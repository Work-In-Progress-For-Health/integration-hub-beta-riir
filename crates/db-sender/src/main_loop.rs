//! Assembling and running the database sender.
//!
//! Implements `spec/10-senders.md` §7.1 and §7.6, over the receive loop every
//! service shares (`spec/03-message-bus.md` §5.3.3).
//!
//! Not `ihb_sender::main_loop::run`: that is the §2 pipeline (throttle,
//! message store, acknowledgement) and this service has none of it (`§7.1`).

// Startup calls `azservicebus`, whose futures are ~32 KB. `ihb_bus::live`
// records why that is allowed rather than boxed away.
#![allow(clippy::large_futures)]

use std::process::ExitCode;

use ihb_bus::connection::Endpoint;
use ihb_bus::live::LiveBus;
use ihb_bus::message::Incoming;
use ihb_bus::worker::{self, Decision, Finished, Handler, Ingress, LiveSource, Settlement};
use ihb_runtime::shutdown::Shutdown;
use ihb_telemetry::events::EventLogger;
use ihb_telemetry::metrics::Metrics;

use crate::config::{AppConfig, ProcedureType};
use crate::db::{ProcedureRunner, SqlRunner};
use crate::processor::{Disposition, process_one};

/// Read the configuration, connect, and run until shutdown.
///
/// `default_procedure` is the procedure when `DB_PROCEDURE_TYPE` is absent
/// (`§7.10.0`). The exit code is the report, because this is what `main`
/// returns.
#[allow(
    clippy::too_many_lines,
    reason = "one linear start-up sequence; splitting it would scatter the ordering that spec/03 §5.1 depends on"
)]
pub async fn run(default_service: &str, default_procedure: ProcedureType) -> ExitCode {
    let config = match AppConfig::from_env(default_procedure) {
        Ok(config) => config,
        Err(errors) => {
            // Printed rather than logged: telemetry is not up yet.
            eprintln!("{default_service}: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        &config.microservice_id,
        // INFO, unlike the transformers' ERROR: upstream `db_sender` logs
        // at INFO by default.
        "INFO",
    ));

    // `spec/18-deployment.md` §4.3.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    tracing::info!(
        subscription = %format!("{}/{}", config.ingress_topic, config.ingress_subscription),
        database = %config.db.database,
        procedure = %config.db.stored_procedure,
        batch = config.max_batch_size,
        export_enabled = telemetry.export_enabled,
        "{default_service} starting"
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
    let source = LiveSource::new(
        &bus,
        // Upstream passes `INGRESS_SESSION_ID`, possibly `None`.
        Ingress::subscription(&config.ingress_topic, &config.ingress_subscription)
            .with_session(config.ingress_session_id.as_deref()),
    );
    let mut execute = Execute {
        runner: SqlRunner::new(config.db.clone()),
        config: &config,
        events: &events,
        metrics: &metrics,
    };
    let finished = worker::run(
        &source,
        &mut execute,
        u32::try_from(config.max_batch_size).unwrap_or(u32::MAX),
        &metrics,
        &shutdown.watcher(),
    )
    .await;

    health.stop().await;
    if finished == Finished::Unhealthy {
        return ExitCode::FAILURE;
    }
    tracing::info!("db-sender stopped");
    ExitCode::SUCCESS
}

/// Runs the configured procedure for each message
/// (`spec/10-senders.md` §7.2).
///
/// One message at a time, so each is settled before the next procedure runs. A
/// message whose procedure committed and whose completion then failed comes
/// back and runs again: the safe direction, and why upstream's WRRS procedure
/// is the place to deduplicate, not this loop.
struct Execute<'a, R> {
    /// The database.
    runner: R,
    /// This deployment.
    config: &'a AppConfig,
    /// Events.
    events: &'a EventLogger,
    /// Counters.
    metrics: &'a Metrics,
}

impl<R: ProcedureRunner> Handler for Execute<'_, R> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let Some(message) = batch.first() else {
            return Decision::all(0, Settlement::Abandon);
        };
        self.metrics.message_received();
        let disposition = process_one(
            message,
            &mut self.runner,
            self.config,
            self.events,
            self.metrics,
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
