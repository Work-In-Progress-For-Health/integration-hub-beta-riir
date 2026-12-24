//! Logging setup, trace context, and the handler span.
//!
//! Implements `spec/04-observability.md` §4, §5 and §6.
//!
//! Three jobs, and they are less alike than they look:
//!
//! 1. **Install a subscriber** so `tracing` output goes somewhere, at the
//!    levels the deployment asked for ([`configure`]).
//! 2. **Carry trace context across a queue**, so one message is one
//!    distributed trace end to end ([`inject`] and [`extract`]).
//! 3. **Wrap the work on one message in a span**, so a slow or failing message
//!    is attributable ([`Work`]).
//!
//! # What leaves the process
//!
//! The spans [`Work`] opens, and nothing else: no other span, and **no log
//! record**, which `tracing-opentelemetry` would otherwise attach to the span it
//! was written in (`spec/04-observability.md` §4.7.4). A log line is redacted for
//! the log; a trace is another place, read by other people.
//!
//! # What is deliberately not here
//!
//! **Auto-instrumentation.** The Python disables eight instrumentors by
//! name, having found that their per-call metric time series grew without
//! bound and cost measurable CPU over a container's lifetime. Rust has none
//! to disable, and per `spec/04-observability.md` §4.4 none may be added to
//! these services without a specification change.
//!
//! **An `AZURE_MONITOR_OWNER` handshake.** The Python has three libraries
//! racing to initialise the exporter and an environment variable to
//! arbitrate. [`configure`] is the one place, called once, and the variable
//! is accepted and ignored (§6.5).
//!
//! # Examples
//!
//! ```
//! use ihb_telemetry::otel::{Config, configure};
//!
//! // Absent connection string: no export, and the process still starts.
//! let outcome = configure(&Config {
//!     service_name: "phw_hl7_server".into(),
//!     log_level: "info".into(),
//!     azure_log_level: "warn".into(),
//!     rust_log: None,
//!     connection_string: None,
//! });
//!
//! assert!(!outcome.export_enabled);
//! ```

use std::collections::BTreeMap;
use std::sync::OnceLock;

use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;

/// The trace id and span id written on a record when no span is active.
///
/// Emitted rather than omitted: a Log Analytics join behaves differently on
/// a missing column than on a zero value, and the Python emits the zeros
/// (`spec/04-observability.md` §4.5).
pub const NO_TRACE_ID: &str = "00000000000000000000000000000000";

/// The span id counterpart of [`NO_TRACE_ID`].
pub const NO_SPAN_ID: &str = "0000000000000000";

/// The W3C trace-context header carried on a Service Bus message.
pub const TRACEPARENT: &str = "traceparent";

/// The W3C vendor-state header carried alongside [`TRACEPARENT`].
pub const TRACESTATE: &str = "tracestate";

/// What [`configure`] needs, already read from the environment.
///
/// Taking values rather than variable names keeps this testable without
/// mutating the process environment
/// (`spec/02-configuration.md` §10.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `MICROSERVICE_ID`; the OpenTelemetry `service.name`.
    pub service_name: String,
    /// `LOG_LEVEL`.
    pub log_level: String,
    /// `AZURE_LOG_LEVEL`, applied to the Azure SDK targets.
    pub azure_log_level: String,
    /// `RUST_LOG`. When set, it replaces the two levels above.
    pub rust_log: Option<String>,
    /// `APPLICATIONINSIGHTS_CONNECTION_STRING`. Blank or absent disables
    /// export entirely (`spec/04-observability.md` §6.1).
    pub connection_string: Option<String>,
}

impl Config {
    /// Read common telemetry settings from the process environment.
    ///
    /// Implements `spec/02-configuration.md` §1.1, §1.2, and §2, and
    /// `spec/04-observability.md` §4 and §6.1. `service_name` resolves
    /// `OTEL_SERVICE_NAME`, then `MICROSERVICE_ID`, then `default_service`,
    /// treating blank values as absent. `AZURE_LOG_LEVEL` defaults to `"WARN"`.
    #[must_use]
    pub fn from_env(default_service: &str, default_log_level: &str) -> Self {
        Self::from_lookup(default_service, default_log_level, true, |name| {
            std::env::var(name).ok()
        })
    }

    /// Read telemetry settings from the process environment without consulting
    /// `MICROSERVICE_ID`.
    ///
    /// Implements `spec/02-configuration.md` §1.1, §1.2, and §2 for standalone
    /// tools and operational services that do not use `MICROSERVICE_ID`.
    #[must_use]
    pub fn from_env_standalone(default_service: &str, default_log_level: &str) -> Self {
        Self::from_lookup(default_service, default_log_level, false, |name| {
            std::env::var(name).ok()
        })
    }

    /// Read common telemetry settings from explicit key/value pairs, for tests.
    ///
    /// Implements `spec/02-configuration.md` §1.1, §1.2, and §2.
    #[must_use]
    pub fn from_pairs<I, K, V>(default_service: &str, default_log_level: &str, pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self::from_pairs_with(default_service, default_log_level, true, pairs)
    }

