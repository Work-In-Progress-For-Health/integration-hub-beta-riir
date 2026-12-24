//! The overview payload.
//!
//! Implements `spec/15-dashboard.md` §2.2 and §3.
//!
//! This is what `/api/status` returns and what the overview page renders
//! from. The JSON shape is a contract with `dashboard.js` (§8.5), so the
//! field names here are the Python's even where a Rust name would read
//! better.
//!
//! # The one place the shape is deliberately different
//!
//! The Python computes its KPI totals as
//! `sum(q.get("active_message_count", 0) for q in queues)` — a queue whose
//! depth could not be read contributes **zero**. So an operations centre
//! looking at "0 messages waiting" cannot tell a quiet estate from a
//! management API outage, which is the exact confusion §2.2.2 exists to
//! prevent, appearing in the number an operator looks at first.
//!
//! Here a total is [`Option`]: `None` when any queue in it is unknown, and
//! `queues_unknown` says how many. Recorded as §9.8.

use crate::config::Thresholds;
use crate::flow_queues::FlowQueues;
use crate::flows::Flow;
use crate::health::{ContainerState, Health, QueueDepths};
use crate::observe::{Container, Exception, RetryDelay};

/// One flow, as the page shows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlowRow {
    /// The `WORKFLOW_ID` (§3.1.1).
    pub id: &'static str,
    /// What an operator reads.
    pub label: &'static str,
    /// The source system.
    pub source: &'static str,
    /// The destination.
    pub destination: &'static str,
    /// The ingress port.
    pub source_port: u16,
    /// The transformer, when there is one.
    pub transformer: Option<&'static str>,
    /// This flow's health (§3.2).
    #[serde(serialize_with = "health_string")]
    pub health: Health,
    /// Messages waiting, or `None` when that could not be read.
    ///
    /// Server-rendered by `overview.html` and `flows.html`. The JSON API
    /// also carries [`FlowRow::pre_queue`] and [`FlowRow::post_queue`],
    /// which is what `dashboard.js` reads — see those fields.
    pub active: Option<u64>,
    /// Dead-lettered messages, or `None`.
    pub dlq: Option<u64>,
    /// The queue **before** the transformer, as `dashboard.js` reads it.
    ///
    /// §2.2 makes the JSON shapes a contract with the browser, and
    /// `dashboard.js` sums `pre_queue.active + post_queue.active` for the
    /// flow card's total. It reads them with a `|| {}` fallback, so a
    /// missing pair does not raise — it silently renders **zero for every
    /// flow**, which is a wrong number that looks like a right one. See
    /// §2.3.1a.
    pub pre_queue: FlowQueue,
    /// The queue **after** the transformer.
    pub post_queue: FlowQueue,
    /// The subscriptions that feed the flow (§3.4.5), which `dashboard.js`
    /// also folds into the total.
    ///
    /// Present when there are none, because the script reduces over it, and an
    /// absent array and an empty one are the same to `|| []` only by luck.
    pub subscriptions: Vec<FlowQueue>,
    /// The flow's container apps that are not running (§3.7), for the page.
    #[serde(skip)]
    pub stopped: Vec<String>,
    /// What could not be seen, in words (§3.7.4), for the page.
    #[serde(skip)]
    pub unseen: Vec<String>,
}

/// One of a flow's two queues, in the shape `dashboard.js` expects
/// (§2.3.1a).
///
/// Distinct from [`QueueRow`], which is the estate-wide queue table and
/// uses the broker's own longer key names. The two are different shapes
/// because the script reads them differently, not by accident.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlowQueue {
    /// The queue name, or `None` when it is not known.
    ///
    /// `updateQueueNode` returns early on a falsy `name`, so `None` means
    /// "draw nothing" rather than "draw an empty node".
    pub name: Option<String>,
    /// Messages waiting. `0` rather than `None`: the script does arithmetic
    /// on this and `null` would poison the sum.
    pub active: u64,
    /// Dead-lettered messages.
    pub dlq: u64,
    /// Whether the queue's depths were read. When not, the two numbers are
    /// placeholders and `health` is `unknown`.
    pub exists: bool,
    /// The health class the script puts on the node box.
    pub health: &'static str,
}

impl FlowQueue {
    /// A queue that was not found.
    const fn absent() -> Self {
        Self {
            name: None,
            active: 0,
            dlq: 0,
            exists: false,
            health: "healthy",
        }
    }

    /// A queue the flow has, which may not have been read.
    fn named(name: &str, depths: QueueDepths, thresholds: Thresholds) -> Self {
        Self {
            name: Some(name.to_owned()),
            active: depths.active.unwrap_or(0),
            dlq: depths.dead_letter.unwrap_or(0),
            exists: depths.is_known(),
            health: crate::health::assess(depths, &[], thresholds).css_class(),
        }
    }
}

