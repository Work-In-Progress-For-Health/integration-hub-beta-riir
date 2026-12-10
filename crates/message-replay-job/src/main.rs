//! The `message-replay-job` binary.
//!
//! Implements `spec/13-message-replay.md` §1 and §7.
//!
//! A job: it runs to completion and exits 0 or 1. No health check, no
//! signal handling, no backoff — a job that cannot do its work should stop
//! and let an operator look at it.
//!
//! The loop here is §1.3's fetch, send, mark; the per-step retry rules
//! (§5) and statements (§3, §6) are in the library, so this file is only
//! configuration, connections and the order of the three steps.

// Startup and the send call `azservicebus` through `ihb-bus`, whose futures
// are ~32 KB. `ihb_bus::live` records why that is allowed rather than boxed
// away.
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
use ihb_config::Reader;
use ihb_sql::{SqlConfig, SqlConnection};
use message_replay_job::job::{fetch, log_page, mark, mark_failed, send};
use message_replay_job::sql::Status;
use uuid::Uuid;

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("message-replay-job: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(run())
}

/// This job's configuration (`spec/02-configuration.md` §7.2).
#[derive(Debug)]
struct Config {
    /// `REPLAY_BATCH_ID` — the one batch this execution replays (§1.2).
    batch_id: Uuid,
    /// `REPLAY_BATCH_SIZE` — rows per page (default 100). `i32` because it
    /// is bound as the `TOP (@P1)` parameter, which TDS types as `int`.
    /// Read by [`replay_batch_size`], which rejects `0`
    /// (`spec/02-configuration.md` §7.2): a `0` would fetch nothing and the
    /// job would report success having replayed nothing.
    batch_size: i32,
    /// `PRIORITY_QUEUE_NAME` — where replayed messages go.
    priority_queue_name: String,
    /// Resolved Service Bus endpoint (connection string or namespace).
    endpoint: Endpoint,
    /// The database settings of `spec/12-message-store.md` §5.
    sql: SqlConfig,
}

/// `REPLAY_BATCH_SIZE`: positive `i32`, or a startup failure; blank is the default.
///
/// `spec/02-configuration.md` §7.2. The Python rejects zero too
/// (`app_config.py`, `_read_replay_batch_size`): a zero-row page would
/// fetch nothing and exit 0 as "complete", which is the worst possible
/// answer for a replay. Out-of-range values (`> i32::MAX`) are refused
/// rather than clamped (`spec/02-configuration.md` §1.6, `AGENTS.md`).
fn replay_batch_size(reader: &mut Reader) -> i32 {
    reader
        .optional_positive_integer::<i32>("REPLAY_BATCH_SIZE")
        .unwrap_or(100_i32)
}

/// Read everything, reporting every problem at once
/// (`spec/02-configuration.md` §1.4).
///
/// # Errors
///
/// Every unusable variable, together; a `REPLAY_BATCH_ID` that is not a
/// UUID is among them (§7.2 of that spec).
fn config() -> Result<Config, ihb_config::ConfigErrors> {
    config_from(Reader::from_env())
}

/// Parse configuration from an explicit [`Reader`], accumulated for §1.4.
fn config_from(mut reader: Reader) -> Result<Config, ihb_config::ConfigErrors> {
    // §7.2 — a value that is not a UUID is a startup failure. A job pointed
    // at a batch that cannot exist would report "nothing to replay" and
    // exit 0, which is the worst possible answer.
    let batch_id = reader.required_uuid("REPLAY_BATCH_ID");
    let priority_queue_name = reader.required_string("PRIORITY_QUEUE_NAME");
    let batch_size = replay_batch_size(&mut reader);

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
    reader.finish()?;

    // Unreachable None: `Err` above recorded a conflict on `reader`, so `finish()` exited early.
    let endpoint = resolved_endpoint.unwrap_or_else(|| Endpoint::Namespace(String::new()));

    Ok(Config {
        batch_id,
        batch_size,
        priority_queue_name,
        endpoint,
        sql,
    })
}