    /// Read telemetry settings from explicit key/value pairs without consulting
    /// `MICROSERVICE_ID`, for tests of standalone tools and operational services.
    ///
    /// Implements `spec/02-configuration.md` §1.1, §1.2, and §2.
    #[must_use]
    pub fn from_pairs_standalone<I, K, V>(
        default_service: &str,
        default_log_level: &str,
        pairs: I,
    ) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self::from_pairs_with(default_service, default_log_level, false, pairs)
    }

    /// Shared body of [`Self::from_pairs`] and [`Self::from_pairs_standalone`].
    fn from_pairs_with<I, K, V>(
        default_service: &str,
        default_log_level: &str,
        use_microservice_id: bool,
        pairs: I,
    ) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let map: BTreeMap<String, String> = pairs
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Self::from_lookup(
            default_service,
            default_log_level,
            use_microservice_id,
            |name| map.get(name).cloned(),
        )
    }

    /// Shared body of the environment and pair constructors.
    fn from_lookup<F>(
        default_service: &str,
        default_log_level: &str,
        use_microservice_id: bool,
        get: F,
    ) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let read = |name: &str| {
            get(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };

        let service_name = read("OTEL_SERVICE_NAME")
            .or_else(|| {
                use_microservice_id
                    .then(|| read("MICROSERVICE_ID"))
                    .flatten()
            })
            .unwrap_or_else(|| default_service.to_string());

        Self {
            service_name,
            log_level: read("LOG_LEVEL").unwrap_or_else(|| default_log_level.to_string()),
            azure_log_level: read("AZURE_LOG_LEVEL").unwrap_or_else(|| "WARN".to_string()),
            rust_log: read("RUST_LOG"),
            connection_string: read("APPLICATIONINSIGHTS_CONNECTION_STRING"),
        }
    }
}

/// What [`configure`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Whether telemetry export is on.
    pub export_enabled: bool,
    /// Whether a tracer provider was actually built.
    ///
    /// Distinct from [`Outcome::export_enabled`], which records what the
    /// configuration **asked for**. §6.2 says a failure to initialise the
    /// exporter is logged and the process continues, so these two differ
    /// exactly when export was wanted and could not be set up — which is
    /// the case an operator needs to see.
    pub tracing_installed: bool,
    /// The `EnvFilter` directive that was installed, for the log line that
    /// says what the levels ended up as.
    pub filter: String,
    /// True when this call installed the subscriber, false when one was
    /// already in place. `configure` is idempotent
    /// (`spec/04-observability.md` §4.1).
    pub installed: bool,
}

/// Build the `EnvFilter` directive for a configuration.
///
/// `RUST_LOG` wins outright when set, because someone debugging a container
/// has reached for it deliberately and should not have it merged with
/// anything. Otherwise the directive is the root level plus an override for
/// the Azure SDK targets, which are noisy at anything below `warn`.
///
/// # Examples
///
/// ```
/// use ihb_telemetry::otel::{Config, filter_directive};
///
/// let config = Config {
///     service_name: "phw_hl7_server".into(),
///     log_level: "info".into(),
///     azure_log_level: "warn".into(),
///     rust_log: None,
///     connection_string: None,
/// };
/// assert_eq!(filter_directive(&config), "info,azservicebus=warn,azure_core=warn");
///
/// // RUST_LOG replaces the lot.
/// let overridden = Config { rust_log: Some("debug".into()), ..config };
/// assert_eq!(filter_directive(&overridden), "debug");
/// ```
#[must_use]
pub fn filter_directive(config: &Config) -> String {
    if let Some(rust_log) = config
        .rust_log
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return rust_log.to_string();
    }

    let root = normalise_level(&config.log_level, "info");
    let azure = normalise_level(&config.azure_log_level, "warn");
    format!("{root},azservicebus={azure},azure_core={azure}")
}

/// Map a configured level onto what `EnvFilter` understands.
///
/// `WARNING` is accepted because Python's `logging` spells it that way and
/// a deployment may have copied the value across
/// (`spec/02-configuration.md` §2).
fn normalise_level(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "warning" => "warn".to_string(),
        "critical" | "fatal" => "error".to_string(),
        "notset" => fallback.to_string(),
        other => other.to_string(),
    }
}

/// Install the logging subscriber for this process.
///
/// Safe to call more than once: a global subscriber can only be installed
/// once, so a second call leaves the first in place and reports
/// `installed: false` (`spec/04-observability.md` §4.1).
///
/// With no connection string, nothing is exported and the process starts
/// cleanly — the normal case for a local run and for every test (§6.1).
///
/// # Export
///
/// There is no Azure Monitor exporter for Rust, so this exports over OTLP
/// to whatever `OTEL_EXPORTER_OTLP_ENDPOINT` names — a collector, not
/// Application Insights directly, which does not ingest raw OTLP. The
/// exporter sits behind [`TraceExporter`] so an Azure-native one can
/// replace it without touching a call site (§6.3).
///
/// Two things worth knowing before changing this function:
///
/// - Building the OTLP exporter needs a **Tokio runtime**. Call this from
///   inside one, as every service's `main` does (§6.3.3).
/// - The provider must be built **before** the subscriber, because the
///   subscriber needs the tracer to build its layer — and without that
///   layer the provider is inert (§6.3.2).
///
/// # Examples
///
/// ```
/// use ihb_telemetry::otel::{Config, configure};
///
/// let config = Config {
///     service_name: "phw_hl7_server".into(),
///     log_level: "info".into(),
///     azure_log_level: "warn".into(),
///     rust_log: None,
///     connection_string: Some("   ".into()),
/// };
///
/// // A blank connection string is an absent one.
/// assert!(!configure(&config).export_enabled);
/// ```
#[must_use]
pub fn configure(config: &Config) -> Outcome {
    configure_with(config, &Otlp)
}

