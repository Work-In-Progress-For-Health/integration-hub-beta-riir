//! Which Service Bus queues belong to which flow.
//!
//! Implements `spec/15-dashboard.md` §3.4.
//!
//! Configured rather than worked out from the names. A queue's name does not
//! carry the `WORKFLOW_ID`, and the MPI sender's queue serves four flows, so
//! any rule on names shows either nothing or another flow's depth.

use std::collections::BTreeMap;

use crate::flows::{FLOWS, flow};

/// The most characters Service Bus allows in a queue name.
const MAX_QUEUE_NAME: usize = 260;

/// One flow's two queues, either of which may be absent (§2.3.1a).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueuePair {
    /// The queue before the transformer.
    pub pre: Option<String>,
    /// The queue before the sender.
    pub post: Option<String>,
}

/// The queues of every flow that has an entry (§3.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlowQueues(BTreeMap<&'static str, QueuePair>);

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
            if !is_queue_name(queue) {
                return refuse("not a name a queue can have");
            }

            let pair = found.entry(flow.workflow_id).or_default();
            let slot = match side {
                "pre" => &mut pair.pre,
                "post" => &mut pair.post,
                _ => return refuse("the side is neither pre nor post"),
            };
            if slot.is_some() {
                return refuse("this side of the flow already has a queue");
            }
            *slot = Some(queue.to_string());
            if pair.pre == pair.post {
                return refuse("the flow has the same queue on both sides");
            }
        }

        Ok(Self(found))
    }

    /// One flow's queues, when it has an entry.
    #[must_use]
    pub fn of(&self, workflow_id: &str) -> Option<&QueuePair> {
        self.0.get(workflow_id)
    }

    /// Every queue named, once each.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .0
            .values()
            .flat_map(|pair| [&pair.pre, &pair.post])
            .flatten()
            .cloned()
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// The flows with no entry, which read Unknown (§3.4.3).
    #[must_use]
    pub fn unmapped(&self) -> Vec<&'static str> {
        FLOWS
            .iter()
            .map(|flow| flow.workflow_id)
            .filter(|id| !self.0.contains_key(id))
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
            (vec!["phw-to-mpi.middle=q"], "neither"),
            (vec!["phw-to-mpi.pre="], "name"),
            (vec!["phw-to-mpi.pre=a queue"], "name"),
            (vec!["phw-to-mpi.pre=-q"], "name"),
            (vec!["phw-to-mpi.pre=a", "phw-to-mpi.pre=b"], "already"),
            (vec!["phw-to-mpi.pre=a", "phw-to-mpi.post=a"], "both sides"),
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
}
