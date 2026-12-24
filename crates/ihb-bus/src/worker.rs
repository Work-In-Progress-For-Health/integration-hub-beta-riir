//! The receive loop, written once.
//!
//! Implements `spec/03-message-bus.md` §5.1.3 to §5.1.5, §5.2, §5.3 and §5.4.
//!
//! Every service that takes messages off the bus runs this loop and supplies
//! only a [`Handler`]: what to do with a message, and how it should be
//! settled. Seven services used to carry a copy each, and the copies had
//! drifted: four did not rebuild a dead connection, one did not reopen a lost
//! session, and none waited after a batch it could not deliver (§5.3.3).
//!
//! # What the loop promises
//!
//! - A batch that was not wholly delivered is followed by a wait, and the wait
//!   grows until a batch settles cleanly. Without it, a destination that is
//!   down uses up a message's ten deliveries in milliseconds and the broker
//!   dead-letters it (§5.4.6).
//! - Messages are handled in order, and nothing behind an undelivered message
//!   is attempted (§5.2.2).
//! - A receiver whose link, session or settlement failed is replaced, not
//!   retried (§5.1.5, §5.2.4).
//! - Shutdown is noticed during every wait.
//!
//! # Testing it
//!
//! [`Source`] and [`Receiver`] are the two things the loop needs from a
//! broker, and are traits so a scripted one can lose a lock or a connection on
//! cue, on a paused clock.

// The `azservicebus` futures this awaits are about 32 KB; `crate::live`
// records why that is allowed rather than boxed away.
#![allow(clippy::large_futures)]
#![allow(
    clippy::future_not_send,
    reason = "a service runs one loop, on its main task; asking `Send` of every handler would \
              restrict them for nothing"
)]

use std::future::Future;
use std::time::Duration;

use ihb_runtime::backoff::Backoff;
use ihb_runtime::shutdown::Watcher;
use ihb_telemetry::metrics::Metrics;
use ihb_telemetry::otel::Work;

use crate::error::{BusError, PermanentFailures};
use crate::live::{DRAINED_SESSION_WAIT, LiveBus, LiveReceiver, renewal_was_clean};
use crate::message::{Incoming, Outcome};
use crate::renew::LockRenewer;

/// The longest wait between attempts to open a receiver.
///
/// The Python's sleep after `SessionCannotBeLockedError`
/// (`spec/03-message-bus.md` §5.3).
const MAX_OPEN_DELAY: Duration = Duration::from_secs(60);

/// How many times in a row opening may fail before the process gives up.
///
/// With the waits of [`MAX_OPEN_DELAY`] that is about two and a quarter
/// minutes: longer than a broker failover, shorter than an outage anyone
/// should have to notice by themselves (`spec/03-message-bus.md` §5.1.5a).
const MAX_OPEN_FAILURES: usize = 6;

/// What to do with a message once it has been handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// Its work is done. Complete it.
    Complete,
    /// Not delivered. Abandon it, so the broker redelivers it.
    Abandon,
    /// It can never succeed. Dead-letter it.
    DeadLetter {
        /// The reason, for whoever triages the dead-letter queue.
        reason: String,
        /// The description: identifiers, never payload (`spec/index.md` §0.8).
        description: String,
    },
}

/// What a [`Handler`] decided about the messages it was offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// One settlement for each leading message it handled, in order.
    settlements: Vec<Settlement>,
    /// Leave the rest of the batch unattempted.
    stop: bool,
}

impl Decision {
    /// The first message was handled, and only that one.
    ///
    /// An [`Settlement::Abandon`] stops the batch: order within a session is
    /// the contract (`spec/03-message-bus.md` §5.2.2).
    ///
    /// # Examples
    ///
    /// ```
    /// use ihb_bus::worker::{Decision, Settlement};
    ///
    /// assert!(!Decision::one(Settlement::Complete).stops_the_batch());
    /// assert!(Decision::one(Settlement::Abandon).stops_the_batch());
    /// ```
    #[must_use]
    pub fn one(settlement: Settlement) -> Self {
        Self {
            stop: settlement == Settlement::Abandon,
            settlements: vec![settlement],
        }
    }

    /// All `count` messages were handled together, with one outcome
    /// (`spec/03-message-bus.md` §5.2.3).
    #[must_use]
    pub fn all(count: usize, settlement: Settlement) -> Self {
        Self {
            stop: settlement == Settlement::Abandon,
            settlements: vec![settlement; count],
        }
    }

    /// The same decision, leaving the rest of the batch unattempted.
    ///
    /// For a sender's `AR`, which is dead-lettered and still holds back what
    /// follows it (`spec/10-senders.md` §3.7.1).
    #[must_use]
    pub const fn and_stop(mut self) -> Self {
        self.stop = true;
        self
    }

    /// Whether the rest of the batch is left unattempted.
    #[must_use]
    pub const fn stops_the_batch(&self) -> bool {
        self.stop
    }
}

/// What a service does with its messages.
pub trait Handler {
    /// Handle one or more messages from the front of `batch`, which is never
    /// empty, and say how to settle them.
    ///
    /// Called again with whatever is left. A handler that takes one message at
    /// a time has it settled before the next is started, so a lock that has
    /// been lost is noticed before more work is done under it.
    fn handle(&mut self, batch: &[Incoming]) -> impl Future<Output = Decision>;

    /// Whether it takes the whole batch at once. Such a call is the work of many
    /// messages and belongs to no one trace, so it has no span
    /// (`spec/04-observability.md` §4.7.5).
    fn takes_batches(&self) -> bool {
        false
    }
}

/// An open receiver.
pub trait Receiver {
    /// The queue, or `topic/subscription`.
    fn entity(&self) -> &str;

    /// Receive up to `limit` messages; empty when none came in time.
    fn receive(&self, limit: u32) -> impl Future<Output = Result<Vec<Incoming>, BusError>>;

    /// As [`Receiver::receive`], from a session that has already been read and
    /// is given up once it is empty: a short wait, because the other sessions
    /// are waiting too (`spec/03-message-bus.md` §5.1.5d).
    fn receive_more(&self, limit: u32) -> impl Future<Output = Result<Vec<Incoming>, BusError>> {
        self.receive(limit)
    }

