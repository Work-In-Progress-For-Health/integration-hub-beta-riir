//! What to do when a send fails.
//!
//! Implements `spec/03-message-bus.md` §3.2 and §5.3.
//!
//! The classification matters more than the retry count. A message that is
//! too large will still be too large on the third attempt, and retrying it
//! costs three round trips and delays every message behind it in the
//! session. A dropped AMQP link, by contrast, is fixed by rebuilding the
//! sender and trying again.
//!
//! Getting this wrong in the permissive direction turns a poison message
//! into an infinite loop; getting it wrong in the strict direction drops a
//! clinical message that would have gone through a moment later.

/// How many times a send is attempted in total.
///
/// From `message_sender_client.py :: MAX_SERVICE_BUS_RETRIES`.
pub const MAX_SEND_ATTEMPTS: usize = 3;

/// What to do about a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Try again as-is.
    Retry,
    /// Rebuild the client first, then try again.
    ///
    /// For a link or session that has gone stale underneath us: the retry
    /// cannot succeed on the same connection.
    Rebuild,
    /// Give up. This will not succeed however many times it is tried.
    Fatal,
}

impl Disposition {
    /// Whether another attempt is worth making.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Retry | Self::Rebuild)
    }
}

/// Text that names a failure no retry will cure: the credential is refused,
/// or the entity does not exist or is disabled (`spec/03-message-bus.md`
/// §5.3.2).
///
/// Two spellings of each. The Python SDK's exception names are what the
/// specification was written from; the AMQP conditions are what
/// `azservicebus` renders, and matching only the first set meant a deleted
/// queue was retried for ever.
const PERMANENT: [&str; 14] = [
    "unauthorized",
    "unauthorised",
    "authenticationerror",
    "authorizationerror",
    "authentication failed",
    "forbidden",
    "messagingentitynotfound",
    "entity not found",
    "amqperror(notfound)",
    "amqp:not-found",
    "messagingentitydisabled",
    "entity-disabled",
    "entity is disabled",
    "entity disabled",
];

/// Text that names a link, session or connection that is gone, so nothing
/// more can be done on it (`spec/03-message-bus.md` §3.2.2).
///
/// The first six are the Python SDK's wording. The rest are what
/// `fe2o3-amqp` renders, in both its `Debug` form (which `SendError` and
/// `RecvError` embed) and its `Display` form (which an attach error uses).
const STALE: [&str; 26] = [
    "create_receiver_link",
    "client_ready",
    "link is closed",
    "connection is closed",
    "session is closed",
    "detached",
    "illegalsessionstate",
    "illegal session state",
    "session has dropped",
    "illegalstate",
    "illegal local state",
    "remoteclosed",
    "remote closed",
    "closedbyremote",
    "closed by remote",
    "expectimmediatedetach",
    "immediately detach",
    "immediate detach",
    "connectionforced",
    "connection:forced",
    "detach-forced",
    "scope is disposed",
    "scopedisposed",
    "client is disposed",
    "connection reset",
    "broken pipe",
];

/// Conditions the broker reports by closing the link, where the connection
/// itself is sound: another receiver holds the session, this receiver's lock
/// ran out, or no session had work before the wait ended. Rebuilding for
/// these would drop every other link in the process for nothing
/// (`spec/03-message-bus.md` §5.1.5, §8.1.3).
const CONNECTION_IS_SOUND: [&str; 4] = [
    "session-cannot-be-locked",
    "sessioncannotbelocked",
    "session-lock-lost",
    "com.microsoft:timeout",
];

/// Whether `lowered` contains any of `needles`.
fn names_any(lowered: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| lowered.contains(needle))
}

/// Whether `error` names a failure that retrying will not cure
/// (`spec/03-message-bus.md` §5.3.2).
///
/// # Examples
///
/// ```
/// use ihb_bus::retry::is_permanent;
///
/// assert!(is_permanent("AmqpError(NotFound)"));
/// assert!(!is_permanent("operation timed out"));
/// ```
#[must_use]
pub fn is_permanent(error: &str) -> bool {
    let lowered = error.to_ascii_lowercase();
    names_any(&lowered, &PERMANENT)
        // Both halves: "could not be found" alone is also what a resolver
        // says about a host, which does come back.
        || (lowered.contains("messaging entity")
            && (lowered.contains("could not be found") || lowered.contains("currently disabled")))
}

