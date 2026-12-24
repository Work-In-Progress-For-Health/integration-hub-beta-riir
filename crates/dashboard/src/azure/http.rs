//! A small HTTPS client for the Azure REST APIs.
//!
//! Implements `spec/15-dashboard.md` §4.6 and §4.7.
//!
//! # Why this exists rather than a client library
//!
//! Three requests, all of them "GET or POST JSON with a bearer token and a
//! deadline". A general-purpose HTTP client would bring its own TLS stack
//! alongside the `tokio-rustls` one this workspace already has, and
//! `deny.toml` counts duplicate stacks as something to justify rather than
//! collect.
//!
//! # Everything has a deadline
//!
//! §2.2.2 gives every route a timeout even when Azure is unreachable. A
//! request with no deadline is how a page hangs, and a hung operations
//! dashboard is worse than one reporting unknown — nobody can tell it is
//! broken.

use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, RETRY_AFTER};
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

/// How long any single request may take.
///
/// Chosen against §2.2.2: a page fans out to several of these
/// concurrently, so this is roughly the worst case for a cold render, and
/// a whole minute of it would be a blank page for a minute.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a request did not produce a body.
///
/// Every variant ends the same way — §4.2 turns it into an empty result —
/// but they are distinguished because the **log line** is the only place an
/// operator finds out why a panel is blank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// The URL could not be parsed, or names no host.
    Url(String),
    /// The connection or the TLS handshake failed.
    Connect(String),
    /// The request was sent and no answer arrived in time.
    Timeout,
    /// The server answered with a status outside 2xx.
    Status {
        /// The status.
        code: u16,
        /// As much of the body as is worth logging.
        body: String,
        /// How long the service asked to be left alone, when it said.
        retry_after: Option<Duration>,
    },
    /// The answer arrived and was not what was expected.
    Body(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(reason) => write!(f, "the URL is not usable: {reason}"),
            Self::Connect(reason) => write!(f, "could not connect: {reason}"),
            Self::Timeout => write!(f, "no answer within {REQUEST_TIMEOUT:?}"),
            Self::Status { code, body, .. } => write!(f, "the service answered {code}: {body}"),
            Self::Body(reason) => write!(f, "the answer could not be read: {reason}"),
        }
    }
}

/// How much of an error body reaches a log line.
///
/// An Azure error body is a short JSON document, but a misrouted request
/// can return an HTML error page, and a whole one in a log line helps
/// nobody.
const ERROR_BODY_LIMIT: usize = 512;

/// A client that speaks HTTPS to one set of hosts.
///
/// The TLS configuration is built once and shared: assembling the root
/// store per request is measurable, and every request here goes to Azure.
#[derive(Clone)]
pub struct HttpsClient {
    /// The shared TLS configuration (§4.7).
    tls: Arc<ClientConfig>,
}

impl std::fmt::Debug for HttpsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpsClient").finish_non_exhaustive()
    }
}

/// Maximum Azure response body size accepted (16 MiB).
const MAX_RESPONSE_BYTES: usize = 16_777_216;

/// Split an Azure HTTPS URL into `(connect_host, port, host_header, path_and_query)`.
fn parse_https_target(url: &str) -> Result<(String, u16, String, String), HttpError> {
    let uri: Uri = url.parse().map_err(|e| HttpError::Url(format!("{e}")))?;
    let raw_host = uri
        .host()
        .ok_or_else(|| HttpError::Url("no host".to_string()))?;

    // §4.7 — HTTPS only. A plaintext URL here would send a bearer token
    // for the whole subscription over the network in the clear, so this
    // is a refusal rather than a downgrade.
    if uri.scheme_str() != Some("https") {
        return Err(HttpError::Url(format!(
            "{raw_host} was reached over {}; Azure endpoints must be https \
             (spec/15-dashboard.md §4.7)",
            uri.scheme_str().unwrap_or("no scheme")
        )));
    }

    let connect_host = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host)
        .to_string();
    if connect_host.is_empty() {
        return Err(HttpError::Url("no host".to_string()));
    }
    let port = uri.port_u16().unwrap_or(443);
    let host_header = uri
        .authority()
        .map_or_else(|| raw_host.to_string(), |a| a.as_str().to_string());
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| "/".to_string(), |p| p.as_str().to_string());

    Ok((connect_host, port, host_header, path_and_query))
}