/// [`configure`], with the exporter named explicitly.
///
/// §6.3's seam made usable: a test passes its own [`TraceExporter`] and a
/// future Azure-native exporter is a different argument here rather than an
/// edit to every `main`.
///
/// # Examples
///
/// An exporter that refuses to build must not stop the process (§6.2):
///
/// ```
/// use ihb_telemetry::otel::{Config, TraceExporter, configure_with};
/// use opentelemetry_sdk::trace::SdkTracerProvider;
///
/// struct Broken;
/// impl TraceExporter for Broken {
///     fn build(&self, _: &str) -> Result<SdkTracerProvider, String> {
///         Err("the collector is not reachable".into())
///     }
///     fn describe(&self) -> &'static str { "broken" }
/// }
///
/// let outcome = configure_with(
///     &Config {
///         service_name: "s".into(),
///         log_level: "info".into(),
///         azure_log_level: "warn".into(),
///         rust_log: None,
///         connection_string: Some("InstrumentationKey=x".into()),
///     },
///     &Broken,
/// );
///
/// // Export was asked for and could not be set up. The process continues.
/// assert!(outcome.export_enabled);
/// assert!(!outcome.tracing_installed);
/// ```
pub fn configure_with(config: &Config, exporter: &dyn TraceExporter) -> Outcome {
    let filter = filter_directive(config);
    let export_enabled = config
        .connection_string
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());

    // §6.3 — build the provider **before** the subscriber, because the
    // subscriber needs the tracer to build its layer. §6.2 — a failure
    // here is not fatal; the error is held and logged once the subscriber
    // that can carry it exists.
    let (provider, export_error) = if export_enabled {
        match exporter.build(&config.service_name) {
            Ok(provider) => (Some(provider), None),
            Err(error) => (None, Some(error)),
        }
    } else {
        (None, None)
    };
    let tracing_installed = provider.is_some();
    // The first call's name, as it is the first call's subscriber (§4.1).
    let _ = SERVICE.set(config.service_name.clone());

    // Installing a global subscriber can only happen once per process.
    // `try_init` failing means another one is already there, which is the
    // idempotence §4.1 asks for rather than an error.
    let installed = install_subscriber(&filter, provider);

    if let Some(error) = export_error {
        tracing::error!(
            %error,
            exporter = exporter.describe(),
            "could not initialise trace export; continuing without it \
             (spec/04-observability.md §6.2)"
        );
    }

    if export_enabled {
        tracing::info!(
            service_name = %config.service_name,
            exporter = exporter.describe(),
            tracing_installed,
            "telemetry export is configured"
        );
    } else {
        tracing::info!(
            service_name = %config.service_name,
            "APPLICATIONINSIGHTS_CONNECTION_STRING not set — telemetry export disabled"
        );
    }

    Outcome {
        export_enabled,
        tracing_installed,
        filter,
        installed,
    }
}

/// Where traces are sent.
///
/// `spec/04-observability.md` §6.3's seam. There is no Azure Monitor
/// exporter for Rust, so this ships an OTLP one — but the call sites know
/// only this trait, so an Azure-native exporter can replace it later
/// without touching them.
///
/// The trait is deliberately tiny: building a provider is the only thing
/// that differs between exporters, and everything downstream of it is
/// `opentelemetry`'s own API.
pub trait TraceExporter {
    /// Build a tracer provider, or explain why not.
    ///
    /// # Errors
    ///
    /// A string describing the failure. §6.2 makes this non-fatal — the
    /// caller logs it and continues with export disabled — so there is no
    /// typed error to match on.
    fn build(&self, service_name: &str) -> Result<SdkTracerProvider, String>;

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

impl TraceExporter for Otlp {
    fn build(&self, service_name: &str) -> Result<SdkTracerProvider, String> {
        use opentelemetry_otlp::WithExportConfig as _;

        // §6.3.5 — the crate's default is a collector on this machine, and in a
        // container there is none: every span would be made, kept, and dropped.
        if !collector_is_named(|name| std::env::var(name).ok()) {
            return Err("OTEL_EXPORTER_OTLP_ENDPOINT names no collector".to_string());
        }

        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_timeout(EXPORT_TIMEOUT)
            .build()
            .map_err(|error| format!("building the OTLP span exporter: {error}"))?;

        Ok(SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(
                opentelemetry_sdk::Resource::builder_empty()
                    .with_service_name(service_name.to_owned())
                    .build(),
            )
            .build())
    }

    fn describe(&self) -> &'static str {
        "OTLP/gRPC"
    }
}

