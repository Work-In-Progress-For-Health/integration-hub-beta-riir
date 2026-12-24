//! The HTTP endpoint.
//!
//! Implements `spec/11-mock-receivers.md` §3.1, §3.2 and §3.9.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::CONTENT_TYPE;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ihb_bus::message::Outgoing;
use ihb_bus::sink::MessageSink;
use ihb_runtime::shutdown::Watcher;
use tokio::net::TcpListener;

use crate::soap::{control_id, detect_version, extract_payload, fault, success};

/// What the receiver forwards to, and how it is configured.
///
/// Shared by every connection behind an `Arc`; it is read-only after
/// startup, so no lock is needed.
pub struct Receiver<S> {
    /// Where a received message goes, when one is configured (§3.9).
    pub sink: Option<S>,
    /// `EGRESS_SESSION_ID`, stamped on every forwarded message; a
    /// session-enabled queue refuses a message that has none.
    pub session_id: Option<String>,
    /// The Promptly mock (§3.10); its state is shared by every connection.
    pub fhir: crate::fhir::FhirMock,
}

/// What bounds a connection, and the wait for the last of them
/// (`spec/11-mock-receivers.md` §3.1.1).
///
/// Fixed rather than read from the environment: they are set far above what a
/// working sender does, so nobody needs to tune them. A type so that a test
/// can shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Connections served at once; more wait in the listen backlog.
    pub connections: usize,
    /// For a request's headers to arrive, and for a kept-alive connection to
    /// send another request.
    pub header: Duration,
    /// How long shutdown waits for requests already being served.
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            header: Duration::from_secs(30),
            drain: Duration::from_secs(20),
        }
    }
}

/// The pause after a failed accept. Out of file descriptors, every accept
/// fails at once, and without it the loop spins.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// How long a request's whole body may take to arrive.
const BODY_LIMIT: Duration = Duration::from_secs(300);

/// Serve until the watcher says stop.
///
/// On stop the listener closes first and requests already being served are
/// then awaited rather than dropped, for at most [`Limits::drain`], so one
/// already being forwarded still gets its reply. Connections are HTTP/1.1 only; a SOAP sender here needs no more.
///
/// # Errors
///
/// [`std::io::Error`] if the address cannot be bound.
pub async fn serve<S>(
    address: SocketAddr,
    receiver: Arc<Receiver<S>>,
    watcher: Watcher,
) -> std::io::Result<()>
where
    S: MessageSink + 'static,
{
    serve_within(address, receiver, watcher, Limits::default()).await
}

/// [`serve`], with limits other than the usual ones.
///
/// # Errors
///
/// As [`serve`].
pub async fn serve_within<S>(
    address: SocketAddr,
    receiver: Arc<Receiver<S>>,
    watcher: Watcher,
    limits: Limits,
) -> std::io::Result<()>
where
    S: MessageSink + 'static,
{
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr().unwrap_or(address);
    tracing::info!(%bound, forwarding = receiver.sink.is_some(), "http mock receiver listening");

    let mut connections = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            biased;

            () = watcher.wait() => break,

            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined {
                    tracing::warn!(%error, "connection task panicked");
                }
            }

            accepted = listener.accept(), if connections.len() < limits.connections => match accepted {
                Ok((stream, peer)) => {
                    let receiver = Arc::clone(&receiver);
                    let watcher = watcher.clone();
                    connections.spawn(async move {
                        let service = service_fn(move |request| {
                            let receiver = Arc::clone(&receiver);
                            async move { handle(request, receiver).await }
                        });
                        let mut connection = std::pin::pin!(
                            hyper::server::conn::http1::Builder::new()
                                // Without a timer hyper has no limit on the
                                // headers at all.
                                .timer(TokioTimer::new())
                                .header_read_timeout(limits.header)
                                .serve_connection(TokioIo::new(stream), service)
                        );
                        let served = tokio::select! {
                            served = connection.as_mut() => served,
                            // A kept-alive connection with nothing in hand
                            // closes here instead of holding shutdown open.
                            () = watcher.wait() => {
                                connection.as_mut().graceful_shutdown();
                                connection.await
                            }
                        };
                        if let Err(error) = served {
                            tracing::debug!(%peer, %error, "connection ended");
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "could not accept a connection");
                    watcher.sleep(ACCEPT_BACKOFF).await;
                }
            },
        }
    }

    drain(connections, limits.drain).await;
    tracing::info!("http mock receiver stopped");

    Ok(())
}

