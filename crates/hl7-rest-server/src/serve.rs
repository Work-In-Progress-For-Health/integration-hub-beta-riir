//! Accepting connections, with or without TLS.
//!
//! Implements `spec/19-rest-servers.md` §1 and the shutdown discipline of
//! `spec/07-hl7-server.md` §8: a request that has been answered `201` must
//! have been forwarded, so in-flight requests are awaited, not cancelled.
//!
//! The same accept loop as `hl7-soap-server`'s, generic over what answers the
//! request so that `rest-server` can serve either of its pipelines through
//! it. TLS lives here because both services need it and neither should have
//! its own copy of how a PEM file becomes a `ServerConfig`.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body, Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use ihb_runtime::shutdown::Watcher;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::config::Tls;

/// Something that answers a request.
pub trait Handler: Send + Sync + 'static {
    /// Answer one request. Never fails: every failure is a response.
    fn handle(
        &self,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> impl Future<Output = Response<Full<Bytes>>> + Send;
}

/// Why TLS could not be set up. Each variant names the file.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    /// A file could not be read.
    #[error("could not read {path}: {source}")]
    Unreadable {
        /// Which file.
        path: String,
        /// Why.
        #[source]
        source: io::Error,
    },

    /// A file held no certificate.
    #[error("{path} contains no certificate")]
    Empty {
        /// Which file.
        path: String,
    },

    /// rustls refused the pair.
    #[error("the certificate and key were not accepted: {0}")]
    Rejected(String),
}

/// Build a rustls configuration from the PEM files.
///
/// # Errors
///
/// [`TlsError`] naming the file at fault.
pub fn tls_config(tls: &Tls) -> Result<ServerConfig, TlsError> {
    let certificates = read_certificates(&tls.certificate)?;
    let key = PrivateKeyDer::from_pem_file(&tls.key).map_err(|error| TlsError::Unreadable {
        path: tls.key.display().to_string(),
        source: io::Error::other(error.to_string()),
    })?;

    ihb_tls::server_builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| TlsError::Rejected(error.to_string()))
}

/// The certificate chain, leaf first.
fn read_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let display = path.display().to_string();
    let unreadable = |error: tokio_rustls::rustls::pki_types::pem::Error| TlsError::Unreadable {
        path: display.clone(),
        source: io::Error::other(error.to_string()),
    };

    let certificates: Vec<_> = CertificateDer::pem_file_iter(path)
        .map_err(unreadable)?
        .collect::<Result<_, _>>()
        .map_err(unreadable)?;

    if certificates.is_empty() {
        return Err(TlsError::Empty { path: display });
    }
    Ok(certificates)
}

/// What bounds a connection, and the wait for the last of them
/// (`spec/08-hl7-soap-server.md` §2.4).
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

/// How long a request's whole body may take to arrive
/// (`spec/08-hl7-soap-server.md` §2.4).
pub const BODY_LIMIT: Duration = Duration::from_secs(300);

/// Why a request's body was not read.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// It is larger than the cap.
    #[error("the request body is larger than the limit")]
    TooLarge,
    /// It was cut short, or did not arrive in time.
    #[error("the request body could not be read: {0}")]
    Unreadable(String),
}

/// Read a request's whole body: at most `cap` bytes, within `limit`.
///
/// # Errors
///
/// [`BodyError`]. Too large is told apart from cut short because a caller
/// should not send the first again and should send the second.
pub async fn read_body<B>(body: B, cap: usize, limit: Duration) -> Result<Bytes, BodyError>
where
    B: Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match tokio::time::timeout(limit, Limited::new(body, cap).collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(error)) if error.downcast_ref::<LengthLimitError>().is_some() => {
            Err(BodyError::TooLarge)
        }
        Ok(Err(error)) => Err(BodyError::Unreadable(error.to_string())),
        Err(_) => Err(BodyError::Unreadable("it did not arrive in time".into())),
    }
}

/// Serve until the watcher says stop.
///
/// # Errors
///
/// [`io::Error`] if the address cannot be bound.
pub async fn serve<H: Handler>(
    address: SocketAddr,
    handler: Arc<H>,
    tls: Option<ServerConfig>,
    watcher: Watcher,
) -> io::Result<()> {
    serve_within(address, handler, tls, watcher, Limits::default()).await
}

