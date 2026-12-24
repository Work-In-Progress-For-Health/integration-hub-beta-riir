//! What leaves the process, and how.
//!
//! Implements `spec/04-observability.md` §6.
//!
//! Three signals go to one OpenTelemetry collector:
//!
//! - **audit events** ([`crate::events`]), as log records;
//! - **metrics** ([`crate::metrics`]);
//! - **traces**, the spans of [`crate::otel::Work`].
//!
//! The dashboard and its alarms read the first two back out of Log Analytics.
//! They are not a copy of the log: nothing else that is logged goes with them.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::SystemTime;

use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity};
use opentelemetry::metrics::{Counter, Histogram, Meter, MeterProvider as _};
use opentelemetry::{Key, KeyValue, SpanId, TraceId};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{SdkLogRecord, SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::field::{Field, Visit};

/// How long an export attempt may take.
///
/// Short on purpose: an exporter that blocks is an exporter that turns a
/// telemetry problem into a service problem, which §6.2 forbids.
const EXPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Where each signal goes.
///
/// The default has no exporter for any of them. A test sets the one it reads.
#[derive(Debug, Clone)]
pub struct Providers {
    /// The spans of [`crate::otel::Work`].
    pub traces: SdkTracerProvider,
    /// The audit events.
    pub logs: SdkLoggerProvider,
    /// The metrics.
    pub metrics: SdkMeterProvider,
}

impl Default for Providers {
    fn default() -> Self {
        Self {
            traces: SdkTracerProvider::builder().build(),
            logs: SdkLoggerProvider::builder().build(),
            metrics: SdkMeterProvider::builder().build(),
        }
    }
}

/// How telemetry leaves.
///
/// `spec/04-observability.md` §6.3's seam. There is no Azure Monitor
/// exporter for Rust, so this ships an OTLP one — but the call sites know
/// only this trait, so an Azure-native exporter can replace it later
/// without touching them.
///
/// The trait is deliberately tiny: building the providers is the only thing
/// that differs between exporters, and everything downstream of it is
/// `opentelemetry`'s own API.
pub trait Exporter {
    /// Build the providers, or explain why not.
    ///
    /// # Errors
    ///
    /// A string describing the failure. §6.2 makes this non-fatal — the
    /// caller logs it and continues with export disabled — so there is no
    /// typed error to match on.
    fn build(&self, service_name: &str) -> Result<Providers, String>;

    /// What to call this exporter in a log line.
    fn describe(&self) -> &'static str;
}

/// The OTLP exporter (§6.3).
///
/// Sends over gRPC to whatever `OTEL_EXPORTER_OTLP_ENDPOINT` names, which
/// in this estate is a collector sidecar rather than Application Insights
/// directly: App Insights does not ingest raw OTLP, which is the whole
/// reason [`plan.md` §8] lists this as a gap.
#[derive(Debug, Clone, Copy, Default)]
pub struct Otlp;

impl Exporter for Otlp {
    fn build(&self, service_name: &str) -> Result<Providers, String> {
        use opentelemetry_otlp::{
            LogExporter, MetricExporter, SpanExporter, WithExportConfig as _,
        };
        use opentelemetry_sdk::metrics::Temporality;

        // §6.3.5 — the crate's default is a collector on this machine, and in a
        // container there is none: everything would be made, kept, and dropped.
        if !collector_is_named(std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok().as_deref()) {
            return Err("OTEL_EXPORTER_OTLP_ENDPOINT names no collector".to_string());
        }

        let resource = opentelemetry_sdk::Resource::builder_empty()
            .with_service_name(service_name.to_owned())
            // The runbook tells a Rust revision from a Python one by this.
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
            .build();
        let spans = SpanExporter::builder()
            .with_tonic()
            .with_timeout(EXPORT_TIMEOUT)
            .build()
            .map_err(|error| format!("building the OTLP span exporter: {error}"))?;
        let logs = LogExporter::builder()
            .with_tonic()
            .with_timeout(EXPORT_TIMEOUT)
            .build()
            .map_err(|error| format!("building the OTLP log exporter: {error}"))?;
        let metrics = MetricExporter::builder()
            .with_tonic()
            .with_timeout(EXPORT_TIMEOUT)
            // §3.4.2 — a cumulative counter is sent every minute whether it
            // moved or not, so "nothing was sent lately" would never be seen.
            .with_temporality(Temporality::Delta)
            .build()
            .map_err(|error| format!("building the OTLP metric exporter: {error}"))?;

        Ok(Providers {
            traces: SdkTracerProvider::builder()
                .with_batch_exporter(spans)
                .with_resource(resource.clone())
                .build(),
            logs: SdkLoggerProvider::builder()
                .with_batch_exporter(logs)
                .with_resource(resource.clone())
                .build(),
            metrics: SdkMeterProvider::builder()
                .with_periodic_exporter(metrics)
                .with_resource(resource)
                .build(),
        })
    }

    fn describe(&self) -> &'static str {
        "OTLP/gRPC"
    }
}

