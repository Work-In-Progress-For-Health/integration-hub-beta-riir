//! Which queues, subscriptions and containers belong to which flow.
//!
//! Implements `spec/15-dashboard.md` §3.4 and §3.5.
//!
//! Configured rather than worked out from the names. A queue's name does not
//! carry the `WORKFLOW_ID`, and the MPI sender's queue serves four flows, so
//! any rule on names shows either nothing or another flow's depth.

use std::collections::{BTreeMap, BTreeSet};

use crate::flows::{FLOWS, Flow, flow};

/// The most characters Service Bus allows in a queue or topic name.
const MAX_QUEUE_NAME: usize = 260;

/// The most characters Service Bus allows in a subscription name.
const MAX_SUBSCRIPTION_NAME: usize = 50;

/// The most characters Azure allows in a container app's name.
const MAX_CONTAINER_NAME: usize = 32;

/// One flow's two queues, either of which may be absent (§2.3.1a), and the
/// subscriptions that feed it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueuePair {
    /// The queue before the transformer.
    pub pre: Option<String>,
    /// The queue before the sender.
    pub post: Option<String>,
    /// `{topic}/{subscription}` (§3.4.5), in the order configured.
    pub subscriptions: Vec<String>,
}

/// Which flows this environment runs (§3.6), and what is configured for every
/// one that has an entry (§3.4, §3.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowQueues {
    /// The flows shown, in the order of [`FLOWS`].
    shown: Vec<&'static Flow>,
    /// By `WORKFLOW_ID`, from `DASHBOARD_FLOW_QUEUES`.
    queues: BTreeMap<&'static str, QueuePair>,
    /// By `WORKFLOW_ID`, from `DASHBOARD_FLOW_CONTAINERS`.
    containers: BTreeMap<&'static str, Vec<String>>,
}

impl Default for FlowQueues {
    /// Every flow, and nothing configured for any.
    fn default() -> Self {
        Self {
            shown: FLOWS.iter().collect(),
            queues: BTreeMap::new(),
            containers: BTreeMap::new(),
        }
    }
}

impl FlowQueues {
    /// Read the entries of `DASHBOARD_FLOW_QUEUES`.
    ///
    /// # Errors
    ///
    /// The entry at fault and what is wrong with it (§3.4.4).
    ///
    /// # Examples
    ///
    /// ```
    /// use dashboard::flow_queues::FlowQueues;
    ///
    /// let queues = FlowQueues::parse([
    ///     "phw-to-mpi.pre=hub-phw-transformer-ingress",
    ///     "phw-to-mpi.post=hub-mpi-sender-ingress",
    ///     "wds-to-mpi.post=hub-mpi-sender-ingress",
    /// ])
    /// .unwrap();
    ///
    /// let phw = queues.of("phw-to-mpi").unwrap();
    /// assert_eq!(phw.pre.as_deref(), Some("hub-phw-transformer-ingress"));
    /// assert_eq!(queues.names().len(), 2, "a shared queue is one queue");
    /// assert!(queues.of("paris-to-mpi").is_none(), "not configured");
    ///
    /// assert!(FlowQueues::parse(["phw.pre=hub-phw"]).is_err());
    /// ```
    pub fn parse<I, T>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        let mut found: BTreeMap<&'static str, QueuePair> = BTreeMap::new();

