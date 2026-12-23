//! Accepting connections, with or without TLS.
//!
//! Implements `spec/08-hl7-soap-server.md` §7 and the shutdown discipline
//! of `spec/07-hl7-server.md` §8.3, which applies here for the same reason:
//! a request that has been answered `200` must have been forwarded.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use ihb_bus::sink::MessageSink;
use ihb_runtime::shutdown::Watcher;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::config::Tls;
use crate::http::handle;
use crate::process::{Mint, Processor};

/// Why TLS could not be set up.
///
/// Each variant names the file, because "invalid certificate" without a
/// path is the least useful message a deployment can fail with.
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

    /// A file held no PEM item of the kind wanted.
    #[error("{path} contains no {wanted}")]
    Empty {
        /// Which file.
        path: String,
        /// What was being looked for.
        wanted: &'static str,
    },

    /// The certificate and key were read but rustls refused them.
    #[error("the certificate and key were not accepted: {0}")]
    Rejected(String),
}

/// Build a rustls configuration from the PEM files.
///
/// No client authentication is requested (`with_no_client_auth`): callers
/// are identified by the assigning-authority check of `spec/08` §4, not by
/// a client certificate. Called once at startup so a bad file stops the
/// service there, not on the first request.
///
/// # Errors
///
/// [`TlsError`] naming the file at fault.
pub fn tls_config(tls: &Tls) -> Result<ServerConfig, TlsError> {
    let certificates = read_certificates(&tls.certificate)?;
    let key = read_key(&tls.key)?;

    ihb_tls::server_builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| TlsError::Rejected(error.to_string()))
}

/// The certificate chain, leaf first.
fn read_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let display = path.display().to_string();

    // `rustls-pki-types` rather than the archived `rustls-pemfile`
    // (RUSTSEC-2025-0134); its own advisory says this is the same code.
    let certificates: Vec<_> = CertificateDer::pem_file_iter(path)
        .map_err(|error| TlsError::Unreadable {
            path: display.clone(),
            source: io::Error::other(error.to_string()),
        })?
        .collect::<Result<_, _>>()
        .map_err(|error| TlsError::Unreadable {
            path: display.clone(),
            source: io::Error::other(error.to_string()),
        })?;

    if certificates.is_empty() {
        return Err(TlsError::Empty {
            path: display,
            wanted: "certificate",
        });
    }
    Ok(certificates)
}

/// The private key: the first PEM key in the file, in any of the formats
/// `rustls-pki-types` accepts (PKCS#1, PKCS#8, SEC1).
fn read_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    PrivateKeyDer::from_pem_file(path).map_err(|error| TlsError::Unreadable {
        path: path.display().to_string(),
        source: io::Error::other(error.to_string()),
    })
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
    /// For a request's whole body to arrive.
    pub body: Duration,
    /// How long shutdown waits for requests already being served.
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            header: Duration::from_secs(30),
            body: Duration::from_secs(300),
            drain: Duration::from_secs(20),
        }
    }
}

/// The pause after a failed accept. Out of file descriptors, every accept
/// fails at once, and without it the loop spins.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Serve until the watcher says stop.
///
/// `tls` of `None` serves plaintext, which is the normal shape behind Azure
/// Container Apps ingress (which terminates TLS itself; see
/// `spec/08-hl7-soap-server.md` §6.2). On stop the listener closes first and
/// in-flight requests are then awaited, for at most [`Limits::drain`].
///
/// # Errors
///
/// [`io::Error`] if the address cannot be bound. Per-connection failures
/// are logged and do not end the loop.
pub async fn serve<E, S, M>(
    address: SocketAddr,
    processor: Arc<Processor<E, S, M>>,
    tls: Option<ServerConfig>,
    watcher: Watcher,
) -> io::Result<()>
where
    E: MessageSink + 'static,
    S: MessageSink + 'static,
    M: Mint + 'static,
{
    serve_within(address, processor, tls, watcher, Limits::default()).await
}

/// [`serve`], with limits other than the usual ones.
///
/// # Errors
///
/// As [`serve`].
pub async fn serve_within<E, S, M>(
    address: SocketAddr,
    processor: Arc<Processor<E, S, M>>,
    tls: Option<ServerConfig>,
    watcher: Watcher,
    limits: Limits,
) -> io::Result<()>
where
    E: MessageSink + 'static,
    S: MessageSink + 'static,
    M: Mint + 'static,
{
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr().unwrap_or(address);
    let acceptor = tls.map(|config| TlsAcceptor::from(Arc::new(config)));

    tracing::info!(%bound, tls = acceptor.is_some(), "SOAP listener started");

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
                    let processor = Arc::clone(&processor);
                    let acceptor = acceptor.clone();
                    let watcher = watcher.clone();
                    connections.spawn(async move {
                        match connection(stream, acceptor, processor, bound, watcher, limits).await {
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

    tracing::info!("SOAP listener stopped accepting; draining in-flight requests");
    // A request that has been answered `200` must have been forwarded, so
    // in-flight work is awaited rather than cancelled at once.
    drain(connections, limits.drain).await;
    tracing::info!("SOAP listener drained");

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
/// shutdown open indefinitely (`spec/08-hl7-soap-server.md` §7).
const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Serve HTTP/1.1 on `io` while initiating graceful keep-alive shutdown when
/// `watcher` fires.
async fn serve_http<I, S>(
    io: I,
    service: S,
    watcher: &Watcher,
    header_limit: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    S: hyper::service::HttpService<hyper::body::Incoming>,
    S::ResBody: hyper::body::Body + 'static,
    <S::ResBody as hyper::body::Body>::Error: std::error::Error + Send + Sync + 'static,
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
///
/// The two arms are near-identical and deliberately not unified behind a
/// trait object: `TokioIo` is generic over the stream, and boxing it to
/// share one code path would add a virtual call to every read and write on
/// the hot path to save six lines here.
async fn connection<E, S, M>(
    stream: tokio::net::TcpStream,
    acceptor: Option<TlsAcceptor>,
    processor: Arc<Processor<E, S, M>>,
    bound: SocketAddr,
    watcher: Watcher,
    limits: Limits,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    E: MessageSink + 'static,
    S: MessageSink + 'static,
    M: Mint + 'static,
{
    let service = service_fn(move |request| {
        let processor = Arc::clone(&processor);
        async move { handle(request, processor, bound, limits.body).await }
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
            serve_http(stream, service, &watcher, limits.header).await?;
        }
        None => {
            serve_http(stream, service, &watcher, limits.header).await?;
        }
    }

    Ok(())
}
