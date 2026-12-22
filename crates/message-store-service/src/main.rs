//! The `message-store-service` binary.
//!
//! Implements `spec/12-message-store.md` §4.
//!
//! Wiring only: read configuration, then build and insert each batch the
//! shared receive loop hands over (`spec/03-message-bus.md` §5.3.3). The
//! decisions live in the library
//! ([`message_store_service::batch`] for the all-or-nothing rule,
//! [`message_store_service::record`] for the document-to-row mapping).

// Startup and the receive loop call `azservicebus` through `ihb-bus`, whose
// futures are ~32 KB. `ihb_bus::live` records why that is allowed rather
// than boxed away.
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

use ihb_bus::connection::Endpoint;
use ihb_bus::live::LiveBus;
use ihb_bus::message::Incoming;
use ihb_bus::worker::{self, Decision, Finished, Handler, Ingress, LiveSource, Settlement};
use ihb_config::Reader;
use ihb_runtime::shutdown::Shutdown;
use ihb_sql::{SqlConfig, SqlConnection};
use ihb_telemetry::events::EventLogger;
use message_store_service::batch::{
    BatchOutcome, WORKFLOW_ID, build_all, report_failure, stored_at_now,
};
use message_store_service::insert::insert_all;

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("message-store-service: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(run())
}

/// This service's configuration (`spec/02-configuration.md` §7.1).
///
/// Built once by [`config`] before any socket is bound, so a bad value
/// fails the container at start rather than on the first batch.
#[derive(Debug)]
struct Config {
    /// `INGRESS_QUEUE_NAME` — the message-store queue.
    ingress_queue_name: String,
    /// `MAX_BATCH_SIZE` — messages per receive and so per transaction.
    /// Positive integer, defaulting to `100` to stay under §5.6's limit.
    max_batch_size: u32,
    /// `MICROSERVICE_ID`.
    microservice_id: String,
    /// `HEALTH_BOARD`, a metric dimension.
    health_board: String,
    /// `PEER_SERVICE`, a metric dimension.
    peer_service: String,
    /// Where the health check binds.
    health_check: std::net::SocketAddr,
    /// Resolved Service Bus endpoint (connection string or namespace).
    endpoint: Endpoint,
    /// `HL7_LOG_REDACTION_ENABLED`.
    redaction_enabled: bool,
    /// The database settings of §5.
    sql: SqlConfig,
}

/// Read everything, reporting every problem at once
/// (`spec/02-configuration.md` §1.4).
///
/// # Errors
///
/// Every unusable variable, together, so one deployment attempt surfaces
/// all of them. An unparseable `HEALTH_CHECK_HOST` is not one of them: it
/// falls back to loopback rather than failing.
fn config() -> Result<Config, ihb_config::ConfigErrors> {
    config_from(Reader::from_env())
}

/// Parse configuration from an explicit [`Reader`], accumulated for §1.4.
fn config_from(mut reader: Reader) -> Result<Config, ihb_config::ConfigErrors> {
    let ingress_queue_name = reader.required_string("INGRESS_QUEUE_NAME");
    let microservice_id = reader.string_or("MICROSERVICE_ID", "message_store_service");
    let health_board = reader.string_or("HEALTH_BOARD", "UNKNOWN");
    let peer_service = reader.string_or("PEER_SERVICE", "SQL");
    let max_batch_size = reader
        .optional_positive_integer::<u32>("MAX_BATCH_SIZE")
        .unwrap_or(100);

    let health_host = reader.string_or("HEALTH_CHECK_HOST", ihb_health::DEFAULT_HOST);
    let health_port: Option<u16> = reader.optional_positive_integer("HEALTH_CHECK_PORT");

    let connection_string = reader.optional_secret("SERVICE_BUS_CONNECTION_STRING");
    let namespace = reader.optional_string("SERVICE_BUS_NAMESPACE");
    let resolved_endpoint = match Endpoint::from_config(
        connection_string.as_ref().map(ihb_config::Secret::expose),
        namespace.as_deref(),
    ) {
        Ok(endpoint) => Some(endpoint),
        Err(error) => {
            reader.conflict(error.to_string());
            None
        }
    };

    let sql = SqlConfig::read(&mut reader)?;
    let redaction_enabled = reader.lenient_bool_or("HL7_LOG_REDACTION_ENABLED", true);

    reader.finish()?;

    // Unreachable None: `Err` above recorded a conflict on `reader`, so `finish()` exited early.
    let endpoint = resolved_endpoint.unwrap_or_else(|| Endpoint::Namespace(String::new()));

    Ok(Config {
        ingress_queue_name,
        max_batch_size,
        microservice_id,
        health_board,
        peer_service,
        health_check: std::net::SocketAddr::new(
            health_host
                .parse()
                .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            health_port.unwrap_or(ihb_health::DEFAULT_PORT),
        ),
        endpoint,
        redaction_enabled,
        sql,
    })
}

