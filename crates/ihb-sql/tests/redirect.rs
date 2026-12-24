//! `spec/12-message-store.md` §5.10 — Azure SQL redirects its clients.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod gateway;

use std::time::Duration;

use gateway::gateway;
use ihb_sql::login::{LoginError, login};
use tiberius::{AuthMethod, Config, EncryptionLevel, error::Error};
use tokio::net::TcpListener;

const LIMIT: Duration = Duration::from_secs(15);

fn config() -> Config {
    let mut config = Config::new();
    config.database("IntegrationHub");
    config.encryption(EncryptionLevel::NotSupported);
    config.authentication(AuthMethod::sql_server("sa", "hunter2"));
    config
}

fn sent(login: &[u8], text: &str) -> bool {
    let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    login.windows(wide.len()).any(|window| window == wide)
}

#[tokio::test]
async fn a_redirect_is_followed_once() {
    // `spec/12-message-store.md` §5.10, §5.10.2. The second server answers
    // with a redirect as well, which both proves that it was logged in to
    // and must not send the client on.
    let (node, at_node) = gateway("never.invalid", 1).await;
    let (front, at_front) = gateway("localhost", node).await;

    let error = login("127.0.0.1", front, config(), LIMIT)
        .await
        .map(|_| ())
        .unwrap_err();

    assert!(
        matches!(&error, LoginError::Login(Error::Routing { host, .. }) if host == "never.invalid"),
        "{error:?}"
    );
    assert!(sent(&at_front.await.unwrap(), "IntegrationHub"));
    let login = at_node.await.unwrap();
    assert!(sent(&login, "IntegrationHub"));
    assert!(sent(&login, "localhost"), "the node is told its own name");
}

#[tokio::test]
async fn a_node_that_cannot_be_reached_is_named_with_its_port() {
    // §5.10.3: the usual cause is a firewall that knows only 1433.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let (front, _) = gateway("localhost", closed).await;

    let error = login("127.0.0.1", front, config(), LIMIT)
        .await
        .map(|_| ())
        .unwrap_err()
        .to_string();

    assert!(
        error.contains(&format!("redirected to localhost:{closed}")),
        "{error}"
    );
    assert!(error.contains("11000-11999"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
}