    /// Complete, abandon or dead-letter one message.
    fn settle(
        &self,
        message: &Incoming,
        settlement: &Settlement,
    ) -> impl Future<Output = Result<(), BusError>>;

    /// Start renewing the session lock, when there is a session.
    fn renewer(&self) -> Option<LockRenewer>;

    /// Close it.
    fn close(self) -> impl Future<Output = Result<(), BusError>>;
}

/// Where receivers come from.
pub trait Source {
    /// The receiver this opens.
    type Receiver: Receiver;

    /// The queue, or `topic/subscription`.
    fn entity(&self) -> String;

    /// Whether this takes any session that has work, so that finding none is
    /// the normal state of an idle queue and not a failure to open.
    fn takes_any_session(&self) -> bool;

    /// Open a receiver.
    fn open(&self) -> impl Future<Output = Result<Self::Receiver, BusError>>;

    /// Replace the connection receivers are opened on.
    fn rebuild(&self) -> impl Future<Output = Result<(), BusError>>;
}

/// Which session of an entity to read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionChoice {
    /// The entity has no sessions.
    None,
    /// This one.
    Fixed(String),
    /// Whichever has work.
    Any,
}

/// The queue or subscription a service reads, and which session of it.
///
/// # Examples
///
/// ```
/// use ihb_bus::worker::Ingress;
///
/// let ingress = Ingress::subscription("lims", "lims-wrrs-sub").with_session(Some("lims"));
/// assert_eq!(ingress.entity(), "lims/lims-wrrs-sub");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ingress {
    /// The queue, or the topic.
    name: String,
    /// The subscription, when `name` is a topic.
    subscription: Option<String>,
    /// The session.
    session: SessionChoice,
}

impl Ingress {
    /// A queue, with no session.
    #[must_use]
    pub fn queue(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            subscription: None,
            session: SessionChoice::None,
        }
    }

    /// A topic subscription, with no session.
    #[must_use]
    pub fn subscription(topic: impl Into<String>, subscription: impl Into<String>) -> Self {
        Self {
            name: topic.into(),
            subscription: Some(subscription.into()),
            session: SessionChoice::None,
        }
    }

    /// Read this session, when there is one.
    #[must_use]
    pub fn with_session(mut self, session: Option<&str>) -> Self {
        self.session = session.map_or(SessionChoice::None, |id| {
            SessionChoice::Fixed(id.to_string())
        });
        self
    }

    /// Read whichever session has work.
    #[must_use]
    pub fn with_any_session(mut self) -> Self {
        self.session = SessionChoice::Any;
        self
    }

    /// The queue, or `topic/subscription` (`spec/03-message-bus.md` §2.2).
    #[must_use]
    pub fn entity(&self) -> String {
        self.subscription.as_ref().map_or_else(
            || self.name.clone(),
            |subscription| format!("{}/{subscription}", self.name),
        )
    }
}

/// An [`Ingress`] on the real broker.
#[derive(Debug)]
pub struct LiveSource<'a> {
    /// The connection.
    bus: &'a LiveBus,
    /// What to open on it.
    ingress: Ingress,
}

impl<'a> LiveSource<'a> {
    /// Read `ingress` over `bus`.
    #[must_use]
    pub const fn new(bus: &'a LiveBus, ingress: Ingress) -> Self {
        Self { bus, ingress }
    }
}

impl Source for LiveSource<'_> {
    type Receiver = LiveReceiver;

    fn entity(&self) -> String {
        self.ingress.entity()
    }

    fn takes_any_session(&self) -> bool {
        self.ingress.session == SessionChoice::Any
    }

    async fn open(&self) -> Result<LiveReceiver, BusError> {
        let name = &self.ingress.name;
        match (&self.ingress.subscription, &self.ingress.session) {
            (None, SessionChoice::None) => self.bus.queue_receiver(name).await,
            (None, SessionChoice::Fixed(id)) => self.bus.session_receiver(name, id).await,
            (None, SessionChoice::Any) => self.bus.next_session_receiver(name).await,
            (Some(subscription), SessionChoice::None) => {
                self.bus
                    .plain_subscription_receiver(name, subscription)
                    .await
            }
            (Some(subscription), SessionChoice::Fixed(id)) => {
                self.bus.subscription_receiver(name, subscription, id).await
            }
            (Some(subscription), SessionChoice::Any) => {
                self.bus
                    .next_subscription_session_receiver(name, subscription)
                    .await
            }
        }
    }

    async fn rebuild(&self) -> Result<(), BusError> {
        self.bus.rebuild().await
    }
}

impl Receiver for LiveReceiver {
    fn entity(&self) -> &str {
        Self::entity(self)
    }

    async fn receive(&self, limit: u32) -> Result<Vec<Incoming>, BusError> {
        Self::receive(self, limit).await
    }

    async fn receive_more(&self, limit: u32) -> Result<Vec<Incoming>, BusError> {
        Self::receive_first_within(self, limit, DRAINED_SESSION_WAIT).await
    }

    async fn settle(&self, message: &Incoming, settlement: &Settlement) -> Result<(), BusError> {
        match settlement {
            Settlement::Complete => Self::settle(self, message, Outcome::Accepted).await,
            Settlement::Abandon => Self::settle(self, message, Outcome::Deferred).await,
            Settlement::DeadLetter {
                reason,
                description,
            } => Self::dead_letter(self, message, reason, description).await,
        }
    }

    fn renewer(&self) -> Option<LockRenewer> {
        self.renew_session_lock()
    }

    async fn close(self) -> Result<(), BusError> {
        Self::close(self).await
    }
}

/// How the loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finished {
    /// Shutdown was requested.
    Stopped,
    /// The service cannot do its work and will not recover by waiting. The
    /// caller stops its health check and exits non-zero, so the platform
    /// restarts it (`spec/05-health-check.md` §3.6).
    Unhealthy,
}

