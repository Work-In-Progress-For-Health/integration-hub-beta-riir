//! Assembling and running the FHIR sender.
//!
//! Implements `spec/10-senders.md` §8.1 and §8.7, over the receive loop every
//! service shares (`spec/03-message-bus.md` §5.3.3).
//!
//! Not `ihb_sender::main_loop::run`: that is the §2 pipeline (throttle,
//! message store, acknowledgement) and this service has none of it (`§8.1`).
//! The session lock matters more here than anywhere: one status poll can
//! outlast the queue's lock duration, and only a renewed session survives it.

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

use crate::client::{FhirClient, TokioClock};
use crate::config::AppConfig;
use crate::http::HyperTransport;
use crate::processor::{Disposition, process_one};

/// The client this service runs.
type Client = FhirClient<HyperTransport, TokioClock>;

/// Read the configuration, connect, and run until shutdown.
///
/// The exit code is the report, because this is what `main` returns.
#[allow(
    clippy::too_many_lines,
    reason = "one linear start-up sequence; splitting it would scatter the ordering that spec/03 §5.1 depends on"
)]
pub async fn run(default_service: &str) -> ExitCode {
    let config = match AppConfig::from_env() {
        Ok(config) => config,
        Err(errors) => {
            // Printed rather than logged: telemetry is not up yet.
            eprintln!("{default_service}: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        &config.microservice_id,
        // ERROR, as upstream `fhir_sender` does: `LOG_LEVEL` defaults to
        // `ERROR` there, and the local env file turns it up.
        "ERROR",
    ));

    // `spec/18-deployment.md` §4.3.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    tracing::info!(
        queue = %config.ingress_queue,
        endpoint = %config.endpoint_url.split('?').next().unwrap_or(""),
        auth = %match config.auth {
            crate::config::AuthConfig::ApiKey(_) => "api_key",
            crate::config::AuthConfig::OAuth2 { .. } => "oauth2",
        },
        batch = config.max_batch_size,
        export_enabled = telemetry.export_enabled,
        "fhir-sender starting"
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
    let events = EventLogger::new(&config.workflow_id, &config.microservice_id);
    let metrics = Metrics::new(
        &config.workflow_id,
        &config.microservice_id,
        &config.health_board,
        &config.peer_service,
    );
    let client = match build_client(&config) {
        Ok(client) => client,
        Err(error) => {
            tracing::error!(%error, "could not build the FHIR client");
            health.stop().await;
            return ExitCode::FAILURE;
        }
    };

    // A session is required, for the lock renewal that a long status poll
    // depends on.
    let source = LiveSource::new(
        &bus,
        Ingress::queue(&config.ingress_queue).with_session(Some(&config.ingress_session_id)),
    );
    let mut submit = Submit {
        client,
        events: &events,
        metrics: &metrics,
    };
    let finished = worker::run(
        &source,
        &mut submit,
        u32::try_from(config.max_batch_size).unwrap_or(u32::MAX),
        &metrics,
        &shutdown.watcher(),
    )
    .await;

    health.stop().await;
    if finished == Finished::Unhealthy {
        return ExitCode::FAILURE;
    }
    tracing::info!("fhir-sender stopped");
    ExitCode::SUCCESS
}

/// Submits each message (`spec/10-senders.md` §8.2).
///
/// One message at a time, so each is settled before the next is submitted. A
/// bundle that was accepted and whose completion then failed is submitted
/// again; the IG defines no idempotency mechanism (`spec/10-senders.md` §8.8).
struct Submit<'a> {
    /// The endpoint.
    client: Client,
    /// Events.
    events: &'a EventLogger,
    /// Counters.
    metrics: &'a Metrics,
}

impl Handler for Submit<'_> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let Some(message) = batch.first() else {
            return Decision::all(0, Settlement::Abandon);
        };
        self.metrics.message_received();
        Decision::one(
            process_one(message, &mut self.client, self.events, self.metrics)
                .await
                .into(),
        )
    }
}

/// The client for the configured endpoint and credentials.
fn build_client(config: &AppConfig) -> Result<Client, String> {
    let transport = HyperTransport::new().map_err(|error| error.to_string())?;
    FhirClient::new(
        &config.endpoint_url,
        config.build_auth()?,
        config.settings,
        transport,
        TokioClock::new(),
    )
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
