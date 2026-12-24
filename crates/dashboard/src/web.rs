//! The pages and the JSON API.
//!
//! Implements `spec/15-dashboard.md` §2.
//!
//! # Every route works with no Azure at all
//!
//! §1.2, and it is structural rather than defensive: the application is
//! generic over an [`Observatory`], and [`Unconfigured`] is a perfectly
//! good one. There is no "is Azure configured" branch in any handler —
//! there is only data that may say it does not know.
//!
//! [`Unconfigured`]: crate::observe::Unconfigured

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use ihb_runtime::shutdown::Watcher;
use serde::Deserialize;

use crate::alarm::notify::Notifier;
use crate::alarm::rules::{Assessed, Row, Summary, assess, failure_trip, inactivity_trip};
use crate::alarm::store::{AlarmStore, Partition, StoreError};
use crate::alarm::{RuleConfig, Trip};
use crate::azure::http::REQUEST_TIMEOUT;
use crate::cache::Cached;
use crate::config::Config;
use crate::language::{Language, safe_redirect};
use crate::observe::{MessageEvent, Observatory};
use crate::status::Status;

/// The bundled stylesheet.
const STYLESHEET: &str = include_str!("../static/dashboard.css");

/// Rubik (SIL Open Font License 1.1, `static/rubik-OFL.txt`), served from here
/// so that no page asks another company's server for anything (§2.5.2).
const RUBIK_LATIN: &[u8] = include_bytes!("../static/rubik-latin.woff2");

/// The rest of Latin, which holds the circumflexed letters of Welsh (ŵ, ŷ).
const RUBIK_LATIN_EXT: &[u8] = include_bytes!("../static/rubik-latin-ext.woff2");

/// The licence, which has to travel with the font.
const RUBIK_LICENCE: &str = include_str!("../static/rubik-OFL.txt");

/// Everything the handlers share.
pub struct AppState<O, S = crate::alarm::store::Disabled> {
    /// Where the Azure data comes from.
    pub azure: O,
    /// Where alarm configuration and state live (§5.6).
    pub alarms: S,
    /// What we were configured with.
    pub config: Config,
    /// §2.2.1's shared 30-second cache.
    pub status: Cached<Status>,
    /// When the daily contact purge last ran (§10.3.4), so it runs on a page
    /// view at most once a day without a scheduler.
    pub contacts_purged_at: std::sync::Mutex<Option<time::OffsetDateTime>>,
    /// When the background evaluation last finished (§5.9.6).
    pub evaluated_at: std::sync::Mutex<Option<time::OffsetDateTime>>,
    /// Held while a network test's history is read and written back (§10.4.4a).
    pub network_history: tokio::sync::Mutex<()>,
}

impl<O: Observatory> AppState<O, crate::alarm::store::Disabled> {
    /// Build state around an observatory, with alarms not persisted.
    ///
    /// §5.6's first row, which §1.2 makes the normal state on a laptop.
    // Not `const`: `O` may have a destructor, which a `const fn` cannot drop.
    #[allow(clippy::missing_const_for_fn)]
    pub fn new(azure: O, config: Config) -> Self {
        Self::with_alarms(azure, crate::alarm::store::Disabled, config)
    }
}

impl<O: Observatory, S: AlarmStore> AppState<O, S> {
    /// Build state around an observatory and an alarm store.
    pub const fn with_alarms(azure: O, alarms: S, config: Config) -> Self {
        let ttl = config.api_cache_ttl;
        Self {
            azure,
            alarms,
            config,
            status: Cached::new(ttl),
            contacts_purged_at: std::sync::Mutex::new(None),
            evaluated_at: std::sync::Mutex::new(None),
            network_history: tokio::sync::Mutex::const_new(()),
        }
    }

    /// Evaluate all three alarms (§5.1.2, §5.3–§5.5) to show them.
    ///
    /// Changes nothing, however often a page is opened (§5.9.1).
    ///
    /// A partition whose store could not be read comes back named in
    /// [`AlarmView::failed`] rather than silently contributing nothing:
    /// §5.6.3, because one alarm's outage must not blank the other two and
    /// must not look like having no rules.
    async fn evaluate_alarms(&self, now: time::OffsetDateTime) -> AlarmView {
        let mut view = AlarmView::default();
        let pauses = self.pauses().await;
        view.pauses = crate::alarm::pause::summarise(&pauses, now);

        for partition in Partition::all() {
            match self.assess_alarm(partition, now, &pauses).await {
                Ok(assessed) => view.push(partition, assessed.rows),
                Err(error) => {
                    tracing::warn!(%error, alarm = partition.as_str(), "the alarm store failed");
                    view.failed.push(partition.as_str());
                }
            }
        }

        view
    }

    /// Evaluate all three alarms, send what escalates and store the state
    /// (§5.9.2). For the background task alone.
    ///
    /// Once `watcher` says stop, no further query or send starts (§5.9.4). A
    /// query is dropped; a send under way is not, because the state that
    /// records it has still to be stored.
    pub async fn escalate_alarms<N: Notifier>(
        &self,
        now: time::OffsetDateTime,
        notifier: &N,
        watcher: &Watcher,
    ) {
        let pauses = self.pauses().await;

        for partition in Partition::all() {
            let assessed = tokio::select! {
                biased;
                () = watcher.wait() => return,
                assessed = self.assess_alarm(partition, now, &pauses) => assessed,
            };
            let done = match assessed {
                Ok(assessed) => {
                    crate::alarm::rules::escalate(&self.alarms, partition, assessed, now, notifier)
                        .await
                        .map(|_| ())
                }
                Err(error) => Err(error),
            };
            if let Err(error) = done {
                tracing::error!(%error, alarm = partition.as_str(), "the alarm store failed");
            }
        }

        if let Ok(mut evaluated_at) = self.evaluated_at.lock() {
            *evaluated_at = Some(now);
        }
    }