/// Receive and handle until shutdown, or until there is no point going on.
///
/// `limit` is the most messages to take at once.
pub async fn run<S: Source, H: Handler>(
    source: &S,
    handler: &mut H,
    limit: u32,
    metrics: &Metrics,
    watcher: &Watcher,
) -> Finished {
    let finished = receive(source, handler, limit, metrics, watcher).await;
    flush_telemetry().await;
    finished
}

/// Export the audit events, metrics and traces of the last messages, which are
/// still waiting for their batch to fill (`spec/04-observability.md` §6.3.6).
///
/// [`run`] does this. A service with no receive loop calls it when it stops.
pub async fn flush_telemetry() {
    if let Err(error) = tokio::task::spawn_blocking(ihb_telemetry::export::flush).await {
        tracing::warn!(%error, "the last telemetry was not exported");
    }
}

/// [`run`], up to the end of the loop.
async fn receive<S: Source, H: Handler>(
    source: &S,
    handler: &mut H,
    limit: u32,
    metrics: &Metrics,
    watcher: &Watcher,
) -> Finished {
    let entity = source.entity();
    let mut retry = Retry::new();
    let mut rebuild = false;

    loop {
        let receiver = match open(source, &entity, rebuild, watcher).await {
            Ok(receiver) => receiver,
            Err(finished) => return finished,
        };

        // §5.1.3 — without renewal the lock expires while the flow is idle
        // and every later receive fails.
        let renewer = receiver.renewer();
        if let Some(renewer) = &renewer {
            renewer.end_batch();
        }
        let end = serve(
            &receiver,
            renewer.as_ref(),
            source.takes_any_session(),
            handler,
            limit,
            &mut retry,
            watcher,
        )
        .await;

        // §5.1.4 — the renewer stops **before** the receiver closes, so no
        // renewal is in flight against a receiver being torn down. `close`
        // refuses while the renewer holds it, which makes the ordering
        // enforced rather than remembered.
        if let Some(renewer) = renewer {
            let ended = renewer.stop().await;
            if !renewal_was_clean(ended) {
                tracing::warn!(?ended, "the session lock renewer ended badly");
            }
        }
        // §1.4c — a connection that will not close a link will not open one.
        let unanswered = receiver.close().await.is_err_and(|error| {
            tracing::warn!(%error, "the receiver did not close cleanly");
            error.needs_rebuild()
        });

        match end {
            End::Stopped => return Finished::Stopped,
            End::Unhealthy => return Finished::Unhealthy,
            End::Reopen { stale, wait } => {
                // The receiver is closed for the wait, as in the Python, which
                // opens one per receive. Holding it would keep the session from
                // another replica, and would hand back whatever the link had
                // already buffered ahead of the messages just abandoned.
                if wait && !retry.wait(&entity, metrics, watcher).await {
                    return Finished::Stopped;
                }
                rebuild = stale || unanswered;
            }
        }
    }
}

/// Why [`serve`] finished with a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Shutdown was requested.
    Stopped,
    /// Permanent errors repeated (`spec/03-message-bus.md` §5.3.2).
    Unhealthy,
    /// This receiver is finished with; open another.
    Reopen {
        /// The connection is dead too: rebuild it first (§1.4).
        stale: bool,
        /// Wait out the back-off before reopening (§5.4).
        wait: bool,
    },
}

/// What outlives one receiver: how badly things have been going.
struct Retry {
    /// The schedule of `spec/03-message-bus.md` §5.4.
    backoff: Backoff,
    /// Consecutive permanent failures (§5.3.2).
    permanent: PermanentFailures,
    /// A batch went undelivered, and none has settled cleanly since.
    undelivered: bool,
    /// When the wait just finished ran out; taken by the line it is logged in.
    due: Option<tokio::time::Instant>,
}

impl Retry {
    /// Nothing has gone wrong yet.
    const fn new() -> Self {
        Self {
            backoff: Backoff::new(),
            permanent: PermanentFailures::new(),
            undelivered: false,
            due: None,
        }
    }

    /// A batch settled cleanly: back to the start of the schedule (§5.4.2).
    const fn delivered(&mut self) {
        self.backoff.succeeded();
        self.undelivered = false;
        self.due = None;
    }

    /// A receive worked and brought nothing.
    ///
    /// That shows the broker is well, so it clears a wait the broker caused.
    /// It says nothing about an undelivered message, which is merely not back
    /// yet, so it does not clear a wait a message caused (§5.4.2).
    fn idle(&mut self, entity: &str) {
        if !self.undelivered {
            self.delivered();
        } else if let Some(due) = self.due.take() {
            // §5.4.5 — the most useful line there is for a stalled flow.
            tracing::info!(
                queue = %entity,
                attempt = self.backoff.attempt(),
                seconds_since_due = due.elapsed().as_secs(),
                "no messages received during the retry window; \
                 the message may not be available again yet"
            );
        }
    }

    /// Record a failure and wait it out. `false` means shutdown was requested.
    ///
    /// Waits the delay in force **now** and raises it afterwards, so the first
    /// wait is the five seconds §5.4.1 asks for and not the second step.
    async fn wait(&mut self, entity: &str, metrics: &Metrics, watcher: &Watcher) -> bool {
        let current = self.backoff.clone();
        self.backoff.failed();
        let delay = current.delay();
        let attempt = self.backoff.attempt();

        tracing::warn!(
            queue = %entity,
            attempt,
            seconds = delay.as_secs(),
            "waiting before the next receive"
        );
        metrics.retry_delay_seconds(delay.as_secs_f64(), entity, attempt);

        let elapsed = current.wait(watcher).await;
        self.due = Some(tokio::time::Instant::now());
        elapsed
    }
}