/// [`serve`], with limits other than the usual ones.
///
/// # Errors
///
/// As [`serve`].
pub async fn serve_within<H: Handler>(
    address: SocketAddr,
    handler: Arc<H>,
    tls: Option<ServerConfig>,
    watcher: Watcher,
    limits: Limits,
) -> io::Result<()> {
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr().unwrap_or(address);
    let acceptor = tls.map(|config| TlsAcceptor::from(Arc::new(config)));

    tracing::info!(%bound, tls = acceptor.is_some(), "REST listener started");

    let mut connections = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            // A pending shutdown wins over a ready connection, so a busy
            // endpoint cannot keep the process alive indefinitely.
            biased;

            () = watcher.wait() => break,

            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined {
                    tracing::warn!(%error, "connection task panicked");
                }
            }

            accepted = listener.accept(), if connections.len() < limits.connections => match accepted {
                Ok((stream, peer)) => {
                    let handler = Arc::clone(&handler);
                    let acceptor = acceptor.clone();
                    let watcher = watcher.clone();
                    connections.spawn(async move {
                        let served =
                            connection(stream, peer, acceptor, handler, watcher, limits.header);
                        match served.await {
                            Err(error) if went_quiet(error.as_ref()) => {
                                tracing::debug!(%peer, "closed a quiet connection");
                            }
                            Err(error) => {
                                tracing::warn!(%peer, %error, "connection ended with an error");
                            }
                            Ok(()) => {}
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

    tracing::info!("REST listener stopped accepting; draining in-flight requests");
    drain(connections, limits.drain).await;
    tracing::info!("REST listener drained");

    Ok(())
}

/// Wait for the open connections, but not for ever
/// (`spec/08-hl7-soap-server.md` §2.4).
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

/// Whether a connection ended only because its peer went quiet: normal for one
/// kept alive with nothing more to send, so not worth a warning.
fn went_quiet(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    error
        .downcast_ref::<hyper::Error>()
        .is_some_and(hyper::Error::is_timeout)
}

/// Timeout applied to a peer's TLS handshake so a stalled peer cannot hold
/// shutdown open indefinitely.
const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Serve HTTP/1.1 on `io` while allowing graceful shutdown on `watcher`.
async fn serve_http<I, S>(
    io: I,
    service: S,
    watcher: &Watcher,
    header_limit: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    S: hyper::service::HttpService<hyper::body::Incoming, ResBody = Full<Bytes>>,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let mut conn = std::pin::pin!(
        hyper::server::conn::http1::Builder::new()
            // Without a timer hyper has no limit on the headers at all.
            .timer(TokioTimer::new())
            .header_read_timeout(header_limit)
            .serve_connection(TokioIo::new(io), service)
    );
    tokio::select! {
        result = conn.as_mut() => Ok(result?),
        () = watcher.wait() => {
            conn.as_mut().graceful_shutdown();
            Ok(conn.await?)
        }
    }
}

/// One connection, over TLS or not.
async fn connection<H: Handler>(
    stream: TcpStream,
    peer: SocketAddr,
    acceptor: Option<TlsAcceptor>,
    handler: Arc<H>,
    watcher: Watcher,
    header_limit: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let service = service_fn(move |request| {
        let handler = Arc::clone(&handler);
        async move { Ok::<_, Infallible>(handler.handle(request, peer).await) }
    });

    match acceptor {
        Some(acceptor) => {
            let accepted = tokio::select! {
                () = watcher.wait() => return Ok(()),
                res = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)) => res,
            };
            let stream = accepted.map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out")
            })??;
            serve_http(stream, service, &watcher, header_limit).await?;
        }
        None => {
            serve_http(stream, service, &watcher, header_limit).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// A body whose sender has gone quiet.
    struct Stalled;

    impl Body for Stalled {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Infallible>>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn a_body_is_read_whole_or_refused_for_its_own_reason() {
        // `spec/19-rest-servers.md` §1.4.
        let body = || Full::new(Bytes::from_static(b"12345"));
        assert_eq!(read_body(body(), 5, BODY_LIMIT).await.unwrap(), "12345");
        assert!(matches!(
            read_body(body(), 4, BODY_LIMIT).await,
            Err(BodyError::TooLarge)
        ));
        assert!(matches!(
            read_body(Stalled, 5, Duration::from_millis(20)).await,
            Err(BodyError::Unreadable(_))
        ));
    }
}