/// Serialise [`Health`] as the lowercase string `dashboard.js` expects.
// serde calls `serialize_with` functions with a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn health_string<S: serde::Serializer>(health: &Health, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(health.css_class())
}

/// The headline numbers (§2.2).
///
/// Every total is optional. See this module's documentation: a `0` that
/// might mean "I could not look" is worse than no number at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Kpis {
    /// Messages waiting across every queue, or `None` if any is unknown.
    pub total_active_messages: Option<u64>,
    /// Dead-lettered messages across every queue, or `None`.
    pub total_dlq_messages: Option<u64>,
    /// How many queues could not be read at all.
    ///
    /// The flag §2.2.2 asks for: a browser renders "unavailable" from this
    /// rather than inferring it from a zero.
    pub queues_unknown: usize,
    /// Exceptions in the last hour, at most
    /// [`EXCEPTIONS_LIMIT`](crate::kql::EXCEPTIONS_LIMIT), or `None` when they
    /// could not be read.
    pub exception_count_1h: Option<usize>,
    /// Flows in each state.
    pub flows_healthy: usize,
    /// Flows in each state.
    pub flows_warning: usize,
    /// Flows in each state.
    pub flows_critical: usize,
    /// Flows in each state.
    pub flows_unknown: usize,
}

/// The whole overview payload.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Status {
    /// When this was built, RFC 3339.
    pub refreshed_at: String,
    /// The estate's health, rolled up (§3.2).
    #[serde(serialize_with = "health_string")]
    pub system_health: Health,
    /// Whether Azure was reachable at all (§2.2.2).
    ///
    /// `false` means every number below is a placeholder. The browser
    /// renders "unavailable"; it does not render zeroes.
    pub azure_configured: bool,
    /// The headline numbers.
    pub kpis: Kpis,
    /// One row per flow.
    pub flows: Vec<FlowRow>,
    /// One row per queue (§2.3.1) — `dashboard.js` renders the queue table
    /// from this, so it is part of the payload rather than only
    /// `/api/servicebus-metrics`.
    pub queues: Vec<QueueRow>,
    /// The five most recent exceptions. Empty says nothing when
    /// `kpis.exception_count_1h` is absent.
    pub recent_exceptions: Vec<Exception>,
    /// The most recent retry delay per flow. Empty says nothing when
    /// `retry_delay_kpis` is absent.
    pub retry_delays: Vec<RetryDelay>,
    /// The retry panel's headline numbers (§2.3.1).
    pub retry_delay_kpis: RetryKpis,
}

/// One queue, as `dashboard.js` renders it (§2.3.1).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct QueueRow {
    /// The queue's name.
    pub name: String,
    /// Messages waiting, or `null` when it could not be read.
    pub active_message_count: Option<u64>,
    /// Dead-lettered messages, or `null`.
    pub dead_letter_message_count: Option<u64>,
}

/// The retry panel's numbers (§2.3.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct RetryKpis {
    /// Flows whose most recent retry delay exceeded a minute, or `None` when the
    /// delays could not be read.
    pub flows_over_1m: Option<usize>,
    /// Flows reporting a retry delay at all, or `None`.
    pub flows_reporting: Option<usize>,
}

/// How many exceptions the overview shows.
const RECENT_EXCEPTIONS: usize = 5;