    /// The alarm pauses, or none when they cannot be read.
    async fn pauses(&self) -> Vec<crate::alarm::pause::Pause> {
        // §10.2.6 — fail open: pauses that cannot be read are no pauses, so
        // an outage never silences an alarm. Said in the log, because a
        // pause an operator set that is not being honoured is exactly the
        // thing they will ask about.
        match crate::alarm::pause::list(&self.alarms).await {
            Ok(pauses) => pauses,
            Err(error) => {
                tracing::warn!(%error, "alarm pauses could not be read; none are applied");
                Vec::new()
            }
        }
    }

    /// Measure and evaluate one alarm's rules.
    ///
    /// One Log Analytics query for every workflow that alarm has a rule for
    /// (and per window, for Alarm 3) — not one per rule. §4.3.1's queries take
    /// an `in (...)` list precisely so a dozen rules are one query, and a
    /// workspace charges per query.
    async fn assess_alarm(
        &self,
        partition: Partition,
        now: time::OffsetDateTime,
        pauses: &[crate::alarm::pause::Pause],
    ) -> Result<Assessed, StoreError> {
        // The rules first, so the queries ask about exactly the workflows
        // that are configured.
        let rules = self.alarms.rules(partition).await?;
        let measurement = self.measure(partition, &rules).await;

        assess(&self.alarms, partition, rules, now, pauses, |rule| {
            measurement.trip_for(rule, now)
        })
        .await
    }

    /// When the background evaluation last finished, in words (§5.9.6).
    fn last_evaluated(&self) -> Option<String> {
        let at = (*self.evaluated_at.lock().ok()?)?;
        at.replace_nanosecond(0)
            .ok()?
            .format(&time::format_description::well_known::Rfc3339)
            .ok()
    }

    /// The status payload with §2.3.1's three alarm summaries added.
    ///
    /// `dashboard.js :: refreshData` reads `data.alarm1_summary` and its
    /// two siblings. They are merged here rather than built into
    /// [`Status`] because evaluating an alarm needs the store, which the
    /// status builder deliberately does not have — it is pure so §3's
    /// health logic is testable without one.
    ///
    /// Not covered by §2.2.1's cache: that exists for the Azure fan-out,
    /// and an alarm's cooldown moving between two renders is exactly what
    /// an operator is watching for.
    async fn with_alarm_summaries(&self, status: &Status) -> serde_json::Value {
        let mut body = serde_json::to_value(status).unwrap_or_else(|_| serde_json::json!({}));
        let view = self.evaluate_alarms(now_utc()).await;

        if let Some(object) = body.as_object_mut() {
            // §10.2.9 — the overview's "N paused / M scheduled" indicator.
            object.insert(
                "pause_summary".to_string(),
                serde_json::to_value(view.pauses).unwrap_or_else(|_| serde_json::json!({})),
            );

            for partition in Partition::all() {
                let rows: Vec<Row> = view
                    .partitions
                    .iter()
                    .filter(|(name, _)| *name == partition.as_str())
                    .flat_map(|(_, rows)| rows.iter().cloned())
                    .collect();

                object.insert(
                    format!("{}_summary", partition.as_str()),
                    serde_json::to_value(Summary::of(&rows))
                        .unwrap_or_else(|_| serde_json::json!({})),
                );
            }
        }

        body
    }