        for entry in entries {
            let entry = entry.as_ref();
            let refuse = |why: &str| Err(format!("{entry}: {why}"));

            let Some(((id, side), queue)) = entry
                .split_once('=')
                .and_then(|(key, queue)| Some((key.trim().rsplit_once('.')?, queue.trim())))
            else {
                return refuse("not of the form WORKFLOW_ID.pre=QUEUE");
            };
            let Some(flow) = flow(id) else {
                return refuse("not a WORKFLOW_ID of a flow");
            };
            let pair = found.entry(flow.workflow_id).or_default();
            if side == "sub" {
                if !is_subscription_entity(queue) {
                    return refuse("not of the form TOPIC/SUBSCRIPTION");
                }
                if pair.subscriptions.iter().any(|known| known == queue) {
                    return refuse("the flow already has this subscription");
                }
                pair.subscriptions.push(queue.to_string());
                continue;
            }
            if !is_queue_name(queue) {
                return refuse("not a name a queue can have");
            }
            let slot = match side {
                "pre" => &mut pair.pre,
                "post" => &mut pair.post,
                _ => return refuse("the side is none of pre, post and sub"),
            };
            if slot.is_some() {
                return refuse("this side of the flow already has a queue");
            }
            *slot = Some(queue.to_string());
            if pair.pre == pair.post {
                return refuse("the flow has the same queue on both sides");
            }
        }

        Ok(Self {
            queues: found,
            ..Self::default()
        })
    }

    /// Show only the flows of `DASHBOARD_FLOWS`; all of them when it is empty
    /// (§3.6).
    ///
    /// # Errors
    ///
    /// The entry at fault: one that is no flow, or a flow left out that has a
    /// queue, a subscription or a container app configured (§3.6.2).
    ///
    /// # Examples
    ///
    /// ```
    /// use dashboard::flow_queues::FlowQueues;
    ///
    /// let queues = FlowQueues::default().showing(["wds-to-cdr", "phw-to-mpi"]).unwrap();
    /// let shown: Vec<_> = queues.flows().iter().map(|flow| flow.workflow_id).collect();
    /// assert_eq!(shown, ["phw-to-mpi", "wds-to-cdr"]);
    ///
    /// assert!(FlowQueues::default().showing(["phw"]).is_err());
    /// ```
    pub fn showing<I, T>(mut self, ids: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        let mut wanted: BTreeSet<&'static str> = BTreeSet::new();
        for id in ids {
            let id = id.as_ref().trim();
            let Some(flow) = flow(id) else {
                return Err(format!("{id}: not a WORKFLOW_ID of a flow"));
            };
            wanted.insert(flow.workflow_id);
        }
        if wanted.is_empty() {
            return Ok(self);
        }
        if let Some(left_out) = self
            .queues
            .keys()
            .chain(self.containers.keys())
            .find(|id| !wanted.contains(*id))
        {
            return Err(format!(
                "{left_out}: has queues or container apps configured and is not in the list"
            ));
        }
        self.shown.retain(|flow| wanted.contains(flow.workflow_id));
        Ok(self)
    }

    /// The flows shown (§3.6).
    #[must_use]
    pub fn flows(&self) -> &[&'static Flow] {
        &self.shown
    }

    /// Add the entries of `DASHBOARD_FLOW_CONTAINERS` (§3.5).
    ///
    /// # Errors
    ///
    /// The entry at fault and what is wrong with it (§3.5.3).
    ///
    /// # Examples
    ///
    /// ```
    /// use dashboard::flow_queues::FlowQueues;
    ///
    /// let queues = FlowQueues::default()
    ///     .with_containers(["phw-to-mpi=uks-dev-phw-hl7transformer-ca"])
    ///     .unwrap();
    ///
    /// assert_eq!(queues.containers_of("phw-to-mpi"), ["uks-dev-phw-hl7transformer-ca"]);
    /// assert!(queues.containers_of("paris-to-mpi").is_empty());
    ///
    /// assert!(FlowQueues::default().with_containers(["phw=an-app"]).is_err());
    /// ```
    pub fn with_containers<I, T>(mut self, entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        for entry in entries {
            let entry = entry.as_ref();
            let refuse = |why: &str| Err(format!("{entry}: {why}"));

            let Some((id, name)) = entry.split_once('=') else {
                return refuse("not of the form WORKFLOW_ID=CONTAINER_APP");
            };
            let Some(flow) = flow(id.trim()) else {
                return refuse("not a WORKFLOW_ID of a flow");
            };
            let name = name.trim();
            if !is_container_name(name) {
                return refuse("not a name a container app can have");
            }
            let mine = self.containers.entry(flow.workflow_id).or_default();
            if mine.iter().any(|known| known == name) {
                return refuse("the flow already has this container app");
            }
            mine.push(name.to_string());
        }
        Ok(self)
    }

    /// One flow's queues, when it has an entry.
    #[must_use]
    pub fn of(&self, workflow_id: &str) -> Option<&QueuePair> {
        self.queues.get(workflow_id)
    }

    /// One flow's container apps; none when it has no entry.
    #[must_use]
    pub fn containers_of(&self, workflow_id: &str) -> &[String] {
        self.containers.get(workflow_id).map_or(&[], Vec::as_slice)
    }

    /// Every subscription named, once each.
    #[must_use]
    pub fn subscriptions(&self) -> BTreeSet<&str> {
        self.queues
            .values()
            .flat_map(|pair| pair.subscriptions.iter().map(String::as_str))
            .collect()
    }

    /// Every container app named, once each.
    #[must_use]
    pub fn containers(&self) -> BTreeSet<&str> {
        self.containers
            .values()
            .flatten()
            .map(String::as_str)
            .collect()
    }

    /// Every queue named, once each.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .queues
            .values()
            .flat_map(|pair| [&pair.pre, &pair.post])
            .flatten()
            .cloned()
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// The flows that have a transformer and no container app (§3.5.2).
    #[must_use]
    pub fn without_a_container(&self) -> Vec<&'static str> {
        self.shown
            .iter()
            .filter(|flow| flow.transformer.is_some())
            .map(|flow| flow.workflow_id)
            .filter(|id| !self.containers.contains_key(id))
            .collect()
    }

    /// The flows with no entry, which read Unknown (§3.4.3).
    #[must_use]
    pub fn unmapped(&self) -> Vec<&'static str> {
        self.shown
            .iter()
            .map(|flow| flow.workflow_id)
            .filter(|id| !self.queues.contains_key(id))
            .collect()
    }
}

