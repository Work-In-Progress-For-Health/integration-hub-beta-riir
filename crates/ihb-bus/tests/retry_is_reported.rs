//! What an operator sees while a flow is stalled.
//!
//! Implements `spec/17-testing-and-quality.md` §6.2 for
//! `spec/03-message-bus.md` §5.4.4 and §5.4.5: the gauge each wait emits, and
//! the line that says a retry came round and found nothing.
//!
//! One test, in a binary of its own, because it installs the process-wide
//! subscriber. A thread-local one shares `tracing`'s callsite cache with every
//! other test in the process, and misses records when they run at once.

// See spec/17-testing-and-quality.md §2.3.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ihb_bus::fake::FakeBus;
use ihb_bus::message::{Incoming, Outcome, Outgoing};
use ihb_bus::worker::{self, Decision, Handler, Settlement};
use ihb_runtime::shutdown::Shutdown;
use ihb_telemetry::metrics::Metrics;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};

/// One record's fields, as text.
type Fields = BTreeMap<String, String>;

/// Collects a record's fields.
#[derive(Default)]
struct Collect(Fields);

impl Visit for Collect {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }
}

/// Keeps every record.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Fields>>>);

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Collect::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Fails, and takes the message away so the retry finds an empty queue.
struct FailsAndHides(FakeBus);

impl Handler for FailsAndHides {
    #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let (bus, message) = (self.0.clone(), batch[0].clone());
        tokio::spawn(async move {
            // pause-ok: the clock is paused; this is virtual time.
            tokio::time::sleep(Duration::from_secs(1)).await;
            for held in bus.receive("in", 1) {
                bus.settle(&held, Outcome::Accepted).unwrap();
            }
            drop(message);
        });
        Decision::one(Settlement::Abandon)
    }
}

#[tokio::test(start_paused = true)]
async fn each_wait_is_measured_and_an_empty_retry_is_explained() {
    let capture = Capture::default();
    tracing::subscriber::set_global_default(capture.clone()).unwrap();

    let bus = FakeBus::new();
    bus.send("in", Outgoing::new("x")).unwrap();
    let shutdown = Shutdown::new();
    let watcher = shutdown.watcher();
    tokio::spawn(async move {
        // pause-ok: the clock is paused; this is virtual time.
        tokio::time::sleep(Duration::from_secs(60)).await;
        shutdown.stop();
    });
    worker::run(
        &bus.source("in"),
        &mut FailsAndHides(bus.clone()),
        10,
        &Metrics::new("w", "m", "h", "p"),
        &watcher,
    )
    .await;

    let records = capture.0.lock().unwrap().clone();
    let gauge: Vec<_> = records
        .iter()
        .filter(|r| r.get("metric").map(String::as_str) == Some("retry_delay_seconds"))
        .collect();
    assert_eq!(gauge.len(), 1, "one wait, one reading");
    assert_eq!(gauge[0]["value"], "5.0");
    let rendered = format!("{:?}", gauge[0]);
    assert!(
        rendered.contains("in") && rendered.contains('1'),
        "{rendered}"
    );

    let explained: Vec<_> = records
        .iter()
        .filter(|r| {
            r.get("message")
                .is_some_and(|m| m.starts_with("no messages received during the retry window"))
        })
        .collect();
    assert_eq!(
        explained.len(),
        1,
        "once for each retry, not at every receive"
    );
    assert_eq!(explained[0]["queue"], "in");
    assert_eq!(explained[0]["attempt"], "1");
}
