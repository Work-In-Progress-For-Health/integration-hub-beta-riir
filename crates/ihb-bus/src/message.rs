//! A message, as it crosses the bus.
//!
//! Implements `spec/03-message-bus.md` §3.1 and §4.2.
//!
//! Deliberately not `azservicebus`'s own type. Two reasons, and the second
//! is the one that matters: a service tested against the fake bus should not
//! have to construct an AMQP message, and the disposition rules of §5.2 are
//! easier to get right when "the thing being disposed of" is ours.

use crate::metadata::Properties;

/// A message to send.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outgoing {
    /// The payload.
    pub body: Vec<u8>,
    /// The Service Bus message id.
    ///
    /// Set to `MSH-10` at ingress, so duplicate detection keys on the source
    /// system's own identifier (`spec/01-architecture.md` §5.2). Left unset
    /// elsewhere.
    pub message_id: Option<String>,
    /// The session to send under, for a session-enabled queue.
    pub session_id: Option<String>,
    /// The tracking metadata and trace context.
    ///
    /// An **empty map is sent as absent**, not as an empty map
    /// (`spec/03-message-bus.md` §3.1.1).
    pub properties: Properties,
}

impl Outgoing {
    /// A message carrying `body`.
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::message::Outgoing;
    ///
    /// let message = Outgoing::new("MSH|^~\\&|252").with_message_id("MSG1");
    /// assert_eq!(message.message_id.as_deref(), Some("MSG1"));
    /// ```
    #[must_use]
    pub fn new(body: impl Into<Vec<u8>>) -> Self {
        Self {
            body: body.into(),
            ..Self::default()
        }
    }

    /// Set the Service Bus message id.
    ///
    /// Replaces any earlier id. Ingress passes `MSH-10` so that duplicate
    /// detection (when enabled on the queue) keys on the source system's own
    /// identifier rather than one minted here.
    #[must_use]
    pub fn with_message_id(mut self, id: impl Into<String>) -> Self {
        self.message_id = Some(id.into());
        self
    }

    /// Set the session.
    ///
    /// Required for a session-enabled queue: the broker rejects a send
    /// without one (`spec/01-architecture.md` §2.3.1). The value is a flow
    /// name such as `phw-to-mpi`, never a message identifier (§2.3.2).
    #[must_use]
    pub fn with_session(mut self, session: impl Into<String>) -> Self {
        self.session_id = Some(session.into());
        self
    }

    /// Set the session, when there is one.
    ///
    /// Passing `None` clears any session already set, which is what lets one
    /// code path serve both session-enabled queues and the message-store
    /// queue (`spec/01-architecture.md` §2.3.3).
    #[must_use]
    pub fn with_optional_session(mut self, session: Option<&str>) -> Self {
        self.session_id = session.map(str::to_string);
        self
    }

    /// Attach application properties, replacing any already set.
    ///
    /// Not merged: a forwarding hop passes the received map through whole so
    /// the tracking keys arrive unchanged (`spec/03-message-bus.md` §4).
    #[must_use]
    pub fn with_properties(mut self, properties: Properties) -> Self {
        self.properties = properties;
        self
    }

    /// The body as text, when it is valid UTF-8.
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::message::Outgoing;
    ///
    /// assert_eq!(Outgoing::new("hello").text().as_deref(), Some("hello"));
    /// assert_eq!(Outgoing::new(vec![0xff]).text(), None);
    /// ```
    #[must_use]
    pub fn text(&self) -> Option<String> {
        String::from_utf8(self.body.clone()).ok()
    }
}

/// A message that was received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    /// The payload.
    pub body: Vec<u8>,
    /// Structural reason the broker body could not be read as bytes, if any.
    pub body_error: Option<String>,
    /// The Service Bus message id, when the sender set one.
    pub message_id: Option<String>,
    /// The session it arrived on.
    pub session_id: Option<String>,
    /// The application properties, with non-string values already dropped
    /// per `spec/03-message-bus.md` §4.2.
    pub properties: Properties,
    /// How many times this message has been delivered.
    ///
    /// `None` when the broker did not say. A sender treats that as a first
    /// attempt (`spec/10-senders.md` §2.2).
    pub delivery_count: Option<u32>,
    /// An opaque handle, so the message can be completed or abandoned.
    pub token: Token,
}

