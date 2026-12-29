//! One HTTP request, over plain TCP or TLS, behind a trait.
//!
//! The trait exists so the retry and polling policy of [`crate::client`] is
//! tested without a socket (`spec/10-senders.md` §8.8). [`HyperTransport`] is
//! the real one: a fresh connection per request, no redirects followed, and a
//! cap on how much of a response is read.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::HOST;
use hyper::{Request as HyperRequest, Uri};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

/// The most of a response that is read. An `OperationOutcome` is small; a
/// peer that sends more is not one.
pub const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// The request methods this service uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// The status poll.
    Get,
    /// The Bundle and the token request.
    Post,
}

impl Method {
    /// The wire name, also used in log lines.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// A request to send.
#[derive(Clone)]
pub struct Request {
    /// The method.
    pub method: Method,
    /// An absolute `http` or `https` URL.
    pub url: String,
    /// Header names and values, in order.
    pub headers: Vec<(String, String)>,
    /// The body, for a `POST`.
    pub body: Option<Vec<u8>>,
    /// Bounds the whole exchange: connect, TLS, request and response.
    pub timeout: Duration,
}

/// A response. For an accepted POST, a redirect or a client error, an
/// unreadable body leaves the status and headers intact (`spec/10-senders.md` §8.2).
#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// Header names (lower-cased) and values.
    pub headers: Vec<(String, String)>,
    /// The body, at most [`MAX_RESPONSE_BYTES`].
    pub body: Vec<u8>,
}

// §8.6. URLs, headers and bodies can all carry secrets or clinical data.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Response {
    /// A header by case-insensitive name.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The body as text, lossily.
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The body as JSON, or `None` when it is not.
    #[must_use]
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// Anything that stopped a request producing a response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

/// Something that can send a [`Request`].
pub trait Transport: Send {
    /// Send it and read the response. Preserve a POST's 202 and any 3xx
    /// or 4xx even if its body fails or times out (spec/10 `§8.2`–`§8.2a`).
    ///
    /// # Errors
    ///
    /// [`TransportError`] for a bad URL, a refused connection, TLS or HTTP
    /// failure, an oversized response or the timeout.
    fn send(
        &mut self,
        request: Request,
    ) -> impl Future<Output = Result<Response, TransportError>> + Send;
}

/// The real transport.
#[derive(Clone)]
pub struct HyperTransport {
    /// Verifies `https` peers against the workspace roots.
    tls: TlsConnector,
}

impl std::fmt::Debug for HyperTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HyperTransport").finish_non_exhaustive()
    }
}

impl HyperTransport {
    /// A transport that verifies `https` peers against the workspace roots.
    ///
    /// # Errors
    ///
    /// [`TransportError`] when the trust roots cannot be built.
    pub fn new() -> Result<Self, TransportError> {
        let roots = ihb_tls::root_store().map_err(|error| TransportError(error.to_string()))?;
        let config = ihb_tls::client_builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            tls: TlsConnector::from(Arc::new(config)),
        })
    }
}

impl Transport for HyperTransport {
    async fn send(&mut self, request: Request) -> Result<Response, TransportError> {
        let timeout = request.timeout;
        let method = request.method;
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| TransportError("request deadline is out of range".to_string()))?;
        let timed_out =
            |_| TransportError(format!("timed out after {:.1}s", timeout.as_secs_f64()));
        let response = tokio::time::timeout_at(deadline, self.exchange(request))
            .await
            .map_err(timed_out)??;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some((name.as_str().to_string(), value.to_str().ok()?.to_string()))
            })
            .collect();

        // One deadline covers both phases. A lost error body must not
        // turn a refusal into a transport retry. In particular a 404
        // ends the exchange on both submission and polling (§8.2a).
        let read = Limited::new(response.into_body(), MAX_RESPONSE_BYTES).collect();
        let body = match tokio::time::timeout_at(deadline, read).await {
            Ok(Ok(bytes)) => bytes.to_bytes().to_vec(),
            _ if (method == Method::Post && status == 202) || (300..500).contains(&status) => {
                Vec::new()
            }
            Ok(Err(error)) => {
                return Err(TransportError(format!(
                    "could not read the response: {error}"
                )));
            }
            Err(error) => return Err(timed_out(error)),
        };
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

