//! Which replica may send an alarm e-mail.
//!
//! Implements `spec/15-dashboard.md` §5.9.5.
//!
//! Every replica evaluates every rule, so two of them find the same alarm at
//! the same moment. Before one sends, it writes its name and an end time beside
//! the rule in the shared state document, and only if nobody has changed that
//! document since it was read. The other then sees the name and does not send.
//!
//! The functions here decide; [`AlarmStore::update_state`] makes the decision
//! hold across processes. They are plain functions of the state so that each
//! case can be tested without a database.
//!
//! [`AlarmStore::update_state`]: crate::alarm::store::AlarmStore::update_state

use std::collections::BTreeMap;
use std::time::Duration;

use time::OffsetDateTime;

use crate::alarm::{RuleConfig, RuleState, minutes_between};

/// The longest a lease is given for, and the longest one that is believed.
///
/// A lease that ends later than this was written by a broken clock. Believing
/// it would silence the alarm until then, with nobody told.
pub const LONGEST: Duration = Duration::from_secs(3600);

/// The right to send one rule's e-mail, until a moment (§5.9.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// Whose it is: a new random name for every send.
    pub id: String,
    /// When it ends, whatever became of the process that took it.
    pub until: OffsetDateTime,
}

impl Lease {
    /// A new lease from `at`, for `length` or [`LONGEST`] if that is less.
    #[must_use]
    pub fn new(at: OffsetDateTime, length: Duration) -> Self {
        Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            // An end that cannot be represented is no lease: the send goes
            // ahead, and at worst two e-mails say the same thing.
            until: end(at, length.min(LONGEST)).unwrap_or(at),
        }
    }

    /// Whether this stops somebody else sending at `now`.
    fn holds(&self, now: OffsetDateTime) -> bool {
        self.until > now && end(now, LONGEST).is_none_or(|latest| self.until <= latest)
    }
}

/// `at` and `length` later, or `None` when that is not a date.
fn end(at: OffsetDateTime, length: Duration) -> Option<OffsetDateTime> {
    at.checked_add(time::Duration::try_from(length).ok()?)
}

/// Take the right to send `rule`'s e-mail, and say whether it was given.
///
/// Not given while another lease holds, or when another replica has sent within
/// the rule's gap. Nothing is changed then.
#[must_use]
pub fn claim(
    rules: &mut BTreeMap<String, RuleState>,
    rule: &RuleConfig,
    lease: &Lease,
    now: OffsetDateTime,
) -> bool {
    if let Some(held) = rules.get(&rule.id) {
        let sent = held
            .last_alarm_at
            .is_some_and(|last| minutes_between(last, now) < f64::from(rule.alerting_gap_minutes));
        let taken = held
            .lease
            .as_ref()
            .is_some_and(|other| other.id != lease.id && other.holds(now));
        if sent || taken {
            return false;
        }
    }
    rules.entry(rule.id.clone()).or_default().lease = Some(lease.clone());
    true
}

/// Record that the e-mail went at `at`, and give the lease up.
///
/// A later time that is already there is kept, and so is a lease that is
/// somebody else's: this one may have ended while its owner was still sending.
pub fn sent(
    rules: &mut BTreeMap<String, RuleState>,
    rule_id: &str,
    lease: &Lease,
    at: OffsetDateTime,
) {
    let state = rules.entry(rule_id.to_string()).or_default();
    state.last_alarm_at = state.last_alarm_at.max(Some(at));
    // Only a rule whose pause is over is sent (§5.1.2 step 2).
    state.paused_until = None;
    state.pause_reason = None;
    drop_lease(state, lease);
}

/// Give the lease up without having sent, so that the next evaluation tries
/// again (§5.9.3).
pub fn release(rules: &mut BTreeMap<String, RuleState>, rule_id: &str, lease: &Lease) {
    if let Some(state) = rules.get_mut(rule_id) {
        drop_lease(state, lease);
        if state.is_empty() {
            rules.remove(rule_id);
        }
    }
}

