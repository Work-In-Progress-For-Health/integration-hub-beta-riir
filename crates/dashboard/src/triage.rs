//! What needs attention, worst first.
//!
//! Implements `spec/15-dashboard.md` §3.7: the top of the overview says which
//! flows are in trouble and **why**, so that an operator does not have to read
//! every row of every table to find the one that matters.

use crate::alarm::rules::Row;
use crate::config::Thresholds;
use crate::health::Health;
use crate::status::{FlowQueue, FlowRow, Status};

/// A retry delay longer than this is worth saying (§3.7.2).
const LONG_RETRY_SECONDS: f64 = 60.0;

/// One flow in trouble, or one alarm with no flow on the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// What an operator reads.
    pub label: String,
    /// The `WORKFLOW_ID`.
    pub id: String,
    /// `Critical` or `Warning`.
    pub severity: Health,
    /// Every reason, the flow's own first.
    pub reasons: Vec<String>,
}

/// What each alarm watches for, in words.
fn alarm_name(partition: &str) -> &'static str {
    match partition {
        "alarm1" => "Alarm 1 (nothing received)",
        "alarm2" => "Alarm 2 (nothing sent)",
        _ => "Alarm 3 (failures)",
    }
}

/// The queues and subscriptions of a flow holding some of what `pick` counts:
/// how many in all, and `name (count)` for each. `None` when there are none,
/// or too many to add up.
fn holding(flow: &FlowRow, pick: fn(&FlowQueue) -> u64) -> Option<(u64, String)> {
    let held: Vec<(&str, u64)> = [&flow.pre_queue, &flow.post_queue]
        .into_iter()
        .chain(&flow.subscriptions)
        .filter_map(|queue| Some((queue.name.as_deref()?, pick(queue))))
        .filter(|(_, count)| *count > 0)
        .collect();
    let total = held
        .iter()
        .try_fold(0_u64, |sum, (_, count)| sum.checked_add(*count))?;
    let places: Vec<String> = held
        .iter()
        .map(|(name, count)| format!("{name} ({count})"))
        .collect();
    (total > 0).then(|| (total, places.join(", ")))
}

/// Why §3.2 calls a flow Critical or Warning.
fn flow_reasons(flow: &FlowRow, thresholds: Thresholds) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some((total, places)) = holding(flow, |queue| queue.dlq)
        && total >= thresholds.dlq_warning
    {
        reasons.push(format!("{total} dead-lettered: {places}"));
    }
    if let Some((total, places)) = holding(flow, |queue| queue.active)
        && total >= thresholds.queue_warning.min(thresholds.queue_critical)
    {
        reasons.push(format!("{total} waiting: {places}"));
    }
    reasons.extend(
        flow.stopped
            .iter()
            .map(|name| format!("container app {name} is not running")),
    );
    reasons
}