/// Everything after the runtime exists.
///
/// The exit code is the job's whole result to the scheduler: `SUCCESS` only
/// when a fetch returned no rows, which is how the loop knows every page of
/// the batch was sent and marked `Loaded`. Any other exit leaves unmarked
/// rows `Pending` or `Failed`, and re-running the job is the recovery
/// (`spec/13-message-replay.md` §2.2).
async fn run() -> ExitCode {
    let config = match config() {
        Ok(config) => config,
        Err(errors) => {
            eprintln!("message-replay-job: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    // The outcome is not inspected here: this is a batch job, and
    // `spec/04-observability.md` §6.2 makes a telemetry failure non-fatal,
    // so there is nothing to branch on.
    let _telemetry = ihb_telemetry::otel::configure(
        &ihb_telemetry::otel::Config::from_env_standalone("message_replay_job", "INFO"),
    );

    // `spec/18-deployment.md` §4.3 — a configured CA bundle that cannot be
    // used stops the service here, rather than becoming a TLS failure in
    // whichever component happens to need it first.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    tracing::info!(
        batch_id = %config.batch_id,
        batch_size = config.batch_size,
        queue = %config.priority_queue_name,
        server = %config.sql.server,
        "message-replay-job starting"
    );

    let bus = match LiveBus::connect(&config.endpoint).await {
        Ok(bus) => bus,
        Err(error) => {
            tracing::error!(%error, "could not reach Service Bus");
            return ExitCode::FAILURE;
        }
    };

    let outcome = run_with_bus(&bus, &config).await;
    if let Err(error) = bus.close().await {
        tracing::warn!(%error, "Service Bus client did not close cleanly");
    }
    outcome
}

/// Execute the fetch-send-mark loop against `bus` so callers close `bus` on every exit.
async fn run_with_bus(bus: &LiveBus, config: &Config) -> ExitCode {
    let sink = match bus.sender(&config.priority_queue_name).await {
        Ok(sender) => sender,
        Err(error) => {
            tracing::error!(%error, queue = %config.priority_queue_name, "could not open the sender");
            return ExitCode::FAILURE;
        }
    };

    let mut sql = SqlConnection::new(config.sql.clone());
    let mut page_number = 0_usize;

    // §1.3 — fetch, send, mark, repeat, until a fetch returns nothing.
    loop {
        let Some(next_page) = page_number.checked_add(1) else {
            tracing::error!("the replay job's page counter is exhausted");
            return ExitCode::FAILURE;
        };
        page_number = next_page;

        let page = match fetch(&mut sql, config.batch_id, config.batch_size).await {
            Ok(page) => page,
            Err(error) => {
                tracing::error!(%error, "the replay job could not fetch");
                return ExitCode::FAILURE;
            }
        };

        if page.is_empty() {
            // §7.2's completion lines.
            tracing::info!("No more pending records found. Job complete.");
            tracing::info!("Message replay job finished successfully");
            return ExitCode::SUCCESS;
        }

        log_page(page_number, config.batch_id, &page);

        if let Err(error) = send(&sink, &page).await {
            tracing::error!(%error, "the replay job could not send a page");
            // §5.2.1 and §5.2.2 — mark the page `Failed` so a re-run picks
            // it up (§2.2), and do not let a failure doing so mask this
            // error.
            mark_failed(&mut sql, &page).await;
            return ExitCode::FAILURE;
        }

        match mark(&mut sql, &page, Status::Loaded).await {
            Ok(count) => {
                tracing::info!("Batch {page_number}: {count} records marked as Loaded");
            }
            Err(error) => {
                tracing::error!(%error, "the replay job could not mark a page");
                return ExitCode::FAILURE;
            }
        }
    }
}

#[cfg(test)]
// Tests may unwrap: a panic is the failure report.
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn minimal_pairs() -> Vec<(&'static str, &'static str)> {
        vec![
            ("REPLAY_BATCH_ID", "550e8400-e29b-41d4-a716-446655440000"),
            ("PRIORITY_QUEUE_NAME", "local-inthub-priority-messagequeue"),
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
    fn a_blank_batch_size_is_the_default_of_one_hundred() {
        // spec/02-configuration.md §7.2 — blank means the default.
        for pairs in [vec![], vec![("REPLAY_BATCH_SIZE", "  ")]] {
            let mut reader = Reader::from_pairs(pairs);
            assert_eq!(replay_batch_size(&mut reader), 100);
            reader.finish().unwrap();
        }
    }

    #[test]
    fn a_batch_size_of_zero_is_a_startup_failure() {
        // spec/02-configuration.md §7.2 — "must be a positive integer". A
        // zero would fetch nothing and report the replay complete.
        let mut reader = Reader::from_pairs([("REPLAY_BATCH_SIZE", "0")]);
        let _ = replay_batch_size(&mut reader);
        assert!(reader.finish().is_err());
    }

    #[test]
    fn a_batch_size_above_i32_max_is_rejected_not_clamped() {
        // spec/02-configuration.md §1.6 and AGENTS.md.
        let mut pairs = minimal_pairs();
        pairs.push(("REPLAY_BATCH_SIZE", "5000000000"));
        let errors = config_from(Reader::from_pairs(pairs)).unwrap_err();
        assert!(errors.to_string().contains("REPLAY_BATCH_SIZE"), "{errors}");
    }

    #[test]
    fn a_positive_batch_size_is_used() {
        let mut reader = Reader::from_pairs([("REPLAY_BATCH_SIZE", "25")]);
        assert_eq!(replay_batch_size(&mut reader), 25);
        reader.finish().unwrap();
    }

    #[test]
    fn invalid_uuid_and_missing_fields_are_accumulated() {
        // spec/02-configuration.md §1.4, §2.1.1, §7.2.
        let errors =
            config_from(Reader::from_pairs([("REPLAY_BATCH_ID", "not-a-uuid")])).unwrap_err();
        let rendered = errors.to_string();
        assert!(rendered.contains("REPLAY_BATCH_ID"), "{rendered}");
        assert!(rendered.contains("PRIORITY_QUEUE_NAME"), "{rendered}");
        assert!(rendered.contains("SQL_SERVER"), "{rendered}");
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