    /// Ask Azure what this alarm needs to know (§4.3.1).
    async fn measure(&self, partition: Partition, rules: &[RuleConfig]) -> Measurement {
        let workflow_ids = |wanted: &dyn Fn(&RuleConfig) -> bool| -> Vec<String> {
            rules
                .iter()
                .filter(|rule| rule.is_active() && wanted(rule))
                .map(|rule| rule.workflow_id.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let all = workflow_ids(&|_| true);
        if all.is_empty() {
            // Nothing configured, so nothing to ask. `Absent` rather than
            // an empty answer: there is no rule to report on either way.
            return Measurement::Absent;
        }

        match partition {
            Partition::Alarm1 => Measurement::Inactivity(self.azure.last_received(&all).await),
            Partition::Alarm2 => Measurement::Inactivity(self.azure.last_sent(&all).await),
            Partition::Alarm3 => {
                let window = |rule: &RuleConfig| rule.failures.map(|f| f.window_minutes);
                let windows: BTreeSet<u32> = rules
                    .iter()
                    .filter(|rule| rule.is_active())
                    .filter_map(window)
                    .collect();

                // §5.5.3 — one query per window, within one deadline. A window
                // not reached is absent from the map, which reads as unknown.
                let mut counts = BTreeMap::new();
                let asked = async {
                    for minutes in windows {
                        let ids = workflow_ids(&|rule| window(rule) == Some(minutes));
                        if let Some(found) = self.azure.failure_counts(&ids, minutes).await {
                            counts.insert(minutes, found);
                        }
                    }
                };
                if tokio::time::timeout(REQUEST_TIMEOUT, asked).await.is_err() {
                    tracing::warn!("the failure counts were not all read in time");
                }
                Measurement::Failures(counts)
            }
        }
    }

    /// Fetch everything and build §2.2's payload.
    ///
    /// The four Azure calls run concurrently: on a cold cache this is one
    /// round-trip rather than four, and §2.2.2 gives the page a deadline.
    async fn build_status(&self) -> Status {
        let queues: Vec<String> = self.queue_names();

        let (depths, subscriptions, containers, exceptions, retry_delays) = tokio::join!(
            self.azure.queue_depths(&queues),
            self.subscription_depths(),
            self.azure.containers(),
            self.exceptions(1),
            self.azure.retry_delays(1),
        );

        // §3.5.2 — the likely cause is a misspelling. None at all is an estate
        // that could not be read, which is logged where it failed.
        let wanted = self.config.flow_queues.containers();
        let absent: Vec<&str> = wanted
            .into_iter()
            .filter(|name| !containers.iter().any(|found| found.name == *name))
            .collect();
        if !containers.is_empty() && !absent.is_empty() {
            tracing::warn!(containers = ?absent, "there is no such container app");
        }

        crate::status::build(
            &depths,
            &subscriptions,
            &self.config.flow_queues,
            &containers,
            exceptions.as_deref(),
            retry_delays.as_deref(),
            self.config.thresholds,
            self.azure.is_configured(),
            now(),
        )
    }

    /// Exceptions as they may be shown (§1.3.1).
    ///
    /// The one way a handler gets them, so none can show the original.
    async fn exceptions(&self, hours: u32) -> Option<Vec<crate::observe::Exception>> {
        self.azure
            .exceptions(hours)
            .await
            .map(|found| self.rendered(found))
    }

    /// Exceptions with their text masked as configured (§1.3.1).
    fn rendered(&self, found: Vec<crate::observe::Exception>) -> Vec<crate::observe::Exception> {
        found
            .into_iter()
            .map(|exception| exception.rendered(self.config.redact))
            .collect()
    }

    /// One operation's exceptions, as they may be shown (§1.3.1).
    async fn trace_exceptions(&self, operation_id: &str) -> Option<Vec<crate::observe::Exception>> {
        self.azure
            .trace_exceptions(operation_id)
            .await
            .map(|found| self.rendered(found))
    }

    /// The depths of the subscriptions that feed flows (§3.4.5).
    ///
    /// Not asked for when no flow has one: it is a request for each topic.
    async fn subscription_depths(&self) -> BTreeMap<String, crate::health::QueueDepths> {
        let wanted = self.config.flow_queues.subscriptions();
        if wanted.is_empty() {
            return BTreeMap::new();
        }
        let Some(topics) = self.azure.topics().await else {
            return BTreeMap::new();
        };
        let found = crate::topics::subscription_depths(&topics);
        let absent: Vec<&str> = wanted
            .into_iter()
            .filter(|name| !found.contains_key(*name))
            .collect();
        if !absent.is_empty() {
            tracing::warn!(subscriptions = ?absent, "the namespace has no such subscription");
        }
        found
    }

    /// The queues to ask about: the configured ones (§3.4).
    fn queue_names(&self) -> Vec<String> {
        self.config.flow_queues.names()
    }
}

/// The routes of §2.
pub fn router<O: Observatory, S: AlarmStore>(state: Arc<AppState<O, S>>) -> Router {
    Router::new()
        // §2.1's pages.
        .route("/", get(overview::<O, S>))
        .route("/flows", get(flows_page::<O, S>))
        .route("/exceptions", get(exceptions_page::<O, S>))
        .route("/service-bus", get(service_bus_page::<O, S>))
        .route("/alarms", get(alarms_page::<O, S>))
        .route("/messages", get(messages_page::<O, S>))
        .route("/trace/{operation_id}", get(trace_page::<O, S>))
        .route("/help", get(help_page::<O, S>))
        .route("/set-language", post(set_language))
        // §2.2's JSON API.
        .route("/healthz", get(healthz))
        .route("/api/status", get(api_status::<O, S>))
        .route("/api/refresh", post(api_refresh::<O, S>))
        .route("/api/refresh", get(api_refresh::<O, S>))
        .route("/api/flows", get(api_flows::<O, S>))
        .route("/api/servicebus-metrics", get(api_service_bus::<O, S>))
        .route("/api/hl7-throughput", get(api_throughput::<O, S>))
        .route("/api/messages", get(api_messages::<O, S>))
        .route("/api/alarms/status", get(api_alarms::<O, S>))
        .merge(crate::pages::pauses::routes::<O, S>())
        .merge(crate::pages::contacts::routes::<O, S>())
        .merge(crate::pages::network_test::routes::<O, S>())
        .route("/static/dashboard.css", get(stylesheet))
        .route(
            "/static/rubik-latin.woff2",
            get(|| async { font(RUBIK_LATIN) }),
        )
        .route(
            "/static/rubik-latin-ext.woff2",
            get(|| async { font(RUBIK_LATIN_EXT) }),
        )
        .route("/static/rubik-OFL.txt", get(|| async { RUBIK_LICENCE }))
        .with_state(state)
        // Last, so that both cover every route above. The headers go outside
        // the guard, so that a refusal carries them too.
        .layer(axum::middleware::from_fn(|request, next| {
            crate::origin::guard(request, next, cross_site_refusal)
        }))
        .layer(axum::middleware::from_fn(security_headers))
}

/// The answer to a request another site made a browser send (§2.4.1).
fn cross_site_refusal() -> Response {
    crate::pages::error_json(
        StatusCode::FORBIDDEN,
        "this request came from another site, so nothing was changed",
    )
}

/// What a page may load (§2.5.1).
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
     style-src 'self' 'unsafe-inline'; font-src 'self'; \
     img-src 'self'; connect-src 'self'; \
     form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

/// Put §2.5.1's headers on a response.
async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    response
}

/// `/set-language`'s form body (§6.2).
#[derive(Debug, Default, Deserialize)]
pub struct LanguageForm {
    /// `en` or `cy`. Anything else falls back to English.
    #[serde(default)]
    pub lang: Option<String>,
}

/// How long the language preference is remembered.
const LANGUAGE_COOKIE_MAX_AGE: u32 = 60 * 60 * 24 * 365;

/// `POST /set-language` (§2.1, §6).
///
/// Stores the choice in a cookie and returns to where the form was posted
/// from — via [`safe_redirect`], because the `Referer` is client-supplied
/// (§6.4).
///
/// A cookie rather than a session: the preference is not a secret, and
/// §9.3 means this deployment may have no stable session key at all.
async fn set_language(
    headers: axum::http::HeaderMap,
    axum::extract::Form(form): axum::extract::Form<LanguageForm>,
) -> Response {
    let language = Language::parse(form.lang.as_deref().unwrap_or_default());

    let referer = headers
        .get(axum::http::header::REFERER)
        .and_then(|value| value.to_str().ok());

    let cookie = format!(
        "lang={}; Path=/; Max-Age={LANGUAGE_COOKIE_MAX_AGE}; SameSite=Lax; HttpOnly",
        language.code()
    );

    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, safe_redirect(referer)),
            (header::SET_COOKIE, cookie),
        ],
    )
        .into_response()
}

