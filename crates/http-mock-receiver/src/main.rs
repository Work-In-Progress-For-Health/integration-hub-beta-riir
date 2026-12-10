//! The `http-mock-receiver` binary.
//!
//! Implements `spec/11-mock-receivers.md` §3.
//!
//! A stand-in for a downstream SOAP system: it answers anything vaguely
//! SOAP-shaped, forwards the payload if a queue is configured, and answers
//! a SOAP fault to anything containing the word `fail` (§1.1). Unlike
//! `hl7-mock-receiver` there is no `reject` trigger: SOAP has no
//! reject/error distinction to drive.

#![allow(clippy::large_futures)]
// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): see `lib.rs`.
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::integer_division,
        clippy::unreachable,
        clippy::float_arithmetic,
        clippy::float_cmp,
        clippy::lossy_float_literal
    )
)]

use std::process::ExitCode;
use std::sync::Arc;

use http_mock_receiver::config::Config;
use http_mock_receiver::server::{Receiver, serve};
use ihb_bus::connection::Endpoint;
use ihb_bus::live::{LiveBus, LiveSender};
use ihb_runtime::shutdown::Shutdown;

fn main() -> ExitCode {
    ihb_fields::timestamp::capture_local_offset();

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("http-mock-receiver: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(run())
}

/// Everything after the runtime exists.
async fn run() -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(errors) => {
            eprintln!("http-mock-receiver: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        "http-mock-receiver",
        "INFO",
    ));

    // `spec/18-deployment.md` §4.3 — a configured CA bundle that cannot be
    // used stops the service here, rather than becoming a TLS failure in
    // whichever component happens to need it first.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }

    let listen = config.listen;
    tracing::info!(
        %listen,
        queue = ?config.egress_queue_name,
        export_enabled = telemetry.export_enabled,
        "http-mock-receiver starting"
    );

    // §3.9 — forwarding is optional; absent means log-only, which is how
    // this runs on a laptop.
    let sink: Option<LiveSender> = match config.egress_queue_name.as_deref() {
        None => {
            tracing::info!("no EGRESS_QUEUE_NAME; payloads will be acknowledged and logged");
            None
        }
        Some(queue) => match connect(&config, queue).await {
            Ok(sender) => Some(sender),
            Err(code) => return code,
        },
    };

    let shutdown = Shutdown::new();
    shutdown.listen_for_signals();

    let receiver = Arc::new(Receiver {
        sink,
        session_id: config.egress_session_id,
        fhir: http_mock_receiver::fhir::FhirMock::new(),
    });

    match serve(listen, receiver, shutdown.watcher()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, %listen, "the listener failed");
            ExitCode::FAILURE
        }
    }
}

/// Open the egress sender, or say why not.
async fn connect(config: &Config, queue: &str) -> Result<LiveSender, ExitCode> {
    let endpoint = Endpoint::from_config(
        config
            .connection_string
            .as_ref()
            .map(ihb_config::Secret::expose),
        config.namespace.as_deref(),
    )
    .map_err(|error| {
        tracing::error!(%error, "Service Bus is not configured");
        ExitCode::FAILURE
    })?;

    let bus = LiveBus::connect(&endpoint).await.map_err(|error| {
        tracing::error!(%error, "could not reach Service Bus");
        ExitCode::FAILURE
    })?;

    bus.sender(queue).await.map_err(|error| {
        tracing::error!(%error, queue, "could not open the sender");
        ExitCode::FAILURE
    })
}