/// Build the payload (§2.2, §3.2).
///
/// Pure: everything it needs has already been fetched, so the whole of §3's
/// health logic is testable without an Azure client or a clock.
///
/// # Examples
///
/// With nothing configured, every flow is Unknown and no total is invented:
///
/// ```
/// use dashboard::config::Thresholds;
/// use dashboard::health::Health;
/// use dashboard::status::build;
///
/// let status = build(
///     &Default::default(),
///     &Default::default(),
///     &Default::default(),
///     &[],
///     None,
///     None,
///     Thresholds::default(),
///     false,
///     "2026-08-21T09:15:00Z".to_string(),
/// );
///
/// assert_eq!(status.system_health, Health::Unknown);
/// assert!(!status.azure_configured);
/// assert_eq!(status.kpis.total_active_messages, None, "not zero");
/// assert_eq!(status.kpis.exception_count_1h, None);
/// assert_eq!(status.kpis.flows_unknown, status.flows.len());
/// ```
#[must_use]
// The things the page is made of; a struct would name them twice.
#[allow(clippy::too_many_arguments)]
pub fn build(
    depths: &std::collections::BTreeMap<String, QueueDepths>,
    subscriptions: &std::collections::BTreeMap<String, QueueDepths>,
    queues: &FlowQueues,
    containers: &[Container],
    exceptions: Option<&[Exception]>,
    retry_delays: Option<&[RetryDelay]>,
    thresholds: Thresholds,
    azure_configured: bool,
    refreshed_at: String,
) -> Status {
    let rows: Vec<FlowRow> = queues
        .flows()
        .iter()
        .map(|flow| flow_row(flow, depths, subscriptions, queues, containers, thresholds))
        .collect();

    let all: Vec<QueueDepths> = depths.values().copied().collect();

    // No queues reported at all is *unknown*, not an estate with zero
    // messages on it — `total` over an empty iterator is `Some(0)`, which
    // is the right answer to "what is the sum" and the wrong answer to
    // "how many messages are waiting". This is the module's own defect,
    // caught by its own test; see `flow_row` for the same guard one level
    // down.
    let totals = |pick: fn(&QueueDepths) -> Option<u64>| {
        if all.is_empty() {
            None
        } else {
            total(all.iter().map(pick))
        }
    };

    Status {
        refreshed_at,
        // §3.2 rolled up. `Health`'s ordering is worst-first, so the
        // minimum is the worst — which is what an estate's health is.
        system_health: rows
            .iter()
            .map(|row| row.health)
            .min()
            .unwrap_or(Health::Unknown),
        azure_configured,
        kpis: Kpis {
            total_active_messages: totals(|d| d.active),
            total_dlq_messages: totals(|d| d.dead_letter),
            queues_unknown: all.iter().filter(|d| !d.is_known()).count(),
            exception_count_1h: exceptions.map(<[Exception]>::len),
            flows_healthy: count_of(&rows, Health::Healthy),
            flows_warning: count_of(&rows, Health::Warning),
            flows_critical: count_of(&rows, Health::Critical),
            flows_unknown: count_of(&rows, Health::Unknown),
        },
        flows: rows,
        queues: depths
            .iter()
            .map(|(name, depths)| QueueRow {
                name: name.clone(),
                active_message_count: depths.active,
                dead_letter_message_count: depths.dead_letter,
            })
            .collect(),
        recent_exceptions: exceptions
            .unwrap_or_default()
            .iter()
            .take(RECENT_EXCEPTIONS)
            .cloned()
            .collect(),
        retry_delay_kpis: RetryKpis {
            flows_over_1m: retry_delays.map(|delays| {
                delays
                    .iter()
                    .filter(|delay| delay.delay_seconds.is_some_and(|seconds| seconds > 60.0))
                    .count()
            }),
            flows_reporting: retry_delays.map(<[RetryDelay]>::len),
        },
        retry_delays: retry_delays.unwrap_or_default().to_vec(),
    }
}

/// Sum, or `None` if anything is missing.
///
/// The correction this module's documentation describes: a partial sum
/// presented as a total is a wrong number that looks like a right one.
fn total<I: IntoIterator<Item = Option<u64>>>(values: I) -> Option<u64> {
    let mut sum = 0_u64;
    for value in values {
        sum = sum.checked_add(value?)?;
    }
    Some(sum)
}

/// How many rows are in this state.
fn count_of(rows: &[FlowRow], health: Health) -> usize {
    rows.iter().filter(|row| row.health == health).count()
}

/// What keeps a flow from being called healthy, in words (§3.7.4).
fn not_seen<'a>(
    queues: impl Iterator<Item = (&'a String, QueueDepths)>,
    apps: &[(&String, ContainerState)],
    uncontained: bool,
) -> Vec<String> {
    let mut unseen: Vec<String> = Vec::new();
    let mut any = false;
    for (name, depths) in queues {
        any = true;
        if depths.active.is_none() || depths.dead_letter.is_none() {
            unseen.push(format!("{name} could not be read"));
        }
    }
    if !any {
        unseen.push("no queue or subscription is configured".to_string());
    }
    if uncontained {
        unseen.push("no container app is configured for its transformer".to_string());
    }
    for (name, state) in apps {
        if *state == ContainerState::Unknown {
            unseen.push(format!("{name} was not reported"));
        }
    }
    unseen
}

