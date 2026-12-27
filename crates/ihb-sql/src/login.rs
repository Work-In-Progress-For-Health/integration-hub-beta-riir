//! Opening a connection, and following the server's redirect.
//!
//! Implements `spec/12-message-store.md` §5.10. Shared with `db-sender`, which
//! has its own configuration and its own classes of failure.

use std::time::Duration;

use tiberius::{Client, Config, error::Error};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

/// A `tiberius` client over a Tokio socket. The `Compat` adapter is needed
/// because `tiberius` speaks `futures::io`, not `tokio::io`.
pub type Connected = Client<Compat<TcpStream>>;

/// Why a connection did not open.
#[derive(thiserror::Error)]
pub enum LoginError {
    /// No TCP connection. Says where to, which after a redirect is not the
    /// configured server.
    #[error("{0}")]
    Tcp(String),
    /// The server, or the protocol, refused.
    #[error("{}", crate::error::driver_reason(.0))]
    Login(Error),
}

// Driver Debug and Display can both contain login names (§5.7).
impl std::fmt::Debug for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Connect to `server` and log in, following one redirect.
///
/// `limit` is the most each TCP connection may take, name resolution included.
/// `tiberius` limits the handshake that follows.
///
/// # Errors
///
/// [`LoginError`]. A second redirect is an error: the first names the node that
/// holds the database, and there is nowhere further to go.
pub async fn login(
    server: &str,
    port: u16,
    mut config: Config,
    limit: Duration,
) -> Result<Connected, LoginError> {
    config.host(server);
    config.port(port);
    let first = Box::pin(login_to(server, port, config.clone(), limit)).await;
    let Err(LoginError::Login(Error::Routing { host, port })) = first else {
        return first;
    };

    tracing::info!(%host, port, "the SQL server redirected this connection");
    // The certificate is now checked against the node's own name.
    config.host(&host);
    config.port(port);
    Box::pin(login_to(&host, port, config, limit))
        .await
        .map_err(|error| match error {
            LoginError::Tcp(reason) => LoginError::Tcp(format!(
                "redirected to {host}:{port}, which could not be reached \
                 (is outbound traffic to ports 11000-11999 allowed?): {reason}"
            )),
            login @ LoginError::Login(_) => login,
        })
}

/// One connection and one login.
async fn login_to(
    server: &str,
    port: u16,
    config: Config,
    limit: Duration,
) -> Result<Connected, LoginError> {
    let address = format_host_port(server, port);
    let stream = connect_within(limit, TcpStream::connect(&address))
        .await
        .map_err(LoginError::Tcp)?;
    stream.set_nodelay(true).ok();
    // Boxed: the TLS handshake future is ~17 KB (`large_futures`).
    Box::pin(Client::connect(config, stream.compat_write()))
        .await
        .map_err(LoginError::Login)
}

/// Wait for `connecting`, but no longer than `limit` (§5.9).
///
/// Name resolution is inside the limit too: `TcpStream::connect` does both.
async fn connect_within<T>(
    limit: Duration,
    connecting: impl Future<Output = std::io::Result<T>>,
) -> Result<T, String> {
    match tokio::time::timeout(limit, connecting).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!("no connection within {} seconds", limit.as_secs())),
    }
}

/// Format `server:port` for TCP connection, bracketing bare IPv6 literals.
fn format_host_port(server: &str, port: u16) -> String {
    if server.contains(':') && !server.starts_with('[') {
        format!("[{server}]:{port}")
    } else {
        format!("{server}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_text_never_reaches_debug_or_display() {
        let error = LoginError::Login(Error::Protocol("Login failed for user 'SENTINEL'".into()));
        assert!(!format!("{error:?} {error}").contains("SENTINEL"));
        assert!(std::error::Error::source(&error).is_none());
    }

    const LIMIT: Duration = Duration::from_secs(15);

    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_answers_is_given_up_on() {
        // §5.9. Time is paused, so nothing waits.
        let started = tokio::time::Instant::now();

        let error = connect_within::<()>(LIMIT, std::future::pending())
            .await
            .unwrap_err();

        assert_eq!(started.elapsed(), LIMIT);
        assert_eq!(error, "no connection within 15 seconds");
    }

    #[test]
    fn an_ipv6_address_is_bracketed_and_a_name_is_not() {
        assert_eq!(format_host_port("::1", 1433), "[::1]:1433");
        assert_eq!(format_host_port("[::1]", 1433), "[::1]:1433");
        assert_eq!(format_host_port("db", 1433), "db:1433");
    }
}