/// Whether there is a collector to send to (§6.3.5).
fn collector_is_named(endpoint: Option<&str>) -> bool {
    endpoint.is_some_and(|endpoint| !endpoint.trim().is_empty())
}

/// What this process exports to, once it does.
static INSTALLED: OnceLock<(Providers, Instruments)> = OnceLock::new();

/// Export through these from now on. The first call wins (§4.1).
pub(crate) fn install(providers: Providers) {
    opentelemetry::global::set_tracer_provider(providers.traces.clone());
    let instruments = Instruments::new(&providers.metrics);
    let _ = INSTALLED.set((providers, instruments));
}

/// The instruments that are exported, or `None` when metrics are only logged.
pub(crate) fn instruments() -> Option<&'static Instruments> {
    INSTALLED.get().map(|(_, instruments)| instruments)
}

/// Send what is still waiting to be exported.
///
/// For the end of a process: everything is sent in batches, and the last batch,
/// which holds what happened just before the stop, would otherwise be lost.
/// Blocks for up to five seconds, the export timeout, so call it on a blocking
/// thread (`tokio::task::spawn_blocking`): the exporter needs the runtime
/// meanwhile.
pub fn flush() {
    let Some((providers, _)) = INSTALLED.get() else {
        return;
    };
    let report = |signal: &str, flushed: OTelSdkResult| {
        if let Err(error) = flushed {
            tracing::warn!(%error, signal, "the last telemetry could not be exported");
        }
    };
    // Together, so that a collector that does not answer is waited for once.
    std::thread::scope(|scope| {
        scope.spawn(|| report("audit events", providers.logs.force_flush()));
        scope.spawn(|| report("metrics", providers.metrics.force_flush()));
        scope.spawn(|| report("traces", providers.traces.force_flush()));
    });
}

/// The instruments, each made on first use and kept (§3.1.1).
#[derive(Debug)]
pub(crate) struct Instruments {
    /// Makes them.
    meter: Meter,
    /// The counters, by name.
    counters: Mutex<BTreeMap<String, Counter<u64>>>,
    /// The histograms, by name.
    histograms: Mutex<BTreeMap<String, Histogram<f64>>>,
}

impl Instruments {
    /// Instruments that report to `provider`.
    pub(crate) fn new(provider: &SdkMeterProvider) -> Self {
        Self {
            meter: provider.meter("ihb"),
            counters: Mutex::default(),
            histograms: Mutex::default(),
        }
    }

    /// Add to a counter.
    pub(crate) fn count(&self, name: &str, value: u64, dimensions: &[KeyValue]) {
        let mut counters = locked(&self.counters);
        if let Some(counter) = counters.get(name) {
            counter.add(value, dimensions);
            return;
        }
        let counter = self.meter.u64_counter(name.to_string()).build();
        counter.add(value, dimensions);
        counters.insert(name.to_string(), counter);
    }

    /// Record a value, in seconds: the unit the Python gives every histogram.
    pub(crate) fn record(&self, name: &str, value: f64, dimensions: &[KeyValue]) {
        let mut histograms = locked(&self.histograms);
        if let Some(histogram) = histograms.get(name) {
            histogram.record(value, dimensions);
            return;
        }
        let histogram = self
            .meter
            .f64_histogram(name.to_string())
            .with_unit("s")
            .build();
        histogram.record(value, dimensions);
        histograms.insert(name.to_string(), histogram);
    }
}

/// The map, even if a thread panicked while it held it: it is a cache.
fn locked<T>(map: &Mutex<T>) -> MutexGuard<'_, T> {
    map.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `tracing` layer that exports audit events.
///
/// It is given those alone (§6.5): the filter is in [`crate::otel::subscriber`].
#[derive(Debug)]
pub(crate) struct Events(SdkLogger);

impl Events {
    /// Events that go to `provider`.
    pub(crate) fn new(provider: &SdkLoggerProvider) -> Self {
        Self(provider.logger("ihb"))
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Events {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let level = *event.metadata().level();
        let mut record = self.0.create_log_record();
        record.set_timestamp(SystemTime::now());
        record.set_severity_text(level.as_str());
        // §1.2.3 — an event is one or the other.
        record.set_severity_number(if level == tracing::Level::ERROR {
            Severity::Error
        } else {
            Severity::Info
        });

        let mut fields = Fields {
            record: &mut record,
            trace: None,
            span: None,
        };
        event.record(&mut fields);
        // What joins the event to its trace: `OperationId` in Log Analytics.
        if let (Some(trace), Some(span)) = (fields.trace, fields.span) {
            record.set_trace_context(trace, span, None);
        }
        self.0.emit(record);
    }
}

/// Copies an event's fields into a log record.
struct Fields<'a> {
    /// The record.
    record: &'a mut SdkLogRecord,
    /// The trace the event names, unless it is the zeros of §4.5a.
    trace: Option<TraceId>,
    /// The span it names, likewise.
    span: Option<SpanId>,
}