impl HttpsClient {
    /// A client trusting the Mozilla root store, plus the corporate CA
    /// bundle if one is configured (§4.7, `spec/18-deployment.md` §4.1).
    ///
    /// Certificate verification is not configurable here, deliberately.
    /// The one place this specification allows it to be turned off is the
    /// local Cosmos emulator (§5.6.1), and that is a separate decision made
    /// in the configuration rather than a knob on the transport.
    ///
    /// # Errors
    ///
    /// [`ihb_tls::TrustError`] if `SSL_CERT_FILE` names a bundle that
    /// cannot be read or contains no usable certificate. This is fallible
    /// rather than falling back to the default roots, because
    /// `spec/18-deployment.md` §4.3 says exactly that: continuing with the
    /// defaults turns a certificate problem into a handshake failure
    /// somewhere else entirely.
    ///
    /// With no bundle configured — the laptop case of §1.2 — this cannot
    /// fail.
    pub fn new() -> Result<Self, ihb_tls::TrustError> {
        let tls = ihb_tls::client_builder()
            .with_root_certificates(ihb_tls::root_store()?)
            .with_no_client_auth();

        Ok(Self { tls: Arc::new(tls) })
    }

    /// `GET url` with a bearer token, parsed as JSON.
    ///
    /// # Errors
    ///
    /// Any [`HttpError`]. The caller turns it into an empty result (§4.2)
    /// after logging it.
    pub async fn get_json(
        &self,
        url: &str,
        token: Option<&str>,
    ) -> Result<serde_json::Value, HttpError> {
        self.send(Method::Get, url, token, None, &[]).await
    }

    /// `POST url` with a JSON body and a bearer token, parsed as JSON.
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn post_json(
        &self,
        url: &str,
        token: Option<&str>,
        body: String,
    ) -> Result<serde_json::Value, HttpError> {
        self.send(
            Method::Post,
            url,
            token,
            Some(("application/json", body)),
            &[],
        )
        .await
    }

    /// `POST url` with a form body — the AAD token endpoint's shape.
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn post_form(&self, url: &str, body: String) -> Result<serde_json::Value, HttpError> {
        self.send(
            Method::Post,
            url,
            None,
            Some(("application/x-www-form-urlencoded", body)),
            &[],
        )
        .await
    }