/// Whether the environment names a collector for traces (§6.3.5).
fn collector_is_named(lookup: impl Fn(&str) -> Option<String>) -> bool {
    [
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .into_iter()
    .filter_map(lookup)
    .any(|endpoint| !endpoint.trim().is_empty())
}

/// How long an export attempt may take.
///
/// Short on purpose: an exporter that blocks is an exporter that turns a
/// telemetry problem into a service problem, which §6.2 forbids.
const EXPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The `tracing` target of the spans that are exported (§4.7.4).
///
/// A target of its own, so that a filter can tell them from every other span,
/// the Azure SDK's included.
const WORK_TARGET: &str = "ihb::work";

/// Whether this is one of ours, to export and not to log.
fn is_work(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.is_span() && metadata.target() == WORK_TARGET
}

/// The service's name, for the names of its spans.
static SERVICE: OnceLock<String> = OnceLock::new();

/// What [`flush`] flushes.
static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

/// The subscriber: the log, and the traces when there is a `provider`.
///
/// Two layers that share nothing. `filter`, which is `LOG_LEVEL`, says what is
/// logged and has no say in what is traced: at `ERROR`, which is most services'
/// default, it would drop every span. And the trace layer takes [`Work`]'s spans
/// alone, so what is logged is not exported (§4.7.4).
///
/// Public for a test that must see both, through
/// `tracing::subscriber::with_default`. A service calls [`configure`].
#[must_use]
pub fn subscriber(
    filter: tracing_subscriber::EnvFilter,
    provider: Option<&SdkTracerProvider>,
) -> impl tracing::Subscriber + Send + Sync + use<> {
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::filter::{FilterExt as _, filter_fn};
    use tracing_subscriber::layer::SubscriberExt as _;

    let log = tracing_subscriber::fmt::layer()
        .with_filter(filter.and(filter_fn(|metadata| !is_work(metadata))));
    // Without this layer the tracer provider is inert: setting it globally
    // does **not** make `tracing` spans become OTel spans, so nothing would
    // ever be exported and `tracing_installed` would be a lie. The layer is
    // what connects the two.
    //
    // The filter is outside the `Option`: a layer that is absent and has no
    // filter counts as one that wants everything, and every span would then be
    // made for nobody (§4.7.3).
    let exporting = provider.is_some();
    let traces = provider
        .map(|provider| {
            // Without what is the same on every span: the line of this file.
            tracing_opentelemetry::layer()
                .with_location(false)
                .with_threads(false)
                .with_target(false)
                .with_tracked_inactivity(false)
                .with_tracer(provider.tracer("ihb"))
        })
        .with_filter(filter_fn(move |metadata| exporting && is_work(metadata)));

    tracing_subscriber::registry().with(log).with(traces)
}

/// Install a subscriber, reporting whether this call was the one that did.
///
/// Kept separate so [`configure`] reads as policy and this reads as
/// mechanism.
///
/// A test that wants to capture output uses
/// `tracing::subscriber::with_default`, which sets a thread-local dispatcher
/// that takes precedence over whatever is installed globally — so this does
/// not fight the test suite.
fn install_subscriber(filter: &str, provider: Option<SdkTracerProvider>) -> bool {
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::util::SubscriberInitExt as _;

    // An unparseable directive is the operator's typo, not a reason to run with
    // no logging at all. Fall back to the default and say so, once the
    // subscriber that can say it is in place.
    let parsed = EnvFilter::try_new(filter).ok();
    let usable = parsed.is_some();
    let env_filter = parsed.unwrap_or_else(|| EnvFilter::new("info"));

    let installed = subscriber(env_filter, provider.as_ref()).try_init().is_ok();
    if let Some(provider) = provider {
        opentelemetry::global::set_tracer_provider(provider.clone());
        // A second call's provider is dropped, as its subscriber was (§4.1).
        let _ = PROVIDER.set(provider);
    }
    if !usable {
        tracing::warn!(
            filter,
            "the configured log filter could not be parsed; using `info`"
        );
    }
    installed
}

/// Send the spans that are still waiting to be exported.
///
/// For the end of a process: they are sent in batches, and the last batch,
/// which holds what happened just before the stop, would otherwise be lost.
/// Blocks for up to five seconds, the export timeout, so call it on a blocking thread
/// (`tokio::task::spawn_blocking`): the exporter needs the runtime meanwhile.
pub fn flush() {
    if let Some(Err(error)) = PROVIDER.get().map(SdkTracerProvider::force_flush) {
        tracing::warn!(%error, "the last traces could not be exported");
    }
}

/// Inject the current trace context into a property map.
///
/// The map is **copied**, never mutated in place: the caller's tracking
/// metadata is used for other things and must not gain fields as a side
/// effect (`spec/04-observability.md` §4.6.1).
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use ihb_telemetry::otel::inject;
///
/// let mut properties = BTreeMap::new();
/// properties.insert("CorrelationId".to_string(), "3f6d".to_string());
///
/// let carried = inject(&properties);
///
/// // The original is untouched.
/// assert_eq!(properties.len(), 1);
/// assert!(carried.contains_key("CorrelationId"));
/// ```
#[must_use]
pub fn inject(properties: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    use opentelemetry::propagation::TextMapPropagator as _;
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let mut carrier = properties.clone();
    let context = tracing::Span::current().context();
    // §4.5b — only a real trace is named. With none, what the map already had
    // is passed on.
    if context.span().span_context().is_valid() {
        let mut headers = std::collections::HashMap::new();
        TraceContextPropagator::new().inject_context(&context, &mut headers);
        // The sender's vendor state belongs to the sender's span. An empty one
        // is what this span has when it has none.
        carrier.remove(TRACESTATE);
        carrier.extend(headers.into_iter().filter(|(_, value)| !value.is_empty()));
    }
    carrier
}

/// The current trace and span ids, or the all-zero placeholders.
///
/// `spec/04-observability.md` §4.5. Both are lower-case hex, 32 and 16
/// characters — the widths [`NO_TRACE_ID`] and [`NO_SPAN_ID`] declare, so a
/// consumer can parse one column without knowing which it got.
///
/// Zeros mean there is no recording span: either export is off, or this
/// code is not inside a handler span. That is information, not a failure —
/// it says "this record cannot be joined to a trace" rather than pretending
/// it can.
///
/// # Examples
///
/// Outside any span, with no exporter configured:
///
/// ```
/// use ihb_telemetry::otel::{current_ids, NO_SPAN_ID, NO_TRACE_ID};
///
/// let (trace_id, span_id) = current_ids();
/// assert_eq!(trace_id, NO_TRACE_ID);
/// assert_eq!(span_id, NO_SPAN_ID);
/// ```
#[must_use]
pub fn current_ids() -> (String, String) {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let context = tracing::Span::current().context();
    let span = context.span();
    let sc = span.span_context();

    if sc.is_valid() {
        (sc.trace_id().to_string(), sc.span_id().to_string())
    } else {
        (NO_TRACE_ID.to_owned(), NO_SPAN_ID.to_owned())
    }
}

/// Extract the propagation headers a received message carries.
///
/// Values that are not strings are **dropped**. Service Bus permits an
/// integer or a boolean application property, and the W3C propagator
/// expects header-shaped strings; handing it a number is how the Python got
/// a `TypeError` out of `re.search` deep inside the propagator
/// (`spec/03-message-bus.md` §4.2).
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use ihb_telemetry::otel::{extract, TRACEPARENT};
///
/// let mut properties = BTreeMap::new();
/// properties.insert(TRACEPARENT.to_string(), "00-abc-def-01".to_string());
/// properties.insert("DeliveryCount".to_string(), "3".to_string());
///
/// let carrier = extract(&properties);
/// assert_eq!(carrier.get(TRACEPARENT).map(String::as_str), Some("00-abc-def-01"));
/// // Only propagation headers are taken; the rest is not trace context.
/// assert!(!carrier.contains_key("DeliveryCount"));
/// ```
#[must_use]
pub fn extract(properties: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut carrier = BTreeMap::new();
    for header in [TRACEPARENT, TRACESTATE] {
        if let Some(value) = properties.get(header) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                carrier.insert(header.to_string(), trimmed.to_string());
            }
        }
    }
    carrier
}

