//! The HTTP client that posts an envelope.
//!
//! Implements `spec/10-senders.md` §4.1 and §4.3.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use ihb_config::Secret;
use ihb_sender::{Delivery, DeliveryError, Verdict};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::envelope::{Format, evaluate_with_parse_flag};

/// The content type §4.1 requires.
pub const CONTENT_TYPE_VALUE: &str = "text/xml; charset=utf-8";

/// Cap on a downstream SOAP response body (16 MiB) so an oversized reply cannot
/// exhaust memory.
const MAX_RESPONSE_BYTES: usize = 16_777_216;

/// Where to post, and how.
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// `SOAP_ENDPOINT_URL`.
    pub url: String,
    /// `SOAP_TIMEOUT_SECONDS`.
    pub timeout: Duration,
    /// `SOAP_API_KEY`, sent as `Authorization: ApiKey {key}`.
    pub api_key: Option<Secret>,
    /// `SOAP_CLIENT_CERT_PATH`: optional PEM bundle containing client cert and key for mTLS.
    pub client_cert_path: Option<PathBuf>,
}

/// A SOAP client.
///
/// # No connection reuse, unlike MLLP
///
/// `spec/10-senders.md` §4.3 retries with a **fresh client**, and the
/// Python opened one per request. HTTP endpoints behind a load balancer
/// expect that; the long-lived connection of §3.1 is an MLLP convention,
/// not an HTTP one.
#[derive(Debug)]
pub struct SoapClient {
    /// Where it posts.
    endpoint: Endpoint,
    /// Which envelope (`spec/10-senders.md` §4.6).
    format: Format,
    /// Additional CA trust roots (for tests verifying TLS/mTLS without mutating env vars).
    extra_roots: Vec<CertificateDer<'static>>,
}

impl SoapClient {
    /// A client for `endpoint`.
    #[must_use]
    pub const fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            format: Format::Default,
            extra_roots: Vec::new(),
        }
    }

    /// Add extra CA trust roots for TLS verification.
    #[must_use]
    pub fn with_extra_roots(mut self, roots: Vec<CertificateDer<'static>>) -> Self {
        self.extra_roots = roots;
        self
    }

    /// Use another envelope (`spec/10-senders.md` §4.6).
    #[must_use]
    pub const fn with_format(mut self, format: Format) -> Self {
        self.format = format;
        self
    }

    /// Where this posts.
    #[must_use]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Which envelope this posts (`spec/10-senders.md` §4.6).
    #[must_use]
    pub const fn format(&self) -> Format {
        self.format
    }

    /// Post one envelope and read the response.
    async fn post(&self, body: String) -> Result<(u16, String), Attempt> {
        let (secure, connect_host, port, host_header, path_and_query) =
            parse_endpoint(&self.endpoint.url)?;

        let stream = match tokio::time::timeout(
            self.endpoint.timeout,
            TcpStream::connect((connect_host.as_str(), port)),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return Err(Attempt::Connection(error.to_string())),
            Err(_) => return Err(Attempt::Timeout),
        };

        if secure {
            let connector =
                build_tls_connector(self.endpoint.client_cert_path.as_deref(), &self.extra_roots)?;
            let server_name = ServerName::try_from(connect_host)
                .map_err(|_| Attempt::Connection("invalid TLS server name".to_string()))?;
            let tls_stream = match tokio::time::timeout(
                self.endpoint.timeout,
                connector.connect(server_name, stream),
            )
            .await
            {
                Ok(Ok(tls)) => tls,
                Ok(Err(error)) => return Err(Attempt::Connection(error.to_string())),
                Err(_) => return Err(Attempt::Timeout),
            };
            self.exchange(tls_stream, &host_header, &path_and_query, body)
                .await
        } else {
            self.exchange(stream, &host_header, &path_and_query, body)
                .await
        }
    }

    /// Run one HTTP/1.1 request/response exchange over `io`.
    async fn exchange<S>(
        &self,
        io: S,
        host_header: &str,
        path_and_query: &str,
        body: String,
    ) -> Result<(u16, String), Attempt>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
            .await
            .map_err(|error| Attempt::Connection(error.to_string()))?;

        // The connection drives itself on its own task; dropping the join
        // handle is fine because the response is awaited below.
        tokio::spawn(async move {
            let _ = connection.await;
        });

        let mut builder = Request::builder()
            .method("POST")
            .uri(path_and_query)
            .header(CONTENT_TYPE, CONTENT_TYPE_VALUE)
            .header(hyper::header::HOST, host_header);

        // §4.1 — the key is a secret and never reaches a log line; only its
        // presence does.
        if let Some(key) = &self.endpoint.api_key {
            builder = builder.header(AUTHORIZATION, format!("ApiKey {}", key.expose()));
        }

        let request = builder
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| Attempt::Connection(error.to_string()))?;

        let response =
            match tokio::time::timeout(self.endpoint.timeout, sender.send_request(request)).await {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => return Err(Attempt::Connection(error.to_string())),
                Err(_) => return Err(Attempt::Timeout),
            };

        let status = response.status().as_u16();
        let limited = Limited::new(response.into_body(), MAX_RESPONSE_BYTES);
        let collected = match tokio::time::timeout(self.endpoint.timeout, limited.collect()).await {
            Ok(Ok(collected)) => collected.to_bytes(),
            Ok(Err(error)) => return Err(Attempt::Connection(error.to_string())),
            Err(_) => return Err(Attempt::Timeout),
        };

        Ok((status, String::from_utf8_lossy(&collected).into_owned()))
    }
}

