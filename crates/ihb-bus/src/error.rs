//! What can go wrong with the bus.
//!
//! Implements `spec/03-message-bus.md` §3.2 and §5.3.
//!
//! As everywhere in this workspace, an error carries **where and why**, never
//! a message payload (`spec/index.md` §0.8.3). A queue name and a
//! disposition are operational; the message that failed to send is not, and
//! it is already in the message store.

use crate::retry::Disposition;

/// Why a bus operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BusError {
    /// Neither a connection string nor a namespace was configured.
    #[error(
        "no Service Bus endpoint configured: set SERVICE_BUS_CONNECTION_STRING or SERVICE_BUS_NAMESPACE"
    )]
    NotConfigured,

    /// The connection could not be established.
    #[error("could not connect to Service Bus namespace {namespace}: {reason}")]
    Connect {
        /// The namespace that was being reached.
        namespace: String,
        /// Why, structurally.
        reason: String,
    },

    /// A send failed, after whatever retries its classification allowed.
    #[error("could not send to {destination} after {attempts} attempt(s): {reason}")]
    Send {
        /// The queue or topic.
        destination: String,
        /// How many attempts were made.
        attempts: usize,
        /// Why, structurally. Never a payload.
        reason: String,
        /// What the failure was classified as.
        disposition: Disposition,
    },

    /// A single message could not fit an empty batch.
    ///
    /// Unrecoverable by construction, and called out separately because the
    /// remedy is different: the message has to be split or rejected, not
    /// retried (`spec/03-message-bus.md` §3.3.2).
    #[error("a single message exceeds the maximum batch size for {destination}")]
    MessageTooLarge {
        /// The queue or topic.
        destination: String,
    },

    /// A receive failed.
    #[error("could not receive from {entity}: {reason}")]
    Receive {
        /// The queue, or `topic/subscription`. Named `entity` rather than
        /// `source` because `thiserror` reads a field called `source` as an
        /// error cause.
        entity: String,
        /// Why, structurally.
        reason: String,
    },

    /// A message could not be completed, abandoned or dead-lettered.
    #[error("could not {action} a message from {entity}: {reason}")]
    Disposition {
        /// What was attempted: `complete`, `abandon`, `dead-letter`.
        action: &'static str,
        /// The queue, or `topic/subscription`.
        entity: String,
        /// Why, structurally.
        reason: String,
    },
}