/// Open a receiver, retrying with a wait that grows to [`MAX_OPEN_DELAY`].
///
/// `Err` when shutdown was requested, or when it is time to give up
/// (`spec/03-message-bus.md` §5.1.5a):
///
/// - **another receiver holds the session**: never. The lock comes free, and
///   until it does another replica is doing the work;
/// - **no session has work**, for a source that takes any: never. That is an
///   idle queue;
/// - **permanent errors**: at the third in a row (§5.3.2);
/// - **anything else**: at the [`MAX_OPEN_FAILURES`]th in a row, rebuilding the
///   connection before each new attempt.
async fn open<S: Source>(
    source: &S,
    entity: &str,
    mut rebuild: bool,
    watcher: &Watcher,
) -> Result<S::Receiver, Finished> {
    let mut waits = Backoff::new().with_max_delay(MAX_OPEN_DELAY);
    let mut permanent = PermanentFailures::new();
    // One step for each failure that may be followed by another attempt.
    let mut more_attempts = 1..MAX_OPEN_FAILURES;

    while watcher.is_running() {
        let error = match open_once(source, &mut rebuild).await {
            Ok(receiver) => {
                tracing::info!(entity = %entity, "receiver open");
                return Ok(receiver);
            }
            Err(error) => error,
        };

        if permanent.failed(&error) {
            tracing::error!(%error, entity = %entity, "permanent Service Bus errors repeated; giving up");
            return Err(Finished::Unhealthy);
        }
        if error.is_session_held() {
            tracing::warn!(entity = %entity, "another receiver holds the session; waiting for it");
        } else if source.takes_any_session() && !error.is_permanent() && !error.needs_rebuild() {
            tracing::debug!(%error, entity = %entity, "no session available yet");
        } else {
            tracing::error!(%error, entity = %entity, "could not open the receiver");
            if more_attempts.next().is_none() {
                return Err(Finished::Unhealthy);
            }
            rebuild |= !error.is_permanent();
        }

        if !waits.wait(watcher).await {
            break;
        }
        waits.failed();
    }
    Err(Finished::Stopped)
}

/// One attempt to open a receiver, rebuilding the connection first when asked.
///
/// `rebuild` is cleared only once a rebuild has worked: until then there is no
/// connection to open anything on (`spec/03-message-bus.md` §1.4b).
async fn open_once<S: Source>(source: &S, rebuild: &mut bool) -> Result<S::Receiver, BusError> {
    if *rebuild {
        source.rebuild().await?;
        *rebuild = false;
    }
    source.open().await
}

/// Receive and handle on one receiver until it has to be replaced.
async fn serve<R: Receiver, H: Handler>(
    receiver: &R,
    renewer: Option<&LockRenewer>,
    any_session: bool,
    handler: &mut H,
    limit: u32,
    retry: &mut Retry,
    watcher: &Watcher,
) -> End {
    // Whether this receiver has ever worked. A lock that lapses after good
    // service is reopened at once; one that fails every time it is opened has
    // to be waited for, or reopening is a hot loop.
    let mut proven = false;

    while watcher.is_running() {
        let outcome = if any_session && proven {
            receiver.receive_more(limit).await
        } else {
            receiver.receive(limit).await
        };
        let batch = match outcome {
            Ok(batch) => batch,
            Err(error) => {
                if retry.permanent.failed(&error) {
                    tracing::error!(%error, "permanent Service Bus errors repeated; giving up");
                    return End::Unhealthy;
                }
                let stale = error.needs_rebuild();
                let gone = stale || error.is_session_lost();
                if gone {
                    tracing::warn!(%error, stale, "the receiver was lost; reopening it");
                } else {
                    tracing::error!(%error, "receive failed");
                }
                return End::Reopen {
                    stale,
                    wait: !(gone && proven),
                };
            }
        };
        proven = true;
        retry.permanent.succeeded();

        // The receive window expiring on an idle queue (§5.1.2), not a fault.
        if batch.is_empty() {
            retry.idle(receiver.entity());
            if any_session {
                // §5.1.5d — this session is drained. Its lock would be renewed
                // for as long as it was held, and the others would wait.
                return End::Reopen {
                    stale: false,
                    wait: false,
                };
            }
            continue;
        }

        if let Some(renewer) = renewer {
            renewer.begin_batch();
        }
        let result = handle_batch(receiver, renewer, handler, &batch).await;
        if let Some(renewer) = renewer {
            renewer.end_batch();
        }

        match result {
            Batch::Clean => retry.delivered(),
            Batch::Undelivered => {
                retry.undelivered = true;
                return End::Reopen {
                    stale: false,
                    wait: true,
                };
            }
            Batch::Unsettled { stale } => {
                retry.undelivered = true;
                return End::Reopen { stale, wait: true };
            }
        }
        if renewer.is_some_and(LockRenewer::has_ended) {
            // The batch is done but the lock is not being kept. Better to give
            // the session up now than to find out from the next message.
            return End::Reopen {
                stale: false,
                wait: false,
            };
        }
    }
    End::Stopped
}

/// How a batch went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Batch {
    /// Every message was completed or dead-lettered.
    Clean,
    /// At least one message was abandoned.
    Undelivered,
    /// The broker may not have been told what happened to a message.
    Unsettled {
        /// The connection is dead too.
        stale: bool,
    },
}

