//! One span per message and none for a batch (`spec/04-observability.md` §4.7.2, §4.7.5).
//!
//! Keep this test in its own process, like `retry_is_reported`. Parallel
//! worker tests share tracing's callsite cache and can disable a callsite
//! while a thread-local subscriber is recording it.

#![allow(clippy::unwrap_used, reason = "test assertions (spec/17 §2.3)")]

use std::time::Duration;

use ihb_bus::FakeBus;
use ihb_bus::message::{Incoming, Outgoing};
use ihb_bus::worker::{self, Decision, Finished, Handler, Settlement};
use ihb_runtime::shutdown::Shutdown;
use ihb_telemetry::metrics::Metrics;

struct Each;

impl Handler for Each {
    #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        Decision::one(if batch[0].body == b"a" {
            Settlement::DeadLetter {
                reason: "r".into(),
                description: "d".into(),
            }
        } else {
            Settlement::Complete
        })
    }
}

struct Whole;

impl Handler for Whole {
    fn takes_batches(&self) -> bool {
        true
    }

    #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        assert_eq!(batch.len(), 2);
        Decision::all(batch.len(), Settlement::Complete)
    }
}

async fn run_pair(handler: &mut impl Handler) -> FakeBus {
    let bus = FakeBus::new();
    for body in ["a", "b"] {
        bus.send("in", Outgoing::new(body)).unwrap();
    }
    let shutdown = Shutdown::new();
    let watcher = shutdown.watcher();
    tokio::spawn(async move {
        // pause-ok: one second of virtual time on a paused clock.
        tokio::time::sleep(Duration::from_secs(1)).await;
        shutdown.stop();
    });
    let metrics = Metrics::new("w", "m", "h", "p");
    let result = worker::run(&bus.source("in"), handler, 2, &metrics, &watcher).await;
    assert_eq!(result, Finished::Stopped);
    bus
}

#[tokio::test(start_paused = true)]
async fn each_message_is_a_span_and_a_whole_batch_is_none() {
    let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let subscriber = ihb_telemetry::otel::subscriber(
        "off".parse().unwrap(),
        Some(&ihb_telemetry::export::Providers {
            traces: provider,
            ..Default::default()
        }),
    );
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let bus = run_pair(&mut Each).await;
    assert_eq!(bus.dead_lettered("in").len(), 1);
    assert_eq!(bus.completed("in").len(), 1);
    let spans = exporter.get_finished_spans().unwrap();
    let statuses: Vec<String> = spans
        .iter()
        .map(|span| format!("{:?}", span.status))
        .collect();
    assert_eq!(statuses.len(), 2, "{statuses:?}");
    assert!(statuses[0].contains("dead-lettered"), "{statuses:?}");
    assert_eq!(statuses[1], "Unset");

    exporter.reset();
    let bus = run_pair(&mut Whole).await;
    assert_eq!(bus.completed("in").len(), 2);
    assert_eq!(exporter.get_finished_spans().unwrap().len(), 0);
}