/// Wait for the open connections, but not for ever
/// (`spec/11-mock-receivers.md` §3.1.1).
///
/// Whatever is left is dropped: its peer has had no answer, so it sends again.
async fn drain(mut connections: tokio::task::JoinSet<()>, limit: Duration) {
    let all = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(limit, all).await.is_err() {
        tracing::warn!(
            open = connections.len(),
            seconds = limit.as_secs(),
            "shutdown did not wait for the connections still open"
        );
    }
}

/// Maximum request body size buffered by the mock receiver
/// (`spec/11-mock-receivers.md` §1.2, §2.7).
pub const MAX_REQUEST_BYTES: usize = 16_777_216;

/// Reject a request whose body exceeded [`MAX_REQUEST_BYTES`].
fn payload_too_large(is_process_message: bool) -> Response<Full<Bytes>> {
    if is_process_message {
        fhir_response(&crate::fhir::MockResponse {
            status: 413,
            body: Some(crate::fhir::operation_outcome(
                "error",
                "too-costly",
                "Request body exceeds maximum size",
            )),
            headers: vec![],
        })
    } else {
        respond(
            crate::soap::Version::OneOne,
            StatusCode::PAYLOAD_TOO_LARGE,
            fault(
                crate::soap::Version::OneOne,
                "Request body exceeds maximum size",
            ),
        )
    }
}

/// Answer one request.
///
/// # Errors
///
/// Never: §1.2 requires a mock to always answer, so every path here
/// produces a response.
async fn handle<S: MessageSink>(
    request: Request<Incoming>,
    receiver: Arc<Receiver<S>>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    handle_with_limit(request, receiver, MAX_REQUEST_BYTES).await
}