/// A message read without locking or consuming it.
///
/// The result of a **peek**, which `spec/14-buswatch.md` §4.3 makes the only
/// way BusWatch reads a queue: it leaves the message where it is, so a
/// developer can look at what a service is about to process without taking
/// it away from that service.
///
/// Distinct from [`Incoming`] because a peeked message carries no lock
/// token, and so cannot be settled. That is a type-level distinction rather
/// than a documented one on purpose: there is no way to accidentally
/// complete something that was only looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peeked {
    /// The payload.
    pub body: Vec<u8>,
    /// Structural reason the broker body could not be read as bytes, if any.
    pub body_error: Option<String>,
    /// The broker's sequence number, which is how §5.1 addresses a message.
    pub sequence: i64,
    /// When the broker enqueued it, in RFC 3339.
    pub enqueued_at: String,
    /// The Service Bus message id, when the sender set one.
    pub message_id: Option<String>,
    /// The session it is on.
    pub session_id: Option<String>,
    /// The application properties, all non-null values stringified for BusWatch
    /// (`spec/03-message-bus.md` §4.2).
    pub properties: Properties,
    /// How many times it has been delivered.
    pub delivery_count: Option<u32>,
    /// The correlation id the broker holds, which is separate from the
    /// `CorrelationId` application property of `spec/03-message-bus.md` §4.
    pub correlation_id: Option<String>,
    /// The content type, when set.
    pub content_type: Option<String>,
    /// The subject, when set.
    pub subject: Option<String>,
}

impl Peeked {
    /// The body as text, when readable and valid UTF-8.
    ///
    /// # Examples
    ///
    /// ```
    /// # use ihb_bus::message::Peeked;
    /// # use ihb_bus::metadata::Properties;
    /// let peeked = Peeked {
    ///     body: b"MSH|^~\\&|252".to_vec(),
    ///     body_error: None,
    ///     sequence: 7,
    ///     enqueued_at: "2026-08-21T09:15:00Z".to_string(),
    ///     message_id: None,
    ///     session_id: None,
    ///     properties: Properties::new(),
    ///     delivery_count: None,
    ///     correlation_id: None,
    ///     content_type: None,
    ///     subject: None,
    /// };
    ///
    /// assert_eq!(peeked.text().as_deref(), Some("MSH|^~\\&|252"));
    /// ```
    #[must_use]
    pub fn text(&self) -> Option<String> {
        if self.body_error.is_some() {
            return None;
        }
        String::from_utf8(self.body.clone()).ok()
    }
}

impl Incoming {
    /// The body as text, when readable and valid UTF-8.
    ///
    /// Copies the body, so call it once per message rather than per field.
    /// `None` means either a broker body extraction error or a non-UTF-8
    /// payload, which the caller must reject rather than lossily decode
    /// (`spec/index.md` §0.6).
    #[must_use]
    pub fn text(&self) -> Option<String> {
        if self.body_error.is_some() {
            return None;
        }
        String::from_utf8(self.body.clone()).ok()
    }

    /// Whether this is the first delivery attempt.
    ///
    /// A missing or zero delivery count means yes. Implements
    /// `spec/10-senders.md` §2.2: the store event is emitted once, on the
    /// first attempt, so a retried message is not stored again.
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::message::{Incoming, Token};
    /// # use ihb_bus::metadata::Properties;
    ///
    /// let mut message = Incoming {
    ///     body: b"x".to_vec(),
    ///     body_error: None,
    ///     message_id: None,
    ///     session_id: None,
    ///     properties: Properties::new(),
    ///     delivery_count: None,
    ///     token: Token::fake(1),
    /// };
    ///
    /// // The broker said nothing: treat it as the first attempt.
    /// assert!(message.is_first_delivery());
    ///
    /// message.delivery_count = Some(2);
    /// assert!(!message.is_first_delivery());
    /// ```
    #[must_use]
    pub const fn is_first_delivery(&self) -> bool {
        match self.delivery_count {
            None => true,
            Some(count) => count <= 1,
        }
    }
}