/// Handle a batch from the front, settling as it goes.
async fn handle_batch<R: Receiver, H: Handler>(
    receiver: &R,
    renewer: Option<&LockRenewer>,
    handler: &mut H,
    batch: &[Incoming],
) -> Batch {
    let mut rest = batch;
    while !rest.is_empty() {
        if renewer.is_some_and(LockRenewer::has_ended) {
            // §5.1.3 — handling more without the lock would only do the work
            // twice: the session is about to be someone else's.
            tracing::warn!(
                remaining = rest.len(),
                "the session lock is no longer renewed; abandoning the rest of the batch"
            );
            abandon(receiver, rest).await;
            return Batch::Unsettled { stale: false };
        }

        let work = rest
            .first()
            .filter(|_| !handler.takes_batches())
            .map(|message| Work::on_message(receiver.entity(), &message.properties));
        let decision = match &work {
            Some(work) => work.run(handler.handle(rest)).await,
            None => handler.handle(rest).await,
        };
        if let Some(work) = work {
            match decision.settlements.first() {
                Some(Settlement::Complete) => {}
                Some(Settlement::DeadLetter { .. }) => work.failed("dead-lettered"),
                Some(Settlement::Abandon) | None => work.failed("abandoned"),
            }
        }
        let decided = decision.settlements.len();
        let mut abandoned = false;
        let mut failure: Option<BusError> = None;

        for (message, settlement) in rest.iter().zip(&decision.settlements) {
            abandoned |= *settlement == Settlement::Abandon;
            if let Err(error) = receiver.settle(message, settlement).await {
                tracing::error!(%error, "could not settle a message");
                let dead = is_finished(&error);
                failure = Some(error);
                if dead {
                    break;
                }
                // Not dead: the remaining decisions are still worth sending.
                // A stored batch must not be stored again because one of its
                // hundred completions failed.
            }
        }
        rest = rest.get(decided..).unwrap_or(&[]);

        if let Some(error) = failure {
            // §5.2.4 — the failed message comes back when its lock expires, so
            // nothing behind it may go first.
            if !is_finished(&error) {
                abandon(receiver, rest).await;
            }
            return Batch::Unsettled {
                stale: error.needs_rebuild(),
            };
        }
        // A handler that decided nothing would be asked for ever.
        if decision.stop || decided == 0 {
            if !rest.is_empty() {
                tracing::warn!(
                    remaining = rest.len(),
                    "abandoning the rest of the batch behind an undelivered message"
                );
                abandon(receiver, rest).await;
                abandoned = true;
            }
            return if abandoned {
                Batch::Undelivered
            } else {
                Batch::Clean
            };
        }
    }
    Batch::Clean
}

/// Whether this receiver can settle nothing more.
fn is_finished(error: &BusError) -> bool {
    error.needs_rebuild() || error.is_session_lost()
}

