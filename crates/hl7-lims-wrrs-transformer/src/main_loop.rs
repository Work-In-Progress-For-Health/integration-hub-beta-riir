//! Assembling and running the classifier service.
//!
//! Implements `spec/09-transformers.md` §10.1 and §10.7, over the receive loop
//! every service shares (`spec/03-message-bus.md` §5.3.3).
//!
//! Not `ihb_transformer::main_loop::run`: that runtime is one message in and
//! one out, and this service fans out (`§10.1`).

// Startup calls `azservicebus`, whose futures are ~32 KB. `ihb_bus::live`
// records why that is allowed rather than boxed away.
#![allow(clippy::large_futures)]

use std::process::ExitCode;

use ihb_bus::connection::Endpoint;
use ihb_bus::live::LiveBus;
use ihb_bus::message::Incoming;
use ihb_bus::sink::MessageSink;
use ihb_bus::worker::{self, Decision, Finished, Handler, LiveSource, Settlement};
use ihb_runtime::shutdown::Shutdown;
use ihb_telemetry::events::EventLogger;
use ihb_telemetry::metrics::Metrics;
use ihb_transformer::config::{Config, Egress, Ingress};

use crate::mapping::MappingTypes;
use crate::processor::{Disposition, process_one};

/// The batch size when `MAX_BATCH_SIZE` is unset: the Python's `config.ini`
/// (`§10.7`), not the shared runtime's 100.
pub const DEFAULT_BATCH_SIZE: usize = 1;

/// Check that the shared configuration has the shape `§10.7` needs.
///
/// # Errors
///
/// A message naming what is missing: this service reads a topic
/// subscription and writes a topic, never a queue.
///
/// # Examples
///
/// ```
/// use hl7_lims_wrrs_transformer::main_loop::require_topics;
/// use ihb_transformer::config::Config;
///
/// let queue = Config::from_pairs([
///     ("WORKFLOW_ID", "w"), ("MICROSERVICE_ID", "m"), ("HEALTH_BOARD", "h"),
///     ("PEER_SERVICE", "p"), ("INGRESS_QUEUE_NAME", "q"), ("EGRESS_QUEUE_NAME", "q2"),
/// ])?;
/// assert!(require_topics(&queue).is_err());
/// # Ok::<(), ihb_config::ConfigErrors>(())
/// ```
pub fn require_topics(config: &Config) -> Result<(), String> {
    if !matches!(config.ingress, Ingress::Subscription { .. }) {
        return Err(
            "INGRESS_TOPIC_NAME and INGRESS_SUBSCRIPTION_NAME are required for this service".into(),
        );
    }
    if !matches!(config.egress, Egress::Topic(_)) {
        return Err(
            "EGRESS_TOPIC_NAME is required: classified messages are published to a topic".into(),
        );
    }
    Ok(())
}