/// `/healthz` — liveness (§2.2).
///
/// Deliberately independent of Azure. A dashboard that reported itself
/// unhealthy because a *watched* service was unreachable would be
/// restarted by its orchestrator at exactly the moment somebody needed to
/// look at it.
async fn healthz() -> Response {
    Json(serde_json::json!({ "status": "ok" })).into_response()
}

/// `/api/status` (§2.2.1), from the shared cache.
async fn api_status<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let status = state.status.get_or_refresh(|| state.build_status()).await;

    Json(state.with_alarm_summaries(&status).await).into_response()
}

/// `/api/refresh` (§2.2) — rebuild, then answer.
async fn api_refresh<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let status = state.status.refresh(|| state.build_status()).await;

    Json(state.with_alarm_summaries(&status).await).into_response()
}

/// `/api/flows` (§2.2).
async fn api_flows<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let status = state.status.get_or_refresh(|| state.build_status()).await;

    Json(serde_json::json!({
        "flows": status.flows,
        "azure_configured": status.azure_configured,
    }))
    .into_response()
}

/// `/api/servicebus-metrics` (§2.2, §2.3.2).
///
/// Two named series, as `sb-chart.js` reads them — plus the per-queue
/// depths, which the Service Bus page renders.
async fn api_service_bus<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
    Query(query): Query<ThroughputQuery>,
) -> Response {
    let hours = match query.hours_or_default() {
        Ok(hours) => hours,
        Err(message) => return crate::pages::error_json(StatusCode::BAD_REQUEST, &message),
    };

    let queues = state.queue_names();
    let (depths, series, topics) = tokio::join!(
        state.azure.queue_depths(&queues),
        state.azure.throughput(hours, None, None),
        state.azure.topics(),
    );

    let rows: Vec<serde_json::Value> = depths
        .iter()
        .map(|(name, depths)| {
            serde_json::json!({
                "name": name,
                // Null, not zero: §2.2.2.
                "active_message_count": depths.active,
                "dead_letter_message_count": depths.dead_letter,
                "known": depths.is_known(),
            })
        })
        .collect();

    Json(serde_json::json!({
        "incoming": series.incoming,
        "outgoing": series.outgoing,
        "timespan": series.timespan,
        "series_known": series.known,
        "queues": rows,
        // §10.5.5 -- beside the existing fields, which do not change.
        "topics": topics.as_ref().map_or_else(Vec::new, |topics| {
            topics
                .iter()
                .map(|t| crate::topics::topic_json(t, state.config.thresholds))
                .collect()
        }),
        "topics_known": topics.is_some(),
        "namespace_kpis": topics.as_deref().map(crate::topics::kpis),
        "azure_configured": state.azure.is_configured(),
    }))
    .into_response()
}

/// `/api/hl7-throughput`'s query string.
///
/// Every field is lenient. §1.2 makes this a page rather than a 400: a
/// bookmarked URL from an older version, or one somebody typed, must render
/// with the defaults instead of refusing.
#[derive(Debug, Default, Deserialize)]
pub struct ThroughputQuery {
    /// Hours to look back.
    ///
    /// Read as text and parsed here, because `Option<u32>` makes `axum`'s
    /// extractor reject `hours=banana` with a `400` before any handler
    /// runs — and a 400 is not a page.
    #[serde(default)]
    pub hours: Option<String>,
    /// Narrow to one health board.
    #[serde(default)]
    pub health_board: Option<String>,
    /// Narrow to one flow.
    #[serde(default)]
    pub workflow_id: Option<String>,
}