impl HyperTransport {
    /// Connect and send up to the response headers.
    async fn exchange(
        &self,
        request: Request,
    ) -> Result<hyper::Response<hyper::body::Incoming>, TransportError> {
        let fail = |error: &dyn std::fmt::Display| TransportError(error.to_string());
        let (secure, connect_host, port, host_header, path_and_query) = parse_target(&request.url)?;

        let mut builder = HyperRequest::builder()
            .method(request.method.as_str())
            .uri(&path_and_query)
            .header(HOST, host_header);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        let hyper_request = builder
            .body(Full::new(Bytes::from(request.body.unwrap_or_default())))
            .map_err(|error| fail(&error))?;

        let tcp = TcpStream::connect((connect_host.as_str(), port))
            .await
            .map_err(|error| fail(&error))?;
        if secure {
            let name = ServerName::try_from(connect_host)
                .map_err(|error| TransportError(format!("invalid server name: {error}")))?;
            let stream = self
                .tls
                .connect(name, tcp)
                .await
                .map_err(|error| fail(&error))?;
            exchange(stream, hyper_request).await
        } else {
            exchange(tcp, hyper_request).await
        }
    }
}

/// Split an HTTP(S) target into `(secure, connect_host, port, host_header, path_and_query)`.
fn parse_target(url: &str) -> Result<(bool, String, u16, String, String), TransportError> {
    let uri: Uri = url
        .parse()
        .map_err(|error| TransportError(format!("the URL is invalid: {error}")))?;
    let raw_host = uri
        .host()
        .ok_or_else(|| TransportError("the URL names no host".to_string()))?;
    let secure = match uri.scheme_str() {
        Some("https") => true,
        Some("http") => false,
        _ => return Err(TransportError("the URL is not http or https".to_string())),
    };
    let connect_host = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host)
        .to_string();
    if connect_host.is_empty() {
        return Err(TransportError("the URL names no host".to_string()));
    }
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let host_header = authority_header(raw_host, uri.port_u16());
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| "/".to_string(), |p| p.as_str().to_string());
    Ok((secure, connect_host, port, host_header, path_and_query))
}

/// `Host` carries the port only when the URL did.
fn authority_header(host: &str, port: Option<u16>) -> String {
    port.map_or_else(|| host.to_string(), |port| format!("{host}:{port}"))
}

/// Return the response as soon as its headers arrive.
async fn exchange<I>(
    io: I,
    request: HyperRequest<Full<Bytes>>,
) -> Result<hyper::Response<hyper::body::Incoming>, TransportError>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let fail = |error: &dyn std::fmt::Display| TransportError(error.to_string());
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|error| fail(&error))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });

    sender
        .send_request(request)
        .await
        .map_err(|error| fail(&error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_debug_excludes_credentials_and_payloads() {
        // spec/10 §8.4, §8.6.
        for name in ["Authorization", "X-API-Key", "Content-Type"] {
            let headers = vec![(name.into(), "SECRET".into())];
            let body = b"client_secret=SECRET".to_vec();
            let request = Request {
                method: Method::Post,
                url: "https://example.test/?token=SECRET".into(),
                headers: headers.clone(),
                body: Some(body.clone()),
                timeout: Duration::from_secs(1),
            };
            let response = Response {
                status: 200,
                headers,
                body,
            };
            assert_eq!(format!("{request:?}"), "Request { method: Post, .. }");
            assert_eq!(format!("{response:?}"), "Response { status: 200, .. }");
        }
    }

    #[test]
    fn a_header_is_found_whatever_its_case() {
        let response = Response {
            status: 202,
            headers: vec![("content-location".into(), "/status/1".into())],
            body: vec![],
        };
        assert_eq!(response.header("Content-Location"), Some("/status/1"));
        assert_eq!(response.header("Retry-After"), None);
    }

    #[test]
    fn the_host_header_carries_the_port_only_when_the_url_did() {
        assert_eq!(authority_header("example.org", None), "example.org");
        assert_eq!(authority_header("localhost", Some(8080)), "localhost:8080");
    }

    #[test]
    fn a_body_that_is_not_json_is_none() {
        let response = Response {
            status: 200,
            headers: vec![],
            body: b"not json".to_vec(),
        };
        assert!(response.json().is_none());
        assert_eq!(response.text(), "not json");
    }

    #[test]
    fn target_parsing_handles_ipv6_default_ports_and_bad_schemes() {
        assert_eq!(
            parse_target("http://[::1]:8080/Bundle").unwrap(),
            (
                false,
                "::1".to_string(),
                8080,
                "[::1]:8080".to_string(),
                "/Bundle".to_string()
            )
        );
        assert_eq!(
            parse_target("https://fhir.example/r4").unwrap(),
            (
                true,
                "fhir.example".to_string(),
                443,
                "fhir.example".to_string(),
                "/r4".to_string()
            )
        );
        assert!(parse_target("ftp://fhir.example/r4").is_err());
    }
}
