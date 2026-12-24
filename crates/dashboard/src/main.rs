//! The `dashboard` binary.
//!
//! Implements `spec/15-dashboard.md`.
//!
//! The operations dashboard: flow health, queue depths, exceptions, message
//! throughput, and three alarm rules with e-mail escalation.
//!
//! # It starts with nothing configured
//!
//! §1.2. There is no Azure configuration this binary requires, and no page
//! that fails without it. That is what makes it developable on a laptop —
//! `cargo run -p dashboard` and the whole thing is there, reporting
//! everything as unknown.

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

use dashboard::alarm::cosmos_store::{CosmosStore, Credential};
use dashboard::alarm::evaluator;
use dashboard::alarm::notify::AlarmMail;
use dashboard::azure::http::HttpsClient;
use dashboard::azure::live::LiveObservatory;
use dashboard::azure::token::TokenSource;
use dashboard::config::{Config, CosmosMode};
use dashboard::web::{AppState, router};
use ihb_runtime::shutdown::Shutdown;

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("dashboard: could not start the async runtime: {error}");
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
            // Printed rather than logged: telemetry is not up yet, and a
            // configuration failure has to be visible whatever the log
            // level says. Note what reaching here means — §1.2 makes the
            // *absence* of Azure configuration valid, so this is a value
            // that is present and wrong.
            eprintln!("dashboard: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = ihb_telemetry::otel::configure(
        &ihb_telemetry::otel::Config::from_env_standalone("dashboard", "INFO"),
    );

    if !config.redact {
        // §1.3 — allowed, and worth a line in the log so it is never a
        // surprise that patient data is on the screen.
        tracing::warn!(
            "DASHBOARD_REDACT_MESSAGES is off: message content will be displayed \
             unredacted (spec/15-dashboard.md §1.3)"
        );
    }

    tracing::info!(
        listen = %config.listen,
        cosmos = config.cosmos.describe(),
        auth = config.auth.describe(),
        log_analytics = config.azure.has_log_analytics(),
        service_bus = config.azure.has_service_bus(),
        cache_ttl_seconds = config.api_cache_ttl.as_secs(),
        export_enabled = telemetry.export_enabled,
        "dashboard starting"
    );

    log_what_is_not_configured(&config);

    // `spec/18-deployment.md` §4.3 — before binding a port. A service
    // that answers its health check while unable to complete a TLS
    // handshake is worse than one that refused to start, because the
    // failure then surfaces as somebody else's timeout.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }

    let listen = config.listen;
    let azure = match LiveObservatory::new(&config) {
        Ok(azure) => azure,
        Err(error) => {
            tracing::error!(%error, "could not build the HTTPS client");
            return ExitCode::FAILURE;
        }
    };
    // §10.1: the store holds alarm state, pauses, contacts, sources and
    // network test history. Until this was wired, every one of them was
    // `Disabled` in a real deployment whatever `COSMOS_ENDPOINT` said.
    match config.cosmos.clone() {
        CosmosMode::Disabled => serve(Arc::new(AppState::new(azure, config)), listen).await,
        mode => {
            let client = match HttpsClient::new() {
                Ok(client) => client,
                Err(error) => {
                    tracing::error!(%error, "could not build the HTTPS client for Cosmos");
                    return ExitCode::FAILURE;
                }
            };
            let (endpoint, credential) = match mode {
                CosmosMode::Key { endpoint, key } => (endpoint, Credential::Key(key)),
                CosmosMode::Rbac { endpoint } => (
                    endpoint,
                    Credential::Rbac(TokenSource::new(config.auth.clone(), client.clone())),
                ),
                CosmosMode::Disabled => return ExitCode::FAILURE,
            };
            let store = CosmosStore::new(
                endpoint,
                config.cosmos_database.clone(),
                config.cosmos_container.clone(),
                credential,
                client,
            );
            let may_create = matches!(config.cosmos, CosmosMode::Key { .. });
            let state = Arc::new(AppState::with_alarms(azure, store, config));
            if may_create {
                // Beside the server, not before it: an account that does not
                // answer must not keep the pages from being served (§5.6.6).
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(error) = state.alarms.create_container().await {
                        tracing::warn!(%error, "the Cosmos container could not be created");
                    }
                });
            }
            serve(state, listen).await
        }
    }
}

