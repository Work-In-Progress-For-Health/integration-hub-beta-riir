//! `spec/03-message-bus.md` §1.2.4 — a connection over TLS does not panic.
//!
//! In a file of its own because the process default it is about can be set once.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ihb_bus::{BusError, Endpoint, LiveBus};
use tokio_rustls::rustls::ClientConfig;

#[tokio::test]
async fn connecting_chooses_the_crypto_provider_the_library_will_ask_for() {
    // Not the emulator's flag, so this is TLS, as in Azure. Nothing listens on
    // this machine's 5671, and nothing has to: every service used to get past
    // this point and panic once something answered.
    let endpoint = Endpoint::from_config(
        Some("Endpoint=sb://127.0.0.1;SharedAccessKeyName=n;SharedAccessKey=a2V5"),
        None,
    )
    .unwrap();
    let result = LiveBus::connect(&endpoint).await;
    assert!(matches!(result, Err(BusError::Connect { .. })));

    // What `fe2o3-amqp` calls. It panics when two providers are linked, as they
    // are here, and none is the default.
    #[allow(deprecated, reason = "the library's own call")]
    let _ = ClientConfig::builder();
}
