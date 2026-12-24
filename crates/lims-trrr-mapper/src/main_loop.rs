//! Assembling and running the TRRR mapper.
//!
//! Implements `spec/09-transformers.md` §11.2, over the receive loop
//! every service shares (`spec/03-message-bus.md` §5.3.3).
//!
//! Not `ihb_transformer::main_loop::run`: that runtime is one message in and
//! one out, field by field, and this service replaces the body (`§11.1`).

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
use ihb_transformer::config::{Config, Egress, Identity, Ingress};

use crate::mapping::Mapping;
use crate::processor::{Disposition, process_one};

/// The batch size when `MAX_BATCH_SIZE` is unset: upstream's `or 10`
/// (`§11.2`), not the shared runtime's 100.
pub const DEFAULT_BATCH_SIZE: usize = 10;

/// The identifiers when they are unset, which are upstream's (`§11.2`).
pub const IDENTITY: Identity = Identity {
    workflow_id: Some("lims-to-trrr"),
    microservice_id: Some("lims_trrr_mapper"),
    health_board: "SHARED",
    peer_service: "TRRR",
};

/// Check that the shared configuration has the shape `§11.2` needs.
///
/// # Errors
///
/// A message naming what is missing: this service reads a topic
/// subscription and writes a topic, never a queue, and **always into a
/// session**: the board senders' subscriptions are session-enabled and every
/// one locks this exact value, so a missing one leaves the requests stuck.
///
/// # Examples
///
/// ```
/// use ihb_transformer::config::Config;
/// use lims_trrr_mapper::main_loop::require_topics;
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
        return Err("EGRESS_TOPIC_NAME is required: TRRR requests are published to a topic".into());
    }
    if config.egress_session_id.is_none() {
        return Err(
            "EGRESS_SESSION_ID is required: the board senders' subscriptions are session-enabled"
                .into(),
        );
    }
    Ok(())
}

/// Read the configuration, connect, and run until shutdown.
///
/// The exit code is the report, because this is what `main` returns:
/// failure for an unusable configuration or an unreachable bus, success after
/// a clean shutdown. `default_service` names the service in start-up
/// messages printed before telemetry exists. `MAX_BATCH_SIZE` defaults to 10
/// here rather than the shared 100 (§11.2).
#[allow(
    clippy::too_many_lines,
    reason = "one linear start-up sequence; splitting it would scatter the ordering that §10 and spec/03 §5.1 depend on"
)]
pub async fn run(default_service: &str) -> ExitCode {
    let config = match Config::from_env_with(IDENTITY) {
        Ok(mut config) => {
            // Unset means the service default of 10, not the shared 100.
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
    let mapping = match read_mapping() {
        Ok(mapping) => mapping,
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
        session = ?config.egress_session_id,
        mapping = mapping.as_str(),
        batch = config.max_batch_size,
        export_enabled = telemetry.export_enabled,
        "LIMS TRRR mapper starting"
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
    let mut handler = Map {
        egress: &egress,
        egress_session_id: config.egress_session_id.as_deref(),
        mapping,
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
    tracing::info!("LIMS TRRR mapper stopped");
    ExitCode::SUCCESS
}

/// Maps each message to one TRRR request
/// (`spec/09-transformers.md` §11.5).
///
/// One message at a time, so each is settled before the next is published.
struct Map<'a, E> {
    /// Where the results go.
    egress: &'a E,
    /// The session they are sent under.
    egress_session_id: Option<&'a str>,
    /// Which request this deployment builds.
    mapping: Mapping,
    /// Events.
    events: &'a EventLogger,
}

impl<E: MessageSink> Handler for Map<'_, E> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let Some(message) = batch.first() else {
            return Decision::all(0, Settlement::Abandon);
        };
        let disposition = process_one(
            message,
            self.egress,
            self.egress_session_id,
            self.mapping,
            self.events,
        )
        .await;
        Decision::one(disposition.into())
    }
}