/// Say what this deployment cannot show or do, once, at start.
fn log_what_is_not_configured(config: &Config) {
    // §1.2's whole point: with nothing configured the dashboard still
    // serves, reporting unknown rather than zero. `LiveObservatory` is
    // built either way — it is the *configuration* that decides what it can
    // answer, not a branch here, so there is no second code path that only
    // runs in production.
    if !config.azure.has_log_analytics() && !config.azure.has_service_bus() {
        tracing::info!(
            "no Azure configuration found; every page will render with unknown values \
             (spec/15-dashboard.md §1.2)"
        );
    }
    let unmapped = config.flow_queues.unmapped();
    if config.azure.has_service_bus() && !unmapped.is_empty() {
        tracing::warn!(
            flows = ?unmapped,
            "these flows have no queue or subscription in DASHBOARD_FLOW_QUEUES, so their \
             health is unknown (spec/15-dashboard.md §3.4)"
        );
    }
    let uncontained = config.flow_queues.without_a_container();
    if config.azure.has_service_bus() && !uncontained.is_empty() {
        tracing::warn!(
            flows = ?uncontained,
            "these flows have a transformer and no container app in DASHBOARD_FLOW_CONTAINERS, \
             so they cannot read healthy (spec/15-dashboard.md §3.5)"
        );
    }
    if !config.alert_email.missing().is_empty() {
        tracing::error!(
            missing = ?config.alert_email.missing(),
            "ALERT_EMAIL_ENABLED is set and no alarm e-mail can be sent \
             (spec/15-dashboard.md §5.8.5)"
        );
    }
    if config.background_evaluation().is_none() {
        tracing::warn!(
            alert_email = config.alert_email.describe(),
            "the alarms are not evaluated in the background, so none sends an e-mail; it needs \
             COSMOS_ENDPOINT, AZURE_LOG_ANALYTICS_WORKSPACE_ID and ALARM_BACKGROUND_EVAL_ENABLED \
             (spec/15-dashboard.md §5.9.2)"
        );
    }
    if config.cosmos == CosmosMode::Disabled {
        tracing::info!(
            "COSMOS_ENDPOINT is not set, so alarm configuration is not persisted \
             (spec/15-dashboard.md §5.6)"
        );
    }
}

/// How long a stop waits for an alarm e-mail under way (§5.9.4).
///
/// Under the 30 seconds Container Apps allows before it kills the process.
const EVALUATION_STOP: std::time::Duration = std::time::Duration::from_secs(20);

/// Start evaluating the alarms in the background, when configured (§5.9.2).
fn start_evaluation<O, S>(
    state: &Arc<AppState<O, S>>,
    shutdown: &Shutdown,
) -> Result<Option<tokio::task::JoinHandle<()>>, ihb_tls::TrustError>
where
    O: dashboard::observe::Observatory,
    S: dashboard::alarm::store::AlarmStore,
{
    let Some(interval) = state.config.background_evaluation() else {
        return Ok(None);
    };
    let mail = AlarmMail::new(
        &state.config.alert_email,
        &state.config.auth,
        HttpsClient::new()?,
        shutdown.watcher(),
    );
    tracing::info!(
        every_seconds = interval.as_secs(),
        alert_email = state.config.alert_email.describe(),
        "evaluating the alarms in the background"
    );

    Ok(Some(tokio::spawn(evaluator::run(
        Arc::clone(state),
        mail,
        interval,
        shutdown.watcher(),
    ))))
}

/// Bind, serve and shut down.
async fn serve<O, S>(state: Arc<AppState<O, S>>, listen: std::net::SocketAddr) -> ExitCode
where
    O: dashboard::observe::Observatory,
    S: dashboard::alarm::store::AlarmStore,
{
    let shutdown = Shutdown::new();
    shutdown.listen_for_signals();

    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%error, %listen, "could not bind");
            return ExitCode::FAILURE;
        }
    };

    let evaluation = match start_evaluation(&state, &shutdown) {
        Ok(evaluation) => evaluation,
        Err(error) => {
            tracing::error!(%error, "could not build the HTTPS client for the alarm e-mail");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(%listen, "dashboard listening");

    let watcher = shutdown.watcher();
    let served = axum::serve(listener, router(state))
        .with_graceful_shutdown(async move { watcher.wait().await })
        .await;

    // The server can also end by failing, which no signal announced.
    shutdown.stop();
    if let Some(evaluation) = evaluation {
        match tokio::time::timeout(EVALUATION_STOP, evaluation).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "the alarm evaluation had failed"),
            Err(_) => tracing::warn!("the alarm evaluation did not stop in time"),
        }
    }

    match served {
        Ok(()) => {
            tracing::info!("dashboard stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(%error, "dashboard stopped with an error");
            ExitCode::FAILURE
        }
    }
}
