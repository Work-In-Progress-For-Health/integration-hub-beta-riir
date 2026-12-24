//! The alarm store against a Cosmos that answers.
//!
//! `spec/15-dashboard.md` §5.6.5 and §5.9.5. The unit tests hold a fake
//! document that refuses an old `_etag`. Only a real one shows that the requests
//! are the ones Cosmos expects, and that it honours `If-Match`. The emulator
//! accepts any key, so this says nothing about the signature.
//!
//! Behind the `cosmos` feature, because it needs Microsoft's emulator:
//!
//! ```sh
//! podman run -d --name ihb-rs-cosmos-test -p 127.0.0.1:8081:8081 \
//!   mcr.microsoft.com/cosmosdb/linux/azure-cosmos-emulator:vnext-preview --protocol https
//! # The certificate is always verified (§4.7), so trust the emulator's own CA:
//! podman exec ihb-rs-cosmos-test cat /scripts/certs/rootCA.crt > cosmos.pem
//! COSMOS_KEY=YW55 SSL_CERT_FILE=cosmos.pem \
//!   cargo test -p dashboard --features cosmos --test against_cosmos
//! ```
//!
//! `COSMOS_ENDPOINT` names another address than `https://localhost:8081`. Every
//! run makes a database of its own.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dashboard::alarm::cosmos_store::{CosmosStore, Credential};
use dashboard::alarm::lease::Lease;
use dashboard::alarm::notify::{Delivery, Notifier};
use dashboard::alarm::rules::{Row, assess, escalate};
use dashboard::alarm::store::{AlarmStore, Partition};
use dashboard::alarm::{RuleState, Trip};
use dashboard::azure::http::HttpsClient;
use ihb_config::Secret;
use time::OffsetDateTime;

const CONTAINER: &str = "dashboard";

fn endpoint() -> String {
    std::env::var("COSMOS_ENDPOINT").unwrap_or_else(|_| "https://localhost:8081".to_string())
}

fn key() -> Secret {
    Secret::new(std::env::var("COSMOS_KEY").expect("see the top of this file"))
}

/// A database of this test's own, by name, made as the dashboard makes it.
async fn database() -> String {
    let name = format!("test-{}", uuid::Uuid::new_v4().simple());
    let store = replica(&name);
    store.create_container().await.unwrap();
    // §5.6.6 — a second replica, or a second start, finds it there.
    store.create_container().await.unwrap();
    name
}

/// One replica's store: nothing is shared with another but the database.
fn replica(database: &str) -> CosmosStore {
    CosmosStore::new(
        endpoint(),
        database.to_string(),
        CONTAINER.to_string(),
        Credential::Key(key()),
        HttpsClient::new().unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn no_change_is_lost_when_two_replicas_write_at_once() {
    // §5.6.5. The first round makes the document, the others replace it.
    let database = database().await;
    let (one, two) = (replica(&database), replica(&database));
    let now = OffsetDateTime::now_utc();

    for round in 0..20 {
        let add = |store: &'static str| {
            move |rules: &mut std::collections::BTreeMap<String, RuleState>| {
                rules
                    .entry(format!("{store}-{round}"))
                    .or_default()
                    .last_alarm_at = Some(now);
            }
        };
        let (first, second) = tokio::join!(
            one.update_state(Partition::Alarm1, add("one")),
            two.update_state(Partition::Alarm1, add("two")),
        );
        first.unwrap();
        second.unwrap();
    }

    let held = replica(&database).state(Partition::Alarm1).await.unwrap();
    assert_eq!(held.len(), 40);
    assert!(held.values().all(|state| state.last_alarm_at == Some(now)));
}

/// Counts what it is asked to send.
struct Counted<'a>(&'a AtomicUsize);

impl Notifier for Counted<'_> {
    async fn notify(&self, _: Partition, _: &Row, _: OffsetDateTime) -> Delivery {
        self.0.fetch_add(1, Ordering::SeqCst);
        // Let the other replica look while this one is "sending".
        tokio::task::yield_now().await;
        Delivery::Settled
    }
}

/// One evaluation, as the background task makes it.
async fn evaluate(store: &CosmosStore, now: OffsetDateTime, sent: &AtomicUsize) {
    let rules = store.rules(Partition::Alarm1).await.unwrap();
    assert_eq!(rules.len(), 1);
    let assessed = assess(store, Partition::Alarm1, rules, now, &[], |_| Trip::Tripped)
        .await
        .unwrap();
    escalate(store, Partition::Alarm1, assessed, now, &Counted(sent))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_send_one_email_for_one_alarm() {
    // §5.9.5, each time the gap has passed.
    let database = database().await;
    let (one, two) = (replica(&database), replica(&database));
    one.upsert_document(
        "alarm1",
        "config",
        "alarm_config",
        &serde_json::json!({"rules": {"phw-to-mpi": {
            "workflow_id": "phw-to-mpi",
            "alarm_enabled": true,
            "email_alerts_enabled": true,
            "alerting_gap_minutes": 60,
        }}}),
    )
    .await
    .unwrap();
    // A Wednesday at 10:00 UTC.
    let start = time::macros::datetime!(2026-08-19 10:00 UTC);

    let sent = AtomicUsize::new(0);
    for round in 1..=10 {
        let now = start + time::Duration::days(7 * i64::try_from(round).unwrap());
        tokio::join!(evaluate(&one, now, &sent), evaluate(&two, now, &sent));
        assert_eq!(sent.load(Ordering::SeqCst), round);
    }

    let held = one.state(Partition::Alarm1).await.unwrap();
    assert_eq!(held["phw-to-mpi"].lease, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_seen_by_the_other_replica_as_it_was_written() {
    let database = database().await;
    let lease = Lease::new(OffsetDateTime::now_utc(), Duration::from_secs(120));
    replica(&database)
        .update_state(Partition::Alarm2, |rules| {
            rules.entry("r".to_string()).or_default().lease = Some(lease.clone());
        })
        .await
        .unwrap();

    let held = replica(&database).state(Partition::Alarm2).await.unwrap();
    assert_eq!(held["r"].lease.as_ref(), Some(&lease));
}