/// A handle to one received message, for completing or abandoning it.
///
/// Opaque on purpose: what it holds differs between the real bus and the
/// fake, and nothing outside this crate should be able to forge one for a
/// real message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token(pub(crate) u64);

impl Token {
    /// A token for a fake message, for tests.
    #[must_use]
    pub const fn fake(id: u64) -> Self {
        Self(id)
    }
}

/// What was decided about a received message.
///
/// The vocabulary of `spec/index.md` §0.9, and the reason it is an enum
/// rather than a boolean: "processed" and "will never succeed" are different
/// outcomes that happen to share a disposition, and a handler that cannot
/// say which is a handler that will eventually get one of them wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Processed and forwarded. Complete it.
    Accepted,
    /// Structurally or semantically invalid; it will never succeed.
    /// Complete it, having logged why.
    Rejected,
    /// A transient failure. Abandon it, and everything behind it.
    Deferred,
}

impl Outcome {
    /// Whether the message is finished with, either way.
    #[must_use]
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Accepted | Self::Rejected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming(delivery_count: Option<u32>) -> Incoming {
        Incoming {
            body: b"MSH|^~\\&|252".to_vec(),
            body_error: None,
            message_id: Some("MSG1".into()),
            session_id: Some("phw-to-mpi".into()),
            properties: Properties::new(),
            delivery_count,
            token: Token::fake(1),
        }
    }

    #[test]
    fn a_missing_delivery_count_is_a_first_attempt() {
        // spec/10-senders.md §2.2 — the safe reading. Storing a message
        // twice is better than never storing it.
        assert!(incoming(None).is_first_delivery());
    }

    #[test]
    fn delivery_counts_of_zero_and_one_are_both_first_attempts() {
        // Measured against the emulator, which reports 1 on first delivery
        // and 2 after an abandon (spec/03-message-bus.md §8).
        assert!(incoming(Some(0)).is_first_delivery());
        assert!(incoming(Some(1)).is_first_delivery());
    }

    #[test]
    fn a_redelivered_message_is_not_a_first_attempt() {
        assert!(!incoming(Some(2)).is_first_delivery());
        assert!(!incoming(Some(10)).is_first_delivery());
    }

    #[test]
    fn a_body_that_is_not_utf8_reads_as_none_rather_than_lossy() {
        // spec/index.md §0.6 — a payload that is not UTF-8 is rejected at
        // the boundary, not silently mangled into something forwardable.
        let mut message = incoming(None);
        message.body = vec![0xff, 0xfe];
        assert_eq!(message.text(), None);

        let mut errored = incoming(None);
        errored.body_error = Some("AMQP body could not be read as binary data".to_string());
        assert_eq!(errored.text(), None);
    }

    #[test]
    fn an_outgoing_message_builds_by_parts() {
        let message = Outgoing::new("MSH|^~\\&|252")
            .with_message_id("MSG1")
            .with_session("phw-to-mpi");

        assert_eq!(message.text().as_deref(), Some("MSH|^~\\&|252"));
        assert_eq!(message.message_id.as_deref(), Some("MSG1"));
        assert_eq!(message.session_id.as_deref(), Some("phw-to-mpi"));
    }

    #[test]
    fn an_absent_session_is_absent_rather_than_empty() {
        let message = Outgoing::new("x").with_optional_session(None);
        assert_eq!(message.session_id, None);
    }

    #[test]
    fn both_settled_outcomes_are_settled_and_deferred_is_not() {
        // spec/index.md §0.9
        assert!(Outcome::Accepted.is_settled());
        assert!(Outcome::Rejected.is_settled());
        assert!(!Outcome::Deferred.is_settled());
    }
}