impl Fields<'_> {
    /// One field. `message` is the text (§1.2.1), and the rest are attributes.
    fn put(&mut self, name: &'static str, value: String) {
        match name {
            "message" => {
                self.record.set_body(AnyValue::from(value));
                return;
            }
            "otel_trace_id" => {
                self.trace = TraceId::from_hex(&value)
                    .ok()
                    .filter(|id| *id != TraceId::INVALID);
            }
            "otel_span_id" => {
                self.span = SpanId::from_hex(&value)
                    .ok()
                    .filter(|id| *id != SpanId::INVALID);
            }
            _ => {}
        }
        self.record.add_attribute(Key::from_static_str(name), value);
    }
}

impl Visit for Fields<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field.name(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.put(field.name(), format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry_sdk::logs::InMemoryLogExporter;
    use opentelemetry_sdk::trace::InMemorySpanExporter;

    use super::*;
    use crate::events::{EVENT_MESSAGE, EventLogger};
    use crate::otel::{Work, subscriber};

    const MESSAGE: &str = "MSH|^~\\&|252|252|100|100|20260729095037||ADT^A28|MSG1|P|2.5\r\
                           PID|1||NEEDLE0612^^^328^PI||NEEDLESURNAME^NEEDLEFORENAME";

    #[test]
    fn an_audit_event_is_exported_and_no_other_log_record_is() {
        // `spec/04-observability.md` §1.2, §6.5 — at `ERROR`, most services'
        // default, too: a log level does not switch the audit trail off.
        let logs = InMemoryLogExporter::default();
        let spans = InMemorySpanExporter::default();
        let providers = Providers {
            logs: SdkLoggerProvider::builder()
                .with_simple_exporter(logs.clone())
                .build(),
            traces: SdkTracerProvider::builder()
                .with_simple_exporter(spans.clone())
                .build(),
            ..Providers::default()
        };

        let subscriber = subscriber("error".parse().unwrap(), Some(&providers));
        tracing::subscriber::with_default(subscriber, || {
            let events = EventLogger::new("phw-to-mpi", "phw_hl7_server");
            tokio_test::block_on(Work::receiving().run(async {
                events.log_message_received(MESSAGE, None, Some("3f6d"));
                tracing::error!(patient = "NEEDLE", "a log record");
            }));
        });

        let exported = logs.get_emitted_logs().unwrap();
        assert_eq!(exported.len(), 1, "{exported:?}");
        let record = &exported[0].record;
        assert_eq!(record.body(), Some(&AnyValue::from(EVENT_MESSAGE)));
        assert_eq!(record.severity_number(), Some(Severity::Info));

        let fields: BTreeMap<&str, &AnyValue> = record
            .attributes_iter()
            .map(|(name, value)| (name.as_str(), value))
            .collect();
        assert_eq!(fields["workflow_id"], &AnyValue::from("phw-to-mpi"));
        assert_eq!(fields["microservice_id"], &AnyValue::from("phw_hl7_server"));
        assert_eq!(fields["event_type"], &AnyValue::from("MESSAGE_RECEIVED"));
        assert_eq!(fields["correlation_id"], &AnyValue::from("3f6d"));
        assert!(fields.contains_key("message_content"));
        assert!(!fields.contains_key("error_details"), "absent, not blank");
        assert!(!format!("{exported:?}").contains("NEEDLE"), "{exported:?}");

        // The same trace, so the dashboard's link from one to the other works.
        let span = &spans.get_finished_spans().unwrap()[0].span_context;
        let context = record.trace_context().unwrap();
        assert_eq!(context.trace_id, span.trace_id());
        assert_eq!(context.span_id, span.span_id());
    }

    #[test]
    fn a_failure_is_exported_as_an_error() {
        // §1.2.3. And with no trace it names none, rather than zeros.
        let logs = InMemoryLogExporter::default();
        let providers = Providers {
            logs: SdkLoggerProvider::builder()
                .with_simple_exporter(logs.clone())
                .build(),
            ..Providers::default()
        };
        let subscriber = subscriber("off".parse().unwrap(), Some(&providers));
        tracing::subscriber::with_default(subscriber, || {
            EventLogger::new("w", "m").log_message_failed(MESSAGE, "why", None, None);
        });

        let exported = logs.get_emitted_logs().unwrap();
        let record = &exported[0].record;
        assert_eq!(record.severity_number(), Some(Severity::Error));
        assert!(record.trace_context().is_none(), "{record:?}");
    }

    #[test]
    fn export_needs_a_collector_that_is_named() {
        // §6.3.5.
        assert!(collector_is_named(Some("http://localhost:4317")));
        assert!(!collector_is_named(Some(" ")));
        assert!(!collector_is_named(None));
    }
}
