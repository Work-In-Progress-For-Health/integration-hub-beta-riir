//! The lookup source against the real `lookup-service`, over a socket.
//!
//! Implements `spec/09-transformers.md` §8.5a and §8.8. A canned answer would
//! only show that the client agrees with itself: here the two crates have to
//! agree on the path, the key order, the normalisation and the error codes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;

use hl7_core_reference_transformer::CoreReference;
use hl7_core_reference_transformer::config::{FlowConfig, Source};
use ihb_transformer::{TransformError, Transformer as _};
use lookup_service::config::Config;
use lookup_service::file_store::{FileTableStore, SeedSource};
use lookup_service::web::{AppState, router};

/// The tables this stack is given locally (`spec/20-lookup-service.md` §7.0).
fn local_seed() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../local/lookup-seed")
}

/// Start the service on a port of its own, and return its base URL.
async fn lookup_service() -> String {
    let store = FileTableStore::load(&SeedSource::from_dir(&local_seed()).unwrap()).unwrap();
    let state = Arc::new(AppState::new(
        Config {
            environment: "LOCAL".to_owned(),
            auth_disabled: true,
            ..Config::default()
        },
        store,
    ));
    state.start().await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    base
}

/// Send one message through WDS → CDR as `local/` configures it.
fn transform(base: &str, table: &str, sex: &str, title: &str) -> Result<String, TransformError> {
    let codes = Source::from_pairs([
        ("CODE_TRANSLATION_SOURCE", "lookup"),
        ("LOOKUP_SERVICE_URL", base),
        ("LOOKUP_TABLE_NAME", table),
        ("LOOKUP_SERVICE_MAX_RETRIES", "0"),
    ])
    .unwrap()
    .connect()
    .unwrap();
    let flow = FlowConfig::from_pairs([
        ("SUPPORTED_TRIGGER_EVENTS", "A28,A31"),
        ("SUPPORTED_REFERENCE_TYPES", "Sex,Title"),
        ("TARGET_RECEIVING_APP", "370"),
        ("TARGET_RECEIVING_FACILITY", "370"),
    ])
    .unwrap();
    let message = format!(
        "MSH|^~\\&|129|129|100|100|20260101000000||ADT^A28^ADT_A05|1|P|2.5\r\
         PID|1||1000000001^^^NHS^NH||TEST^TEST^^^{title}||20000101|{sex}|||||||EN\r"
    );
    let parsed = ihb_validation::parse(&message).unwrap();
    CoreReference::new(codes)
        .with_flow(flow)
        .transform(&parsed)
        .map(|out| out.to_er7())
}

#[tokio::test(flavor = "multi_thread")]
async fn codes_come_from_the_service_and_a_code_it_lacks_is_cleared() {
    let base = lookup_service().await;

    let out = transform(&base, "wds_to_cdr_codes", "1", "MR").unwrap();
    assert!(out.contains("|TEST^TEST^^^Mr|"), "{out}");
    assert!(out.contains("|20000101|M|"), "{out}");
    assert!(out.contains("|129|129|370|370|"), "{out}");
    assert!(out.contains("|EN"), "not one of this flow's types: {out}");

    // §8.4: no such row, and a row whose code is blank.
    for title in ["NOT A TITLE", "NOT KNOWN"] {
        let out = transform(&base, "wds_to_cdr_codes", "2", title).unwrap();
        assert!(out.contains("|TEST^TEST^^^|"), "{out}");
        assert!(out.contains("|20000101|F|"), "{out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_is_not_there_stops_the_message() {
    // §8.6: it would otherwise clear the fields of every message.
    let base = lookup_service().await;
    let error = transform(&base, "wds_to_cdr_code", "1", "DISTINCTIVE")
        .unwrap_err()
        .to_string();
    assert!(error.contains("table_not_found"), "{error}");
    assert!(error.contains("wds_to_cdr_code"), "{error}");
    assert!(!error.contains("DISTINCTIVE"), "{error}");

    let error = transform("http://127.0.0.1:1", "wds_to_cdr_codes", "1", "MR").unwrap_err();
    assert!(error.to_string().contains("could not connect"), "{error}");
}