/// Answer one request with a caller-supplied body cap (`MAX_REQUEST_BYTES` in production).
async fn handle_with_limit<S, B>(
    request: Request<B>,
    receiver: Arc<Receiver<S>>,
    max_request_bytes: usize,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible>
where
    S: MessageSink,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // §3.10 — the Promptly mock lives beside the SOAP endpoint.
    let path = request.uri().path().to_string();
    let is_process_message =
        request.method() == hyper::Method::POST && crate::fhir::is_process_message_path(&path);
    let status_id = (request.method() == hyper::Method::GET)
        .then(|| path.strip_prefix(&format!("{}/", crate::fhir::STATUS_PATH)))
        .flatten()
        .map(str::to_string);
    let origin = request
        .headers()
        .get(hyper::header::HOST)
        .and_then(|host| host.to_str().ok())
        .map_or_else(
            || "http://localhost".to_string(),
            |host| format!("http://{host}"),
        );

    // §3.11 — and so does the mock CDR.
    let post = request.method() == hyper::Method::POST;
    let is_token = post && path == crate::cdr::TOKEN_PATH;
    let is_cdr = post && path == crate::cdr::MESSAGE_PATH;
    let authorised = is_authorised(request.headers());

    if let Some(job_id) = status_id {
        let result = receiver.fhir.status(&job_id);
        tracing::info!(status = result.status, "FHIR status poll");
        return Ok(fhir_response(&result));
    }

    let body = Limited::new(request.into_body(), max_request_bytes).collect();
    let collected = match tokio::time::timeout(BODY_LIMIT, body).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(error))
            if error
                .downcast_ref::<http_body_util::LengthLimitError>()
                .is_some() =>
        {
            tracing::warn!(
                max_request_bytes,
                "request body exceeds maximum size; rejecting"
            );
            return Ok(payload_too_large(is_process_message));
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "could not read the request body");
            Bytes::new()
        }
        Err(_) => {
            tracing::warn!("the request body did not arrive in time");
            Bytes::new()
        }
    };
    let body = String::from_utf8_lossy(&collected).into_owned();

    if is_process_message {
        return Ok(process_message(&receiver, &body, &origin).await);
    }
    if is_token {
        let result = crate::cdr::token(&body);
        tracing::info!(status = result.status, "CDR token request");
        return Ok(json_response(&result, crate::cdr::JSON));
    }
    if is_cdr {
        return Ok(store_in_cdr(&receiver, &body, authorised).await);
    }

    // §3.3 — detected from the raw text, so a body that does not parse
    // still gets the right reply shape.
    let version = detect_version(&body);

    // §3.4. Note this finds the payload by text scan anywhere in the body,
    // not only as an immediate child of `Body`; broader than §3.4's wording
    // and deliberately forgiving (§3.2).
    let Some(payload) = extract_payload(&body) else {
        // §3.2 — logged at warn, and still answered.
        tracing::warn!("no HL7 payload found in the request");
        return Ok(respond(
            version,
            StatusCode::INTERNAL_SERVER_ERROR,
            fault(version, "No HL7 payload found in the request"),
        ));
    };

    let id = control_id(&payload);

    // §1.1 — the mock convention, honoured here as in `hl7-mock-receiver`.
    if payload.to_ascii_lowercase().contains("fail") {
        tracing::info!(control_id = %id, "rejecting on request");
        return Ok(respond(
            version,
            StatusCode::INTERNAL_SERVER_ERROR,
            fault(version, "Rejected on request"),
        ));
    }

    // §3.9 — forwarding is optional.
    if let Some(sink) = receiver.sink.as_ref() {
        let outgoing = Outgoing::new(payload.clone())
            .with_message_id(id.clone())
            .with_optional_session(receiver.session_id.as_deref());

        if let Err(error) = sink.send(outgoing).await {
            // As `hl7-mock-receiver` §2.3.1: an acknowledgement that says
            // yes when nothing was forwarded is a lie, and a test waiting
            // on the queue would hang rather than fail.
            tracing::error!(%error, control_id = %id, "could not forward; rejecting");
            return Ok(respond(
                version,
                StatusCode::INTERNAL_SERVER_ERROR,
                fault(version, "Could not forward the message"),
            ));
        }
    } else {
        tracing::info!(control_id = %id, bytes = payload.len(), "not forwarding: no queue configured");
    }

    tracing::info!(control_id = %id, "acknowledged");
    Ok(respond(version, StatusCode::OK, success(version, &id)))
}

/// One response, in the detected version's content type (§3.3).
///
/// `Content-Length` is set explicitly so a sender that does not handle
/// chunked replies still reads the whole body. The builder cannot fail for
/// these inputs; the fallback exists so that `handle` stays infallible
/// (§1.2) without an `expect`.
fn respond(
    version: crate::soap::Version,
    status: StatusCode,
    body: String,
) -> Response<Full<Bytes>> {
    let bytes = Bytes::from(body);
    let length = bytes.len();

    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, version.content_type())
        .header(hyper::header::CONTENT_LENGTH, length)
        .body(Full::new(bytes))
        .unwrap_or_else(|_| {
            let mut response = Response::new(Full::new(Bytes::new()));
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response
        })
}

/// `POST /fhir/r4/$process-message` (§3.10).
///
/// Only an **accepted** Bundle is forwarded, so a rejected-then-retried
/// scenario puts one message on the queue, not two. A forward that fails is a
/// `500` rather than an acknowledgement, for the reason §3.9 gives.
async fn process_message<S: MessageSink>(
    receiver: &Receiver<S>,
    body: &str,
    origin: &str,
) -> Response<Full<Bytes>> {
    let result = receiver.fhir.submit(body, origin);
    tracing::info!(bytes = body.len(), status = result.status, "FHIR POST");

    if result.status == 202
        && let Some(sink) = receiver.sink.as_ref()
    {
        let outgoing =
            Outgoing::new(body.to_string()).with_optional_session(receiver.session_id.as_deref());
        if let Err(error) = sink.send(outgoing).await {
            tracing::error!(%error, "could not forward the Bundle; rejecting");
            return fhir_response(&crate::fhir::MockResponse {
                status: 500,
                body: Some(crate::fhir::operation_outcome(
                    "error",
                    "transient",
                    "Could not forward the message",
                )),
                headers: vec![],
            });
        }
    }
    fhir_response(&result)
}