/// Everything wrong, worst first and then in the order of the flow table
/// (§3.7.1).
#[must_use]
pub fn needs_attention(
    status: &Status,
    alarms: &[(&'static str, Vec<Row>)],
    thresholds: Thresholds,
) -> Vec<Issue> {
    let mut issues: Vec<Issue> = Vec::new();
    for flow in &status.flows {
        if matches!(flow.health, Health::Critical | Health::Warning) {
            issues.push(Issue {
                label: flow.label.to_string(),
                id: flow.id.to_string(),
                severity: flow.health,
                reasons: flow_reasons(flow, thresholds),
            });
        }
    }

    // §3.7.3 — an alarm whose cooldown is running is still in alarm. The
    // background evaluation starts the cooldown within a minute, so showing
    // only `Critical` rules would lose nearly all of them.
    for (partition, rows) in alarms {
        for row in rows.iter().filter(|row| row.outcome.status.is_in_alarm()) {
            add(
                &mut issues,
                status,
                &row.rule.workflow_id,
                &row.rule.display_name,
                Health::Critical,
                format!("{}: {}", alarm_name(partition), row.rule.display_name),
            );
        }
    }

    for delay in &status.retry_delays {
        if let Some(seconds) = delay.delay_seconds
            && seconds > LONG_RETRY_SECONDS
        {
            add(
                &mut issues,
                status,
                &delay.workflow_id,
                &delay.workflow_id,
                Health::Warning,
                format!("a sender is waiting {seconds:.0} seconds between attempts"),
            );
        }
    }

    // Stable, so flows of one severity keep the order they were found in.
    issues.sort_by_key(|issue| issue.severity);
    issues
}

/// Add a reason to the flow's issue, or start one.
fn add(
    issues: &mut Vec<Issue>,
    status: &Status,
    id: &str,
    otherwise: &str,
    severity: Health,
    reason: String,
) {
    if let Some(issue) = issues.iter_mut().find(|issue| issue.id == id) {
        issue.severity = issue.severity.min(severity);
        issue.reasons.push(reason);
        return;
    }
    let label = status
        .flows
        .iter()
        .find(|flow| flow.id == id)
        .map_or(otherwise, |flow| flow.label);
    issues.push(Issue {
        label: label.to_string(),
        id: id.to_string(),
        severity,
        reasons: vec![reason],
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::alarm::{Outcome, RuleConfig, Status as AlarmStatus};
    use crate::flow_queues::FlowQueues;
    use crate::health::{ContainerState, QueueDepths};
    use crate::observe::{Container, RetryDelay};

    /// PHW and WDS → MPI, with these depths on their queues.
    fn status(
        entries: &[(&str, QueueDepths)],
        containers: &[Container],
        retries: &[RetryDelay],
    ) -> Status {
        let queues = FlowQueues::parse([
            "phw-to-mpi.pre=in",
            "phw-to-mpi.post=out",
            "wds-to-mpi.post=wds",
        ])
        .unwrap()
        .with_containers(["phw-to-mpi=phw-app"])
        .unwrap()
        .showing(["phw-to-mpi", "wds-to-mpi"])
        .unwrap();
        let depths: BTreeMap<String, QueueDepths> = entries
            .iter()
            .map(|(name, depths)| ((*name).to_string(), *depths))
            .collect();
        crate::status::build(
            &depths,
            &BTreeMap::new(),
            &queues,
            containers,
            Some(&[]),
            Some(retries),
            Thresholds::default(),
            true,
            String::new(),
        )
    }

    fn app(state: ContainerState) -> Container {
        Container {
            name: "phw-app".to_string(),
            state,
            replicas: None,
            restarts: None,
        }
    }

    fn rule(id: &str, status: AlarmStatus) -> Row {
        Row {
            rule: RuleConfig::for_test(id),
            outcome: Outcome {
                status,
                state: None,
                escalate: false,
                cooldown_remaining: None,
                pause_remaining: None,
            },
            pause: None,
            scheduled: None,
        }
    }

    const QUIET: [(&str, QueueDepths); 3] = [
        ("in", QueueDepths::known(0, 0)),
        ("out", QueueDepths::known(0, 0)),
        ("wds", QueueDepths::known(0, 0)),
    ];

    #[test]
    fn a_quiet_estate_needs_nothing() {
        let quiet = status(&QUIET, &[app(ContainerState::Running)], &[]);
        assert!(needs_attention(&quiet, &[], Thresholds::default()).is_empty());
    }

    #[test]
    fn a_flow_says_why_and_the_worst_is_first() {
        // §3.7.1, §3.7.2.
        let status = status(
            &[
                ("in", QueueDepths::known(8, 0)),
                ("out", QueueDepths::known(4, 0)),
                ("wds", QueueDepths::known(0, 2)),
            ],
            &[app(ContainerState::Running)],
            &[],
        );
        let issues = needs_attention(&status, &[], Thresholds::default());

        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].id, "wds-to-mpi");
        assert_eq!(issues[0].severity, Health::Critical);
        assert_eq!(issues[0].reasons, ["2 dead-lettered: wds (2)"]);
        // Neither queue is over the limit by itself; the flow is.
        assert_eq!(issues[1].severity, Health::Warning);
        assert_eq!(issues[1].reasons, ["12 waiting: in (8), out (4)"]);
    }

    #[test]
    fn a_stopped_container_is_a_reason() {
        let status = status(&QUIET, &[app(ContainerState::NotRunning)], &[]);
        let issues = needs_attention(&status, &[], Thresholds::default());
        assert_eq!(issues[0].reasons, ["container app phw-app is not running"]);
    }

    #[test]
    fn every_critical_or_warning_flow_has_a_reason() {
        // §3.7.2 — an issue with no reason is a colour to be puzzled over.
        for active in [0, 9, 10, 49, 50] {
            for dead in [0, 1] {
                for state in [ContainerState::Running, ContainerState::NotRunning] {
                    let read = [("in", QueueDepths::known(active, dead))];
                    for depths in [&read[..], &[read[0], QUIET[1], QUIET[2]][..]] {
                        let status = status(depths, &[app(state)], &[]);
                        for issue in needs_attention(&status, &[], Thresholds::default()) {
                            assert!(!issue.reasons.is_empty(), "{active} {dead} {state:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn an_alarm_joins_its_flow_and_a_cooldown_does_not_hide_it() {
        // §3.7.3.
        let status = status(&QUIET, &[app(ContainerState::Running)], &[]);
        let alarms = [
            (
                "alarm1",
                vec![
                    rule("phw-to-mpi", AlarmStatus::Suppressed),
                    rule("wds-to-mpi", AlarmStatus::Paused),
                    rule("wds-to-mpi", AlarmStatus::Unknown),
                ],
            ),
            ("alarm3", vec![rule("phw-to-mpi", AlarmStatus::Critical)]),
            (
                "alarm2",
                vec![rule("not-a-flow-here", AlarmStatus::Critical)],
            ),
        ];
        let issues = needs_attention(&status, &alarms, Thresholds::default());

        assert_eq!(issues.len(), 2, "{issues:?}");
        assert_eq!(issues[0].label, "PHW → MPI");
        assert_eq!(issues[0].severity, Health::Critical);
        assert!(issues[0].reasons[0].starts_with("Alarm 1 (nothing received)"));
        assert!(issues[0].reasons[1].starts_with("Alarm 3 (failures)"));
        // A rule for a flow this page does not have is not dropped.
        assert_eq!(issues[1].id, "not-a-flow-here");
    }

    #[test]
    fn a_long_retry_is_a_warning() {
        let retry = |seconds| RetryDelay {
            workflow_id: "wds-to-mpi".to_string(),
            delay_seconds: seconds,
            attempt: None,
            queue: String::new(),
            microservice_id: String::new(),
            timestamp: String::new(),
        };
        let running = [app(ContainerState::Running)];
        for quiet in [None, Some(60.0)] {
            let status = status(&QUIET, &running, &[retry(quiet)]);
            assert!(needs_attention(&status, &[], Thresholds::default()).is_empty());
        }

        let status = status(&QUIET, &running, &[retry(Some(90.0))]);
        let issues = needs_attention(&status, &[], Thresholds::default());
        assert_eq!(issues[0].severity, Health::Warning);
        assert_eq!(
            issues[0].reasons,
            ["a sender is waiting 90 seconds between attempts"]
        );
    }
}