impl BusError {
    /// Whether another attempt is worth making.
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::{BusError, retry::Disposition};
    ///
    /// let fatal = BusError::MessageTooLarge { destination: "q".into() };
    /// assert!(!fatal.is_retryable());
    ///
    /// let transient = BusError::Receive { entity: "q".into(), reason: "timeout".into() };
    /// assert!(transient.is_retryable());
    /// ```
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            // Configuration, not weather.
            Self::NotConfigured | Self::MessageTooLarge { .. } => false,
            Self::Send { disposition, .. } => disposition.is_retryable(),
            // A connection or receive failure is the normal transient case;
            // the receive loop's backoff is what bounds it.
            Self::Connect { .. } | Self::Receive { .. } | Self::Disposition { .. } => true,
        }
    }

    /// Whether the session behind this receiver is gone for good.
    ///
    /// A session lock is held for a bounded time and renewed. If renewal
    /// gives up — a long batch, a broker hiccup, a container paused by its
    /// host — the broker drops the session, and **every subsequent receive
    /// on that receiver fails forever**. Backing off and retrying the same
    /// receiver is then an infinite loop that processes nothing while the
    /// health check stays green.
    ///
    /// The remedy is not a retry, it is a **new receiver**: accept the
    /// session again. This predicate distinguishes the two.
    ///
    /// Observed in a container idle for five minutes:
    ///
    /// ```text
    /// WARN  a batch has held its session for 300s; giving up renewal
    /// ERROR receive failed: Session has dropped
    /// ERROR receive failed: Local error: IllegalSessionState   (forever)
    /// ```
    ///
    /// Matching on the message text is unpleasant, and is done anyway: the
    /// AMQP layer surfaces these as opaque strings, and the alternative —
    /// treating them as ordinary transient failures — is the defect above.
    /// See `spec/03-message-bus.md` §5.1.5.
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::error::BusError;
    ///
    /// let dropped = BusError::Receive {
    ///     entity: "q".into(),
    ///     reason: "Session has dropped".into(),
    /// };
    /// assert!(dropped.is_session_lost());
    ///
    /// let illegal = BusError::Receive {
    ///     entity: "q".into(),
    ///     reason: "Local error: IllegalSessionState".into(),
    /// };
    /// assert!(illegal.is_session_lost());
    ///
    /// // An ordinary timeout is not a lost session, and must not cost a
    /// // reconnection.
    /// let timeout = BusError::Receive { entity: "q".into(), reason: "timeout".into() };
    /// assert!(!timeout.is_session_lost());
    /// ```
    #[must_use]
    pub fn is_session_lost(&self) -> bool {
        // A settlement fails for this reason too, and there the remedy is the
        // same: this receiver is finished (§5.2.4).
        let (Self::Receive { reason, .. } | Self::Disposition { reason, .. }) = self else {
            return false;
        };
        let reason = reason.to_ascii_lowercase();
        reason.contains("session has dropped")
            || reason.contains("illegalsessionstate")
            || reason.contains("sessionlocklost")
            || reason.contains("session-lock-lost")
            || reason.contains("session lock was lost")
            || reason.contains("session lock has expired")
    }

    /// Whether another receiver holds the session this one asked for.
    ///
    /// Not a fault: a session lock outlives the receiver that held it, so
    /// this happens on every reconnect (`spec/03-message-bus.md` §8.1.3),
    /// and for as long as another replica owns the flow (§5.3).
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::error::BusError;
    ///
    /// let held = BusError::Receive {
    ///     entity: "q".into(),
    ///     reason: "com.microsoft:session-cannot-be-locked".into(),
    /// };
    /// assert!(held.is_session_held());
    /// assert!(!held.is_session_lost());
    /// ```
    #[must_use]
    pub fn is_session_held(&self) -> bool {
        let Self::Receive { reason, .. } = self else {
            return false;
        };
        let reason = reason.to_ascii_lowercase();
        reason.contains("session-cannot-be-locked") || reason.contains("sessioncannotbelocked")
    }

    /// Whether a receive, or opening the receiver, failed for a reason that
    /// retrying will not cure: authentication, authorisation, an entity that
    /// does not exist, or one that is disabled (`spec/03-message-bus.md`
    /// §5.3.2).
    ///
    /// Matched on the text, for the reason [`BusError::is_session_lost`] is.
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::error::BusError;
    ///
    /// let denied = BusError::Receive { entity: "q".into(), reason: "Unauthorized access".into() };
    /// assert!(denied.is_permanent());
    ///
    /// let timeout = BusError::Receive { entity: "q".into(), reason: "timeout".into() };
    /// assert!(!timeout.is_permanent());
    /// ```
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        // `Connect` too: it is what opening a plain queue receiver returns.
        match self {
            Self::Receive { reason, .. } | Self::Connect { reason, .. } => {
                crate::retry::is_permanent(reason)
            }
            Self::NotConfigured
            | Self::Send { .. }
            | Self::MessageTooLarge { .. }
            | Self::Disposition { .. } => false,
        }
    }

    /// Whether the failure indicates a stale or closed AMQP link/connection that
    /// requires rebuilding the Service Bus connection (`spec/03-message-bus.md` §1.4).
    #[must_use]
    pub fn needs_rebuild(&self) -> bool {
        match self {
            Self::Send { disposition, .. } => *disposition == Disposition::Rebuild,
            Self::Receive { reason, .. }
            | Self::Disposition { reason, .. }
            | Self::Connect { reason, .. } => {
                crate::retry::classify(reason) == Disposition::Rebuild
            }
            Self::NotConfigured | Self::MessageTooLarge { .. } => false,
        }
    }
}

/// Counts consecutive permanent receive failures (`spec/03-message-bus.md`
/// §5.3.2).
///
/// A queue that is gone or a credential that is refused will not recover on
/// the next attempt, and a service that retries it forever reports healthy
/// while it processes nothing. After [`PermanentFailures::THRESHOLD`] in a
/// row the caller closes its health check so the platform restarts it.
#[derive(Debug, Default, Clone, Copy)]
pub struct PermanentFailures {
    /// Permanent failures since the last good receive.
    consecutive: u32,
}

impl PermanentFailures {
    /// Failures in a row that make the service unhealthy.
    pub const THRESHOLD: u32 = 3;

    /// A tracker with nothing recorded.
    #[must_use]
    pub const fn new() -> Self {
        Self { consecutive: 0 }
    }

    /// Record a failed receive. Returns `true` once the threshold is reached.
    ///
    /// An error that is not permanent leaves the count where it was: only a
    /// good receive ([`Self::succeeded`]) clears it.
    pub fn failed(&mut self, error: &BusError) -> bool {
        if error.is_permanent() {
            // An overflow means far more than the threshold, so it is the
            // answer, not a figure to wrap or clamp (AGENTS.md).
            let Some(next) = self.consecutive.checked_add(1) else {
                return true;
            };
            self.consecutive = next;
        }
        self.consecutive >= Self::THRESHOLD
    }