/// Whether a received message carried trace context.
///
/// A message without it starts a new trace, which is worth a warning: the
/// attempt will appear under a new operation id in Application Insights and
/// an operator following a retry needs to be told to use `CorrelationId`
/// instead (`spec/04-observability.md` §4.6.3).
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use ihb_telemetry::otel::{TRACEPARENT, has_trace_context};
///
/// let mut with = BTreeMap::new();
/// with.insert(TRACEPARENT.to_string(), "00-abc-def-01".to_string());
/// assert!(has_trace_context(&with));
///
/// assert!(!has_trace_context(&BTreeMap::new()));
/// ```
#[must_use]
pub fn has_trace_context(properties: &BTreeMap<String, String>) -> bool {
    properties
        .get(TRACEPARENT)
        .map(|value| value.trim())
        .is_some_and(|value| !value.is_empty())
}

/// The work on one message, as a span that is exported.
///
/// `spec/04-observability.md` §4.7. While it runs, every event carries the
/// trace's ids ([`current_ids`]) and every message sent carries its
/// `traceparent` ([`inject`]).
///
/// With no exporter configured there is no span, and [`Work::run`] awaits the
/// work and does nothing else (§4.7.3).
///
/// # Examples
///
/// ```
/// # tokio_test::block_on(async {
/// use std::collections::BTreeMap;
/// use ihb_telemetry::otel::Work;
///
/// let properties = BTreeMap::new();
/// let work = Work::on_message("pre-phw-transform", &properties);
/// let done = work.run(async { true }).await;
/// if !done {
///     work.failed("abandoned");
/// }
/// # });
/// ```
#[derive(Debug)]
pub struct Work(tracing::Span);

impl Work {
    /// Receiving a message from outside: where a trace begins.
    #[must_use]
    pub fn receiving() -> Self {
        Self(tracing::info_span!(
            target: WORK_TARGET,
            parent: None,
            "receive_message",
            otel.name = %named("receive_message"),
            otel.kind = "server",
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
        ))
    }

    /// Handling a message from `destination`, a queue or `topic/subscription`,
    /// in the trace its `properties` name.
    ///
    /// A message that names none starts a new trace, and that is said, because
    /// whoever follows a retry has to use `CorrelationId` instead (§4.6.3).
    #[must_use]
    pub fn on_message(destination: &str, properties: &BTreeMap<String, String>) -> Self {
        use opentelemetry::propagation::TextMapPropagator as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;

        let span = tracing::info_span!(
            target: WORK_TARGET,
            parent: None,
            "process_message",
            otel.name = %named("process_message"),
            otel.kind = "consumer",
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
            messaging.system = "azure_service_bus",
            messaging.destination = %destination,
            integration_hub.correlation_id = tracing::field::Empty,
        );
        if span.is_disabled() {
            return Self(span);
        }

        let correlation_id = correlation_id(properties);
        if let Some(id) = correlation_id {
            span.record("integration_hub.correlation_id", id);
        }
        if has_trace_context(properties) {
            let carrier: std::collections::HashMap<String, String> =
                extract(properties).into_iter().collect();
            let parent = TraceContextPropagator::new().extract(&carrier);
            if let Err(error) = span.set_parent(parent) {
                tracing::warn!(%error, "a message's trace could not be continued");
            }
        } else {
            tracing::warn!(
                correlation_id = correlation_id.unwrap_or("unknown"),
                "no W3C traceparent in the message properties — this attempt will appear \
                 under a new operation id; use CorrelationId to follow it across retries"
            );
        }
        Self(span)
    }