    /// `POST url` with a JSON body and extra headers — Cosmos' shape,
    /// which authenticates with its own signed header rather than a bearer
    /// token (`spec/15-dashboard.md` §5.7.1).
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn post_json_with(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<serde_json::Value, HttpError> {
        self.send(
            Method::Post,
            url,
            None,
            Some(("application/json", body)),
            headers,
        )
        .await
    }

    /// `POST url` as a Cosmos **query** (`spec/15-dashboard.md` §10.1).
    ///
    /// Cosmos distinguishes a query from a create by the content type
    /// alone: the same URL and verb with `application/json` is an attempt to
    /// create a document named by the body.
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn post_query_with(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<serde_json::Value, HttpError> {
        self.send(
            Method::Post,
            url,
            None,
            Some(("application/query+json", body)),
            headers,
        )
        .await
    }

    /// `PUT url` with a JSON body and extra headers — replacing one Cosmos
    /// document, which with `If-Match` is refused with a `412` when somebody
    /// has changed it (`spec/15-dashboard.md` §5.6.5).
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn put_json_with(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<serde_json::Value, HttpError> {
        self.send(
            Method::Put,
            url,
            None,
            Some(("application/json", body)),
            headers,
        )
        .await
    }

    /// `DELETE url` with extra headers (`spec/15-dashboard.md` §10.1).
    ///
    /// A successful delete answers `204` with no body, which is
    /// [`serde_json::Value::Null`] here rather than a parse error.
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn delete_with(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<serde_json::Value, HttpError> {
        self.send(Method::Delete, url, None, None, headers).await
    }

    /// `GET url` with extra headers — the managed-identity endpoint's shape
    /// (§4.6.2), which authenticates with a header rather than a token.
    ///
    /// # Errors
    ///
    /// As [`HttpsClient::get_json`].
    pub async fn get_json_with(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<serde_json::Value, HttpError> {
        self.send(Method::Get, url, None, None, headers).await
    }

    /// One request, with §2.2.2's deadline over the whole of it.
    async fn send(
        &self,
        method: Method,
        url: &str,
        token: Option<&str>,
        body: Option<(&str, String)>,
        headers: &[(&str, &str)],
    ) -> Result<serde_json::Value, HttpError> {
        // The timeout wraps connect, send and read together. Three separate
        // deadlines would let a slow server take three times as long as any
        // one of them allows.
        tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.send_inner(method, url, token, body, headers),
        )
        .await
        .unwrap_or(Err(HttpError::Timeout))
    }

    /// The request itself, which `send` wraps in the overall timeout.
    async fn send_inner(
        &self,
        method: Method,
        url: &str,
        token: Option<&str>,
        body: Option<(&str, String)>,
        headers: &[(&str, &str)],
    ) -> Result<serde_json::Value, HttpError> {
        let (connect_host, port, host_header, path_and_query) = parse_https_target(url)?;

        let tcp = TcpStream::connect((connect_host.as_str(), port))
            .await
            .map_err(|e| HttpError::Connect(e.to_string()))?;

        let server_name = ServerName::try_from(connect_host.clone()).map_err(|e| {
            HttpError::Url(format!("{connect_host} is not a valid server name: {e}"))
        })?;

        let stream = TlsConnector::from(Arc::clone(&self.tls))
            .connect(server_name, tcp)
            .await
            .map_err(|e| HttpError::Connect(format!("TLS: {e}")))?;

        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| HttpError::Connect(e.to_string()))?;

        tokio::spawn(async move {
            let _ = connection.await;
        });

        let mut builder = Request::builder()
            .method(method.as_str())
            .uri(&path_and_query)
            .header(HOST, host_header)
            .header(ACCEPT, "application/json");

        if let Some(token) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }

        let request = match body {
            Some((content_type, body)) => builder
                .header(CONTENT_TYPE, content_type)
                .body(Full::new(Bytes::from(body))),
            None => builder.body(Full::new(Bytes::new())),
        }
        .map_err(|e| HttpError::Url(e.to_string()))?;

        let response = sender
            .send_request(request)
            .await
            .map_err(|e| HttpError::Connect(e.to_string()))?;

        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|text| parse_retry_after(text, time::OffsetDateTime::now_utc()));
        let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|e| HttpError::Body(e.to_string()))?
            .to_bytes();

        if !(200..300).contains(&status) {
            let body = String::from_utf8_lossy(&collected);
            return Err(HttpError::Status {
                code: status,
                // Truncated on a character boundary: a body that is not
                // UTF-8 must not panic the slice.
                body: body.chars().take(ERROR_BODY_LIMIT).collect(),
                retry_after,
            });
        }

        // `204 No Content` is a success with nothing to parse.
        if collected.is_empty() {
            return Ok(serde_json::Value::Null);
        }

        serde_json::from_slice(&collected).map_err(|e| HttpError::Body(e.to_string()))
    }
}

/// Read a `Retry-After`: seconds, or the date to wait for (RFC 9110 §10.2.3).
///
/// A date already past is no wait. Anything else is no answer, and the caller
/// uses its own schedule (§5.8.4).
#[expect(
    clippy::arithmetic_side_effects,
    reason = "RCA-EXC-2: the difference of two OffsetDateTime always fits a Duration"
)]
fn parse_retry_after(text: &str, now: time::OffsetDateTime) -> Option<Duration> {
    let text = text.trim();
    if let Ok(seconds) = text.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let until =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc2822).ok()?;
    Some(Duration::try_from(until - now).unwrap_or(Duration::ZERO))
}

/// The verbs used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `DELETE`.
    Delete,
}

impl Method {
    /// The verb as HTTP spells it.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_plaintext_url_is_refused_rather_than_downgraded() {
        // spec/15-dashboard.md §4.7 — THE test of this file.
        //
        // These requests carry a bearer token good for the whole
        // subscription. Sending one over plaintext because a URL said
        // `http://` would put it on the network in the clear, so a
        // misconfiguration has to fail rather than proceed.
        let client = HttpsClient::new().expect("no CA bundle is configured in tests");

        let error = client
            .get_json("http://management.azure.com/x", Some("a-token"))
            .await
            .expect_err("plaintext must be refused");