/// Everything after the runtime exists.
///
/// Returns failure for anything that stops the service starting; once the
/// loop is running, errors are logged and the loop continues, because a
/// message store that exits on a transient broker or database fault turns
/// that fault into a backlog.
// One straight-line start-up and receive loop; splitting it would only move
// the locals into a struct.
#[allow(clippy::too_many_lines)]
async fn run() -> ExitCode {
    let config = match config() {
        Ok(config) => config,
        Err(errors) => {
            eprintln!("message-store-service: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        &config.microservice_id,
        "INFO",
    ));

    // `spec/18-deployment.md` §4.3 — a configured CA bundle that cannot be
    // used stops the service here, rather than becoming a TLS failure in
    // whichever component happens to need it first.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    tracing::info!(
        queue = %config.ingress_queue_name,
        batch = config.max_batch_size,
        server = %config.sql.server,
        database = %config.sql.database,
        auth = config.sql.auth.describe(),
        export_enabled = telemetry.export_enabled,
        "message-store-service starting"
    );

    let Ok(bus) = LiveBus::connect(&config.endpoint)
        .await
        .inspect_err(|error| tracing::error!(%error, "could not reach Service Bus"))
    else {
        return ExitCode::FAILURE;
    };

    let address = config.health_check;
    let health =
        match ihb_health::HealthCheck::start(&address.ip().to_string(), address.port()).await {
            Ok(check) => check,
            Err(error) => {
                tracing::error!(%error, %address, "could not start the health check");
                if let Err(close_err) = bus.close().await {
                    tracing::warn!(%close_err, "Service Bus client did not close cleanly");
                }
                return ExitCode::FAILURE;
            }
        };

    let shutdown = Shutdown::new();
    shutdown.listen_for_signals();

    // §4.4 — the literal workflow id, not an environment variable.
    let events = EventLogger::new(WORKFLOW_ID, &config.microservice_id)
        .with_redaction(config.redaction_enabled);
    let metrics = ihb_telemetry::metrics::Metrics::new(
        WORKFLOW_ID,
        &config.microservice_id,
        &config.health_board,
        &config.peer_service,
    );

    let mut store = Store {
        // §5.1 — lazily opened, so a database that is briefly unreachable does
        // not stop this service starting and reporting healthy.
        sql: SqlConnection::new(config.sql),
        events,
        metrics: &metrics,
    };
    // `spec/01-architecture.md` §2.3.3 — the message-store queue is **not**
    // session-enabled, so this is a plain receiver rather than a session one.
    let source = LiveSource::new(&bus, Ingress::queue(config.ingress_queue_name));
    let finished = worker::run(
        &source,
        &mut store,
        config.max_batch_size,
        &metrics,
        &shutdown.watcher(),
    )
    .await;

    if let Err(error) = bus.close().await {
        tracing::warn!(%error, "Service Bus client did not close cleanly");
    }
    health.stop().await;

    if finished == Finished::Unhealthy {
        return ExitCode::FAILURE;
    }
    tracing::info!("message-store-service stopped");
    ExitCode::SUCCESS
}

/// Stores each batch in one transaction (`spec/12-message-store.md` §4.1).
struct Store<'a> {
    /// The database.
    sql: SqlConnection,
    /// Events.
    events: EventLogger,
    /// Counters.
    metrics: &'a ihb_telemetry::metrics::Metrics,
}

impl Handler for Store<'_> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        for _ in batch {
            self.metrics.message_received();
        }
        // §4.1 and §4.2 — all or nothing, for the whole batch. Abandoning
        // makes the broker redeliver it, counting toward `MaxDeliveryCount`
        // (§4.3).
        match process(&mut self.sql, &self.events, batch).await {
            BatchOutcome::Committed { count } => {
                for _ in 0..count {
                    self.metrics.message_sent();
                }
                Decision::all(batch.len(), Settlement::Complete)
            }
            BatchOutcome::Abandoned { .. } => Decision::all(batch.len(), Settlement::Abandon),
        }
    }
}