/// Build a rustls connector over workspace roots (plus test roots), presenting a
/// client certificate when `client_cert` is configured (`spec/10-senders.md` §4.5).
fn build_tls_connector(
    client_cert: Option<&Path>,
    extra_roots: &[CertificateDer<'static>],
) -> Result<TlsConnector, Attempt> {
    let mut roots =
        ihb_tls::root_store().map_err(|error| Attempt::Connection(error.to_string()))?;
    for cert in extra_roots {
        roots
            .add(cert.clone())
            .map_err(|error| Attempt::Connection(error.to_string()))?;
    }
    let builder = ihb_tls::client_builder().with_root_certificates(roots);
    let config = if let Some(path) = client_cert {
        let chain = CertificateDer::pem_file_iter(path)
            .map_err(|error| Attempt::Connection(format!("{}: {error}", path.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| Attempt::Connection(format!("{}: {error}", path.display())))?;
        if chain.is_empty() {
            return Err(Attempt::Connection(format!(
                "{}: no certificate in the file",
                path.display()
            )));
        }
        let key = PrivateKeyDer::from_pem_file(path)
            .map_err(|error| Attempt::Connection(format!("{}: {error}", path.display())))?;
        builder
            .with_client_auth_cert(chain, key)
            .map_err(|error| Attempt::Connection(error.to_string()))?
    } else {
        builder.with_no_client_auth()
    };
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Validate that `url` is a well-formed `http://` or `https://` endpoint URL
/// without whitespace or embedded credentials (`spec/10-senders.md` §4.1).
///
/// # Errors
///
/// Structural reason when `url` cannot be used as a SOAP endpoint.
pub fn validate_endpoint_url(url: &str) -> Result<(), String> {
    parse_endpoint(url)
        .map(|_| ())
        .map_err(|attempt| match attempt {
            Attempt::Timeout => "URL validation timed out".to_string(),
            Attempt::Connection(reason) => reason,
        })
}

/// Split an HTTP(S) endpoint URI into `(secure, connect_host, port, host_header, path_and_query)`.
fn parse_endpoint(url: &str) -> Result<(bool, String, u16, String, String), Attempt> {
    let trimmed = url.trim();
    if trimmed.contains(char::is_whitespace) {
        return Err(Attempt::Connection(
            "the endpoint URL contains whitespace".to_string(),
        ));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|error| Attempt::Connection(format!("{error}")))?;

    let authority = uri
        .authority()
        .ok_or_else(|| Attempt::Connection("the endpoint URL names no host".to_string()))?;
    if authority.as_str().contains('@') {
        return Err(Attempt::Connection(
            "the endpoint URL must not include userinfo".to_string(),
        ));
    }

    let raw_host = uri
        .host()
        .ok_or_else(|| Attempt::Connection("the endpoint URL names no host".to_string()))?;

    let secure = match uri.scheme_str() {
        Some(scheme) if scheme.eq_ignore_ascii_case("http") => false,
        Some(scheme) if scheme.eq_ignore_ascii_case("https") => true,
        Some(_) | None => {
            return Err(Attempt::Connection(
                "the endpoint URL scheme must be http or https".to_string(),
            ));
        }
    };

    let connect_host = raw_host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(raw_host)
        .to_string();
    if connect_host.is_empty() {
        return Err(Attempt::Connection(
            "the endpoint URL names no host".to_string(),
        ));
    }

    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let formatted_host = if connect_host.contains(':') && !raw_host.starts_with('[') {
        format!("[{connect_host}]")
    } else {
        raw_host.to_string()
    };
    let host_header = match uri.port_u16() {
        Some(explicit) => format!("{formatted_host}:{explicit}"),
        None => formatted_host,
    };
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| "/".to_string(), |p| p.as_str().to_string());

    Ok((secure, connect_host, port, host_header, path_and_query))
}

/// What one attempt produced.
#[derive(Debug)]
enum Attempt {
    /// No response within the timeout. Retryable once (§4.3).
    Timeout,
    /// A connection failure. Not retried (§4.3).
    Connection(String),
}

impl Delivery for SoapClient {
    /// §4.2, §4.3 and §4.4.
    async fn deliver(&mut self, message: &str) -> Result<Verdict, DeliveryError> {
        // §4.6.3 — a message that cannot be wrapped is not posted.
        let body = self
            .format
            .wrap(message)
            .map_err(DeliveryError::Unexpected)?;

        match self.post(body.clone()).await {
            Ok((status, response)) => return Ok(read(status, &response)),

            Err(Attempt::Connection(reason)) => {
                // §4.3 — a connection error fails immediately, without a
                // retry. The endpoint is not there; trying again in the
                // same millisecond will not change that, and Service Bus
                // will redeliver with backoff.
                return Err(DeliveryError::Connection(format!(
                    "SOAP connection error: {reason}"
                )));
            }

            Err(Attempt::Timeout) => {
                tracing::warn!(
                    seconds = self.endpoint.timeout.as_secs(),
                    "no SOAP response within the timeout; retrying once with a fresh client"
                );
            }
        }

        match self.post(body).await {
            Ok((status, response)) => Ok(read(status, &response)),
            Err(Attempt::Timeout) => Err(DeliveryError::Connection(format!(
                // §4.3's exact wording.
                "No SOAP response within {} seconds",
                self.endpoint.timeout.as_secs()
            ))),
            Err(Attempt::Connection(reason)) => Err(DeliveryError::Connection(format!(
                "SOAP connection error: {reason}"
            ))),
        }
    }
}

/// Evaluate a response, logging only structural detail (`§4.4.2`).
fn read(status: u16, body: &str) -> Verdict {
    let (verdict, unparseable) = evaluate_with_parse_flag(status, body);

    if unparseable {
        tracing::warn!(
            status,
            bytes = body.len(),
            "SOAP response body is not well-formed XML; treating as accepted without Status element"
        );
    }

    if !verdict.is_accepted() {
        tracing::warn!(
            status,
            bytes = body.len(),
            code = %verdict.acknowledgement(),
            "the SOAP endpoint did not accept the message"
        );
    }

    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_carries_its_key_as_a_secret() {
        // `spec/04-observability.md` §2 — an API key must not reach a log
        // line, and `Secret` is what stops it.
        let endpoint = Endpoint {
            url: "http://mpi.example/soap".to_string(),
            timeout: Duration::from_secs(30),
            api_key: Some(Secret::new("super-secret")),
            client_cert_path: None,
        };

        let rendered = format!("{endpoint:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
    }

    #[test]
    fn parse_endpoint_extracts_origin_form_host_and_ipv6_target() {
        assert_eq!(
            parse_endpoint("http://mpi.example:8080/soap?v=1").unwrap(),
            (
                false,
                "mpi.example".to_string(),
                8080,
                "mpi.example:8080".to_string(),
                "/soap?v=1".to_string(),
            )
        );
        assert_eq!(
            parse_endpoint("https://[::1]:9090/soap").unwrap(),
            (
                true,
                "::1".to_string(),
                9090,
                "[::1]:9090".to_string(),
                "/soap".to_string(),
            )
        );
        assert_eq!(
            parse_endpoint("http://mpi.example").unwrap(),
            (
                false,
                "mpi.example".to_string(),
                80,
                "mpi.example".to_string(),
                "/".to_string(),
            )
        );
        assert!(parse_endpoint("https://mpi.example/soap").is_ok());
        assert!(parse_endpoint("https://user:pass@mpi.example/soap").is_err());
        assert!(parse_endpoint("ftp://mpi.example/soap").is_err());
        assert!(parse_endpoint("/relative").is_err());
    }
}
