//! `rest-sender` against the CDR mock, end to end.
//!
//! Implements `spec/11-mock-receivers.md` §3.11 and `spec/10-senders.md` §8.9.
//!
//! The real client over a real socket, asking for a token with an assertion it
//! signs and then posting an HL7 v2 message with it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use aws_lc_rs::encoding::{AsDer as _, Pkcs8V1Der};
use aws_lc_rs::rsa::{KeyPair, KeySize};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ihb_config::Secret;
use rest_sender::assertion::Signer;
use rest_sender::auth::{Auth, Grant, TokenEndpoint};
use rest_sender::client::{Profile, RestClient, Settings, TokioClock};
use rest_sender::error::DeliveryError;
use rest_sender::http::HyperTransport;

use crate::fhir_against_the_sender::{QUEUE, mock};

const ER7: &str = "MSH|^~\\&|WDS|WDS|CDR|CDR|20261224||ADT^A28|1|P|2.5\rPID|1||Si\u{f4}n\r";

fn client(base: &str, auth: Auth) -> RestClient<HyperTransport, TokioClock> {
    RestClient::new(
        &format!("{base}/cdr/hl7v2/v0"),
        auth,
        Settings {
            profile: Profile::CdrHl7Base64,
            allow_insecure_http: true,
            backoff_seconds: 0.01,
            ..Settings::default()
        },
        HyperTransport::new().unwrap(),
        TokioClock::new(),
    )
    .unwrap()
}

/// A bearer token asked for with a signed assertion, by a key made here.
fn signed(base: &str) -> Auth {
    let pair = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let der: Pkcs8V1Der<'_> = pair.as_der().unwrap();
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
        STANDARD.encode(der.as_ref())
    );
    Auth::oauth2(
        TokenEndpoint {
            url: format!("{base}/auth/oauth/v0/token"),
            timeout: Duration::from_secs(5),
            allow_insecure_http: true,
            default_lifetime_seconds: 1800.0,
            refresh_margin_seconds: 120.0,
        },
        Grant::SignedAssertion {
            consumer_key: "local".to_string(),
            signer: Signer::from_pem(&Secret::new(pem)).unwrap(),
        },
    )
    .unwrap()
}

#[tokio::test]
async fn a_message_is_stored_with_a_token_the_sender_asked_for() {
    let mock = mock().await;
    let mut client = client(&mock.base, signed(&mock.base));

    client.send(ER7).await.unwrap();
    client.send(ER7).await.unwrap();

    let forwarded = mock.bus.receive(QUEUE, 10);
    assert_eq!(forwarded.len(), 2);
    assert_eq!(&*forwarded[0].body, ER7.as_bytes(), "byte for byte");
    mock.stop().await;
}

#[tokio::test]
async fn an_api_key_is_accepted_and_a_message_that_is_not_hl7_is_refused() {
    let mock = mock().await;
    let mut client = client(&mock.base, Auth::api_key(Secret::new("local")).unwrap());

    client.send(ER7).await.unwrap();
    let error = client.send("PID|1||SECRET").await.unwrap_err();

    assert!(
        matches!(&error, DeliveryError::Permanent { status: 400, detail }
            if detail.starts_with("INVALID_ARGUMENT (x-request-id mock-cdr-")),
        "{error:?}"
    );
    assert_eq!(mock.bus.receive(QUEUE, 10).len(), 1);
    mock.stop().await;
}