/// Build, insert and commit one batch.
///
/// Never returns an error: both failure paths (a record that will not
/// build, a transaction that will not commit) become
/// [`BatchOutcome::Abandoned`] via `report_failure`, which logs the reason
/// without any payload (§4.2.1). The transaction closure rolls back on
/// `Err`, so an abandoned batch cannot be half-stored and then re-inserted
/// on redelivery (`spec/12-message-store.md` §5.3).
async fn process(
    sql: &mut SqlConnection,
    events: &EventLogger,
    batch: &[Incoming],
) -> BatchOutcome {
    let records = match build_all(batch) {
        Ok(records) => records,
        Err(reason) => return report_failure(events, batch.len(), &reason),
    };

    // §2.2 — one timestamp for the whole batch.
    let stored_at = stored_at_now();
    let count = records.len();

    let inserted = sql
        .transaction(async |client| insert_all(client, &records, stored_at).await)
        .await;

    match inserted {
        Ok(()) => {
            tracing::info!(count, "stored a batch");
            BatchOutcome::Committed { count }
        }
        Err(error) => report_failure(events, batch.len(), &error.to_string()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn minimal_pairs() -> Vec<(&'static str, &'static str)> {
        vec![
            ("INGRESS_QUEUE_NAME", "local-inthub-messagestore"),
            (
                "SERVICE_BUS_CONNECTION_STRING",
                "Endpoint=sb://localhost;SharedAccessKeyName=k;SharedAccessKey=SECRET_SB_NEEDLE;UseDevelopmentEmulator=true",
            ),
            ("SQL_SERVER", "127.0.0.1"),
            ("SQL_DATABASE", "IntegrationHub"),
            ("SQL_USERNAME", "sa"),
            ("MSSQL_SA_PASSWORD", "SECRET_SQL_NEEDLE"),
        ]
    }

    #[test]
    fn minimal_config_applies_defaults_and_blanks() {
        // spec/02-configuration.md §1.1, §7.1.
        let mut pairs = minimal_pairs();
        pairs.push(("MAX_BATCH_SIZE", "  "));
        pairs.push(("MICROSERVICE_ID", "\t"));
        pairs.push(("HEALTH_BOARD", ""));
        let cfg = config_from(Reader::from_pairs(pairs)).unwrap();
        assert_eq!(cfg.max_batch_size, 100);
        assert_eq!(cfg.microservice_id, "message_store_service");
        assert_eq!(cfg.health_board, "UNKNOWN");
        assert_eq!(cfg.peer_service, "SQL");
    }

    #[test]
    fn zero_or_overflowing_max_batch_size_is_rejected() {
        // spec/02-configuration.md §1.6, §7.1.
        for bad in ["0", "5000000000"] {
            let mut pairs = minimal_pairs();
            pairs.push(("MAX_BATCH_SIZE", bad));
            let errors = config_from(Reader::from_pairs(pairs)).unwrap_err();
            assert!(errors.to_string().contains("MAX_BATCH_SIZE"), "{errors}");
        }
    }

    #[test]
    fn missing_variables_including_service_bus_are_accumulated() {
        // spec/02-configuration.md §1.4, §2.1.1.
        let errors = config_from(Reader::from_pairs(Vec::<(&str, &str)>::new())).unwrap_err();
        let rendered = errors.to_string();
        assert!(rendered.contains("INGRESS_QUEUE_NAME"), "{rendered}");
        assert!(rendered.contains("SQL_SERVER"), "{rendered}");
        assert!(rendered.contains("SQL_DATABASE"), "{rendered}");
        assert!(rendered.contains("Service Bus"), "{rendered}");
    }

    #[test]
    fn debug_output_redacts_secrets() {
        // spec/02-configuration.md §10.4.
        let cfg = config_from(Reader::from_pairs(minimal_pairs())).unwrap();
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("SECRET_SB_NEEDLE"), "{debug}");
        assert!(!debug.contains("SECRET_SQL_NEEDLE"), "{debug}");
    }
}