/// Remove `lease` from `state`, if it is the one there.
fn drop_lease(state: &mut RuleState, lease: &Lease) {
    if state.lease.as_ref().is_some_and(|held| held.id == lease.id) {
        state.lease = None;
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    const NOW: OffsetDateTime = datetime!(2026-08-19 10:00 UTC);
    const TWO_MINUTES: Duration = Duration::from_secs(120);

    fn after(minutes: i64) -> OffsetDateTime {
        NOW + time::Duration::minutes(minutes)
    }

    #[test]
    fn one_of_two_replicas_is_given_the_send() {
        // `spec/15-dashboard.md` §5.9.5.
        let rule = RuleConfig::for_test("r");
        let (mine, theirs) = (Lease::new(NOW, TWO_MINUTES), Lease::new(NOW, TWO_MINUTES));
        assert_ne!(mine.id, theirs.id);
        let mut rules = BTreeMap::new();

        assert!(claim(&mut rules, &rule, &mine, NOW));
        assert!(!claim(&mut rules, &rule, &theirs, NOW));
        assert_eq!(rules["r"].lease.as_ref(), Some(&mine), "unchanged");

        // Sent: the cooldown now stops the other, and the lease is gone.
        sent(&mut rules, "r", &mine, NOW);
        assert_eq!(rules["r"].lease, None);
        assert_eq!(rules["r"].last_alarm_at, Some(NOW));
        assert!(!claim(&mut rules, &rule, &theirs, after(59)));
        assert!(claim(&mut rules, &rule, &theirs, after(60)));
    }

    #[test]
    fn a_send_that_failed_or_a_process_that_died_leaves_the_alarm_to_the_next() {
        // §5.9.3 and §5.9.5.
        let rule = RuleConfig::for_test("r");
        let (first, next) = (Lease::new(NOW, TWO_MINUTES), Lease::new(NOW, TWO_MINUTES));

        let mut rules = BTreeMap::new();
        assert!(claim(&mut rules, &rule, &first, NOW));
        release(&mut rules, "r", &first);
        assert!(rules.is_empty(), "nothing is left behind");

        // Died: nobody gave it up, and it ends by itself.
        assert!(claim(&mut rules, &rule, &first, NOW));
        assert!(!claim(&mut rules, &rule, &next, after(1)));
        assert!(claim(&mut rules, &rule, &next, after(2)));

        // The first was only slow. It does not take the second's lease away.
        release(&mut rules, "r", &first);
        assert_eq!(rules["r"].lease.as_ref(), Some(&next));
        sent(&mut rules, "r", &first, NOW);
        assert_eq!(rules["r"].lease.as_ref(), Some(&next));
        // Nor does it move the time of the last e-mail back.
        sent(&mut rules, "r", &next, after(2));
        sent(&mut rules, "r", &first, NOW);
        assert_eq!(rules["r"].last_alarm_at, Some(after(2)));
    }

    #[test]
    fn a_lease_from_a_broken_clock_does_not_silence_the_alarm() {
        // §5.9.5 — an hour is the longest that is given, or believed.
        let rule = RuleConfig::for_test("r");
        let mut rules = BTreeMap::new();
        let mut wrong = Lease::new(NOW, Duration::MAX);
        assert_eq!(wrong.until, after(60));
        assert!(claim(&mut rules, &rule, &wrong, NOW));
        assert!(!claim(
            &mut rules,
            &rule,
            &Lease::new(NOW, TWO_MINUTES),
            NOW
        ));

        wrong.until = after(61);
        rules.entry("r".to_string()).or_default().lease = Some(wrong);
        assert!(claim(&mut rules, &rule, &Lease::new(NOW, TWO_MINUTES), NOW));

        // The end of time itself is no lease, and no panic.
        let last = time::PrimitiveDateTime::MAX.assume_utc();
        assert_eq!(Lease::new(last, TWO_MINUTES).until, last);
    }
}