/// Classify a failure from its rendered text.
///
/// Text rather than a typed error, deliberately: `azservicebus` surfaces
/// several of these as `azure_core::Error` with the distinguishing detail
/// only in the message, and the alternative is matching on a string
/// *somewhere* — better here, in one place, with the reasoning next to it,
/// than scattered through the senders.
///
/// # Examples
///
/// ```
/// use ihb_bus::retry::{classify, Disposition};
///
/// // Too large now is too large later.
/// assert_eq!(classify("MessageSizeExceeded: the message is too large"), Disposition::Fatal);
///
/// // A timeout might not be.
/// assert_eq!(classify("operation timed out"), Disposition::Retry);
///
/// // A stale link needs the client rebuilt first.
/// assert_eq!(classify("no attribute create_receiver_link"), Disposition::Rebuild);
/// ```
#[must_use]
pub fn classify(error: &str) -> Disposition {
    let lowered = error.to_ascii_lowercase();

    // Fatal first: a message that cannot fit will not start fitting, and
    // retrying it blocks the session behind it.
    // spec/03-message-bus.md §3.2.2.
    if lowered.contains("messagesizeexceeded")
        || lowered.contains("message size")
        || lowered.contains("too large")
    {
        return Disposition::Fatal;
    }

    // Authorisation and entity-not-found are configuration, not weather.
    // Retrying cannot fix a queue that does not exist, and the retries hide
    // the real problem behind a timeout.
    if is_permanent(error) {
        return Disposition::Fatal;
    }

    // Before the stale-link check, because the broker reports these by
    // closing the link: the text says both. A session held by another
    // receiver is not an error in any real sense — the emulator does not
    // release a session lock the instant `dispose` returns, so this happens
    // on every reconnect. spec/03-message-bus.md §8.1.3.
    if names_any(&lowered, &CONNECTION_IS_SOUND) {
        return Disposition::Retry;
    }

    // A link or session that has gone stale underneath us. The Python found
    // these surfacing as an AttributeError deep inside the AMQP transport;
    // the shape differs here but the remedy is the same — rebuild, then
    // retry. spec/03-message-bus.md §3.2.2, §5.3.
    if names_any(&lowered, &STALE) {
        return Disposition::Rebuild;
    }

    // Everything else: assume it is weather. A send that cannot succeed will
    // exhaust its attempts in a few seconds and surface then.
    Disposition::Retry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_are_three_attempts() {
        // spec/03-message-bus.md §3.2.1
        assert_eq!(MAX_SEND_ATTEMPTS, 3);
    }

    #[test]
    fn a_message_that_is_too_large_is_never_retried() {
        // spec/03-message-bus.md §3.2.2 — the row that matters most. A
        // poison message must not block its session for three round trips.
        for error in [
            "MessageSizeExceededError",
            "the message size exceeds the limit",
            "payload too large",
        ] {
            assert_eq!(classify(error), Disposition::Fatal, "{error}");
            assert!(!classify(error).is_retryable(), "{error}");
        }
    }

    #[test]
    fn a_configuration_failure_is_not_retried() {
        // Retrying a queue that does not exist hides the real problem.
        for error in [
            "Unauthorized access",
            "MessagingEntityNotFoundError",
            "the entity not found",
        ] {
            assert_eq!(classify(error), Disposition::Fatal, "{error}");
        }
    }

    #[test]
    fn a_timeout_is_retried() {
        // spec/03-message-bus.md §3.2.2
        assert_eq!(classify("operation timed out"), Disposition::Retry);
        assert_eq!(classify("OperationTimeoutError"), Disposition::Retry);
    }

    #[test]
    fn a_stale_link_is_rebuilt_before_retrying() {
        // spec/03-message-bus.md §3.2.2, §5.3 — a retry on the same
        // connection cannot succeed.
        for error in [
            "'NoneType' object has no attribute 'create_receiver_link'",
            "client_ready",
            "the link is closed",
            "connection is closed",
            "link detached by peer",
        ] {
            assert_eq!(classify(error), Disposition::Rebuild, "{error}");
            assert!(classify(error).is_retryable(), "{error}");
        }
    }

    /// What `fe2o3-amqp` 0.14 and Service Bus actually say when a link,
    /// session or connection goes away under a sender or a receiver. The
    /// first four were observed by closing a real connection under a sender.
    const RENDERED_STALE: [&str; 9] = [
        "Local error: ExpectImmediateDetach",
        "Local error: IllegalSessionState",
        "Local error: IllegalState",
        "Local error: RemoteClosed",
        "Local error: RemoteClosedWithError(Error { condition: ConnectionError(ConnectionForced), \
         description: Some(\"The connection was inactive for more than the allowed 60000 \
         milliseconds\"), info: None })",
        "Link is detached DetachedByRemote",
        "Session has dropped",
        "Illegal session state. Session might have stopped.",
        "The connection scope is disposed",
    ];

    #[test]
    fn a_dead_link_as_the_amqp_library_words_it_is_rebuilt() {
        // spec/03-message-bus.md §3.2.2a — every one of these was classified
        // as a plain retry, on the link that had just died.
        for error in RENDERED_STALE {
            assert_eq!(classify(error), Disposition::Rebuild, "{error}");
        }
    }

    #[test]
    fn a_missing_or_disabled_entity_as_service_bus_words_it_is_permanent() {
        // spec/03-message-bus.md §5.3.2
        for error in [
            "Remote peer closed with error Error { condition: AmqpError(NotFound), description: \
             Some(\"The messaging entity 'sb://ns/q' could not be found.\"), info: None }",
            "Local error: RemoteClosedWithError(Error { condition: \
             Custom(Symbol(\"com.microsoft:entity-disabled\")), description: None, info: None })",
            "The messaging entity 'sb://ns/q' is currently disabled.",
        ] {
            assert!(is_permanent(error), "{error}");
            assert_eq!(classify(error), Disposition::Fatal, "{error}");
        }
        // A resolver's wording for a host, which may well come back.
        assert!(!is_permanent("the host name could not be found"));
    }

    #[test]
    fn a_link_closed_over_a_session_does_not_cost_the_connection() {
        // spec/03-message-bus.md §5.1.5, §8.1.3 — the broker closes the link
        // to say these, so the text also matches a stale link. Only the
        // receiver needs reopening.
        for condition in [
            "com.microsoft:session-cannot-be-locked",
            "com.microsoft:session-lock-lost",
            "com.microsoft:timeout",
        ] {
            let error = format!(
                "Local error: RemoteClosedWithError(Error {{ condition: \
                 Custom(Symbol(\"{condition}\")), description: None, info: None }})"
            );
            assert_eq!(classify(&error), Disposition::Retry, "{error}");
        }
    }

    #[test]
    fn a_held_session_is_retried() {
        // spec/03-message-bus.md §8.1.3 — measured against the emulator: a
        // session lock outlives `dispose`, so this happens on reconnect and
        // must not be fatal.
        let error = "com.microsoft:session-cannot-be-locked: The requested session \
                     'phw-to-mpi' cannot be accepted.";
        assert_eq!(classify(error), Disposition::Retry);
    }

    #[test]
    fn an_unrecognised_failure_is_treated_as_weather() {
        // The safe default: a send that truly cannot succeed exhausts its
        // attempts in seconds and surfaces then. Defaulting to fatal would
        // drop clinical messages on any error nobody had seen before.
        assert_eq!(classify("something nobody has seen"), Disposition::Retry);
        assert_eq!(classify(""), Disposition::Retry);
    }

    #[test]
    fn classification_is_case_insensitive() {
        assert_eq!(classify("MESSAGESIZEEXCEEDED"), Disposition::Fatal);
        assert_eq!(classify("Link Is Closed"), Disposition::Rebuild);
    }

    #[test]
    fn fatal_beats_retryable_when_a_message_matches_both() {
        // A size failure reported on a closed link is still a size failure:
        // rebuilding and retrying would not make the message smaller.
        let error = "MessageSizeExceeded while the link is closed";
        assert_eq!(classify(error), Disposition::Fatal);
    }
}