    /// A receive worked.
    pub const fn succeeded(&mut self) {
        self.consecutive = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_permanent_failure_is_recognised() {
        // spec/03-message-bus.md §5.3.2
        for reason in [
            "Unauthorized access",
            "ServiceBusAuthenticationError",
            "MessagingEntityNotFoundError",
            "MessagingEntityDisabledError",
        ] {
            let error = BusError::Receive {
                entity: "q".into(),
                reason: reason.into(),
            };
            assert!(error.is_permanent(), "{reason}");
        }
        let timeout = BusError::Receive {
            entity: "q".into(),
            reason: "timed out".into(),
        };
        assert!(!timeout.is_permanent());
        assert!(!BusError::NotConfigured.is_permanent());
    }

    #[test]
    fn a_missing_entity_is_permanent_when_opening_a_receiver_too() {
        // spec/03-message-bus.md §5.3.2 — a plain queue receiver reports a
        // failed open as `Connect`, a session receiver as `Receive`.
        let reason = "Remote peer closed with error Error { condition: AmqpError(NotFound), \
                      description: None, info: None }";
        assert!(
            BusError::Connect {
                namespace: "n".into(),
                reason: reason.into(),
            }
            .is_permanent()
        );
        assert!(
            BusError::Receive {
                entity: "q".into(),
                reason: reason.into(),
            }
            .is_permanent()
        );
    }

    #[test]
    fn a_lock_lost_as_service_bus_words_it_is_a_lost_session_and_not_a_rebuild() {
        // spec/03-message-bus.md §5.1.5 — the condition is hyphenated on the
        // wire, which the predicate did not recognise.
        let reason = "Local error: RemoteClosedWithError(Error { condition: \
                      Custom(Symbol(\"com.microsoft:session-lock-lost\")), description: None, \
                      info: None })";
        let errors = [
            BusError::Receive {
                entity: "q".into(),
                reason: reason.into(),
            },
            BusError::Disposition {
                action: "complete",
                entity: "q".into(),
                reason: reason.into(),
            },
        ];
        for error in errors {
            assert!(error.is_session_lost(), "{error}");
            assert!(!error.needs_rebuild(), "{error}");
        }
    }

    #[test]
    fn three_permanent_failures_in_a_row_trip_the_tracker_and_a_success_clears_it() {
        // spec/03-message-bus.md §5.3.2
        let denied = BusError::Receive {
            entity: "q".into(),
            reason: "Unauthorized".into(),
        };
        let timeout = BusError::Receive {
            entity: "q".into(),
            reason: "timed out".into(),
        };
        let mut tracker = PermanentFailures::new();
        assert!(!tracker.failed(&denied));
        assert!(!tracker.failed(&timeout)); // neither counts nor clears
        assert!(!tracker.failed(&denied));
        assert!(tracker.failed(&denied));

        tracker.succeeded();
        assert!(!tracker.failed(&denied));
    }

    #[test]
    fn a_missing_endpoint_says_which_variables_to_set() {
        // The first thing anyone does with this error is go looking for the
        // variable name.
        let rendered = BusError::NotConfigured.to_string();
        assert!(rendered.contains("SERVICE_BUS_CONNECTION_STRING"));
        assert!(rendered.contains("SERVICE_BUS_NAMESPACE"));
    }

    #[test]
    fn a_send_failure_names_the_destination_and_the_attempts() {
        let error = BusError::Send {
            destination: "local-inthub-mpi-sender-ingress".into(),
            attempts: 3,
            reason: "operation timed out".into(),
            disposition: Disposition::Retry,
        };
        let rendered = error.to_string();
        assert!(rendered.contains("local-inthub-mpi-sender-ingress"));
        assert!(rendered.contains("3 attempt"));
    }

    #[test]
    fn an_oversize_message_is_not_retryable() {
        // spec/03-message-bus.md §3.3.2
        assert!(
            !BusError::MessageTooLarge {
                destination: "q".into()
            }
            .is_retryable()
        );
    }

    #[test]
    fn a_fatal_send_is_not_retryable_but_a_transient_one_is() {
        let fatal = BusError::Send {
            destination: "q".into(),
            attempts: 1,
            reason: "too large".into(),
            disposition: Disposition::Fatal,
        };
        assert!(!fatal.is_retryable());

        let transient = BusError::Send {
            destination: "q".into(),
            attempts: 3,
            reason: "timeout".into(),
            disposition: Disposition::Retry,
        };
        assert!(transient.is_retryable());
    }

    #[test]
    fn no_error_variant_can_hold_a_payload() {
        // spec/index.md §0.8.3, enforced by the type rather than by care:
        // every field is a name, a count, a reason or a disposition.
        //
        // If a variant ever gains a payload field this test will not catch
        // it — but the reviewer reading this comment will.
        let errors = [
            BusError::NotConfigured,
            BusError::Connect {
                namespace: "n".into(),
                reason: "r".into(),
            },
            BusError::MessageTooLarge {
                destination: "d".into(),
            },
            BusError::Receive {
                entity: "s".into(),
                reason: "r".into(),
            },
        ];
        for error in errors {
            let rendered = error.to_string();
            assert!(!rendered.contains("MSH|"), "{rendered}");
        }
    }

    #[test]
    fn rebuild_errors_are_detected_across_send_receive_and_disposition() {
        assert!(
            BusError::Send {
                destination: "q".into(),
                attempts: 1,
                reason: "link".into(),
                disposition: Disposition::Rebuild,
            }
            .needs_rebuild()
        );
        assert!(
            BusError::Receive {
                entity: "q".into(),
                reason: "Link Is Closed".into(),
            }
            .needs_rebuild()
        );
        assert!(
            BusError::Disposition {
                action: "complete",
                entity: "q".into(),
                reason: "no attribute create_receiver_link".into(),
            }
            .needs_rebuild()
        );
        assert!(!BusError::NotConfigured.needs_rebuild());
    }
}
