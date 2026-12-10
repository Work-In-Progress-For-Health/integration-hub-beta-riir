//! One `POST`, over plain TCP or TLS.
//!
//! Implements `spec/09-transformers.md` §9.2 and §9.5.
//!
//! A fresh connection per call: the transformer makes at most one call per
//! message and the Python's `requests` session gave no guarantee worth
//! preserving across them.

// `rustc`'s `unreachable_pub` wants `pub(crate)` for items a private module
// shares with its parent; clippy's `redundant_pub_crate` wants `pub` for the
// same items. They cannot both be satisfied, and the first is the one that
// says what is meant.
#![allow(clippy::redundant_pub_crate)]

use std::path::Path;
use std::sync::Arc;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{CONTENT_TYPE, HOST};
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::Error;

/// The content type §9.2 requires.
pub(crate) const CONTENT_TYPE_VALUE: &str = "text/xml; charset=utf-8";

/// Maximum WRDS SOAP response body size accepted (16 MiB).
const MAX_RESPONSE_BYTES: usize = 16_777_216;

/// Split a WRDS endpoint URL into `(secure, connect_host, port, host_header, path_and_query)`.
fn parse_endpoint(endpoint: &str) -> Result<(bool, String, u16, String, String), Error> {
    let trimmed = endpoint.trim();
    if trimmed.contains(char::is_whitespace) {
        return Err(Error::Connection(
            "the endpoint URL is invalid: contains whitespace".to_string(),
        ));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|error| Error::Connection(format!("the endpoint URL is invalid: {error}")))?;
    let authority = uri
        .authority()
        .ok_or_else(|| Error::Connection("the endpoint URL names no host".to_string()))?;
    if authority.as_str().contains('@') {
        return Err(Error::Connection(
            "the endpoint URL must not include userinfo".to_string(),
        ));
    }
    let raw_host = uri
        .host()
        .ok_or_else(|| Error::Connection("the endpoint URL names no host".to_string()))?;
    let secure = match uri.scheme_str() {
        Some(scheme) if scheme.eq_ignore_ascii_case("https") => true,
        Some(scheme) if scheme.eq_ignore_ascii_case("http") => false,
        _ => {
            return Err(Error::Connection(
                "the endpoint URL is not http or https".to_string(),
            ));
        }
    };
    let connect_host = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host)
        .to_string();
    if connect_host.is_empty() {
        return Err(Error::Connection(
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

/// Validate that `endpoint` is a well-formed `http://` or `https://` URL
/// without embedded credentials (`spec/09-transformers.md` §8.7).
///
/// # Errors
///
/// [`Error::Connection`] if `endpoint` cannot be parsed or specifies userinfo.
pub fn validate_endpoint_url(endpoint: &str) -> Result<(), Error> {
    parse_endpoint(endpoint).map(|_| ())
}

/// A TLS connector over the workspace trust roots, presenting a client
/// certificate when one is configured.
///
/// `client_cert` is one PEM file holding the chain and the private key, the
/// shape `requests`' `cert=` took.
///
/// # Errors
///
/// [`Error::Tls`], naming the file but never its contents, when the trust
/// roots cannot be built or the PEM has no certificate or no usable key.
pub(crate) fn connector(client_cert: Option<&Path>) -> Result<TlsConnector, Error> {
    let roots = ihb_tls::root_store().map_err(|error| Error::Tls(error.to_string()))?;
    let builder = ihb_tls::client_builder().with_root_certificates(roots);

    let config = if let Some(path) = client_cert {
        let chain = CertificateDer::pem_file_iter(path)
            .map_err(|error| Error::Tls(format!("{}: {error}", path.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| Error::Tls(format!("{}: {error}", path.display())))?;
        if chain.is_empty() {
            return Err(Error::Tls(format!(
                "{}: no certificate in the file",
                path.display()
            )));
        }
        let key = PrivateKeyDer::from_pem_file(path)
            .map_err(|error| Error::Tls(format!("{}: {error}", path.display())))?;
        builder
            .with_client_auth_cert(chain, key)
            .map_err(|error| Error::Tls(error.to_string()))?
    } else {
        builder.with_no_client_auth()
    };

    Ok(TlsConnector::from(Arc::new(config)))
}

/// `POST` `body` and return the response text for a `200`.
///
/// The caller applies the timeout around this whole call (connect, TLS and
/// read), so nothing here sets its own. Any non-`200` is [`Error::Status`]
/// without reading the body, so a SOAP fault sent with a `500` (the SOAP 1.1
/// convention) surfaces as a status, not as [`Error::Fault`]
/// (`spec/09-transformers.md` §9.5).
///
/// # Errors
///
/// [`Error::Connection`] for a bad URL, refused connection, TLS or HTTP
/// failure; [`Error::Tls`] for an `https` endpoint given no connector;
/// [`Error::Status`] for any status but `200`.
pub(crate) async fn post(
    endpoint: &str,
    tls: Option<&TlsConnector>,
    body: String,
) -> Result<String, Error> {
    let (secure, connect_host, port, host_header, path_and_query) = parse_endpoint(endpoint)?;

    let tcp = TcpStream::connect((connect_host.as_str(), port))
        .await
        .map_err(|error| Error::Connection(error.to_string()))?;

    let request = Request::builder()
        .method("POST")
        .uri(&path_and_query)
        .header(CONTENT_TYPE, CONTENT_TYPE_VALUE)
        .header(HOST, &host_header)
        .body(Full::new(Bytes::from(body)))
        .map_err(|error| Error::Connection(error.to_string()))?;

    if secure {
        let connector =
            tls.ok_or_else(|| Error::Tls("an https endpoint needs a TLS connector".to_string()))?;
        let name = ServerName::try_from(connect_host)
            .map_err(|error| Error::Connection(format!("invalid server name: {error}")))?;
        let stream = connector
            .connect(name, tcp)
            .await
            .map_err(|error| Error::Connection(error.to_string()))?;
        exchange(stream, request).await
    } else {
        exchange(tcp, request).await
    }
}

/// Send `request` over `io` and read the whole response.
async fn exchange<I>(io: I, request: Request<Full<Bytes>>) -> Result<String, Error>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|error| Error::Connection(error.to_string()))?;
    // The connection drives itself; the response below is what is awaited.
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let response = sender
        .send_request(request)
        .await
        .map_err(|error| Error::Connection(error.to_string()))?;

    let status = response.status().as_u16();
    if status != 200 {
        return Err(Error::Status(status));
    }
    let bytes = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
        .collect()
        .await
        .map_err(|error| Error::Connection(error.to_string()))?
        .to_bytes();
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch file that is removed afterwards.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str, content: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("wrds-service-{}-{name}", std::process::id()));
            std::fs::write(&path, content).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn tls_message(result: Result<TlsConnector, Error>) -> String {
        match result {
            Err(Error::Tls(message)) => message,
            Err(other) => panic!("expected a TLS error, got {other:?}"),
            Ok(_) => panic!("expected a TLS error, got a connector"),
        }
    }

    #[test]
    fn no_client_certificate_is_a_usable_connector() {
        assert!(connector(None).is_ok());
    }

    #[test]
    fn a_client_certificate_file_that_is_missing_is_named_in_the_refusal() {
        let path = std::env::temp_dir().join("wrds-service-no-such-cert.pem");
        let message = tls_message(connector(Some(&path)));
        assert!(
            message.contains("wrds-service-no-such-cert.pem"),
            "{message}"
        );
    }

    #[test]
    fn a_pem_with_no_certificate_is_refused_and_its_contents_are_not_echoed() {
        let file = Scratch::new("empty.pem", "SECRET-LOOKING-TEXT\n");
        let message = tls_message(connector(Some(&file.0)));
        assert!(message.contains("no certificate in the file"), "{message}");
        assert!(!message.contains("SECRET-LOOKING-TEXT"), "{message}");
    }

    #[tokio::test]
    async fn a_url_that_is_not_a_url_is_a_connection_error() {
        let error = post("http://exa mple/", None, String::new())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Connection(m) if m.contains("invalid")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_url_with_no_host_is_a_connection_error() {
        let error = post("/just/a/path", None, String::new()).await.unwrap_err();
        assert!(
            matches!(&error, Error::Connection(m) if m.contains("no host")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn an_https_endpoint_without_a_connector_is_a_tls_error() {
        // The connection is made first, so give it something to connect to.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = post(&format!("https://127.0.0.1:{port}/"), None, String::new())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Tls(m) if m.contains("needs a TLS connector")),
            "{error:?}"
        );
    }

    #[test]
    fn endpoint_parsing_preserves_host_header_and_strips_ipv6_brackets() {
        assert_eq!(
            parse_endpoint("http://127.0.0.1:8080/wrds?v=1").unwrap(),
            (
                false,
                "127.0.0.1".to_string(),
                8080,
                "127.0.0.1:8080".to_string(),
                "/wrds?v=1".to_string()
            )
        );
        assert_eq!(
            parse_endpoint("https://[::1]:8090/wrds").unwrap(),
            (
                true,
                "::1".to_string(),
                8090,
                "[::1]:8090".to_string(),
                "/wrds".to_string()
            )
        );
        assert_eq!(
            parse_endpoint("  HTTP://127.0.0.1:8080/wrds?v=1  ").unwrap(),
            (
                false,
                "127.0.0.1".to_string(),
                8080,
                "127.0.0.1:8080".to_string(),
                "/wrds?v=1".to_string()
            )
        );
        assert_eq!(
            parse_endpoint("HTTPS://[::1]:8090/wrds").unwrap(),
            (
                true,
                "::1".to_string(),
                8090,
                "[::1]:8090".to_string(),
                "/wrds".to_string()
            )
        );
        assert!(matches!(
            parse_endpoint("ftp://wrds.example/wrds"),
            Err(Error::Connection(m)) if m.contains("not http or https")
        ));
        assert!(matches!(
            parse_endpoint("https://user:pass@wrds.example/wrds"),
            Err(Error::Connection(m)) if m.contains("userinfo")
        ));
        assert_eq!(
            parse_endpoint("https://[::1]/wrds").unwrap(),
            (
                true,
                "::1".to_string(),
                443,
                "[::1]".to_string(),
                "/wrds".to_string()
            )
        );
    }
}