/// One flow's row.
fn flow_row(
    flow: &'static Flow,
    depths: &std::collections::BTreeMap<String, QueueDepths>,
    subscriptions: &std::collections::BTreeMap<String, QueueDepths>,
    queues: &FlowQueues,
    containers: &[Container],
    thresholds: Thresholds,
) -> FlowRow {
    // §3.4 — by whole name, from the configuration. A queue that was mapped
    // and not reported is unknown, and so is the flow.
    let pair = queues.of(flow.workflow_id).cloned().unwrap_or_default();
    let depths_of = |name: &String| {
        depths
            .get(name)
            .copied()
            .unwrap_or_else(QueueDepths::unknown)
    };
    let fed_by: Vec<(&String, QueueDepths)> = pair
        .subscriptions
        .iter()
        .map(|name| {
            let read = subscriptions.get(name).copied();
            (name, read.unwrap_or_else(QueueDepths::unknown))
        })
        .collect();
    let mine: Vec<QueueDepths> = [&pair.pre, &pair.post]
        .into_iter()
        .flatten()
        .map(depths_of)
        .chain(fed_by.iter().map(|(_, depths)| *depths))
        .collect();

    // A flow with no queue at all knows nothing, rather than summing an empty
    // list to zero.
    let combined = if mine.is_empty() {
        QueueDepths::unknown()
    } else {
        QueueDepths {
            active: total(mine.iter().map(|d| d.active)),
            dead_letter: total(mine.iter().map(|d| d.dead_letter)),
        }
    };

    // §3.5 — by whole name too. A transformer nobody configured a container for
    // is one whose state is not known.
    let apps: Vec<(&String, ContainerState)> = queues
        .containers_of(flow.workflow_id)
        .iter()
        .map(|name| {
            let state = containers
                .iter()
                .find(|container| container.name == *name)
                .map_or(ContainerState::Unknown, |container| container.state);
            (name, state)
        })
        .collect();
    let mut states: Vec<ContainerState> = apps.iter().map(|(_, state)| *state).collect();
    let uncontained = states.is_empty() && flow.transformer.is_some();
    if uncontained {
        states.push(ContainerState::Unknown);
    }
    // §3.3a — what was read can condemn a flow; it cannot clear one. Without
    // this, one unreadable queue hid the dead letters on the flow's other one.
    let read = QueueDepths {
        active: total(mine.iter().filter_map(|d| d.active).map(Some)),
        dead_letter: total(mine.iter().filter_map(|d| d.dead_letter).map(Some)),
    };
    let health = match crate::health::assess(combined, &states, thresholds) {
        Health::Unknown => match crate::health::assess(read, &states, thresholds) {
            tripped @ (Health::Critical | Health::Warning) => tripped,
            Health::Unknown | Health::Healthy => Health::Unknown,
        },
        decided => decided,
    };

    // §2.3.1a — `dashboard.js` reads a queue *pair*, not a combined total.
    let side = |name: &Option<String>| {
        name.as_ref().map_or_else(FlowQueue::absent, |name| {
            FlowQueue::named(name, depths_of(name), thresholds)
        })
    };
    let pre_queue = side(&pair.pre);
    let post_queue = side(&pair.post);

    let read_from = [&pair.pre, &pair.post]
        .into_iter()
        .flatten()
        .map(|name| (name, depths_of(name)))
        .chain(fed_by.iter().map(|(name, depths)| (*name, *depths)));
    let unseen = not_seen(read_from, &apps, uncontained);

    FlowRow {
        id: flow.workflow_id,
        label: flow.label,
        source: flow.source,
        destination: flow.destination,
        source_port: flow.port,
        transformer: flow.transformer,
        health,
        stopped: apps
            .iter()
            .filter(|(_, state)| *state == ContainerState::NotRunning)
            .map(|(name, _)| (*name).clone())
            .collect(),
        unseen,
        pre_queue,
        post_queue,
        subscriptions: fed_by
            .into_iter()
            .map(|(name, depths)| FlowQueue::named(name, depths, thresholds))
            .collect(),
        active: combined.active,
        dlq: combined.dead_letter,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::flows::FLOWS;

    const NOW: &str = "2026-08-21T09:15:00Z";

    fn depths(entries: &[(&str, QueueDepths)]) -> BTreeMap<String, QueueDepths> {
        entries
            .iter()
            .map(|(name, depths)| ((*name).to_string(), *depths))
            .collect()
    }

    /// Every flow with one queue, `local-{id}-ingress`.
    fn estate() -> FlowQueues {
        FlowQueues::parse(
            FLOWS
                .iter()
                .map(|f| format!("{0}.post=local-{0}-ingress", f.workflow_id)),
        )
        .unwrap()
        .with_containers(
            FLOWS
                .iter()
                .filter_map(|f| Some(format!("{}={}", f.workflow_id, f.transformer?))),
        )
        .unwrap()
    }

    fn built(
        depths: &BTreeMap<String, QueueDepths>,
        containers: &[Container],
        configured: bool,
    ) -> Status {
        built_with(&estate(), depths, containers, configured)
    }

    fn built_with(
        queues: &FlowQueues,
        depths: &BTreeMap<String, QueueDepths>,
        containers: &[Container],
        configured: bool,
    ) -> Status {
        build(
            depths,
            &BTreeMap::new(),
            queues,
            containers,
            configured.then_some(&[]),
            configured.then_some(&[]),
            Thresholds::default(),
            configured,
            NOW.to_string(),
        )
    }

    #[test]
    fn with_no_azure_every_flow_is_unknown_and_no_total_is_invented() {
        // spec/15-dashboard.md §1.2, §2.2.2 and §8.1.
        let status = built(&BTreeMap::new(), &[], false);

        assert_eq!(status.system_health, Health::Unknown);
        assert!(!status.azure_configured);
        assert_eq!(status.kpis.total_active_messages, None);
        assert_eq!(status.kpis.total_dlq_messages, None);
        assert_eq!(status.kpis.flows_unknown, FLOWS.len());
        assert_eq!(status.kpis.flows_healthy, 0);
        assert_eq!(status.flows.len(), FLOWS.len());
    }

    #[test]
    fn an_unreadable_queue_makes_the_total_absent_rather_than_wrong() {
        // §9.8 — THE test of this file, and the correction to the Python.
        //
        // `sum(q.get("active_message_count", 0) ...)` treats a queue it
        // could not read as empty, so an operations centre sees "3 messages
        // waiting" during a management API outage and cannot tell that from
        // a quiet estate. It is the first number on the page.
        let mixed = depths(&[
            ("local-phw-to-mpi-ingress", QueueDepths::known(3, 0)),
            ("local-pims-to-mpi-ingress", QueueDepths::unknown()),
        ]);

        let status = built(&mixed, &[], true);

        assert_eq!(
            status.kpis.total_active_messages, None,
            "a partial sum must not be presented as a total"
        );
        assert_eq!(status.kpis.queues_unknown, 1, "and the page can say why");
    }

    #[test]
    fn totals_are_summed_when_everything_is_known() {
        let all_known = depths(&[
            ("local-phw-to-mpi-ingress", QueueDepths::known(3, 1)),
            ("local-pims-to-mpi-ingress", QueueDepths::known(4, 0)),
        ]);

        let status = built(&all_known, &[], true);

        assert_eq!(status.kpis.total_active_messages, Some(7));
        assert_eq!(status.kpis.total_dlq_messages, Some(1));
        assert_eq!(status.kpis.queues_unknown, 0);
    }

    #[test]
    fn the_system_health_is_the_worst_flow() {
        // §3.2, rolled up: critical beats warning beats unknown beats
        // healthy, which is the order an operator triages in.
        let one_critical: BTreeMap<String, QueueDepths> = FLOWS
            .iter()
            .map(|f| {
                let dead = if f.workflow_id == "phw-to-mpi" { 5 } else { 0 };
                (
                    format!("local-{}-ingress", f.workflow_id),
                    QueueDepths::known(0, dead),
                )
            })
            .collect();

        let status = built(&one_critical, &[], true);

        assert_eq!(status.system_health, Health::Critical);
        assert_eq!(status.kpis.flows_critical, 1, "PHW, on its dead-letters");

        // A flow with a transformer is unknown, not healthy: no container was
        // reported for it, so §3.2's container row cannot be decided. PHW has
        // one too, but its dead-letters make it Critical whatever the
        // container is doing.
        let transformed = FLOWS.iter().filter(|f| f.transformer.is_some()).count();
        assert_eq!(status.kpis.flows_unknown, transformed - 1);
        assert_eq!(status.kpis.flows_healthy, FLOWS.len() - transformed);
    }

    #[test]
    fn an_unreadable_queue_does_not_hide_the_dead_letters_on_the_other() {
        // §3.3a. The two were added up first, so a flow with 5 dead letters
        // and one queue that did not answer read Unknown.
        let queues = FlowQueues::parse(["phw-to-mpi.pre=a", "phw-to-mpi.post=b"]).unwrap();
        let health_with = |read: QueueDepths| {
            let status = built_with(&queues, &depths(&[("a", read)]), &[], true);
            let phw = status.flows.into_iter().find(|f| f.id == "phw-to-mpi");
            phw.unwrap()
        };

        let phw = health_with(QueueDepths::known(0, 5));
        assert_eq!(phw.health, Health::Critical);
        assert_eq!(phw.dlq, None, "the total is still not known");
        assert!(phw.unseen.contains(&"b could not be read".to_string()));

        assert_eq!(
            health_with(QueueDepths::known(12, 0)).health,
            Health::Warning
        );
        // And what was read never clears it.
        assert_eq!(
            health_with(QueueDepths::known(0, 0)).health,
            Health::Unknown
        );
    }

    #[test]
    fn only_the_flows_this_environment_runs_are_shown() {
        // §3.6.
        let queues = FlowQueues::default().showing(["wds-to-cdr"]).unwrap();
        let status = built_with(&queues, &BTreeMap::new(), &[], true);

        assert_eq!(status.flows.len(), 1);
        assert_eq!(status.flows[0].id, "wds-to-cdr");
        assert_eq!(status.kpis.flows_unknown, 1);
    }

    #[test]
    fn a_healthy_estate_reads_healthy() {
        let quiet: BTreeMap<String, QueueDepths> = FLOWS
            .iter()
            .map(|f| {
                (
                    format!("local-{}-ingress", f.workflow_id),
                    QueueDepths::known(0, 0),
                )
            })
            .collect();

        // Every transformer running, so no container row trips.
        let containers: Vec<Container> = FLOWS
            .iter()
            .filter_map(|f| f.transformer)
            .map(|name| Container {
                name: name.to_string(),
                state: ContainerState::Running,
                replicas: Some(1),
                restarts: Some(0),
            })
            .collect();

        let status = built(&quiet, &containers, true);

        assert_eq!(status.system_health, Health::Healthy);
        assert_eq!(status.kpis.flows_healthy, FLOWS.len());
        assert_eq!(status.kpis.total_active_messages, Some(0));
    }

    #[test]
    fn a_flow_with_no_queue_in_the_map_is_unknown_not_zero() {
        // Summing an empty list gives zero, and zero would read as a
        // healthy queue. A flow nobody reported on is a flow nobody knows
        // about.
        let only_phw = depths(&[("local-phw-to-mpi-ingress", QueueDepths::known(0, 0))]);

        let status = built(&only_phw, &[], true);

        let phw = status.flows.iter().find(|f| f.id == "phw-to-mpi").unwrap();
        let pims = status.flows.iter().find(|f| f.id == "pims-to-mpi").unwrap();

        // PHW has a queue but its transformer is unaccounted for.
        assert_eq!(phw.active, Some(0));

        assert_eq!(pims.health, Health::Unknown);
        assert_eq!(pims.active, None, "not Some(0)");
        assert_eq!(pims.dlq, None);
    }

    #[test]
    fn a_flows_queues_are_added_together() {
        // A flow has a pre-transform and a post-transform queue
        // (`spec/01-architecture.md` §2.1), and the row shows the flow.
        let two = depths(&[
            ("local-phw-to-mpi-pre", QueueDepths::known(2, 0)),
            ("local-phw-to-mpi-post", QueueDepths::known(3, 1)),
        ]);

        let queues = FlowQueues::parse([
            "phw-to-mpi.pre=local-phw-to-mpi-pre",
            "phw-to-mpi.post=local-phw-to-mpi-post",
        ])
        .unwrap();

        let status = built_with(&queues, &two, &[], true);
        let phw = status.flows.iter().find(|f| f.id == "phw-to-mpi").unwrap();

        assert_eq!(phw.active, Some(5));
        assert_eq!(phw.dlq, Some(1));
        assert_eq!(phw.health, Health::Critical, "one dead-letter");
    }

    #[test]
    fn a_stopped_transformer_makes_its_flow_critical() {
        // §3.2's container row.
        let quiet = depths(&[("local-phw-to-mpi-ingress", QueueDepths::known(0, 0))]);
        let stopped = vec![Container {
            name: "hl7-phw-transformer".to_string(),
            state: ContainerState::NotRunning,
            replicas: Some(0),
            restarts: Some(4),
        }];

        let status = built(&quiet, &stopped, true);
        let phw = status.flows.iter().find(|f| f.id == "phw-to-mpi").unwrap();

        assert_eq!(phw.health, Health::Critical);
    }

    #[test]
    fn only_five_exceptions_reach_the_overview() {
        // §2.2's payload. The exceptions *page* shows 200; the overview
        // shows five, and the KPI counts them all.
        let many: Vec<Exception> = (0..12)
            .map(|n| Exception {
                timestamp: format!("2026-08-21T09:{n:02}:00Z"),
                kind: "ValueError".to_string(),
                outer_message: format!("boom {n}"),
                severity_level: Some(3),
                app_name: "phw-hl7-server".to_string(),
                operation_id: format!("op{n}"),
            })
            .collect();

        let status = build(
            &BTreeMap::new(),
            &BTreeMap::new(),
            &estate(),
            &[],
            Some(&many),
            Some(&[]),
            Thresholds::default(),
            true,
            NOW.to_string(),
        );

        assert_eq!(status.recent_exceptions.len(), 5);
        assert_eq!(
            status.kpis.exception_count_1h,
            Some(12),
            "the count is not capped"
        );
        assert_eq!(status.recent_exceptions[0].outer_message, "boom 0");
    }

    #[test]
    fn a_query_that_did_not_run_is_not_none_found() {
        // §4.2.1. Everything else was read, so only the logs are unknown.
        let quiet = depths(&[("in", QueueDepths::known(0, 0))]);
        let built = |exceptions, retries| {
            build(
                &quiet,
                &BTreeMap::new(),
                &estate(),
                &[],
                exceptions,
                retries,
                Thresholds::default(),
                true,
                NOW.to_string(),
            )
        };

        let failed = built(None, None);
        assert_eq!(failed.kpis.exception_count_1h, None);
        assert_eq!(failed.retry_delay_kpis.flows_over_1m, None);
        assert_eq!(failed.retry_delay_kpis.flows_reporting, None);
        let json = serde_json::to_value(&failed).unwrap();
        assert!(json["kpis"]["exception_count_1h"].is_null(), "{json}");

        let quiet = built(Some(&[]), Some(&[]));
        assert_eq!(quiet.kpis.exception_count_1h, Some(0));
        assert_eq!(quiet.retry_delay_kpis.flows_over_1m, Some(0));
    }

    #[test]
    fn the_json_keys_are_the_ones_the_browser_reads() {
        // §2.3.1 and §8.5 — taken from `dashboard.js :: refreshData`, which
        // is the actual contract. A key it reads and this does not emit is
        // an undefined in the browser and a blank panel with nothing in the
        // console.
        let status = built(&BTreeMap::new(), &[], false);
        let json = serde_json::to_value(&status).expect("the status serialises");

        for key in [
            "refreshed_at",
            "system_health",
            "azure_configured",
            "kpis",
            "flows",
            "queues",
            "recent_exceptions",
            "retry_delays",
            "retry_delay_kpis",
        ] {
            assert!(json.get(key).is_some(), "{key} is missing: {json}");
        }

        // The retry panel's two numbers.
        for key in ["flows_over_1m", "flows_reporting"] {
            assert!(
                json["retry_delay_kpis"].get(key).is_some(),
                "{key} is missing: {json}"
            );
        }

        let kpis = json.get("kpis").unwrap();
        for key in [
            "total_active_messages",
            "total_dlq_messages",
            "queues_unknown",
            "exception_count_1h",
            "flows_healthy",
            "flows_warning",
            "flows_critical",
            "flows_unknown",
        ] {
            assert!(kpis.get(key).is_some(), "{key} is missing: {kpis}");
        }

        // §3.2's states render as the lowercase strings the CSS keys on.
        assert_eq!(json["system_health"], "unknown");
    }

    #[test]
    fn an_unknown_total_serialises_as_null_not_zero() {
        // The whole point, at the wire. A browser must be able to tell
        // these apart, and `null` is how.
        let status = built(&BTreeMap::new(), &[], false);
        let json = serde_json::to_string(&status).unwrap();

        assert!(json.contains(r#""total_active_messages":null"#), "{json}");
        assert!(!json.contains(r#""total_active_messages":0"#), "{json}");
    }

    #[test]
    fn a_total_that_would_overflow_is_absent_rather_than_wrapped() {
        // Not reachable with real queue depths, and one line to get right
        // rather than a panic in release and a wrong number in debug.
        let huge = depths(&[
            ("a-phw-to-mpi", QueueDepths::known(u64::MAX, 0)),
            ("b-phw-to-mpi", QueueDepths::known(1, 0)),
        ]);

        let status = built(&huge, &[], true);

        assert_eq!(status.kpis.total_active_messages, None);
    }

    #[test]
    fn a_flow_has_the_queues_it_is_configured_with() {
        // `spec/15-dashboard.md` §2.3.1a and §3.4, with the real local names.
        // Neither contains the `WORKFLOW_ID`, so matching on it found neither.
        let queues = FlowQueues::parse([
            "phw-to-mpi.pre=local-inthub-phw-transformer-ingress",
            "phw-to-mpi.post=local-inthub-mpi-sender-ingress",
            "wds-to-mpi.post=local-inthub-mpi-sender-ingress",
        ])
        .unwrap();
        let read = depths(&[
            (
                "local-inthub-phw-transformer-ingress",
                QueueDepths::known(4, 1),
            ),
            ("local-inthub-mpi-sender-ingress", QueueDepths::known(2, 0)),
        ]);

        let status = built_with(&queues, &read, &[], true);
        let flow = |id: &str| status.flows.iter().find(|f| f.id == id).unwrap();

        let phw = flow("phw-to-mpi");
        assert_eq!(
            phw.pre_queue.name.as_deref(),
            Some("local-inthub-phw-transformer-ingress")
        );
        assert_eq!((phw.pre_queue.active, phw.pre_queue.dlq), (4, 1));
        assert!(phw.pre_queue.exists);
        assert_eq!(phw.pre_queue.health, "critical");
        assert_eq!((phw.post_queue.active, phw.post_queue.dlq), (2, 0));
        assert_eq!(phw.post_queue.health, "healthy");
        assert_eq!(phw.active, Some(6));

        // §3.4.2 — shared by both flows, and one queue in the total.
        assert_eq!(flow("wds-to-mpi").active, Some(2));
        assert_eq!(status.kpis.total_active_messages, Some(6));

        // §3.4.3 — no entry.
        assert_eq!(flow("paris-to-mpi").health, Health::Unknown);
        assert_eq!(flow("paris-to-mpi").active, None);
    }

    #[test]
    fn a_queue_whose_name_only_resembles_the_flow_is_not_the_flows() {
        // §3.4.1.
        let queues = FlowQueues::parse(["phw-to-mpi.post=hub-mpi"]).unwrap();
        let read = depths(&[("hub-phw-to-mpi-archive", QueueDepths::known(9, 9))]);

        let status = built_with(&queues, &read, &[], true);
        let phw = status.flows.iter().find(|f| f.id == "phw-to-mpi").unwrap();

        assert_eq!(phw.active, None);
        assert_eq!(phw.health, Health::Unknown);
        assert_eq!(phw.post_queue.name.as_deref(), Some("hub-mpi"));
        assert!(!phw.post_queue.exists, "mapped, and not in the namespace");
        assert_eq!(phw.post_queue.health, "unknown");
    }

    #[test]
    fn a_container_is_found_by_its_whole_deployed_name() {
        // §3.5. The deployed name does not contain `hl7-phw-transformer`, so
        // looking for that inside it left the flow Unknown for good.
        let queues = FlowQueues::parse(["phw-to-mpi.post=q"])
            .unwrap()
            .with_containers(["phw-to-mpi=uks-dev-phw-hl7transformer-ca"])
            .unwrap();
        let quiet = depths(&[("q", QueueDepths::known(0, 0))]);
        let named = |name: &str, state| Container {
            name: name.to_string(),
            state,
            replicas: None,
            restarts: None,
        };
        let health = |containers: &[Container]| {
            let status = built_with(&queues, &quiet, containers, true);
            let phw = status.flows.iter().find(|f| f.id == "phw-to-mpi");
            phw.unwrap().health
        };

        let deployed = "uks-dev-phw-hl7transformer-ca";
        assert_eq!(
            health(&[named(deployed, ContainerState::Running)]),
            Health::Healthy
        );
        assert_eq!(
            health(&[named(deployed, ContainerState::NotRunning)]),
            Health::Critical
        );
        // One that only resembles it says nothing about it.
        assert_eq!(
            health(&[named(
                "uks-dev-phw-hl7transformer-ca2",
                ContainerState::Running
            )]),
            Health::Unknown
        );
    }

    #[test]
    fn a_topic_fed_flow_is_judged_by_its_subscriptions() {
        // §3.4.5.
        let queues =
            FlowQueues::parse(["paris-to-mpi.sub=in/mpi", "paris-to-mpi.sub=in/store"]).unwrap();
        let row = |read: &[(&str, QueueDepths)]| {
            let status = build(
                &BTreeMap::new(),
                &depths(read),
                &queues,
                &[],
                Some(&[]),
                Some(&[]),
                Thresholds::default(),
                true,
                NOW.to_string(),
            );
            assert!(status.queues.is_empty(), "a subscription is not a queue");
            status
                .flows
                .into_iter()
                .find(|f| f.id == "paris-to-mpi")
                .unwrap()
        };

        let quiet = row(&[
            ("in/mpi", QueueDepths::known(2, 0)),
            ("in/store", QueueDepths::known(1, 0)),
        ]);
        assert_eq!((quiet.health, quiet.active), (Health::Healthy, Some(3)));
        assert_eq!(quiet.subscriptions.len(), 2);
        assert_eq!(quiet.subscriptions[0].name.as_deref(), Some("in/mpi"));
        assert_eq!(quiet.subscriptions[0].active, 2);
        assert_eq!(quiet.pre_queue.name, None);

        let dead = row(&[
            ("in/mpi", QueueDepths::known(0, 1)),
            ("in/store", QueueDepths::known(0, 0)),
        ]);
        assert_eq!(dead.health, Health::Critical);

        // One that was not read leaves the flow unknown, not smaller.
        let part = row(&[("in/mpi", QueueDepths::known(2, 0))]);
        assert_eq!((part.health, part.active), (Health::Unknown, None));
        assert!(!part.subscriptions[1].exists);
    }
}