/// Abandon messages that were never attempted (§5.2.2).
///
/// A failure is only logged: the lock expiring has the same effect.
async fn abandon<R: Receiver>(receiver: &R, messages: &[Incoming]) {
    for message in messages {
        if let Err(error) = receiver.settle(message, &Settlement::Abandon).await {
            tracing::error!(%error, "could not abandon a message behind a failure");
            if is_finished(&error) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use ihb_runtime::shutdown::Shutdown;
    use tokio::time::Instant;

    use super::*;
    use crate::message::Token;
    use crate::metadata::Properties;

    /// Azure's default, and the emulator's.
    const MAX_DELIVERY_COUNT: u32 = 10;

    /// One message on the scripted broker.
    #[derive(Clone)]
    struct Queued {
        id: String,
        deliveries: u32,
    }

    /// A broker that keeps order, counts deliveries, and fails on cue.
    #[derive(Default)]
    struct State {
        waiting: Vec<Queued>,
        completed: Vec<String>,
        dead_lettered: Vec<String>,
        /// When each batch was handed out, and what was in it.
        received: Vec<(Duration, Vec<String>)>,
        /// Results for the next operations; empty means it works.
        opens: VecDeque<BusError>,
        receives: VecDeque<BusError>,
        settles: VecDeque<BusError>,
        closes: VecDeque<BusError>,
        /// What was done to the connection, in order.
        log: Vec<&'static str>,
        /// Every open fails with this, once set.
        never_opens: Option<BusError>,
    }

    struct Broker {
        state: RefCell<State>,
        started: Instant,
        any_session: bool,
        shutdown: Shutdown,
        /// Whether the receivers it opens renew a lock.
        renews: bool,
    }

    impl Broker {
        fn with(ids: &[&str]) -> Self {
            let waiting = ids
                .iter()
                .map(|id| Queued {
                    id: (*id).to_string(),
                    deliveries: 0,
                })
                .collect();
            Self {
                state: RefCell::new(State {
                    waiting,
                    ..State::default()
                }),
                started: Instant::now(),
                any_session: false,
                shutdown: Shutdown::new(),
                renews: false,
            }
        }

        /// Stop the loop after `after` of virtual time.
        fn stop_after(&self, after: Duration) {
            let shutdown = self.shutdown.clone();
            tokio::spawn(async move {
                // pause-ok: the clock is paused; this is virtual time.
                tokio::time::sleep(after).await;
                shutdown.stop();
            });
        }

        async fn run<H: Handler>(&self, handler: &mut H) -> Finished {
            let metrics = Metrics::new("w", "m", "h", "p");
            super::run(&self, handler, 100, &metrics, &self.shutdown.watcher()).await
        }

        /// The seconds at which a non-empty batch was handed out.
        fn received_at(&self) -> Vec<u64> {
            let state = self.state.borrow();
            state.received.iter().map(|(at, _)| at.as_secs()).collect()
        }

        fn count(&self, action: &str) -> usize {
            let state = self.state.borrow();
            state.log.iter().filter(|entry| **entry == action).count()
        }
    }

    impl<'a> Source for &'a Broker {
        type Receiver = Link<'a>;

        fn entity(&self) -> String {
            "in".to_string()
        }

        fn takes_any_session(&self) -> bool {
            self.any_session
        }

        #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
        async fn open(&self) -> Result<Link<'a>, BusError> {
            let mut state = self.state.borrow_mut();
            state.log.push("open");
            if let Some(error) = state
                .opens
                .pop_front()
                .or_else(|| state.never_opens.clone())
            {
                return Err(error);
            }
            Ok(Link { broker: self })
        }

        #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
        async fn rebuild(&self) -> Result<(), BusError> {
            self.state.borrow_mut().log.push("rebuild");
            Ok(())
        }
    }

    struct Link<'a> {
        broker: &'a Broker,
    }

    impl Receiver for Link<'_> {
        fn entity(&self) -> &'static str {
            "in"
        }

        async fn receive_more(&self, limit: u32) -> Result<Vec<Incoming>, BusError> {
            if self.broker.state.borrow().waiting.is_empty() {
                // pause-ok: the clock is paused; this is virtual time.
                tokio::time::sleep(DRAINED_SESSION_WAIT).await;
                return Ok(Vec::new());
            }
            self.receive(limit).await
        }

        async fn receive(&self, limit: u32) -> Result<Vec<Incoming>, BusError> {
            let failure = self.broker.state.borrow_mut().receives.pop_front();
            if let Some(error) = failure {
                return Err(error);
            }
            if self.broker.state.borrow().waiting.is_empty() {
                // pause-ok: the clock is paused; this is virtual time.
                tokio::time::sleep(Duration::from_secs(15)).await;
                return Ok(Vec::new());
            }
            let mut state = self.broker.state.borrow_mut();
            let take = state.waiting.len().min(usize::try_from(limit).unwrap());
            let mut batch = Vec::new();
            for queued in state.waiting.iter_mut().take(take) {
                queued.deliveries += 1;
                batch.push(Incoming {
                    body: Vec::new(),
                    body_error: None,
                    message_id: Some(queued.id.clone()),
                    session_id: None,
                    properties: Properties::new(),
                    delivery_count: Some(queued.deliveries),
                    token: Token(0),
                });
            }
            let ids = batch.iter().map(id_of).collect();
            state.received.push((self.broker.started.elapsed(), ids));
            Ok(batch)
        }

        #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
        async fn settle(
            &self,
            message: &Incoming,
            settlement: &Settlement,
        ) -> Result<(), BusError> {
            let mut state = self.broker.state.borrow_mut();
            if let Some(error) = state.settles.pop_front() {
                return Err(error);
            }
            let id = id_of(message);
            let at = state.waiting.iter().position(|q| q.id == id).unwrap();
            match settlement {
                Settlement::Complete => {
                    state.waiting.remove(at);
                    state.completed.push(id);
                }
                Settlement::DeadLetter { .. } => {
                    state.waiting.remove(at);
                    state.dead_lettered.push(id);
                }
                Settlement::Abandon if state.waiting[at].deliveries >= MAX_DELIVERY_COUNT => {
                    state.waiting.remove(at);
                    state.dead_lettered.push(id);
                }
                Settlement::Abandon => {}
            }
            Ok(())
        }

        fn renewer(&self) -> Option<LockRenewer> {
            self.broker
                .renews
                .then(|| LockRenewer::start(|| std::future::ready(true)))
        }

        #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
        async fn close(self) -> Result<(), BusError> {
            let mut state = self.broker.state.borrow_mut();
            state.log.push("close");
            state.closes.pop_front().map_or(Ok(()), Err)
        }
    }

    fn id_of(message: &Incoming) -> String {
        message.message_id.clone().unwrap()
    }

    /// Settles each message as `decide` says, and remembers what it saw.
    struct Each<F> {
        decide: F,
        seen: Vec<String>,
        takes: Duration,
    }

    impl<F: FnMut(&str) -> Settlement> Each<F> {
        fn new(decide: F) -> Self {
            Self {
                decide,
                seen: Vec::new(),
                takes: Duration::ZERO,
            }
        }
    }

    impl<F: FnMut(&str) -> Settlement> Handler for Each<F> {
        async fn handle(&mut self, batch: &[Incoming]) -> Decision {
            // pause-ok: the clock is paused; this is virtual time.
            tokio::time::sleep(self.takes).await;
            let id = id_of(&batch[0]);
            let settlement = (self.decide)(&id);
            self.seen.push(id);
            Decision::one(settlement)
        }
    }

    fn receive_error(reason: &str) -> BusError {
        BusError::Receive {
            entity: "in".into(),
            reason: reason.into(),
        }
    }

    fn settle_error(reason: &str) -> BusError {
        BusError::Disposition {
            action: "complete",
            entity: "in".into(),
            reason: reason.into(),
        }
    }

    const LOCK_LOST: &str = "Local error: RemoteClosedWithError(Error { condition: \
                             Custom(Symbol(\"com.microsoft:session-lock-lost\")) })";
    const LINK_DEAD: &str = "Local error: ExpectImmediateDetach";
    const HELD: &str = "com.microsoft:session-cannot-be-locked";
    const MISSING: &str = "Error { condition: AmqpError(NotFound), description: None }";

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_will_not_close_a_receiver_is_rebuilt_before_the_next() {
        // spec/03-message-bus.md §1.4c.
        for (reason, rebuilds) in [
            ("the broker did not answer, so the connection is closed", 1),
            ("the peer sent an unexpected detach reply", 0),
        ] {
            let broker = Broker::with(&["1"]);
            broker
                .state
                .borrow_mut()
                .closes
                .push_back(BusError::Receive {
                    entity: "in".into(),
                    reason: reason.into(),
                });
            broker.stop_after(Duration::from_secs(60));
            let mut attempts = 0;
            let mut handler = Each::new(|_: &str| {
                attempts += 1;
                if attempts == 1 {
                    Settlement::Abandon
                } else {
                    Settlement::Complete
                }
            });
            assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
            assert_eq!(broker.state.borrow().completed, ["1"], "{reason}");
            assert_eq!(broker.count("rebuild"), rebuilds, "{reason}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_undelivered_batch_is_retried_on_the_back_off_schedule() {
        // spec/03-message-bus.md §5.4.6 — with the destination down, five
        // messages used up ten deliveries each in no time at all and were
        // dead-lettered. The first wait is five seconds, and each doubles.
        let broker = Broker::with(&["M1", "M2", "M3", "M4", "M5"]);
        let mut handler = Each::new(|_| Settlement::Abandon);
        broker.stop_after(Duration::from_secs(100));

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);

        assert_eq!(broker.received_at(), [0, 5, 15, 35, 75]);
        assert_eq!(handler.seen, ["M1"; 5], "nothing behind M1 was attempted");
        assert_eq!(broker.state.borrow().dead_lettered, Vec::<String>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn each_message_is_a_span_and_a_whole_batch_is_none() {
        // `spec/04-observability.md` §4.7.2 and §4.7.5.
        struct Whole;
        impl Handler for Whole {
            fn takes_batches(&self) -> bool {
                true
            }
            #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
            async fn handle(&mut self, batch: &[Incoming]) -> Decision {
                Decision::all(batch.len(), Settlement::Complete)
            }
        }

        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = ihb_telemetry::otel::subscriber(
            "off".parse().unwrap(),
            Some(&ihb_telemetry::export::Providers {
                traces: provider,
                ..Default::default()
            }),
        );
        let _guard = tracing::subscriber::set_default(subscriber);

        let broker = Broker::with(&["a", "b"]);
        broker.stop_after(Duration::from_secs(1));
        let mut handler = Each::new(|id| match id {
            "a" => Settlement::DeadLetter {
                reason: "r".into(),
                description: "d".into(),
            },
            _ => Settlement::Complete,
        });
        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);

        let spans = exporter.get_finished_spans().unwrap();
        let statuses: Vec<String> = spans
            .iter()
            .map(|span| format!("{:?}", span.status))
            .collect();
        assert_eq!(statuses.len(), 2, "{statuses:?}");
        assert!(statuses[0].contains("dead-lettered"), "{statuses:?}");
        assert_eq!(statuses[1], "Unset");

        exporter.reset();
        let broker = Broker::with(&["a", "b"]);
        broker.stop_after(Duration::from_secs(1));
        assert_eq!(broker.run(&mut Whole).await, Finished::Stopped);
        assert_eq!(broker.state.borrow().completed.len(), 2);
        assert_eq!(exporter.get_finished_spans().unwrap().len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_clean_batch_starts_the_schedule_again() {
        // spec/03-message-bus.md §5.4.2
        let broker = Broker::with(&["M1"]);
        let mut attempts = 0;
        let mut handler = Each::new(|_| {
            attempts += 1;
            // Fails twice, works, then fails again.
            if attempts == 3 {
                broker.state.borrow_mut().waiting.push(Queued {
                    id: "M2".into(),
                    deliveries: 0,
                });
                Settlement::Complete
            } else {
                Settlement::Abandon
            }
        });
        broker.stop_after(Duration::from_secs(21));

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);

        // 5 s and 10 s for M1; M2's own first wait is 5 s again.
        assert_eq!(broker.received_at(), [0, 5, 15, 15, 20]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_receive_does_not_forget_an_undelivered_message() {
        // spec/03-message-bus.md §5.4.2, §5.4.5 — an abandoned message may
        // not be back yet. Finding nothing is not the same as succeeding.
        let broker = Broker::with(&["M1"]);
        let mut retry = Retry::new();
        let metrics = Metrics::new("w", "m", "h", "p");
        let watcher = broker.shutdown.watcher();

        retry.undelivered = true;
        assert!(retry.wait("in", &metrics, &watcher).await);
        retry.idle("in");
        assert_eq!(retry.backoff.delay(), Duration::from_secs(10));

        retry.delivered();
        assert_eq!(retry.backoff.delay(), Duration::from_secs(5));

        // A wait the broker caused is cleared by the broker working.
        assert!(retry.wait("in", &metrics, &watcher).await);
        retry.idle("in");
        assert_eq!(retry.backoff.delay(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_during_a_back_off_ends_the_loop_at_once() {
        // spec/03-message-bus.md §5.4.3
        let broker = Broker::with(&["M1"]);
        let mut handler = Each::new(|_| Settlement::Abandon);
        broker.stop_after(Duration::from_secs(17));

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        assert_eq!(broker.started.elapsed(), Duration::from_secs(17));
        // Closed for the wait, and not opened again.
        assert_eq!(broker.count("open"), broker.count("close"));
    }

    #[tokio::test(start_paused = true)]
    async fn messages_behind_a_dead_letter_are_still_handled() {
        // spec/03-message-bus.md §5.2.2 — a dead letter is out of the way.
        let broker = Broker::with(&["M1", "M2"]);
        let mut handler = Each::new(|id| {
            if id == "M1" {
                Settlement::DeadLetter {
                    reason: "r".into(),
                    description: "d".into(),
                }
            } else {
                Settlement::Complete
            }
        });
        broker.stop_after(Duration::from_secs(1));

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        assert_eq!(broker.state.borrow().dead_lettered, ["M1"]);
        assert_eq!(broker.state.borrow().completed, ["M2"]);
        assert_eq!(broker.received_at(), [0], "nothing to wait for");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_settlement_stops_the_batch_and_reopens() {
        // spec/03-message-bus.md §5.2.4 — M1 was handled but the broker does
        // not know it. It comes back, so M2 must not go ahead of it.
        for (reason, rebuilds) in [(LOCK_LOST, 0), (LINK_DEAD, 1), ("timed out", 0)] {
            let broker = Broker::with(&["M1", "M2"]);
            broker
                .state
                .borrow_mut()
                .settles
                .push_back(settle_error(reason));
            let mut handler = Each::new(|_| Settlement::Complete);
            broker.stop_after(Duration::from_secs(6));

            assert_eq!(broker.run(&mut handler).await, Finished::Stopped);

            assert_eq!(handler.seen, ["M1", "M1", "M2"], "{reason}");
            assert_eq!(broker.received_at(), [0, 5], "{reason}");
            assert_eq!(broker.count("open"), 2, "{reason}");
            assert_eq!(broker.count("rebuild"), rebuilds, "{reason}");
            assert_eq!(broker.state.borrow().completed, ["M1", "M2"], "{reason}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_failed_completion_does_not_undo_the_rest_of_a_stored_batch() {
        // spec/03-message-bus.md §5.2.4 — the handler took the batch as one,
        // so the other completions are still true and still worth sending.
        struct Whole;
        impl Handler for Whole {
            #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
            async fn handle(&mut self, batch: &[Incoming]) -> Decision {
                Decision::all(batch.len(), Settlement::Complete)
            }
        }
        let broker = Broker::with(&["M1", "M2", "M3"]);
        broker
            .state
            .borrow_mut()
            .settles
            .push_back(settle_error("timed out"));
        broker.stop_after(Duration::from_secs(6));

        assert_eq!(broker.run(&mut Whole).await, Finished::Stopped);
        assert_eq!(broker.state.borrow().completed, ["M2", "M3", "M1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_session_is_reopened_and_a_dead_connection_rebuilt_first() {
        // spec/03-message-bus.md §1.4, §5.1.5
        for (reason, expected) in [
            (LOCK_LOST, vec!["open", "close", "open", "close"]),
            (LINK_DEAD, vec!["open", "close", "rebuild", "open", "close"]),
        ] {
            let broker = Broker::with(&["M1"]);
            let mut handler = Each::new(|_| {
                // The message settles, then the next receive fails.
                let mut state = broker.state.borrow_mut();
                state.receives.push_back(receive_error(reason));
                Settlement::Complete
            });
            broker.stop_after(Duration::from_secs(1));

            assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
            assert_eq!(broker.state.borrow().log, expected, "{reason}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_receiver_that_is_lost_whenever_it_is_opened_is_waited_for() {
        // spec/03-message-bus.md §5.1.5 — reopening at once is right after
        // good service. For a receiver that never worked it is a hot loop.
        let broker = Broker::with(&[]);
        broker
            .state
            .borrow_mut()
            .receives
            .extend((0..100).map(|_| receive_error(LOCK_LOST)));
        broker.stop_after(Duration::from_secs(60));

        let mut handler = Each::new(|_| Settlement::Complete);
        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        // At 0, 5, 15 and 35 seconds.
        assert_eq!(broker.count("open"), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_reopen_is_retried_and_the_connection_rebuilt() {
        // spec/03-message-bus.md §5.1.5a — one refused attempt used to end
        // the process.
        let broker = Broker::with(&["M1"]);
        let refused = BusError::Connect {
            namespace: "n".into(),
            reason: "connection refused".into(),
        };
        broker
            .state
            .borrow_mut()
            .opens
            .extend([refused.clone(), refused]);
        let mut handler = Each::new(|_| Settlement::Complete);
        broker.stop_after(Duration::from_secs(20));

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        assert_eq!(broker.received_at(), [15]);
        assert_eq!(broker.count("rebuild"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_ingress_that_cannot_be_reached_ends_the_service() {
        // spec/03-message-bus.md §5.1.5a
        let broker = Broker::with(&[]);
        broker.state.borrow_mut().never_opens = Some(receive_error("connection refused"));
        let mut handler = Each::new(|_| Settlement::Complete);

        assert_eq!(broker.run(&mut handler).await, Finished::Unhealthy);
        assert_eq!(broker.count("open"), MAX_OPEN_FAILURES);
        // 5 + 10 + 20 + 40 + 60.
        assert_eq!(broker.started.elapsed(), Duration::from_secs(135));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_held_by_another_replica_is_waited_for_without_limit() {
        // spec/03-message-bus.md §5.3, §8.1.3 — the other replica is doing
        // the work. Exiting would only restart into the same wait.
        let broker = Broker::with(&[]);
        broker.state.borrow_mut().never_opens = Some(receive_error(HELD));
        broker.stop_after(Duration::from_secs(3600));
        let mut handler = Each::new(|_| Settlement::Complete);

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        assert_eq!(broker.count("rebuild"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn no_session_with_work_is_an_idle_queue_when_any_will_do() {
        // spec/03-message-bus.md §5.1.5a — but a dead connection is still
        // rebuilt, or the wait would be for ever.
        let mut broker = Broker::with(&[]);
        broker.any_session = true;
        broker.state.borrow_mut().never_opens = Some(receive_error("com.microsoft:timeout"));
        broker
            .state
            .borrow_mut()
            .opens
            .push_back(receive_error(LINK_DEAD));
        broker.stop_after(Duration::from_secs(3600));
        let mut handler = Each::new(|_| Settlement::Complete);

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        assert_eq!(broker.count("rebuild"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drained_session_is_let_go_when_any_will_do() {
        // spec/03-message-bus.md §5.1.5d — holding it would keep every other
        // session waiting for ever. A configured session is the only one there
        // is, so that receiver stays. The first is given up after one second
        // (0, 1, 16, 31 and 46 s), not after a whole receive.
        for (any_session, opened) in [(true, 5), (false, 1)] {
            let mut broker = Broker::with(&["M1"]);
            broker.any_session = any_session;
            broker.stop_after(Duration::from_secs(50));
            let mut handler = Each::new(|_| Settlement::Complete);

            assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
            assert_eq!(broker.count("open"), opened, "any session: {any_session}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_queue_ends_the_service_at_the_third_attempt() {
        // spec/03-message-bus.md §5.3.2, on opening and on receiving.
        let mut handler = Each::new(|_| Settlement::Complete);

        let broker = Broker::with(&[]);
        broker.state.borrow_mut().never_opens = Some(receive_error(MISSING));
        assert_eq!(broker.run(&mut handler).await, Finished::Unhealthy);
        assert_eq!(broker.count("open"), 3);
        assert_eq!(broker.count("rebuild"), 0);

        let broker = Broker::with(&[]);
        broker
            .state
            .borrow_mut()
            .receives
            .extend((0..5).map(|_| receive_error(MISSING)));
        assert_eq!(broker.run(&mut handler).await, Finished::Unhealthy);
        assert_eq!(broker.count("open"), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_that_outlives_its_lock_is_not_carried_on_with() {
        // spec/03-message-bus.md §5.1.3 — after 300 seconds the session is
        // given up, and work done without it would be done twice.
        let mut broker = Broker::with(&["M1", "M2", "M3", "M4", "M5"]);
        broker.renews = true;
        let mut handler = Each::new(|_| Settlement::Complete);
        handler.takes = Duration::from_secs(110);
        broker.stop_after(Duration::from_secs(331));

        assert_eq!(broker.run(&mut handler).await, Finished::Stopped);
        assert_eq!(handler.seen, ["M1", "M2", "M3"]);
        assert_eq!(broker.state.borrow().completed, ["M1", "M2", "M3"]);
    }

    #[test]
    fn an_ingress_names_itself_as_receivers_do() {
        // spec/03-message-bus.md §2.2
        assert_eq!(Ingress::queue("q").with_session(Some("s")).entity(), "q");
        assert_eq!(
            Ingress::subscription("t", "s").with_any_session().entity(),
            "t/s"
        );
    }
}