/// Whether Service Bus could have a queue of this name: letters, digits, and
/// `.`, `-`, `_` and `/` inside it.
fn is_queue_name(name: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());

    name.len() <= MAX_QUEUE_NAME
        && edge(name.chars().next())
        && edge(name.chars().next_back())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._/".contains(c))
}

/// Whether this is `{topic}/{subscription}`. A topic's name may itself hold a
/// `/`; a subscription's may not, so the last one divides them.
fn is_subscription_entity(entity: &str) -> bool {
    entity
        .rsplit_once('/')
        .is_some_and(|(topic, subscription)| {
            is_queue_name(topic)
                && is_queue_name(subscription)
                && subscription.len() <= MAX_SUBSCRIPTION_NAME
        })
}

/// Whether Azure could have a container app of this name: lower-case letters,
/// digits, and `-` inside it.
fn is_container_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();

    name.len() <= MAX_CONTAINER_NAME
        && name.chars().next().is_some_and(plain)
        && name.chars().next_back().is_some_and(plain)
        && name.chars().all(|c| plain(c) || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_that_cannot_be_right_is_refused_and_named() {
        // `spec/15-dashboard.md` §3.4.4. Each of these, taken quietly, is a
        // flow that reads Unknown with nothing to say why.
        for (entries, why) in [
            (vec!["phw-to-mpi=q"], "form"),
            (vec!["phw-to-mpi.pre"], "form"),
            (vec!["phw.pre=q"], "WORKFLOW_ID"),
            (vec!["phw-to-mpi.middle=q"], "none of"),
            (vec!["phw-to-mpi.pre="], "name"),
            (vec!["phw-to-mpi.pre=a queue"], "name"),
            (vec!["phw-to-mpi.pre=-q"], "name"),
            (vec!["phw-to-mpi.pre=a", "phw-to-mpi.pre=b"], "already"),
            (vec!["phw-to-mpi.pre=a", "phw-to-mpi.post=a"], "both sides"),
            (vec!["paris-to-mpi.sub=topic"], "TOPIC/SUBSCRIPTION"),
            (vec!["paris-to-mpi.sub=topic/"], "TOPIC/SUBSCRIPTION"),
            (vec!["paris-to-mpi.sub=/sub"], "TOPIC/SUBSCRIPTION"),
            (
                vec!["paris-to-mpi.sub=t/s", "paris-to-mpi.sub=t/s"],
                "already",
            ),
        ] {
            let error = FlowQueues::parse(&entries).unwrap_err();
            assert!(error.contains(why), "{entries:?} -> {error}");
            assert!(error.contains(entries.last().unwrap()), "{error}");
        }
    }

    #[test]
    fn a_flow_with_no_entry_is_listed_as_unmapped() {
        // §3.4.3.
        let queues = FlowQueues::parse(["phw-to-mpi.post=q"]).unwrap();

        assert_eq!(queues.unmapped().len(), FLOWS.len() - 1);
        assert!(!queues.unmapped().contains(&"phw-to-mpi"));
    }

    #[test]
    fn a_container_entry_that_cannot_be_right_is_refused_and_named() {
        // `spec/15-dashboard.md` §3.5.3.
        let long = format!("phw-to-mpi={}", "a".repeat(33));
        for (entries, why) in [
            (vec!["phw-to-mpi"], "form"),
            (vec!["phw=an-app"], "WORKFLOW_ID"),
            (vec!["phw-to-mpi="], "name"),
            (vec!["phw-to-mpi=An-App"], "name"),
            (vec!["phw-to-mpi=an-app-"], "name"),
            (vec![long.as_str()], "name"),
            (vec!["phw-to-mpi=a", "phw-to-mpi=a"], "already"),
        ] {
            let error = FlowQueues::default().with_containers(&entries).unwrap_err();
            assert!(error.contains(why), "{entries:?} -> {error}");
            assert!(error.contains(entries.last().unwrap()), "{error}");
        }
    }

    #[test]
    fn a_flow_may_have_subscriptions_and_no_queue() {
        // §3.4.5. Two flows without a queue are not two flows with the same
        // queue on both sides.
        let queues = FlowQueues::parse(["paris-to-mpi.sub=in/a", "paris-to-mpi.sub=in/b"]).unwrap();

        assert_eq!(
            queues.of("paris-to-mpi").unwrap().subscriptions,
            ["in/a", "in/b"]
        );
        assert!(queues.names().is_empty(), "a subscription is not a queue");
        assert!(!queues.unmapped().contains(&"paris-to-mpi"));
    }

    #[test]
    fn a_flow_this_environment_does_not_run_is_neither_shown_nor_warned_about() {
        // §3.6.
        let queues = FlowQueues::parse(["phw-to-mpi.post=q"])
            .unwrap()
            .showing(["phw-to-mpi", "wds-to-mpi"])
            .unwrap();
        assert_eq!(queues.flows().len(), 2);
        assert_eq!(queues.unmapped(), ["wds-to-mpi"]);
        assert_eq!(queues.without_a_container(), ["phw-to-mpi"]);

        // Unset is every flow.
        let all = FlowQueues::default().showing([""; 0]).unwrap();
        assert_eq!(all.flows().len(), FLOWS.len());
    }

    #[test]
    fn a_flow_left_out_that_is_configured_is_refused() {
        // §3.6.2 — one of the two settings is wrong, and hiding the flow is
        // the answer nobody would notice.
        for queues in [
            FlowQueues::parse(["phw-to-mpi.post=q"]).unwrap(),
            FlowQueues::default()
                .with_containers(["phw-to-mpi=an-app"])
                .unwrap(),
        ] {
            let error = queues.showing(["wds-to-mpi"]).unwrap_err();
            assert!(error.contains("phw-to-mpi"), "{error}");
        }
    }
}
