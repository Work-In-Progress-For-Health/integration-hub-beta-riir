//! Assembling and running a transformer service.
//!
//! Implements `spec/09-transformers.md` §1.1 and §1.2.
//!
//! Every transformer's binary is the same eight lines around a different
//! [`crate::Transformer`]; this is those eight lines.

// Startup calls `azservicebus`, whose futures are about 32 KB. `ihb_bus::live`
// records why that is allowed rather than boxed away; here they are all
// one-per-process or one-per-batch, so even the allocation argument does
// not arise.
#![allow(clippy::large_futures)]

use std::process::ExitCode;

use ihb_bus::connection::Endpoint;
use ihb_bus::live::LiveBus;
use ihb_bus::message::Incoming;
use ihb_bus::sink::MessageSink;
use ihb_bus::worker::{self, Decision, Finished, Handler, LiveSource, Settlement};
use ihb_runtime::shutdown::Shutdown;

use crate::config::Config;
use crate::runtime::Runtime;
use crate::{Outcome, PayloadTransformer};

/// Read the configuration, connect, and run until shutdown.
///
/// # Errors
///
/// Never returns an error type; the exit code is the report, because this
/// is what `main` returns.
pub async fn run<T: PayloadTransformer + 'static>(
    transformer: T,
    default_service: &str,
) -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(errors) => {
            // Printed rather than logged: telemetry is not up yet, and a
            // configuration failure has to be visible whatever the log
            // level says.
            eprintln!("{default_service}: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    run_with_config(transformer, config, default_service).await
}

/// Connect and run until shutdown using pre-validated configuration
/// (`spec/02-configuration.md` §1.4).
pub async fn run_with_config<T: PayloadTransformer + 'static>(
    transformer: T,
    config: Config,
    default_service: &str,
) -> ExitCode {
    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        default_service,
        "ERROR",
    ));

    // `spec/18-deployment.md` §4.3 — a configured CA bundle that cannot be
    // used stops the service here, rather than becoming a TLS failure in
    // whichever component happens to need it first.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    tracing::info!(
        transformer = transformer.name(),
        ingress = %config.ingress.entity(),
        egress = %config.egress.entity(),
        batch = config.max_batch_size,
        export_enabled = telemetry.export_enabled,
        "transformer starting"
    );

    let Some(bus) = connect(&config).await else {
        return ExitCode::FAILURE;
    };

    // `sender` opens a queue or a topic alike, by name. Before the receiver, so
    // a bad egress name is reported before any ingress session lock is taken.
    let Ok(egress) = bus
        .sender(config.egress.entity())
        .await
        .inspect_err(|error| {
            tracing::error!(%error, entity = %config.egress.entity(), "could not open the egress sender");
        })
    else {
        return ExitCode::FAILURE;
    };

    let address = config.health_check;
    let health =
        match ihb_health::HealthCheck::start(&address.ip().to_string(), address.port()).await {
            Ok(check) => check,
            Err(error) => {
                tracing::error!(%error, %address, "could not start the health check");
                return ExitCode::FAILURE;
            }
        };

    let shutdown = Shutdown::new();
    shutdown.listen_for_signals();

    let source = LiveSource::new(&bus, config.receives_from());
    let limit = u32::try_from(config.max_batch_size).unwrap_or(u32::MAX);
    let mut runtime = Runtime::new(config, transformer, egress);
    let metrics = runtime.metrics.clone();

    let finished = worker::run(&source, &mut runtime, limit, &metrics, &shutdown.watcher()).await;

    health.stop().await;
    if finished == Finished::Unhealthy {
        return ExitCode::FAILURE;
    }
    tracing::info!("transformer stopped");
    ExitCode::SUCCESS
}

/// One message at a time, so each is settled before the next is transformed.
impl<T: PayloadTransformer, E: MessageSink> Handler for Runtime<T, E> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let Some(message) = batch.first() else {
            return Decision::all(0, Settlement::Abandon);
        };
        // `spec/09-transformers.md` §1.7 — a failure abandons the message and
        // everything behind it.
        Decision::one(match self.process(message).await {
            Outcome::Handled => Settlement::Complete,
            Outcome::NotHandled { .. } => Settlement::Abandon,
            // §1.6a — nothing behind it has to wait for it.
            Outcome::DeadLetter {
                reason,
                description,
            } => Settlement::DeadLetter {
                reason,
                description,
            },
        })
    }
}

/// Connect to Service Bus. `None` means the cause was already logged
/// (the connection string is a `Secret` and never appears in it).
async fn connect(config: &Config) -> Option<LiveBus> {
    let endpoint = Endpoint::from_config(
        config
            .connection_string
            .as_ref()
            .map(ihb_config::Secret::expose),
        config.namespace.as_deref(),
    )
    .inspect_err(|error| tracing::error!(%error, "Service Bus is not configured"))
    .ok()?;

    LiveBus::connect(&endpoint)
        .await
        .inspect_err(|error| tracing::error!(%error, "could not reach Service Bus"))
        .ok()
}
