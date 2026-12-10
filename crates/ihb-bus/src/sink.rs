//! One place to send a message to.
//!
//! Implements `spec/03-message-bus.md` §7.2.
//!
//! A service sends to a queue or a topic it was configured with, and does
//! not care which — nor whether the thing on the other side is Azure or a
//! test double. [`MessageSink`] is that narrowing: an entity name, and a
//! way to put one message on it.
//!
//! # Why a trait and not an enum
//!
//! The alternative is a `enum AnySink { Live(..), Fake(..) }` that every
//! service matches on. That works, but it means the production type and the
//! test type are welded together in one definition, and adding a third — a
//! recording sink, a sink that drops everything — edits a type that
//! production code depends on. A trait lets a test define its own sink
//! without touching this file, and `spec/07-hl7-server.md` §9.3 needs
//! exactly that: a sink that records the *order* calls arrive in.
//!
//! # Why it is not object safe, and why that is fine
//!
//! `async fn` in a trait is not dyn-compatible, so there is no
//! `Box<dyn MessageSink>`. Nothing needs one. A service picks its sinks
//! once at startup and holds them for its lifetime, so the type can be a
//! generic parameter; the two call sites in `hl7-server` are the egress
//! sink and the store sink, and both are fixed the moment configuration is
//! read. Generics also mean the send path has no vtable dispatch on the
//! per-message hot path, which the boxed version would.

use std::future::Future;

use crate::error::BusError;
use crate::message::Outgoing;

/// Outcome when a tracked batch send fails partway through (`spec/13-message-replay.md` §5.3).
///
/// Any leading `confirmed` messages in the input slice were durably handed over
/// to the broker before `error` occurred on the remaining tail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("batch send failed after {confirmed} confirmed message(s): {error}")]
pub struct BatchSendError {
    /// Count of leading messages already delivered to the broker.
    pub confirmed: usize,
    /// Failure on the first unconfirmed sub-batch or message.
    #[source]
    pub error: BusError,
}

/// Somewhere a message can be sent.
///
/// Implemented by [`crate::live::LiveSender`] for the real broker and by
/// [`crate::fake::FakeSender`] for tests.
///
/// # Examples
///
/// Writing a function once, against both:
///
/// ```
/// use ihb_bus::fake::FakeBus;
/// use ihb_bus::message::Outgoing;
/// use ihb_bus::sink::MessageSink;
///
/// /// Forward a message, naming its destination if it fails.
/// async fn forward<S: MessageSink>(sink: &S, body: &str) -> Result<(), String> {
///     sink.send(Outgoing::new(body))
///         .await
///         .map_err(|error| format!("{}: {error}", sink.entity()))
/// }
///
/// # tokio_test::block_on(async {
/// let bus = FakeBus::new();
/// let sink = bus.sender("pre-phw-transform");
///
/// forward(&sink, "MSH|^~\\&|252").await.unwrap();
/// assert_eq!(bus.all_sent("pre-phw-transform").len(), 1);
/// # });
/// ```
pub trait MessageSink: Send + Sync {
    /// Send one message.
    ///
    /// Whether this retries, and how many times, is the implementation's
    /// business — [`crate::live::LiveSender`] retries per
    /// `spec/03-message-bus.md` §3.2 and the fake does not. A caller sees
    /// only the outcome, and MUST treat an error as "not sent": for an
    /// ingress server that means no acknowledgement (§5.3 of
    /// `spec/07-hl7-server.md`).
    ///
    /// # Errors
    ///
    /// [`BusError::Send`] when the message could not be handed over, or
    /// [`BusError::MessageTooLarge`] when it never could be.
    fn send(&self, message: Outgoing) -> impl Future<Output = Result<(), BusError>> + Send;

    /// Send several messages as one unit, as far as the transport allows.
    ///
    /// The default sends them one at a time and stops at the first failure,
    /// which is the best an implementation without batching can do.
    /// [`crate::live::LiveSender`] overrides it with a real Service Bus
    /// batch, split by size (`spec/03-message-bus.md` §3.3), so that a
    /// failed attempt delivers nothing from the batch it failed in. A
    /// caller that cares about not duplicating a message on retry
    /// (`spec/13-message-replay.md` §4.2, §5.3) should use this rather than
    /// looping over [`MessageSink::send`].
    ///
    /// # Errors
    ///
    /// As [`MessageSink::send`].
    fn send_batch(
        &self,
        messages: Vec<Outgoing>,
    ) -> impl Future<Output = Result<(), BusError>> + Send {
        async move {
            for message in messages {
                self.send(message).await?;
            }
            Ok(())
        }
    }

    /// The queue or topic this sends to.
    ///
    /// For error messages and log lines. A failure that does not say where
    /// it was going is not much of a failure report.
    /// Send several messages as one unit, returning the confirmed prefix count on
    /// partial failure (`spec/13-message-replay.md` §5.3).
    ///
    /// A batch caller that persists checkpoints per sub-batch uses `confirmed` in
    /// [`BatchSendError`] so already-sent leading messages are not replayed
    /// twice.
    ///
    /// # Errors
    ///
    /// [`BatchSendError`], recording how many leading messages were handed over
    /// before the failure.
    fn send_batch_tracked(
        &self,
        messages: Vec<Outgoing>,
    ) -> impl Future<Output = Result<usize, BatchSendError>> + Send {
        async move {
            let mut confirmed: usize = 0;
            for message in messages {
                if let Err(error) = self.send(message).await {
                    return Err(BatchSendError { confirmed, error });
                }
                confirmed = confirmed.checked_add(1).ok_or_else(|| BatchSendError {
                    confirmed,
                    error: BusError::Send {
                        destination: self.entity().to_string(),
                        attempts: 1,
                        reason: "confirmed message count overflowed".to_string(),
                        disposition: crate::retry::Disposition::Fatal,
                    },
                })?;
            }
            Ok(confirmed)
        }
    }

    /// The queue or topic name this sink targets.
    fn entity(&self) -> &str;
}