impl ThroughputQuery {
    /// The window asked for (§2.3.3): the default when `hours` is absent, a
    /// whole number from 1 to [`MAX_THROUGHPUT_HOURS`] when it is supplied,
    /// and an error naming the valid range for anything else. A value is
    /// never moved to the nearest bound or to the default (RCA-IN-2).
    fn hours_or_default(&self) -> Result<u32, String> {
        let Some(text) = self.hours.as_deref() else {
            return Ok(DEFAULT_THROUGHPUT_HOURS);
        };
        text.trim()
            .parse::<u32>()
            .ok()
            .filter(|hours| (1..=MAX_THROUGHPUT_HOURS).contains(hours))
            .ok_or_else(|| format!("hours must be a whole number from 1 to {MAX_THROUGHPUT_HOURS}"))
    }
}

/// How many hours the throughput chart shows by default.
const DEFAULT_THROUGHPUT_HOURS: u32 = 24;

/// The most a caller may ask for.
///
/// A bound rather than trust: `hours` reaches a KQL `ago({hours}h)`, and an
/// unbounded value is a query that scans the whole workspace retention and
/// times the page out. §4.4 sanitises identifiers; this is the same idea
/// for a number.
const MAX_THROUGHPUT_HOURS: u32 = 24 * 30;

/// `/api/hl7-throughput` (§2.2).
async fn api_throughput<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
    Query(query): Query<ThroughputQuery>,
) -> Response {
    let hours = match query.hours_or_default() {
        Ok(hours) => hours,
        Err(message) => return crate::pages::error_json(StatusCode::BAD_REQUEST, &message),
    };

    let series = state
        .azure
        .throughput(
            hours,
            query.health_board.as_deref(),
            query.workflow_id.as_deref(),
        )
        .await;

    // §2.3.2 — the browser reads `incoming` and `outgoing` off the top
    // level. Nesting them under a `points` key draws an empty chart with
    // nothing in the console.
    let mut body = serde_json::to_value(&series).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "azure_configured".to_string(),
            serde_json::json!(state.azure.is_configured()),
        );
    }

    Json(body).into_response()
}

/// The overview (§2.1).
#[derive(Template)]
#[template(path = "overview.html")]
struct OverviewPage {
    /// What is wrong, worst first (§3.7).
    issues: Vec<crate::triage::Issue>,
    /// What every alarm rule is doing (§3.7.5).
    alarms: Summary,
    /// Whether the alarm store could not be read for some alarm (§5.6.3).
    alarms_failed: bool,
    /// The payload the page renders.
    status: Status,
    /// Whether redaction is on, so the page can say so.
    redacted: bool,
}

impl OverviewPage {
    /// How many rules are in alarm, or `None` when that is not known: some were
    /// not measured or not read, and a smaller number would look like good news
    /// (§3.7.5).
    const fn in_alarm(&self) -> Option<usize> {
        if self.alarms_failed || self.alarms.unknown > 0 {
            return None;
        }
        self.alarms.critical.checked_add(self.alarms.suppressed)
    }

    /// How many rules are certainly in alarm, when the whole number is not known.
    const fn at_least_in_alarm(&self) -> Option<usize> {
        match self.alarms.critical.checked_add(self.alarms.suppressed) {
            Some(0) | None => None,
            known => known,
        }
    }

    /// The flows with something that could not be seen (§3.7.4).
    fn unseen(&self) -> Vec<&crate::status::FlowRow> {
        let flows = self.status.flows.iter();
        flows.filter(|flow| !flow.unseen.is_empty()).collect()
    }

    /// Whether there may be more exceptions than were counted.
    fn exceptions_full(&self) -> bool {
        self.status.kpis.exception_count_1h >= Some(crate::kql::EXCEPTIONS_LIMIT)
    }

    /// Whether everything was seen, so that "nothing is wrong" can be said.
    fn all_seen(&self) -> bool {
        self.status.azure_configured && self.unseen().is_empty() && self.in_alarm().is_some()
    }
}

/// The flow table (§2.1).
#[derive(Template)]
#[template(path = "flows.html")]
struct FlowsPage {
    /// The payload the page renders.
    status: Status,
}

/// The help page (§2.6).
#[derive(Template)]
#[template(path = "help.html")]
struct HelpPage {
    /// This environment's thresholds (§2.6.1).
    thresholds: crate::config::Thresholds,
    /// Whether message content is masked here.
    redacted: bool,
    /// How old the overview may be, in seconds (§2.2.1).
    cache_seconds: u64,
}

/// The exceptions page (§2.1).
#[derive(Template)]
#[template(path = "exceptions.html")]
struct ExceptionsPage {
    /// What came back, newest first.
    exceptions: Vec<crate::observe::Exception>,
    /// Whether they could be read (§4.2.1).
    known: bool,
    /// Whether Azure could be reached at all (§2.2.2).
    configured: bool,
    /// How far back this looked.
    hours: u32,
    /// Whether redaction is on, so the page can say so.
    redacted: bool,
}

impl ExceptionsPage {
    /// Whether there may be more than are shown.
    const fn full(&self) -> bool {
        self.exceptions.len() >= crate::kql::EXCEPTIONS_LIMIT
    }
}

/// The queue depths (§2.1).
#[derive(Template)]
#[template(path = "service-bus.html")]
struct ServiceBusPage {
    /// One row per queue.
    queues: Vec<QueueRow>,
    /// Whether Azure could be reached at all.
    configured: bool,
    /// Topics and their subscriptions (§10.5.5).
    topics: Vec<TopicRow>,
    /// Whether the namespace's topics could be read (§10.5.2).
    topics_known: bool,
}

/// One topic, as the page shows it.
struct TopicRow {
    /// The queue or topic name.
    name: String,
    /// Active messages, when they could be read.
    active: Option<u64>,
    /// Dead-lettered messages, when they could be read.
    dead_letter: Option<u64>,
    /// The health derived from the depths.
    health: crate::health::Health,
    /// Whether the subscriptions could be read.
    subscriptions_read: bool,
    /// The topic's subscriptions.
    subscriptions: Vec<SubscriptionRow>,
}