/// Read the configuration, connect, and run until shutdown.
///
/// The exit code is the report, because this is what `main` returns:
/// failure for an unusable configuration or an unreachable bus, success after
/// a clean shutdown. `default_service` names the service in start-up
/// messages printed before telemetry exists. `MAX_BATCH_SIZE` defaults to 1
/// here rather than the shared 100 (§10.7).
#[allow(
    clippy::too_many_lines,
    reason = "one linear start-up sequence; splitting it would scatter the ordering that §10 and spec/03 §5.1 depend on"
)]
pub async fn run(default_service: &str) -> ExitCode {
    let config = match Config::from_env() {
        Ok(mut config) => {
            // Unset means the service default of 1, not the shared 100.
            if !std::env::var("MAX_BATCH_SIZE").is_ok_and(|v| !v.trim().is_empty()) {
                config.max_batch_size = DEFAULT_BATCH_SIZE;
            }
            config
        }
        Err(errors) => {
            // Printed rather than logged: telemetry is not up yet.
            eprintln!("{default_service}: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };
    let types = match MappingTypes::from_env() {
        Ok(types) => types,
        Err(errors) => {
            eprintln!("{default_service}: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(reason) = require_topics(&config) {
        eprintln!("{default_service}: configuration is not usable:\n{reason}");
        return ExitCode::FAILURE;
    }

    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        default_service,
        "ERROR",
    ));

    // `spec/18-deployment.md` §4.3.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    tracing::info!(
        ingress = %config.ingress.entity(),
        egress = %config.egress.entity(),
        nhs_id_update = %types.nhs_id_update,
        a40 = %types.a40,
        batch = config.max_batch_size,
        export_enabled = telemetry.export_enabled,
        "LIMS WRRS transformer starting"
    );

    let Ok(endpoint) = Endpoint::from_config(
        config
            .connection_string
            .as_ref()
            .map(ihb_config::Secret::expose),
        config.namespace.as_deref(),
    )
    .inspect_err(|error| tracing::error!(%error, "Service Bus is not configured")) else {
        return ExitCode::FAILURE;
    };
    let Ok(bus) = LiveBus::connect(&endpoint)
        .await
        .inspect_err(|error| tracing::error!(%error, "could not reach Service Bus"))
    else {
        return ExitCode::FAILURE;
    };
    let Ok(egress) = bus
        .sender(config.egress.entity())
        .await
        .inspect_err(|error| tracing::error!(%error, "could not open the egress sender"))
    else {
        return ExitCode::FAILURE;
    };

    let address = config.health_check;
    let Ok(health) = ihb_health::HealthCheck::start(&address.ip().to_string(), address.port())
        .await
        .inspect_err(|error| tracing::error!(%error, %address, "could not start the health check"))
    else {
        return ExitCode::FAILURE;
    };

    let shutdown = Shutdown::new();
    shutdown.listen_for_signals();
    let events = EventLogger::new(&config.workflow_id, &config.microservice_id)
        .with_redaction(config.redaction_enabled);

    let metrics = Metrics::new(
        &config.workflow_id,
        &config.microservice_id,
        &config.health_board,
        &config.peer_service,
    );

    let source = LiveSource::new(&bus, config.receives_from());
    let mut handler = Classify {
        egress: &egress,
        egress_session_id: config.egress_session_id.as_deref(),
        types: &types,
        events: &events,
    };
    let finished = worker::run(
        &source,
        &mut handler,
        u32::try_from(config.max_batch_size).unwrap_or(u32::MAX),
        &metrics,
        &shutdown.watcher(),
    )
    .await;

    health.stop().await;
    if finished == Finished::Unhealthy {
        return ExitCode::FAILURE;
    }
    tracing::info!("LIMS WRRS transformer stopped");
    ExitCode::SUCCESS
}

/// Publishes each message once for every rule it satisfies
/// (`spec/09-transformers.md` §10.5).
///
/// One message at a time, so each is settled before the next is published.
struct Classify<'a, E> {
    /// Where the results go.
    egress: &'a E,
    /// The session they are sent under.
    egress_session_id: Option<&'a str>,
    /// The `MappingType` value of each rule.
    types: &'a MappingTypes,
    /// Events.
    events: &'a EventLogger,
}

impl<E: MessageSink> Handler for Classify<'_, E> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let Some(message) = batch.first() else {
            return Decision::all(0, Settlement::Abandon);
        };
        let disposition = process_one(
            message,
            self.egress,
            self.egress_session_id,
            self.types,
            self.events,
        )
        .await;
        Decision::one(disposition.into())
    }
}

/// How the shared loop settles what the processor decided.
impl From<Disposition> for Settlement {
    fn from(disposition: Disposition) -> Self {
        match disposition {
            Disposition::Complete => Self::Complete,
            Disposition::Abandon => Self::Abandon,
            Disposition::DeadLetter {
                reason,
                description,
            } => Self::DeadLetter {
                reason,
                description,
            },
        }
    }
}