        assert!(matches!(error, HttpError::Url(_)), "{error:?}");
        assert!(error.to_string().contains("must be https"), "{error}");
    }

    #[tokio::test]
    async fn a_url_with_no_host_is_refused() {
        let client = HttpsClient::new().expect("no CA bundle is configured in tests");

        let error = client.get_json("not a url", None).await.unwrap_err();

        assert!(matches!(error, HttpError::Url(_)), "{error:?}");
    }

    #[tokio::test]
    async fn an_unreachable_host_is_a_connect_error_not_a_hang() {
        // §2.2.2 — a page that hangs is worse than one reporting unknown,
        // because nobody can tell it is broken. `.invalid` is reserved by
        // RFC 2606 and never resolves.
        let client = HttpsClient::new().expect("no CA bundle is configured in tests");

        let error = client
            .get_json("https://dashboard-test.invalid/x", None)
            .await
            .unwrap_err();

        assert!(
            matches!(error, HttpError::Connect(_) | HttpError::Timeout),
            "{error:?}"
        );
    }

    #[test]
    fn every_error_says_something_an_operator_can_act_on() {
        // These are the only explanation of why a panel is empty (§4.2
        // swallows the error itself), so each has to name what happened.
        let errors = [
            HttpError::Url("no host".to_string()),
            HttpError::Connect("refused".to_string()),
            HttpError::Timeout,
            HttpError::Status {
                code: 403,
                body: "Forbidden".to_string(),
                retry_after: None,
            },
            HttpError::Body("expected object".to_string()),
        ];

        for error in errors {
            let rendered = error.to_string();
            assert!(!rendered.is_empty(), "{error:?}");
            assert!(
                rendered.len() > "error".len(),
                "{error:?} renders as {rendered:?}, which explains nothing"
            );
        }

        assert!(
            HttpError::Status {
                code: 403,
                body: "Forbidden".to_string(),
                retry_after: None,
            }
            .to_string()
            .contains("403"),
            "the status is the first thing to look at"
        );
    }

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        // `spec/15-dashboard.md` §5.8.4.
        let now = time::macros::datetime!(2026-12-22 10:00:00 UTC);
        let parse = |text| parse_retry_after(text, now);

        assert_eq!(parse("120"), Some(Duration::from_secs(120)));
        assert_eq!(
            parse("Tue, 22 Dec 2026 10:00:30 GMT"),
            Some(Duration::from_secs(30))
        );
        assert_eq!(parse("Tue, 22 Dec 2026 09:00:00 GMT"), Some(Duration::ZERO));
        for other in ["", "soon", "-5", "1.5"] {
            assert_eq!(parse(other), None, "{other}");
        }
    }

    #[test]
    fn the_verbs_are_spelled_the_way_http_spells_them() {
        assert_eq!(Method::Get.as_str(), "GET");
        assert_eq!(Method::Post.as_str(), "POST");
        assert_eq!(Method::Delete.as_str(), "DELETE");
    }

    #[test]
    fn https_targets_use_origin_form_preserve_port_and_strip_ipv6_brackets() {
        assert_eq!(
            parse_https_target(
                "https://management.azure.com/subscriptions/x?api-version=2024-03-01"
            )
            .unwrap(),
            (
                "management.azure.com".to_string(),
                443,
                "management.azure.com".to_string(),
                "/subscriptions/x?api-version=2024-03-01".to_string(),
            )
        );
        assert_eq!(
            parse_https_target("https://[::1]:8443/dbs/a").unwrap(),
            (
                "::1".to_string(),
                8443,
                "[::1]:8443".to_string(),
                "/dbs/a".to_string(),
            )
        );
        assert!(matches!(
            parse_https_target("http://management.azure.com/x"),
            Err(HttpError::Url(m)) if m.contains("must be https")
        ));
    }

    /// A client that trusts the test authority, and an address that answers each
    /// connection with the next of `answers` and passes on what it was sent.
    ///
    /// The certificate is `ihb-tls`'s, for `localhost`, and for tests only.
    async fn azure(
        answers: Vec<&'static str>,
    ) -> (HttpsClient, String, tokio::sync::mpsc::Receiver<String>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_rustls::rustls::RootCertStore;
        use tokio_rustls::rustls::pki_types::pem::PemObject as _;
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

        let pem = |text: &'static str| CertificateDer::from_pem_slice(text.as_bytes()).unwrap();
        let config = ihb_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![pem(include_str!("../../../ihb-tls/tests/pki/server.pem"))],
                PrivateKeyDer::from_pem_slice(include_bytes!(
                    "../../../ihb-tls/tests/pki/server.key"
                ))
                .unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );

        let (heard, hearing) = tokio::sync::mpsc::channel(answers.len());
        tokio::spawn(async move {
            for answer in answers {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = acceptor.accept(socket).await.unwrap();
                let mut request = Vec::new();
                // The headers, and then the body when the test sends one: it
                // always ends in a brace.
                loop {
                    let mut buffer = [0; 4096];
                    let read = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    let has_body = text.starts_with("POST") || text.starts_with("PUT");
                    if text.ends_with(if has_body { "}" } else { "\r\n\r\n" }) {
                        break;
                    }
                }
                stream.write_all(answer.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
                heard
                    .send(String::from_utf8(request).unwrap())
                    .await
                    .unwrap();
            }
        });

        let mut roots = RootCertStore::empty();
        roots
            .add(pem(include_str!("../../../ihb-tls/tests/pki/ca.pem")))
            .unwrap();
        let tls = ihb_tls::client_builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (HttpsClient { tls: Arc::new(tls) }, url, hearing)
    }

    #[tokio::test]
    async fn a_request_over_tls_carries_what_azure_reads_and_returns_what_it_says() {
        // spec/15-dashboard.md §4.7. Every page's data comes through here.
        const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"value\":1}";
        let (client, url, mut heard) = azure(vec![
            OK,
            OK,
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;

        let body = client
            .post_json(&format!("{url}/v1/q?a=1&b=2"), Some("tok"), "{}".into())
            .await
            .unwrap();
        assert_eq!(body["value"], 1);
        let request = heard.recv().await.unwrap();
        assert!(
            request.starts_with("POST /v1/q?a=1&b=2 HTTP/1.1\r\n"),
            "{request}"
        );
        let host = url.trim_start_matches("https://");
        for line in [
            format!("host: {host}\r\n"),
            "authorization: Bearer tok\r\n".to_string(),
            "content-type: application/json\r\n".to_string(),
            "content-length: 2\r\n".to_string(),
        ] {
            assert!(request.contains(&line), "{line} in {request}");
        }

        client
            .post_query_with(&url, &[("x-ms-version", "2018-12-31")], "{}".into())
            .await
            .unwrap();
        let request = heard.recv().await.unwrap();
        assert!(
            request.contains("x-ms-version: 2018-12-31\r\n"),
            "{request}"
        );
        assert!(
            request.contains("content-type: application/query+json\r\n"),
            "{request}"
        );
        assert!(!request.contains("authorization"), "{request}");

        // Cosmos answers a delete with no body, which is not an error.
        let nothing = client.delete_with(&format!("{url}/d"), &[]).await.unwrap();
        assert!(nothing.is_null());
        assert!(
            heard
                .recv()
                .await
                .unwrap()
                .starts_with("DELETE /d HTTP/1.1")
        );
    }

    #[tokio::test]
    async fn a_refusal_and_a_page_that_is_not_json_are_told_apart() {
        let (client, url, _heard) = azure(vec![
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 4\r\n\r\nslow",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n<html>",
        ])
        .await;

        match client.get_json(&url, None).await.unwrap_err() {
            HttpError::Status {
                code,
                body,
                retry_after,
            } => {
                assert_eq!((code, body.as_str()), (429, "slow"));
                assert_eq!(retry_after, Some(Duration::from_secs(7)));
            }
            other => panic!("{other:?}"),
        }
        let error = client.get_json(&url, None).await.unwrap_err();
        assert!(matches!(error, HttpError::Body(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_certificate_from_nobody_we_trust_is_refused() {
        // §4.7: verification cannot be turned off, so the token is not sent.
        let (_, url, mut heard) = azure(vec![""]).await;
        let client = HttpsClient::new().expect("no CA bundle is configured in tests");

        let error = client.get_json(&url, Some("tok")).await.unwrap_err();
        assert!(matches!(error, HttpError::Connect(_)), "{error:?}");
        assert_eq!(heard.recv().await, None);
    }
}