/// One subscription, as the page shows it.
struct SubscriptionRow {
    /// The subscription name.
    name: String,
    /// Active messages, when they could be read.
    active: Option<u64>,
    /// Dead-lettered messages, when they could be read.
    dead_letter: Option<u64>,
    /// The health derived from the depths.
    health: crate::health::Health,
}

/// One queue, as the page shows it.
struct QueueRow {
    /// The queue's name.
    name: String,
    /// Messages waiting, or `None`.
    active: Option<u64>,
    /// Dead-lettered messages, or `None`.
    dead_letter: Option<u64>,
}

/// The message search (§2.1).
///
/// # Every payload here is redacted
///
/// §1.3. The template renders [`MessageRow::payload`], which is already
/// through [`MessageEvent::rendered`] — the unredacted text does not reach
/// this struct at all, so a template cannot show it by accident.
#[derive(Template)]
#[template(path = "messages.html")]
struct MessagesPage {
    /// The events, newest first.
    messages: Vec<MessageRow>,
    /// Whether they could be read (§4.2.1).
    known: bool,
    /// Whether Azure could be reached at all.
    configured: bool,
    /// Which flow was asked for, if any.
    workflow_id: Option<String>,
    /// Whether redaction is on, so the page can say so.
    redacted: bool,
}

/// One distributed trace (§2.1).
#[derive(Template)]
#[template(path = "trace.html")]
struct TracePage {
    /// The operation id.
    operation_id: String,
    /// Its events, in order.
    messages: Vec<MessageRow>,
    /// Whether they could be read (§4.2.1).
    known: bool,
    /// Its exceptions, in order (§2.1.1), or `None` when they could not be
    /// read (§4.2.1).
    exceptions: Option<Vec<crate::observe::Exception>>,
    /// Whether Azure could be reached at all.
    configured: bool,
    /// Whether redaction is on.
    redacted: bool,
}

/// One message event, as a page may show it.
///
/// Deliberately not [`MessageEvent`]: the payload here has already been
/// through §1.3's redaction, and there is no field carrying the original.
struct MessageRow {
    /// When, RFC 3339.
    timestamp: String,
    /// The event type.
    event_type: String,
    /// Which flow.
    workflow_id: String,
    /// Which service.
    microservice_id: String,
    /// The correlation id.
    correlation_id: String,
    /// The operation id, which links to the trace page.
    operation_id: String,
    /// The payload, **already redacted** unless the deployment turned
    /// redaction off.
    payload: Option<String>,
}

impl MessageRow {
    /// Redact an event and keep only what a page may show (§1.3).
    fn from(event: &MessageEvent, redact: bool) -> Self {
        Self {
            timestamp: event.timestamp.clone(),
            event_type: event.event_type.clone(),
            workflow_id: event.workflow_id.clone(),
            microservice_id: event.microservice_id.clone(),
            correlation_id: event.correlation_id.clone(),
            operation_id: event.operation_id.clone(),
            payload: event.rendered(redact),
        }
    }
}

/// What one alarm's queries came back with.
///
/// A query that did not run is **unknown** (§4.5). It is not an empty result.
enum Measurement {
    /// Nothing was asked, because nothing is configured.
    Absent,
    /// Alarm 1 and 2: the last activity per workflow, or `None` when the query
    /// did not run.
    Inactivity(Option<BTreeMap<String, time::OffsetDateTime>>),
    /// Alarm 3: failure counts per workflow, by window. A window whose query
    /// did not run is absent.
    Failures(BTreeMap<u32, BTreeMap<String, u64>>),
}

impl Measurement {
    /// Whether one rule has tripped (§5.3.2, §5.4.2, §5.5.2).
    fn trip_for(&self, rule: &RuleConfig, now: time::OffsetDateTime) -> Trip {
        match self {
            Self::Absent => Trip::NoData,

            Self::Inactivity(last) => {
                // §5.3.1a — no usable threshold, so nothing to compare with.
                let Some(thresholds) = rule.inactivity else {
                    return Trip::NoData;
                };
                // A query that did not run and a workflow with no activity
                // in the window are both `NoData` here — §5.3.3 makes "no
                // trace in thirty days" unknown rather than critical, which
                // is the same answer.
                let seen = last
                    .as_ref()
                    .and_then(|found| found.get(&rule.workflow_id).copied());

                inactivity_trip(seen, now, thresholds)
            }

            Self::Failures(by_window) => {
                let Some(settings) = rule.failures else {
                    return Trip::NoData;
                };
                // §5.5.3a — the query asked about the sanitised id, so its
                // silence says nothing about any other.
                if rule.workflow_id.is_empty()
                    || crate::kql::identifier(&rule.workflow_id) != rule.workflow_id
                {
                    return Trip::NoData;
                }
                // THE distinction. A query that did not run is unknown; a
                // workflow **absent from a query that did run** had no
                // failures, which is zero and healthy. `summarize count()`
                // emits no row for a workflow with nothing to count.
                let count = by_window
                    .get(&settings.window_minutes)
                    .map(|found| found.get(&rule.workflow_id).copied().unwrap_or(0));

                failure_trip(count, settings)
            }
        }
    }
}