/// Whether a request has a bearer token or an API key. Which one is not
/// checked: the mock issues neither in advance.
fn is_authorised(headers: &hyper::HeaderMap) -> bool {
    let given = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    given("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| given("x-api-key"))
        .is_some_and(|credential| !credential.trim().is_empty())
}

/// `POST /cdr/hl7v2/v0` (§3.11). An accepted message is forwarded as ER7, and
/// a forward that fails is a `500`, as §3.10.1.
async fn store_in_cdr<S: MessageSink>(
    receiver: &Receiver<S>,
    body: &str,
    authorised: bool,
) -> Response<Full<Bytes>> {
    let (result, message) = crate::cdr::store(body, authorised);
    tracing::info!(bytes = body.len(), status = result.status, "CDR POST");

    if let Some(message) = message
        && let Some(sink) = receiver.sink.as_ref()
    {
        let outgoing = Outgoing::new(message).with_optional_session(receiver.session_id.as_deref());
        if let Err(error) = sink.send(outgoing).await {
            tracing::error!(%error, "could not forward the message; rejecting");
            let body = serde_json::json!({ "error": { "code": 500, "status": "INTERNAL" } });
            return json_response(&crate::cdr::answer(500, body), crate::cdr::JSON);
        }
    }
    json_response(&result, crate::cdr::JSON)
}

/// A [`crate::fhir::MockResponse`] as HTTP.
fn fhir_response(result: &crate::fhir::MockResponse) -> Response<Full<Bytes>> {
    json_response(result, "application/fhir+json")
}

/// A [`crate::fhir::MockResponse`] as HTTP, in the media type given.
fn json_response(
    result: &crate::fhir::MockResponse,
    media_type: &'static str,
) -> Response<Full<Bytes>> {
    let bytes = result
        .body
        .as_ref()
        .map_or_else(Bytes::new, |body| Bytes::from(body.to_string()));
    let mut builder = Response::builder()
        .status(result.status)
        .header(hyper::header::CONTENT_LENGTH, bytes.len());
    if result.body.is_some() {
        builder = builder.header(CONTENT_TYPE, media_type);
    }
    for (name, value) in &result.headers {
        builder = builder.header(name, value);
    }
    builder.body(Full::new(bytes)).unwrap_or_else(|_| {
        let mut response = Response::new(Full::new(Bytes::new()));
        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        response
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ihb_bus::fake::FakeSender;

    fn empty_receiver() -> Arc<Receiver<FakeSender>> {
        Arc::new(Receiver {
            sink: None,
            session_id: None,
            fhir: crate::fhir::FhirMock::new(),
        })
    }

    #[tokio::test]
    async fn oversized_soap_and_fhir_bodies_return_413() {
        // spec/11-mock-receivers.md §1.2, §2.7.
        let soap_req = Request::builder()
            .method("POST")
            .uri("/soap")
            .body(Full::new(Bytes::from(vec![b'a'; 64])))
            .unwrap();
        let soap_resp = handle_with_limit(soap_req, empty_receiver(), 32)
            .await
            .unwrap();
        assert_eq!(soap_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let soap_body = soap_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&soap_body).contains("Fault"));

        let fhir_req = Request::builder()
            .method("POST")
            .uri("/fhir/r4/$process-message")
            .body(Full::new(Bytes::from(vec![b'b'; 64])))
            .unwrap();
        let fhir_resp = handle_with_limit(fhir_req, empty_receiver(), 32)
            .await
            .unwrap();
        assert_eq!(fhir_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let fhir_body = fhir_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&fhir_body).contains("OperationOutcome"));
    }
}