    /// Do the work, inside the span.
    pub async fn run<F: Future>(&self, work: F) -> F::Output {
        use tracing::Instrument as _;

        if self.0.is_disabled() {
            work.await
        } else {
            work.instrument(self.0.clone()).await
        }
    }

    /// Mark the span as failed (§4.7.2).
    ///
    /// `how` is a word of ours, never an error's text: that can quote the
    /// message, and this leaves the process.
    pub fn failed(&self, how: &'static str) {
        self.0.record("otel.status_code", "ERROR");
        self.0.record("otel.status_description", how);
    }
}

/// `{service_name}.{work}` (§4.7.1).
fn named(work: &str) -> String {
    SERVICE
        .get()
        .map_or_else(|| work.to_string(), |service| format!("{service}.{work}"))
}

/// The message's `CorrelationId`, if it is the kind of id this hub mints.
///
/// Anything else came from somewhere else, and nobody has said that it holds
/// nothing about a patient.
fn correlation_id(properties: &BTreeMap<String, String>) -> Option<&str> {
    let id = properties.get("CorrelationId")?.trim();
    let uuid = id.len() == 36 && id.chars().all(|c| c == '-' || c.is_ascii_hexdigit());
    uuid.then_some(id)
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::Status;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};

    use super::*;

    /// A configuration with nothing unusual in it.
    fn config() -> Config {
        Config {
            service_name: "phw_hl7_server".into(),
            log_level: "info".into(),
            azure_log_level: "warn".into(),
            rust_log: None,
            connection_string: None,
        }
    }

    #[test]
    fn the_zero_trace_ids_are_the_right_widths() {
        // spec/04-observability.md §4.5 — 32 and 16 hex characters.
        assert_eq!(NO_TRACE_ID.len(), 32);
        assert_eq!(NO_SPAN_ID.len(), 16);
        assert!(NO_TRACE_ID.chars().all(|c| c == '0'));
        assert!(NO_SPAN_ID.chars().all(|c| c == '0'));
    }

    #[test]
    fn the_azure_targets_get_their_own_level() {
        // spec/02-configuration.md §2
        assert_eq!(
            filter_directive(&config()),
            "info,azservicebus=warn,azure_core=warn"
        );
    }

    #[test]
    fn rust_log_replaces_both_levels() {
        // spec/02-configuration.md §2 — a deliberate override is not merged.
        let overridden = Config {
            rust_log: Some("ihb_bus=trace,warn".into()),
            ..config()
        };
        assert_eq!(filter_directive(&overridden), "ihb_bus=trace,warn");
    }

    #[test]
    fn a_blank_rust_log_is_absent() {
        // spec/02-configuration.md §1.1
        let blank = Config {
            rust_log: Some("   ".into()),
            ..config()
        };
        assert_eq!(
            filter_directive(&blank),
            "info,azservicebus=warn,azure_core=warn"
        );
    }

    #[test]
    fn pythons_level_spellings_are_understood() {
        // spec/02-configuration.md §2 — a copied-across Python value.
        assert_eq!(normalise_level("WARNING", "info"), "warn");
        assert_eq!(normalise_level("CRITICAL", "info"), "error");
        assert_eq!(normalise_level("ERROR", "info"), "error");
        assert_eq!(normalise_level("", "info"), "info");
        assert_eq!(normalise_level("NOTSET", "warn"), "warn");
    }

    #[test]
    fn a_blank_connection_string_disables_export() {
        // spec/04-observability.md §6.1 — blank is absent.
        for value in [None, Some(String::new()), Some("   ".to_string())] {
            let config = Config {
                connection_string: value.clone(),
                ..config()
            };
            assert!(!configure(&config).export_enabled, "{value:?}");
        }
    }

    /// An exporter that builds nothing, so the decision can be tested
    /// without a collector or a runtime.
    struct Never;

    impl TraceExporter for Never {
        fn build(&self, _: &str) -> Result<SdkTracerProvider, String> {
            Err("no exporter in tests".into())
        }
        fn describe(&self) -> &'static str {
            "never"
        }
    }

    #[test]
    fn a_present_connection_string_enables_export() {
        let config = Config {
            connection_string: Some("InstrumentationKey=abc".into()),
            ..config()
        };
        // `configure_with` rather than `configure`: the real OTLP exporter
        // builds a batch pipeline that needs a Tokio runtime, and this test
        // is about the *decision*, not the transport. See §6.3.1.
        assert!(configure_with(&config, &Never).export_enabled);
    }

    #[test]
    fn ids_inside_a_recording_span_are_real_and_the_right_width() {
        // §4.5. The point of P1.6a: before a tracer provider existed these
        // were always zeros, and a column of zeros is not a partial
        // implementation — it is no information at all.
        use opentelemetry::trace::TracerProvider as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        // An in-memory provider: no collector, no runtime, real ids.
        let provider = SdkTracerProvider::builder().build();
        let tracer = provider.tracer("test");
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

        let (trace_id, span_id) = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("handler");
            let _entered = span.enter();
            current_ids()
        });

        assert_ne!(
            trace_id, NO_TRACE_ID,
            "a recording span has a real trace id"
        );
        assert_ne!(span_id, NO_SPAN_ID, "and a real span id");
        assert_eq!(trace_id.len(), NO_TRACE_ID.len(), "32 hex characters");
        assert_eq!(span_id.len(), NO_SPAN_ID.len(), "16 hex characters");
        assert!(
            trace_id
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "lower-case hex, so one column parses the same way everywhere: {trace_id}"
        );
    }

    #[test]
    fn a_traceparent_is_produced_only_when_there_is_a_trace_to_name() {
        // §4.6.3 — outside a recording span there is nothing to propagate,
        // and inventing a `traceparent` of zeros would make every unrelated
        // message look like one trace.
        assert!(!has_trace_context(&inject(&BTreeMap::new())));
    }

    #[test]
    fn an_exporter_that_cannot_be_built_does_not_stop_the_process() {
        // §6.2. The two flags differ exactly here: export was asked for
        // and could not be set up.
        let config = Config {
            connection_string: Some("InstrumentationKey=abc".into()),
            ..config()
        };
        let outcome = configure_with(&config, &Never);

        assert!(outcome.export_enabled, "the configuration asked for export");
        assert!(
            !outcome.tracing_installed,
            "and it could not be provided, which must be visible rather than \
             indistinguishable from success"
        );
    }

    #[test]
    fn configure_is_idempotent() {
        // spec/04-observability.md §4.1 — calling it again is safe, and at
        // most one call reports having installed the subscriber.
        let first = configure(&config());
        let second = configure(&config());
        assert_eq!(first.filter, second.filter);
        assert_eq!(first.export_enabled, second.export_enabled);
        assert!(
            !second.installed,
            "the second call must not claim to have installed a subscriber"
        );
    }

    #[test]
    fn an_unparseable_filter_does_not_leave_the_process_silent() {
        // An operator typo in LOG_LEVEL must not mean no logs at all.
        let broken = Config {
            rust_log: Some("=====".into()),
            ..config()
        };
        // Reaching this without panicking is the assertion; the fallback
        // path is exercised whether or not this call wins the install race.
        let outcome = configure(&broken);
        assert_eq!(outcome.filter, "=====");
    }

    #[test]
    fn injection_does_not_mutate_the_callers_map() {
        // spec/04-observability.md §4.6.1
        let mut properties = BTreeMap::new();
        properties.insert("CorrelationId".to_string(), "3f6d".to_string());

        let carried = inject(&properties);

        assert_eq!(properties.len(), 1, "the caller's map gained a field");
        assert_eq!(
            carried.get("CorrelationId").map(String::as_str),
            Some("3f6d")
        );
    }

    #[test]
    fn extraction_takes_only_the_propagation_headers() {
        // spec/03-message-bus.md §4.2 — everything else is not trace context,
        // and handing a non-header to the propagator is what broke the Python.
        let mut properties = BTreeMap::new();
        properties.insert(TRACEPARENT.to_string(), "00-abc-def-01".to_string());
        properties.insert(TRACESTATE.to_string(), "vendor=1".to_string());
        properties.insert("CorrelationId".to_string(), "3f6d".to_string());
        properties.insert("DeliveryCount".to_string(), "3".to_string());

        let carrier = extract(&properties);

        assert_eq!(carrier.len(), 2);
        assert!(carrier.contains_key(TRACEPARENT));
        assert!(carrier.contains_key(TRACESTATE));
    }

    #[test]
    fn a_blank_traceparent_counts_as_absent() {
        let mut properties = BTreeMap::new();
        properties.insert(TRACEPARENT.to_string(), "   ".to_string());
        assert!(!has_trace_context(&properties));
        assert!(extract(&properties).is_empty());
    }

    #[test]
    fn trace_context_is_detected_when_present() {
        // spec/04-observability.md §4.6.3
        let mut properties = BTreeMap::new();
        properties.insert(TRACEPARENT.to_string(), "00-abc-def-01".to_string());
        assert!(has_trace_context(&properties));
    }

    /// What is exported while `work` runs, at the `LOG_LEVEL` most services use.
    fn exported(work: impl FnOnce()) -> Vec<SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let filter = tracing_subscriber::EnvFilter::new("error");
        tracing::subscriber::with_default(subscriber(filter, Some(&provider)), work);
        exporter.get_finished_spans().unwrap()
    }

    fn properties<const N: usize>(all: [(&str, &str); N]) -> BTreeMap<String, String> {
        all.map(|(name, value)| (name.to_string(), value.to_string()))
            .into()
    }

    const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
    const PARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

    #[test]
    fn a_message_is_handled_in_the_trace_it_names_and_passes_it_on() {
        // `spec/04-observability.md` §4.6.1, §4.6.2 and §4.7.1.
        let id = "3f6d1c9e-0000-4000-8000-000000000001";
        let received = properties([(TRACEPARENT, PARENT), ("CorrelationId", id)]);
        let mut sent = BTreeMap::new();
        let mut ids = (String::new(), String::new());

        let spans = exported(|| {
            tokio_test::block_on(Work::on_message("topic/sub", &received).run(async {
                sent = inject(&received);
                ids = current_ids();
            }));
        });

        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert!(span.name.ends_with("process_message"), "{}", span.name);
        assert_eq!(span.parent_span_id.to_string(), "b7ad6b7169203331");
        let attribute = |name: &str| {
            span.attributes
                .iter()
                .find(|held| held.key.as_str() == name)
                .map(|held| held.value.to_string())
        };
        assert_eq!(
            attribute("messaging.system").as_deref(),
            Some("azure_service_bus")
        );
        assert_eq!(
            attribute("messaging.destination").as_deref(),
            Some("topic/sub")
        );
        assert_eq!(
            attribute("integration_hub.correlation_id").as_deref(),
            Some(id)
        );

        let own = span.span_context.span_id().to_string();
        assert_eq!(ids, (TRACE.to_string(), own.clone()), "on every event");
        assert_eq!(sent[TRACEPARENT], format!("00-{TRACE}-{own}-01"));
        assert_eq!(sent["CorrelationId"], id);
        assert_eq!(received[TRACEPARENT], PARENT, "a copy (§4.6.1)");
    }

    #[test]
    fn a_trace_begins_where_a_message_is_received() {
        let mut sent = BTreeMap::new();
        let spans = exported(|| {
            tokio_test::block_on(Work::receiving().run(async { sent = inject(&BTreeMap::new()) }));
        });

        assert!(spans[0].name.ends_with("receive_message"));
        let trace = spans[0].span_context.trace_id().to_string();
        assert!(sent[TRACEPARENT].contains(&trace), "{sent:?}");
        assert!(!sent.contains_key(TRACESTATE), "there is none to pass on");
    }

    #[test]
    fn nothing_about_a_patient_is_exported() {
        // §4.7.4 — a log record is not exported, at any level, and neither is
        // another span. `MSH-10`, which is the message id, is not named: PHW's
        // seems to hold the NHS number (§2.13).
        const NHS_NUMBER: &str = "4444444444";
        let received = properties([
            (TRACEPARENT, PARENT),
            // Not an id this hub minted, so nobody knows what it is.
            ("CorrelationId", NHS_NUMBER),
            ("MessageId", NHS_NUMBER),
        ]);

        let spans = exported(|| {
            tokio_test::block_on(Work::on_message("queue", &received).run(async {
                tracing::error!(patient = NHS_NUMBER, "a log record");
                let other = tracing::error_span!("another span", patient = NHS_NUMBER);
                other.in_scope(|| tracing::error!("inside it"));
            }));
        });

        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].events.len(), 0);
        assert!(!format!("{spans:?}").contains(NHS_NUMBER), "{spans:?}");
    }

    #[test]
    fn a_failure_is_marked_on_the_span() {
        // §4.7.2.
        let spans = exported(|| {
            Work::on_message("queue", &properties([(TRACEPARENT, PARENT)])).failed("abandoned");
        });
        assert_eq!(spans[0].status, Status::error("abandoned"));
    }

    #[test]
    fn work_is_free_when_nothing_is_exported() {
        // spec/04-observability.md §4.7.3 — zero overhead when tracing is not
        // configured, whatever is logged. The old header is still passed on.
        let filter = tracing_subscriber::EnvFilter::new("trace");
        tracing::subscriber::with_default(subscriber(filter, None), || {
            let received = properties([(TRACEPARENT, PARENT)]);
            let work = Work::on_message("queue", &received);
            assert!(work.0.is_disabled());
            assert!(Work::receiving().0.is_disabled());
            let sent = tokio_test::block_on(work.run(async { inject(&received) }));
            assert_eq!(sent, received);
        });
    }

    #[test]
    fn traces_need_a_collector_that_is_named() {
        // §6.3.5.
        let named = |name: &'static str, value: &'static str| {
            collector_is_named(|asked| (asked == name).then(|| value.to_string()))
        };
        assert!(named("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c:4317"));
        assert!(named("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://c:4317"));
        assert!(!named("OTEL_EXPORTER_OTLP_ENDPOINT", " "));
        assert!(!named("OTHER", "http://c:4317"));
    }

    #[test]
    fn blank_service_name_falls_back_through_microservice_id_to_default() {
        // spec/02-configuration.md §1.1 and §2 — blank `OTEL_SERVICE_NAME`
        // must be treated as absent rather than overriding `MICROSERVICE_ID`.
        let from_microservice = Config::from_pairs(
            "hl7-server",
            "INFO",
            [
                ("OTEL_SERVICE_NAME", "   "),
                ("MICROSERVICE_ID", "  phw-ingress "),
            ],
        );
        assert_eq!(from_microservice.service_name, "phw-ingress");

        let from_default = Config::from_pairs(
            "hl7-server",
            "ERROR",
            [("OTEL_SERVICE_NAME", ""), ("MICROSERVICE_ID", " \t ")],
        );
        assert_eq!(from_default.service_name, "hl7-server");
        assert_eq!(from_default.log_level, "ERROR");
        assert_eq!(from_default.azure_log_level, "WARN");
    }

    #[test]
    fn standalone_mode_ignores_microservice_id_and_trims_values() {
        // spec/02-configuration.md §1.1, §1.2, and §2.
        let config = Config::from_pairs_standalone(
            "dashboard",
            "INFO",
            [
                ("MICROSERVICE_ID", "ignored"),
                ("OTEL_SERVICE_NAME", "  "),
                ("LOG_LEVEL", " DEBUG "),
                ("AZURE_LOG_LEVEL", " ERROR "),
                ("RUST_LOG", " info "),
                ("APPLICATIONINSIGHTS_CONNECTION_STRING", "   "),
            ],
        );

        assert_eq!(config.service_name, "dashboard");
        assert_eq!(config.log_level, "DEBUG");
        assert_eq!(config.azure_log_level, "ERROR");
        assert_eq!(config.rust_log.as_deref(), Some("info"));
        assert_eq!(config.connection_string, None);

        let named = Config::from_pairs_standalone(
            "dashboard",
            "INFO",
            [(
                "APPLICATIONINSIGHTS_CONNECTION_STRING",
                " InstrumentationKey=abc ",
            )],
        );
        assert_eq!(
            named.connection_string.as_deref(),
            Some("InstrumentationKey=abc")
        );
    }
}