/// What all three alarms are doing (§5).
///
/// A partition whose store could not be read is named in `failed` rather
/// than silently contributing nothing — §5.6's outage and §5.6's "nothing
/// configured" must not look the same on the page, for the reason
/// `alarm::store` gives.
#[derive(Debug, Default)]
pub struct AlarmView {
    /// The rows, per partition, worst first.
    pub partitions: Vec<(&'static str, Vec<Row>)>,
    /// Partitions whose store could not be read.
    pub failed: Vec<&'static str>,
    /// How many pauses are in force or waiting (§10.2.9).
    pub pauses: crate::alarm::pause::PauseSummary,
}

impl AlarmView {
    /// Record a partition's rows.
    fn push(&mut self, partition: Partition, rows: Vec<Row>) {
        self.partitions.push((partition.as_str(), rows));
    }

    /// Every row, across the three alarms.
    #[must_use]
    pub fn all_rows(&self) -> Vec<&Row> {
        self.partitions
            .iter()
            .flat_map(|(_, rows)| rows.iter())
            .collect()
    }

    /// A count of what every rule is doing.
    #[must_use]
    pub fn summary(&self) -> Summary {
        let owned: Vec<Row> = self.all_rows().into_iter().cloned().collect();
        Summary::of(&owned)
    }
}

/// The alarm page (§2.1).
#[derive(Template)]
#[template(path = "alarms.html")]
struct AlarmsPage {
    /// Whether alarm state is persisted at all (§5.6).
    persistence: &'static str,
    /// What every rule is doing.
    summary: Summary,
    /// The rules, per alarm.
    partitions: Vec<AlarmPartition>,
    /// Alarms whose store could not be read.
    failed: Vec<&'static str>,
    /// Pauses in force or waiting (§10.2.9).
    pauses: crate::alarm::pause::PauseSummary,
    /// How often the background evaluation runs, in seconds, when it does
    /// (§5.9.6).
    every: Option<u64>,
    /// When it last finished.
    last_evaluated: Option<String>,
    /// `off`, `on` or `incomplete` (§5.8.5).
    email: &'static str,
    /// What the e-mail still needs.
    email_missing: Vec<&'static str>,
}

/// One alarm's rules, as the page shows them.
struct AlarmPartition {
    /// `alarm1`, `alarm2` or `alarm3`.
    name: &'static str,
    /// Its rules, worst first.
    rules: Vec<AlarmRow>,
}

/// One rule, as the page shows it.
struct AlarmRow {
    /// What an operator reads.
    display_name: String,
    /// Which flow it watches.
    workflow_id: String,
    /// What it is doing.
    status: crate::alarm::Status,
    /// Why it is paused, when it is (§10.2.9).
    pause_note: Option<String>,
    /// When a pause starts, when one is waiting (§10.2.9).
    scheduled_note: Option<String>,
}

/// Handler: the overview page.
async fn overview<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let (status, alarms) = tokio::join!(
        state.status.get_or_refresh(|| state.build_status()),
        state.evaluate_alarms(now_utc()),
    );
    let issues =
        crate::triage::needs_attention(&status, &alarms.partitions, state.config.thresholds);

    page(&OverviewPage {
        issues,
        alarms: alarms.summary(),
        alarms_failed: !alarms.failed.is_empty(),
        status,
        redacted: state.config.redact,
    })
}

/// Handler: the flows page.
async fn flows_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let status = state.status.get_or_refresh(|| state.build_status()).await;

    page(&FlowsPage { status })
}

/// How far back the exceptions page looks.
const EXCEPTION_HOURS: u32 = 24;

/// Handler: the exceptions page.
async fn exceptions_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let exceptions = state.exceptions(EXCEPTION_HOURS).await;

    page(&ExceptionsPage {
        known: exceptions.is_some(),
        exceptions: exceptions.unwrap_or_default(),
        configured: state.azure.is_configured(),
        hours: EXCEPTION_HOURS,
        redacted: state.config.redact,
    })
}

/// Handler: the Service Bus page.
async fn service_bus_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let names = state.queue_names();
    let (depths, topics) = tokio::join!(state.azure.queue_depths(&names), state.azure.topics(),);
    let thresholds = state.config.thresholds;

    page(&ServiceBusPage {
        topics_known: topics.is_some(),
        topics: topics
            .unwrap_or_default()
            .into_iter()
            .map(|topic| TopicRow {
                health: crate::topics::health(topic.depths, thresholds),
                active: topic.depths.active,
                dead_letter: topic.depths.dead_letter,
                subscriptions_read: topic.subscriptions_read,
                subscriptions: topic
                    .subscriptions
                    .into_iter()
                    .map(|s| SubscriptionRow {
                        health: crate::topics::health(s.depths, thresholds),
                        active: s.depths.active,
                        dead_letter: s.depths.dead_letter,
                        name: s.name,
                    })
                    .collect(),
                name: topic.name,
            })
            .collect(),
        queues: depths
            .into_iter()
            .map(|(name, depths)| QueueRow {
                name,
                active: depths.active,
                dead_letter: depths.dead_letter,
            })
            .collect(),
        configured: state.azure.is_configured(),
    })
}

/// `/messages`'s query string.
#[derive(Debug, Default, Deserialize)]
pub struct MessageQuery {
    /// Narrow to one flow.
    #[serde(default)]
    pub workflow_id: Option<String>,
}