/// `TRRR_MAPPING_TYPE`: required, `NHS_ID_UPDATE` or `MERGE`.
///
/// No default: each deployment of this image is one or the other, and
/// silently picking one would publish the wrong request type (`§11.2`).
fn read_mapping() -> Result<Mapping, String> {
    parse_mapping(std::env::var("TRRR_MAPPING_TYPE").ok().as_deref())
}

/// The testable half of `read_mapping`.
///
/// # Errors
///
/// Names the variable and what it may be, never a value from a message.
///
/// # Examples
///
/// ```
/// use lims_trrr_mapper::Mapping;
/// use lims_trrr_mapper::main_loop::parse_mapping;
///
/// assert_eq!(parse_mapping(Some(" merge ")), Ok(Mapping::Merge));
/// assert!(parse_mapping(None).is_err());
/// assert!(parse_mapping(Some("SPLIT")).is_err());
/// ```
pub fn parse_mapping(raw: Option<&str>) -> Result<Mapping, String> {
    let Some(text) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Err("TRRR_MAPPING_TYPE is required: NHS_ID_UPDATE or MERGE".to_string());
    };
    Mapping::parse(text)
        .ok_or_else(|| "TRRR_MAPPING_TYPE must be NHS_ID_UPDATE or MERGE".to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(extra: &[(&'static str, &'static str)]) -> Result<Config, ihb_config::ConfigErrors> {
        let mut all = vec![
            ("WORKFLOW_ID", "lims-to-trrr"),
            ("MICROSERVICE_ID", "lims_trrr_nhsid_mapper"),
            ("HEALTH_BOARD", "SHARED"),
            ("PEER_SERVICE", "TRRR"),
            ("INGRESS_TOPIC_NAME", "lims"),
            ("INGRESS_SUBSCRIPTION_NAME", "lims-trrr-nhsid-mapper-sub"),
            ("EGRESS_TOPIC_NAME", "mapped"),
        ];
        all.extend_from_slice(extra);
        Config::from_pairs(all)
    }

    #[test]
    fn the_egress_session_is_required_because_every_board_sender_locks_it() {
        // Upstream `app_config.py`: `_read_required_env("EGRESS_SESSION_ID")`.
        let without = pairs(&[]).unwrap();
        let reason = require_topics(&without).unwrap_err();
        assert!(reason.contains("EGRESS_SESSION_ID"), "{reason}");

        let with = pairs(&[("EGRESS_SESSION_ID", "lims-trrr-mapped")]).unwrap();
        assert!(require_topics(&with).is_ok());
    }

    #[test]
    fn the_mapping_type_has_no_default_and_is_case_insensitive() {
        assert!(parse_mapping(None).is_err());
        assert!(parse_mapping(Some("  ")).is_err());
        assert_eq!(
            parse_mapping(Some("nhs_id_update")),
            Ok(Mapping::NhsIdUpdate)
        );
        assert_eq!(parse_mapping(Some("MERGE")), Ok(Mapping::Merge));
        let error = parse_mapping(Some("SPLIT")).unwrap_err();
        assert!(error.contains("NHS_ID_UPDATE or MERGE"), "{error}");
        assert!(!error.contains("SPLIT"), "no value is echoed");
    }

    #[test]
    fn the_identifiers_have_the_defaults_of_the_python() {
        // `spec/09-transformers.md` §11.2.
        let ends = [
            ("INGRESS_TOPIC_NAME", "lims"),
            ("INGRESS_SUBSCRIPTION_NAME", "sub"),
            ("EGRESS_TOPIC_NAME", "mapped"),
        ];
        let config = Config::from_pairs_with(ends, IDENTITY).unwrap();
        assert_eq!(config.workflow_id, "lims-to-trrr");
        assert_eq!(config.microservice_id, "lims_trrr_mapper");
        assert_eq!(config.health_board, "SHARED");
        assert_eq!(config.peer_service, "TRRR");
    }

    #[test]
    fn the_default_batch_is_ten() {
        assert_eq!(DEFAULT_BATCH_SIZE, 10);
    }
}