/// Handler: the messages page.
async fn messages_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
    Query(query): Query<MessageQuery>,
) -> Response {
    let workflow_id = query.workflow_id.filter(|id| !id.trim().is_empty());
    let events = state.azure.messages(workflow_id.as_deref()).await;
    let redact = state.config.redact;

    page(&MessagesPage {
        known: events.is_some(),
        messages: events
            .unwrap_or_default()
            .iter()
            .map(|event| MessageRow::from(event, redact))
            .collect(),
        configured: state.azure.is_configured(),
        workflow_id,
        redacted: redact,
    })
}

/// Handler: the trace page.
async fn trace_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
    Path(operation_id): Path<String>,
) -> Response {
    let (events, exceptions) = tokio::join!(
        state.azure.trace(&operation_id),
        state.trace_exceptions(&operation_id),
    );
    let redact = state.config.redact;

    page(&TracePage {
        operation_id,
        exceptions,
        known: events.is_some(),
        messages: events
            .unwrap_or_default()
            .iter()
            .map(|event| MessageRow::from(event, redact))
            .collect(),
        configured: state.azure.is_configured(),
        redacted: redact,
    })
}

/// `/api/messages` (§2.2).
///
/// The payload is **not** in this response — [`MessageEvent`] does not
/// serialise it (§1.3). A caller wanting message content reads the page,
/// where redaction is applied.
async fn api_messages<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
    Query(query): Query<MessageQuery>,
) -> Response {
    let events = state
        .azure
        .messages(
            query
                .workflow_id
                .as_deref()
                .filter(|id| !id.trim().is_empty()),
        )
        .await;

    Json(serde_json::json!({
        "messages": events.as_deref().unwrap_or_default(),
        // §4.2.1: an empty list that was not read is not "none".
        "messages_known": events.is_some(),
        "azure_configured": state.azure.is_configured(),
    }))
    .into_response()
}

/// `/api/alarms/status` (§2.2).
async fn api_alarms<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let view = state.evaluate_alarms(now_utc()).await;

    let partitions: Vec<serde_json::Value> = view
        .partitions
        .iter()
        .map(|(name, rows)| {
            serde_json::json!({
                "alarm": name,
                "rules": rows
                    .iter()
                    .map(|row| serde_json::json!({
                        "id": row.rule.id,
                        "display_name": row.rule.display_name,
                        "workflow_id": row.rule.workflow_id,
                        "status": row.outcome.status.label().to_lowercase(),
                        "cooldown_remaining_minutes": row.outcome.cooldown_remaining,
                        "pause_remaining_minutes": row.outcome.pause_remaining,
                        // §10.2.9.
                        "pause": row.pause,
                        "scheduled_pause": row.scheduled,
                    }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();

    Json(serde_json::json!({
        "alarms": partitions,
        "summary": view.summary(),
        "pause_summary": view.pauses,
        // §5.6 — a store outage is named, not swallowed. Without this a
        // Cosmos failure and "no rules configured" are the same JSON.
        "unavailable": view.failed,
        "persistence": state.config.cosmos.describe(),
        // §5.9.6.
        "background_evaluation": state.config.background_evaluation().is_some(),
        "last_evaluated_at": state.last_evaluated(),
        "email": state.config.alert_email.describe(),
    }))
    .into_response()
}

/// Handler: the alarms page.
async fn alarms_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    let view = state.evaluate_alarms(now_utc()).await;

    page(&AlarmsPage {
        persistence: state.config.cosmos.describe(),
        summary: view.summary(),
        partitions: view
            .partitions
            .iter()
            .map(|(name, rows)| AlarmPartition {
                name,
                rules: rows
                    .iter()
                    .map(|row| AlarmRow {
                        display_name: row.rule.display_name.clone(),
                        workflow_id: row.rule.workflow_id.clone(),
                        status: row.outcome.status,
                        pause_note: row.pause.as_ref().map(|pause| {
                            if pause.pause_indefinite {
                                format!("until cancelled — {}", pause.pause_reason)
                            } else {
                                format!(
                                    "until {} — {}",
                                    pause.paused_until.clone().unwrap_or_default(),
                                    pause.pause_reason
                                )
                            }
                        }),
                        scheduled_note: row
                            .scheduled
                            .as_ref()
                            .map(|scheduled| format!("pause starts {}", scheduled.start_display)),
                    })
                    .collect(),
            })
            .collect(),
        failed: view.failed.clone(),
        pauses: view.pauses,
        every: state
            .config
            .background_evaluation()
            .map(|interval| interval.as_secs()),
        last_evaluated: state.last_evaluated(),
        email: state.config.alert_email.describe(),
        email_missing: state.config.alert_email.missing().to_vec(),
    })
}

/// Handler: the help page (§2.6).
async fn help_page<O: Observatory, S: AlarmStore>(
    State(state): State<Arc<AppState<O, S>>>,
) -> Response {
    page(&HelpPage {
        thresholds: state.config.thresholds,
        redacted: state.config.redact,
        cache_seconds: state.config.api_cache_ttl.as_secs(),
    })
}

/// A font file. It never changes under its name, so a browser may keep it.
fn font(bytes: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        bytes,
    )
        .into_response()
}

/// Handler: the stylesheet.
async fn stylesheet() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/css; charset=utf-8"),
        )],
        STYLESHEET,
    )
        .into_response()
}

/// Render a template, or say plainly that it could not be rendered.
pub(crate) fn page<T: Template>(template: &T) -> Response {
    template.render().map_or_else(
        |error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("The dashboard could not render this page: {error}"),
            )
                .into_response()
        },
        |html| Html(html).into_response(),
    )
}

/// Now.
pub(crate) fn now_utc() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc()
}

/// Now, in RFC 3339.
fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string())
}
