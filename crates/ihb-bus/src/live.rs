//! The real Service Bus, over AMQP.
//!
//! Implements `spec/03-message-bus.md` §1, §2, §3 and §5.
//!
//! Everything here is a thin layer over `azservicebus` that adds the four
//! things this estate needs and the crate does not provide:
//!
//! 1. **TLS or plaintext, decided once** — see [`crate::connection`], and
//!    §8.1.1 for why that is not a detail.
//! 2. **Retry with classification** — a message that is too large will not
//!    become smaller, and retrying it blocks the session behind it (§3.2.2).
//! 3. **Session lock renewal**, which `azservicebus` has no equivalent of
//!    (§8.1.2).
//! 4. **The shapes the fake bus also implements**, so a service's tests need
//!    no broker.
//!
//! # The receiver is shared, on purpose
//!
//! A session receiver lives behind a [`tokio::sync::Mutex`]. The receive loop
//! locks it to receive and to settle, and lets go while a handler runs; the
//! renewal task locks it briefly every twenty seconds. That is what lets a
//! slow message be processed without losing the session under it — and it is
//! the reason renewal is an async closure rather than a borrowed receiver.
//!
//! # On `clippy::large_futures`
//!
//! Every `azservicebus` operation produces a future of roughly 32 KB —
//! twice the lint's 16 KB threshold — because the crate's AMQP state
//! machines are held inline. The size belongs to the dependency; there is no
//! version of this module that calls it and stays under the threshold.
//!
//! The lint is allowed for the module rather than silenced call by call,
//! and the trade is recorded here as `spec/index.md` §0.1 requires. Taking
//! the suggestion would mean `Box::pin` at fourteen call sites, adding a
//! heap allocation to every send, receive and settle. It would buy nothing:
//! these futures are awaited inside `tokio::spawn`ed tasks, whose futures
//! are already boxed once on the heap, so the 32 KB never sits on a stack
//! and never nests. Fourteen allocations per message to move bytes that are
//! already where the lint wants them is a worse program.
//!
//! If a future here is ever awaited outside a spawned task — in a deeply
//! nested combinator, say — that reasoning stops holding and this allow
//! should go.
//!
//! That caveat has since been exercised. `ihb-e2e`'s end-to-end test awaits
//! a dozen of these in one linear function body, and overflows a 2 MB
//! thread stack doing it. The fix there is a thread with a larger stack,
//! and it is worth knowing that the limit is real rather than theoretical:
//! roughly sixty of these futures nested in one frame is all it takes. No
//! service does that — each of its calls is one step of a loop — but a test
//! that writes a whole flow as one function does.

// See the module documentation above for why this is a considered trade
// rather than an inconvenience.
#![allow(clippy::large_futures)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use azservicebus::core::BasicRetryPolicy;
use azservicebus::receiver::DeadLetterOptions;
use azservicebus::{
    ServiceBusClient, ServiceBusClientOptions, ServiceBusMessage, ServiceBusPeekedMessage,
    ServiceBusReceivedMessage, ServiceBusReceiver, ServiceBusReceiverOptions, ServiceBusSender,
    ServiceBusSenderOptions, ServiceBusSessionReceiver, ServiceBusSessionReceiverOptions,
    ServiceBusTransportType,
};
use fe2o3_amqp_types::messaging::ApplicationProperties;
use tokio::sync::Mutex;

use crate::connection::Endpoint;
use crate::credential::Identity;
use crate::error::BusError;
use crate::message::{Incoming, Outcome, Outgoing, Peeked, Token};
use crate::metadata::Properties;
use crate::renew::{Ended, LockRenewer};
use crate::retry::{Disposition, MAX_SEND_ATTEMPTS, classify};
use crate::sink::{BatchSendError, MessageSink};

/// How long a receive waits for a message before returning empty.
///
/// From `message_receiver_client.py :: MAX_WAIT_TIME_SECONDS`
/// (`spec/03-message-bus.md` §5.1.2).
pub const MAX_WAIT: Duration = Duration::from_secs(60);

/// Maximum idle wait for a single [`LiveReceiver::receive`] on a **session**
/// receiver (`spec/03-message-bus.md` §5.1.2).
///
/// `LiveReceiver` shares one mutex between `receive` and the background session
/// lock renewer; capping each receive wait at 15 seconds ensures the lock renewer
/// can acquire the mutex well before a 60-second session lock expires.
pub const SESSION_RECEIVE_WAIT: Duration = Duration::from_secs(15);

/// How long a receiver that takes any session waits for more from one it has
/// already read, before giving it up (`spec/03-message-bus.md` §5.1.5d).
///
/// From `message_receiver_client.py :: NEXT_AVAILABLE_IDLE_WAIT_TIME_SECONDS`.
pub const DRAINED_SESSION_WAIT: Duration = Duration::from_secs(1);

/// The most characters Service Bus takes in a dead-letter reason or
/// description. More is refused, and the message would then be redelivered.
const MAX_DEAD_LETTER_TEXT: usize = 4096;

/// How long [`LiveReceiver::receive`] goes on collecting once a first message
/// has arrived (`spec/03-message-bus.md` §5.1.2c).
///
/// Long enough for a broker with a backlog to fill the batch, and short beside
/// everything it is measured against: the 60-second lock each collected message
/// is already using up, and the latency a person notices.
pub const BATCH_LINGER: Duration = Duration::from_millis(500);

/// How long closing a link or a connection may take.
///
/// It is a courtesy to the broker, so it is not worth waiting long for.
const CLOSE_LIMIT: Duration = Duration::from_secs(10);

/// How long opening a link may take.
///
/// Not derived from the caller's own timeout. Asked for the next session of an
/// idle queue, the broker takes 65 seconds to say that there is none, whatever
/// the client's timeout is, and that is an ordinary answer
/// (`spec/03-message-bus.md` §1.4c). This is well beyond it.
const OPEN_LIMIT: Duration = Duration::from_secs(120);

/// Wait for the broker's answer to an open or a close, up to `limit`.
///
/// The SDK puts no limit on attaching or detaching a link. On a connection that
/// has stopped answering, it waits for ever, and the service with it
/// (`spec/03-message-bus.md` §1.4c). The text is one that
/// [`BusError::needs_rebuild`] recognises: a new connection is the remedy.
///
/// Boxed before it is wrapped. The SDK's futures are tens of kilobytes, and
/// carrying one inside another overflowed the two-megabyte stack of a test
/// thread, which is also what a tokio worker has.
fn answered<T, E: std::fmt::Display>(
    limit: Duration,
    operation: impl Future<Output = Result<T, E>>,
) -> impl Future<Output = Result<T, String>> {
    let operation = Box::pin(operation);
    async move {
        tokio::time::timeout(limit, operation).await.map_or_else(
            |_elapsed| {
                Err(format!(
                    "the broker did not answer within {} seconds, so the connection is closed",
                    limit.as_secs()
                ))
            },
            |result| result.map_err(|error| error.to_string()),
        )
    }
}

/// One AMQP connection, and a token that lives exactly as long as it does.
struct Connection {
    /// The client that owns the connection.
    client: ServiceBusClient<BasicRetryPolicy>,
    /// Dropped with the connection. A sender keeps a [`Weak`] to it, so it
    /// can tell that the connection it was opened on has been replaced
    /// without taking the client's lock, which a session accept may hold for
    /// a minute (`spec/03-message-bus.md` §1.4a).
    alive: Arc<()>,
}

/// Internal shared state behind [`LiveBus`] and [`LiveSender`].
struct BusInner {
    /// Endpoint configuration used to connect and rebuild after stale links.
    endpoint: Endpoint,
    /// Optional per-attempt timeout configured at connect time.
    try_timeout: Option<Duration>,
    /// The current connection: `None` after [`LiveBus::close`], and after a
    /// rebuild whose reconnection failed.
    client: Mutex<Option<Connection>>,
    /// Permanently set once [`LiveBus::close`] begins (`spec/03-message-bus.md` §5.1.6).
    closed: AtomicBool,
    /// What it connected to, for logs and error messages.
    namespace: String,
}

impl BusInner {
    /// Connect an underlying AMQP client from `endpoint` and `try_timeout`.
    async fn connect_client(
        endpoint: &Endpoint,
        try_timeout: Option<Duration>,
        namespace: &str,
    ) -> Result<ServiceBusClient<BasicRetryPolicy>, BusError> {
        // Before anything can open a TLS connection: the library builds its
        // configuration from the process default, and panics without one.
        ihb_tls::install_default();

        let mut options = ServiceBusClientOptions {
            transport_type: ServiceBusTransportType::AmqpTcp,
            ..Default::default()
        };
        if let Some(try_timeout) = try_timeout {
            options.retry_options.try_timeout = try_timeout;
        }

        let connect_error = |reason| BusError::Connect {
            namespace: namespace.to_string(),
            reason,
        };

        let Some(connection_string) = endpoint.expose_connection_string() else {
            // spec/03-message-bus.md §1.2 — always over TLS: nothing but a
            // connection string can say otherwise.
            let client_id = std::env::var("AZURE_CLIENT_ID")
                .ok()
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty());
            let identity = Identity::new(client_id);
            // The library asks when a link is opened. Asked here, a container
            // with no identity says so, and not that it cannot open a queue.
            identity
                .token()
                .await
                .map_err(|error| connect_error(error.to_string()))?;
            return answered(
                OPEN_LIMIT,
                ServiceBusClient::new_from_token_credential(namespace, Arc::new(identity), options),
            )
            .await
            .map_err(connect_error);
        };

        let client = if endpoint.is_plaintext() {
            // The local emulator only. See spec/03-message-bus.md §8.1.1.
            tracing::warn!(
                %namespace,
                "connecting over PLAINTEXT AMQP; this must only ever be the local emulator"
            );
            answered(
                OPEN_LIMIT,
                azservicebus::client::service_bus_client::WithCustomRetryPolicy::<BasicRetryPolicy>::unsecured()
                    .new_from_connection_string(connection_string, options),
            )
            .await
        } else {
            answered(
                OPEN_LIMIT,
                ServiceBusClient::new_from_connection_string(connection_string, options),
            )
            .await
        };

        client.map_err(connect_error)
    }

    /// Error returned if a factory is called when there is no connection.
    ///
    /// The two causes need different answers. After [`LiveBus::close`]
    /// nothing may reopen it (§5.1.6). After a rebuild that could not
    /// reconnect the remedy is to rebuild again, so the reason is worded for
    /// [`BusError::needs_rebuild`] to recognise.
    fn closed_error(&self) -> BusError {
        let reason = if self.closed.load(Ordering::SeqCst) {
            "the Service Bus client has been closed"
        } else {
            "the Service Bus connection is closed: the last attempt to rebuild it failed"
        };
        BusError::Connect {
            namespace: self.namespace.clone(),
            reason: reason.to_string(),
        }
    }

    /// Create a sender for `entity` on the current client.
    async fn create_sender(&self, entity: &str) -> Result<SenderLink, BusError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(self.closed_error());
        }
        let mut guard = self.client.lock().await;
        let connection = guard.as_mut().ok_or_else(|| self.closed_error())?;
        let sender = answered(
            OPEN_LIMIT,
            connection
                .client
                .create_sender(entity, ServiceBusSenderOptions::default()),
        )
        .await
        .map_err(|reason| BusError::Connect {
            namespace: self.namespace.clone(),
            reason,
        })?;
        let link = SenderLink {
            sender,
            connection: Arc::downgrade(&connection.alive),
        };
        drop(guard);
        Ok(link)
    }

    /// Dispose the old client (logging any error at warn) and reconnect (`spec/03-message-bus.md` §1.4).
    async fn rebuild(&self) -> Result<(), BusError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(self.closed_error());
        }
        let mut guard = self.client.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(self.closed_error());
        }
        if let Some(old) = guard.take()
            && let Err(error) = answered(CLOSE_LIMIT, old.client.dispose()).await
        {
            tracing::warn!(
                namespace = %self.namespace,
                %error,
                "could not close stale Service Bus client cleanly before rebuild"
            );
        }

        let client =
            Self::connect_client(&self.endpoint, self.try_timeout, &self.namespace).await?;
        *guard = Some(Connection {
            client,
            alive: Arc::new(()),
        });
        drop(guard);
        tracing::info!(namespace = %self.namespace, "rebuilt Service Bus connection");
        Ok(())
    }
}

/// A connected Service Bus client.
///
/// One per process. Senders and receivers are created from it and are cheap
/// relative to the connection.
pub struct LiveBus {
    /// Shared client state, also held by senders for stale-link rebuilds.
    inner: Arc<BusInner>,
}

impl std::fmt::Debug for LiveBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveBus")
            .field("namespace", &self.inner.namespace)
            .finish_non_exhaustive()
    }
}

impl LiveBus {
    /// Connect.
    ///
    /// The endpoint decides whether this is TLS or plaintext, and
    /// [`Endpoint::is_plaintext`] is the only thing that can choose the
    /// latter (`spec/03-message-bus.md` §8.1.1).
    ///
    /// # Errors
    ///
    /// [`BusError::Connect`] when the namespace cannot be reached, or when it is
    /// to be reached with a managed identity and there is none.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, BusError> {
        Self::connect_within(endpoint, None).await
    }

    /// Connect, with a shorter per-attempt timeout.
    ///
    /// [`LiveBus::connect`] leaves `azservicebus` on its default 60 seconds
    /// per attempt, which is right for a service: a receive loop that waits
    /// a minute for a message that is not there has lost nothing.
    ///
    /// It is wrong for an interactive tool. `spec/14-buswatch.md` §3 has a
    /// developer waiting on an HTTP response, and an operation against an
    /// **empty** queue is the normal case there — clearing a queue that is
    /// already clear, or asking for the next session on an idle queue. A
    /// minute of that per queue is a page that never loads.
    ///
    /// Shortening the timeout rather than wrapping the call in
    /// [`tokio::time::timeout`] is deliberate: cancelling a session
    /// acceptance mid-flight can leave the session locked, and a developer
    /// tool must not be able to block the service it is watching.
    ///
    /// # Errors
    ///
    /// As [`LiveBus::connect`].
    pub async fn connect_within(
        endpoint: &Endpoint,
        try_timeout: Option<Duration>,
    ) -> Result<Self, BusError> {
        let namespace = endpoint.namespace();
        let client = BusInner::connect_client(endpoint, try_timeout, &namespace).await?;

        tracing::info!(%namespace, "connected to Service Bus");

        Ok(Self {
            inner: Arc::new(BusInner {
                endpoint: endpoint.clone(),
                try_timeout,
                client: Mutex::new(Some(Connection {
                    client,
                    alive: Arc::new(()),
                })),
                closed: AtomicBool::new(false),
                namespace,
            }),
        })
    }

    /// Close and recreate the underlying Service Bus connection (`spec/03-message-bus.md` §1.4).
    ///
    /// A failure closing the previous connection is logged at `warn` and does
    /// not prevent the rebuild.
    ///
    /// # Errors
    ///
    /// [`BusError::Connect`] or [`BusError::NotConfigured`] when the replacement
    /// client cannot be established.
    pub async fn rebuild(&self) -> Result<(), BusError> {
        self.inner.rebuild().await
    }

    /// A sender for a queue or a topic.
    ///
    /// # Errors
    ///
    /// [`BusError::Connect`] when the link cannot be established.
    pub async fn sender(&self, entity: &str) -> Result<LiveSender, BusError> {
        let sender = self.inner.create_sender(entity).await?;

        Ok(LiveSender {
            bus: Arc::clone(&self.inner),
            sender: Mutex::new(Some(sender)),
            entity: entity.to_string(),
        })
    }

    /// A receiver for a queue, with no session.
    ///
    /// The message-store queue is the only one in the estate like this
    /// (`spec/01-architecture.md` §2.3.3).
    ///
    /// # Errors
    ///
    /// [`BusError::Connect`] when the link cannot be established.
    pub async fn queue_receiver(&self, queue: &str) -> Result<LiveReceiver, BusError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(self.inner.closed_error());
        }
        let mut guard = self.inner.client.lock().await;
        let client = &mut guard
            .as_mut()
            .ok_or_else(|| self.inner.closed_error())?
            .client;
        let receiver = answered(
            OPEN_LIMIT,
            client.create_receiver_for_queue(queue, ServiceBusReceiverOptions::default()),
        )
        .await
        .map_err(|reason| BusError::Connect {
            namespace: self.inner.namespace.clone(),
            reason,
        })?;
        drop(guard);

        Ok(LiveReceiver::new(Inner::Queue(receiver), queue.to_string()))
    }

    /// A receiver for one session of a queue.
    ///
    /// # Errors
    ///
    /// [`BusError::Receive`] when the session cannot be locked. That is
    /// **retryable**: a session lock outlives the `dispose` of whoever held
    /// it, so this happens on every reconnect
    /// (`spec/03-message-bus.md` §8.1.3).
    pub async fn session_receiver(
        &self,
        queue: &str,
        session: &str,
    ) -> Result<LiveReceiver, BusError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(self.inner.closed_error());
        }
        let mut guard = self.inner.client.lock().await;
        let client = &mut guard
            .as_mut()
            .ok_or_else(|| self.inner.closed_error())?
            .client;
        let receiver = answered(
            OPEN_LIMIT,
            client.accept_session_for_queue(
                queue,
                session,
                ServiceBusSessionReceiverOptions::default(),
            ),
        )
        .await
        .map_err(|reason| BusError::Receive {
            entity: queue.to_string(),
            reason,
        })?;
        drop(guard);

        Ok(LiveReceiver::new(
            Inner::Session(receiver),
            queue.to_string(),
        ))
    }

    /// Close the connection.
    ///
    /// Every service here runs until the process stops, so this exists for
    /// the one that does not: `spec/14-buswatch.md` §7.3 requires BusWatch
    /// to release its AMQP resources on shutdown, because a developer
    /// restarting it repeatedly against the emulator's hard connection
    /// quota (§6.1) will otherwise run out.
    ///
    /// # Errors
    ///
    /// [`BusError::Connect`] carrying whatever the broker said on the way
    /// out — worth logging, not worth acting on: the process is stopping.
    pub async fn close(self) -> Result<(), BusError> {
        self.inner.closed.store(true, Ordering::SeqCst);
        let Some(client) = self.inner.client.lock().await.take() else {
            return Ok(());
        };
        client
            .client
            .dispose()
            .await
            .map_err(|error| BusError::Connect {
                namespace: self.inner.namespace.clone(),
                reason: error.to_string(),
            })
    }

    /// A receiver for whichever session of a queue is free next.
    ///
    /// A session-enabled queue cannot be read without holding a session
    /// lock, so an inspector that does not know the session ids has to ask
    /// for the next available one (`spec/14-buswatch.md` §4.4). What comes
    /// back is one session's messages, not the queue's.
    ///
    /// # Errors
    ///
    /// [`BusError::Receive`] when no session is available, which on an idle
    /// queue is the normal case rather than a fault.
    pub async fn next_session_receiver(&self, queue: &str) -> Result<LiveReceiver, BusError> {
        let mut guard = self.inner.client.lock().await;
        let client = &mut guard
            .as_mut()
            .ok_or_else(|| self.inner.closed_error())?
            .client;
        let receiver = answered(
            OPEN_LIMIT,
            client
                .accept_next_session_for_queue(queue, ServiceBusSessionReceiverOptions::default()),
        )
        .await
        .map_err(|reason| BusError::Receive {
            entity: queue.to_string(),
            reason,
        })?;
        drop(guard);

        Ok(LiveReceiver::new(
            Inner::Session(receiver),
            queue.to_string(),
        ))
    }

    /// A receiver for whichever session of a subscription is next available.
    ///
    /// # Errors
    ///
    /// As [`LiveBus::next_session_receiver`].
    pub async fn next_subscription_session_receiver(
        &self,
        topic: &str,
        subscription: &str,
    ) -> Result<LiveReceiver, BusError> {
        let entity = format!("{topic}/{subscription}");

        let mut guard = self.inner.client.lock().await;
        let client = &mut guard
            .as_mut()
            .ok_or_else(|| self.inner.closed_error())?
            .client;
        let receiver = answered(
            OPEN_LIMIT,
            client.accept_next_session_for_subscription(
                topic,
                subscription,
                ServiceBusSessionReceiverOptions::default(),
            ),
        )
        .await
        .map_err(|reason| BusError::Receive {
            entity: entity.clone(),
            reason,
        })?;
        drop(guard);

        Ok(LiveReceiver::new(Inner::Session(receiver), entity))
    }

    /// A receiver for a topic subscription, with no session.
    ///
    /// For a transformer whose `INGRESS_SESSION_ID` is unset
    /// (`spec/02-configuration.md` §5.2).
    ///
    /// # Errors
    ///
    /// As [`LiveBus::queue_receiver`].
    pub async fn plain_subscription_receiver(
        &self,
        topic: &str,
        subscription: &str,
    ) -> Result<LiveReceiver, BusError> {
        let entity = format!("{topic}/{subscription}");

        let mut guard = self.inner.client.lock().await;
        let client = &mut guard
            .as_mut()
            .ok_or_else(|| self.inner.closed_error())?
            .client;
        let receiver = answered(
            OPEN_LIMIT,
            client.create_receiver_for_subscription(
                topic,
                subscription,
                ServiceBusReceiverOptions::default(),
            ),
        )
        .await
        .map_err(|reason| BusError::Connect {
            namespace: self.inner.namespace.clone(),
            reason,
        })?;
        drop(guard);

        Ok(LiveReceiver::new(Inner::Queue(receiver), entity))
    }

    /// A receiver for one session of a topic subscription.
    ///
    /// # Errors
    ///
    /// As [`LiveBus::session_receiver`].
    pub async fn subscription_receiver(
        &self,
        topic: &str,
        subscription: &str,
        session: &str,
    ) -> Result<LiveReceiver, BusError> {
        // spec/03-message-bus.md §2.2 — a subscription names itself
        // `topic/subscription` everywhere it is reported.
        let entity = format!("{topic}/{subscription}");

        let mut guard = self.inner.client.lock().await;
        let client = &mut guard
            .as_mut()
            .ok_or_else(|| self.inner.closed_error())?
            .client;
        let receiver = answered(
            OPEN_LIMIT,
            client.accept_session_for_subscription(
                topic,
                subscription,
                session,
                ServiceBusSessionReceiverOptions::default(),
            ),
        )
        .await
        .map_err(|reason| BusError::Receive {
            entity: entity.clone(),
            reason,
        })?;
        drop(guard);

        Ok(LiveReceiver::new(Inner::Session(receiver), entity))
    }
}

/// A sender link, and the connection it was opened on.
struct SenderLink {
    /// The link.
    sender: ServiceBusSender,
    /// Dead once [`BusInner::rebuild`] has replaced that connection.
    connection: Weak<()>,
}

impl SenderLink {
    /// Whether the connection under this link has been replaced or closed.
    fn is_orphaned(&self) -> bool {
        self.connection.strong_count() == 0
    }
}

/// Sends to one queue or topic.
///
/// A receive loop that rebuilds the connection (`spec/03-message-bus.md`
/// §1.4) takes every sender's link away with it. The next send notices and
/// opens a new one (§1.4a), so an owner never has to be told.
///
/// **Keep it as long as the [`LiveBus`].** Dropping one closes its link without
/// waiting for the broker, and the connection then answers nothing more until it
/// is rebuilt (§1.4c).
pub struct LiveSender {
    /// Shared bus client, used to recreate a stale sender or connection.
    bus: Arc<BusInner>,
    /// The link (`None` briefly while rebuilding after a stale-link error).
    sender: Mutex<Option<SenderLink>>,
    /// The queue or topic, for errors and logs.
    entity: String,
}

impl std::fmt::Debug for LiveSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSender")
            .field("entity", &self.entity)
            .finish_non_exhaustive()
    }
}

impl LiveSender {
    /// Dispose any stale link and recreate the sender (`spec/03-message-bus.md` §2.3, §3.2.2).
    async fn recreate_sender(&self) -> Result<(), BusError> {
        let mut guard = self.sender.lock().await;
        if let Some(old) = guard.take()
            // Closing a link whose connection has gone can only fail.
            && !old.is_orphaned()
            && let Err(error) = old.sender.dispose().await
        {
            tracing::warn!(entity = %self.entity, %error, "stale sender did not close cleanly");
        }
        let link = match self.bus.create_sender(&self.entity).await {
            Ok(link) => link,
            // A new connection does not create a missing entity or grant a
            // permission, and it would drop every other link in the process.
            Err(error) if error.is_permanent() => return Err(error),
            Err(_) => {
                self.bus.rebuild().await?;
                self.bus.create_sender(&self.entity).await?
            }
        };
        *guard = Some(link);
        drop(guard);
        Ok(())
    }

    /// Whether there is no usable link: none yet, or its connection has been
    /// rebuilt underneath it (`spec/03-message-bus.md` §1.4a).
    async fn needs_link(&self) -> bool {
        self.sender
            .lock()
            .await
            .as_ref()
            .is_none_or(SenderLink::is_orphaned)
    }

    /// One attempt to send, opening a link first when there is none.
    async fn send_once(&self, outgoing: ServiceBusMessage) -> Result<(), String> {
        if self.needs_link().await {
            self.recreate_sender()
                .await
                .map_err(|error| error.to_string())?;
        }
        match self.sender.lock().await.as_mut() {
            Some(link) => link
                .sender
                .send_message(outgoing)
                .await
                .map_err(|error| error.to_string()),
            None => Err("the Service Bus sender is unavailable".to_string()),
        }
    }

    /// Send one message, retrying per its classification.
    ///
    /// At most [`MAX_SEND_ATTEMPTS`] attempts, and **fewer** when the failure
    /// is one that will not improve: a message too large for the entity is
    /// returned immediately rather than blocking the session for three round
    /// trips (`spec/03-message-bus.md` §3.2.2). Stale AMQP links trigger sender
    /// recreation before the next attempt.
    ///
    /// # Errors
    ///
    /// [`BusError::Send`], carrying the classification so a caller can tell
    /// "try later" from "never".
    pub async fn send(&self, message: Outgoing) -> Result<(), BusError> {
        let mut last = String::new();
        let mut disposition = Disposition::Retry;
        let mut attempts = 0_usize;

        for attempt in 1..=MAX_SEND_ATTEMPTS {
            attempts = attempt;
            let outgoing = to_service_bus(&message, &self.entity)?;

            match self.send_once(outgoing).await {
                Ok(()) => {
                    tracing::debug!(entity = %self.entity, "message sent");
                    return Ok(());
                }
                Err(error_text) => {
                    last = error_text;
                    disposition = classify(&last);

                    if disposition == Disposition::Fatal || attempt == MAX_SEND_ATTEMPTS {
                        break;
                    }

                    tracing::warn!(
                        entity = %self.entity,
                        attempt,
                        ?disposition,
                        "a send failed; retrying"
                    );

                    if disposition == Disposition::Rebuild
                        && let Err(rebuild_error) = self.recreate_sender().await
                    {
                        tracing::warn!(
                            entity = %self.entity,
                            %rebuild_error,
                            "could not recreate stale sender before retry"
                        );
                    }
                }
            }
        }

        Err(BusError::Send {
            destination: self.entity.clone(),
            attempts,
            reason: last,
            disposition,
        })
    }

    /// Send several messages as one or more batches, reporting any confirmed prefix
    /// count before a failure (`spec/13-message-replay.md` §5.3).
    ///
    /// # Errors
    ///
    /// [`BatchSendError`], recording how many leading messages landed on the
    /// broker before the failure.
    #[expect(
        clippy::too_many_lines,
        reason = "one send loop with its recreate, split and retry arms; splitting it scatters the confirmed-prefix count"
    )]
    pub async fn send_batch_tracked(
        &self,
        messages: Vec<Outgoing>,
    ) -> Result<usize, BatchSendError> {
        if messages.is_empty() {
            return Ok(0);
        }

        if self.needs_link().await
            && let Err(error) = self.recreate_sender().await
        {
            return Err(BatchSendError {
                confirmed: 0,
                error,
            });
        }
        let mut sender_guard = self.sender.lock().await;
        let sender = sender_guard
            .as_mut()
            .map(|link| &mut link.sender)
            .ok_or_else(|| BatchSendError {
                confirmed: 0,
                error: BusError::Send {
                    destination: self.entity.clone(),
                    attempts: 1,
                    reason: "the Service Bus sender is unavailable".to_string(),
                    disposition: Disposition::Rebuild,
                },
            })?;
        let mut sent = 0;
        let mut batch = sender
            .create_message_batch(azservicebus::CreateMessageBatchOptions::default())
            .map_err(|error| BatchSendError {
                confirmed: 0,
                error: BusError::Send {
                    destination: self.entity.clone(),
                    attempts: 1,
                    reason: error.to_string(),
                    disposition: Disposition::Retry,
                },
            })?;
        let mut in_batch = 0;

        for message in messages {
            let outgoing =
                to_service_bus(&message, &self.entity).map_err(|error| BatchSendError {
                    confirmed: sent,
                    error,
                })?;

            if batch.try_add_message(outgoing).is_err() {
                if in_batch == 0 {
                    // A single message that will not fit an empty batch
                    // cannot be sent at all; splitting further is not
                    // possible. spec/03-message-bus.md §3.3.2.
                    return Err(BatchSendError {
                        confirmed: sent,
                        error: BusError::MessageTooLarge {
                            destination: self.entity.clone(),
                        },
                    });
                }

                // Flush and start again with this message.
                send_batch_inner(sender, batch, &self.entity)
                    .await
                    .map_err(|error| BatchSendError {
                        confirmed: sent,
                        error,
                    })?;
                sent = counted(sent, in_batch, &self.entity).map_err(|error| BatchSendError {
                    confirmed: sent,
                    error,
                })?;

                batch = sender
                    .create_message_batch(azservicebus::CreateMessageBatchOptions::default())
                    .map_err(|error| BatchSendError {
                        confirmed: sent,
                        error: BusError::Send {
                            destination: self.entity.clone(),
                            attempts: 1,
                            reason: error.to_string(),
                            disposition: Disposition::Retry,
                        },
                    })?;
                in_batch = 0;

                let retry =
                    to_service_bus(&message, &self.entity).map_err(|error| BatchSendError {
                        confirmed: sent,
                        error,
                    })?;
                if batch.try_add_message(retry).is_err() {
                    return Err(BatchSendError {
                        confirmed: sent,
                        error: BusError::MessageTooLarge {
                            destination: self.entity.clone(),
                        },
                    });
                }
            }
            in_batch = counted(in_batch, 1, &self.entity).map_err(|error| BatchSendError {
                confirmed: sent,
                error,
            })?;
        }

        if in_batch > 0 {
            send_batch_inner(sender, batch, &self.entity)
                .await
                .map_err(|error| BatchSendError {
                    confirmed: sent,
                    error,
                })?;
            sent = counted(sent, in_batch, &self.entity).map_err(|error| BatchSendError {
                confirmed: sent,
                error,
            })?;
        }
        drop(sender_guard);

        Ok(sent)
    }

    /// Send several messages as one or more batches.
    ///
    /// The batch is split when a message would not fit, and a message that
    /// does not fit an **empty** batch is [`BusError::MessageTooLarge`] —
    /// unrecoverable, and not retried (`spec/03-message-bus.md` §3.3).
    ///
    /// Returns how many were sent.
    ///
    /// # Errors
    ///
    /// [`BusError::MessageTooLarge`] or [`BusError::Send`].
    pub async fn send_batch(&self, messages: Vec<Outgoing>) -> Result<usize, BusError> {
        self.send_batch_tracked(messages).await.map_err(|e| e.error)
    }
}

/// `count + more`, or a send error: a tally of messages sent that cannot be
/// represented is refused, never wrapped or held, so the caller is not told a
/// wrong number (RCA-INT-1).
fn counted(count: usize, more: usize, destination: &str) -> Result<usize, BusError> {
    count.checked_add(more).ok_or_else(|| BusError::Send {
        destination: destination.to_string(),
        attempts: 1,
        reason: "the count of messages sent is out of range".to_string(),
        disposition: Disposition::Fatal,
    })
}

/// `text` cut to what Service Bus takes ([`MAX_DEAD_LETTER_TEXT`]).
fn dead_letter_text(text: &str) -> String {
    text.chars().take(MAX_DEAD_LETTER_TEXT).collect()
}

/// Send one assembled batch.
async fn send_batch_inner(
    sender: &mut ServiceBusSender,
    batch: azservicebus::ServiceBusMessageBatch,
    entity: &str,
) -> Result<(), BusError> {
    sender
        .send_message_batch(batch)
        .await
        .map_err(|error| BusError::Send {
            destination: entity.to_string(),
            attempts: 1,
            reason: error.to_string(),
            disposition: classify(&error.to_string()),
        })
}

/// The three receiver shapes, which `azservicebus` gives distinct types.
enum Inner {
    /// A queue, with no session.
    Queue(ServiceBusReceiver),
    /// A queue or subscription session.
    Session(ServiceBusSessionReceiver),
}

/// Receives from a queue, a session, or a subscription.
///
/// Behind a [`tokio::sync::Mutex`] so the lock renewer can share it; see the
/// module documentation.
pub struct LiveReceiver {
    /// The receiver, and the messages currently in flight.
    state: Arc<Mutex<ReceiverState>>,
    /// The queue, or `topic/subscription`.
    entity: String,
    /// Whether this receiver holds a Service Bus session (`Inner::Session`).
    has_session: bool,
}

/// A receiver and what it is currently holding.
struct ReceiverState {
    /// The receiver itself.
    inner: Inner,
    /// Messages received but not settled, by token.
    ///
    /// The broker's own message is what settles it, so it has to be kept —
    /// unlike the fake, where a token is enough.
    in_flight: Vec<(Token, ServiceBusReceivedMessage)>,
    /// The next token.
    next_token: u64,
}

impl std::fmt::Debug for LiveReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveReceiver")
            .field("entity", &self.entity)
            .field("has_session", &self.has_session)
            .finish_non_exhaustive()
    }
}

impl LiveReceiver {
    /// Wrap a receiver.
    fn new(inner: Inner, entity: String) -> Self {
        let has_session = matches!(&inner, Inner::Session(_));
        Self {
            state: Arc::new(Mutex::new(ReceiverState {
                inner,
                in_flight: Vec::new(),
                next_token: 0,
            })),
            entity,
            has_session,
        }
    }

    /// The queue, or `topic/subscription`.
    #[must_use]
    pub fn entity(&self) -> &str {
        &self.entity
    }

    /// Receive up to `limit` messages, waiting at most [`MAX_WAIT`] (or
    /// [`SESSION_RECEIVE_WAIT`] when receiving from a session).
    ///
    /// An empty result is not an error: it means the queue is empty
    /// (`spec/03-message-bus.md` §5.1.2).
    ///
    /// Returns within [`BATCH_LINGER`] of the first message, with whatever
    /// has arrived, so a batch may be smaller than both `limit` and the queue.
    /// The SDK's own receive returns only when it has `limit` messages or the
    /// whole wait has passed, which holds a lone message for up to a minute
    /// while its lock runs down (§5.1.2c). So this asks twice: for one
    /// message with the full wait, then for the rest with a short one. Each
    /// receive runs to its own end; neither is cancelled (§5.5).
    ///
    /// # Errors
    ///
    /// [`BusError::Receive`].
    pub async fn receive(&self, limit: u32) -> Result<Vec<Incoming>, BusError> {
        let wait = if self.has_session {
            SESSION_RECEIVE_WAIT
        } else {
            MAX_WAIT
        };
        self.receive_first_within(limit, wait).await
    }

    /// [`LiveReceiver::receive`], waiting at most `wait` for the first message.
    pub(crate) async fn receive_first_within(
        &self,
        limit: u32,
        wait: Duration,
    ) -> Result<Vec<Incoming>, BusError> {
        let Some(rest) = limit.checked_sub(1).filter(|rest| *rest > 0) else {
            return self.receive_within(limit, wait).await;
        };
        let mut batch = self.receive_within(1, wait).await?;
        if batch.is_empty() {
            return Ok(batch);
        }
        match self.receive_within(rest, BATCH_LINGER).await {
            Ok(more) => batch.extend(more),
            // The first message is held and can still be processed. If the
            // link really is dead, settling it says so.
            Err(error) => {
                tracing::warn!(%error, "could not collect the rest of a batch");
            }
        }
        Ok(batch)
    }

    /// Receive up to `limit` messages, waiting at most `wait`.
    ///
    /// [`LiveReceiver::receive`] waits [`MAX_WAIT`], which is right for a
    /// service: a receive loop that waits a minute for a message that is
    /// not there has lost nothing.
    ///
    /// It is wrong for an interactive tool, where an empty queue is the
    /// normal case and a developer is waiting on the answer
    /// (`spec/14-buswatch.md` §3).
    ///
    /// Shortening the wait rather than wrapping [`LiveReceiver::receive`] in
    /// [`tokio::time::timeout`] is deliberate, and the difference is not
    /// cosmetic: cancelling a receive mid-flight **loses messages the
    /// broker has already handed over** — see `spec/03-message-bus.md` §5.5,
    /// which was written after two queues with messages on them read as
    /// empty through fifteen attempts.
    ///
    /// # Errors
    ///
    /// [`BusError::Receive`].
    pub async fn receive_within(
        &self,
        limit: u32,
        wait: Duration,
    ) -> Result<Vec<Incoming>, BusError> {
        let mut state = self.state.lock().await;

        let received = match &mut state.inner {
            Inner::Queue(receiver) => {
                receiver
                    .receive_messages_with_max_wait_time(limit, wait)
                    .await
            }
            Inner::Session(receiver) => {
                receiver
                    .receive_messages_with_max_wait_time(limit, wait)
                    .await
            }
        }
        .map_err(|error| BusError::Receive {
            entity: self.entity.clone(),
            reason: error.to_string(),
        })?;

        let mut out = Vec::with_capacity(received.len());
        for message in received {
            // A token that wrapped would name two in-flight messages and
            // settle the wrong one: refuse at 2^64, never reuse.
            let Some(next_token) = state.next_token.checked_add(1) else {
                return Err(BusError::Receive {
                    entity: self.entity.clone(),
                    reason: "the token counter is exhausted".to_string(),
                });
            };
            state.next_token = next_token;
            let token = Token(next_token);
            out.push(to_incoming(&message, token));
            state.in_flight.push((token, message));
        }
        // The lock renewer waits on this same mutex (§5.1.2), so hand it
        // back the moment the receiver is no longer needed rather than at
        // the end of the scope. A renewal that misses its window because a
        // caller was formatting a return value would lose the session.
        drop(state);

        Ok(out)
    }

    /// Look at up to `limit` messages without locking or consuming them.
    ///
    /// The read `spec/14-buswatch.md` §4.3 requires: a peek leaves the
    /// message where it is, so a developer can see what a service is about
    /// to process without taking it away from that service. `from` starts
    /// the scan at a sequence number; `None` continues from wherever the
    /// last peek on this receiver stopped.
    ///
    /// Peeked messages carry no lock token, so they come back as
    /// [`Peeked`] rather than [`Incoming`] and cannot be settled.
    ///
    /// # Errors
    ///
    /// [`BusError::Receive`].
    pub async fn peek(&self, limit: u32, from: Option<i64>) -> Result<Vec<Peeked>, BusError> {
        let mut state = self.state.lock().await;

        let peeked = match &mut state.inner {
            Inner::Queue(receiver) => receiver.peek_messages(limit, from).await,
            Inner::Session(receiver) => receiver.peek_messages(limit, from).await,
        }
        .map_err(|error| BusError::Receive {
            entity: self.entity.clone(),
            reason: error.to_string(),
        })?;
        drop(state);

        Ok(peeked.iter().map(to_peeked).collect())
    }

    /// Settle a received message.
    ///
    /// [`Outcome::Accepted`] and [`Outcome::Rejected`] complete it;
    /// [`Outcome::Deferred`] abandons it, so it is redelivered
    /// (`spec/index.md` §0.9).
    ///
    /// # Errors
    ///
    /// [`BusError::Disposition`].
    pub async fn settle(&self, message: &Incoming, outcome: Outcome) -> Result<(), BusError> {
        let mut state = self.state.lock().await;

        let Some(index) = state
            .in_flight
            .iter()
            .position(|(token, _)| *token == message.token)
        else {
            return Err(BusError::Disposition {
                action: "settle",
                entity: self.entity.clone(),
                reason: "the message is not in flight".to_string(),
            });
        };
        let (_, held) = state.in_flight.remove(index);

        let action = if outcome.is_settled() {
            "complete"
        } else {
            "abandon"
        };

        let result = match (&mut state.inner, outcome) {
            (Inner::Queue(receiver), Outcome::Accepted | Outcome::Rejected) => {
                receiver.complete_message(&held).await
            }
            (Inner::Queue(receiver), Outcome::Deferred) => {
                receiver.abandon_message(&held, None).await
            }
            (Inner::Session(receiver), Outcome::Accepted | Outcome::Rejected) => {
                receiver.complete_message(&held).await
            }
            (Inner::Session(receiver), Outcome::Deferred) => {
                receiver.abandon_message(&held, None).await
            }
        };

        drop(state);

        result.map_err(|error| BusError::Disposition {
            action,
            entity: self.entity.clone(),
            reason: error.to_string(),
        })
    }

    /// Move a received message to the dead-letter subqueue.
    ///
    /// For a message that will never succeed and must not be lost or
    /// redelivered: the reason and description are visible to whoever
    /// triages the dead-letter queue, so they carry identifiers and never
    /// payload (`spec/index.md` §0.8).
    ///
    /// # Errors
    ///
    /// [`BusError::Disposition`].
    pub async fn dead_letter(
        &self,
        message: &Incoming,
        reason: &str,
        description: &str,
    ) -> Result<(), BusError> {
        let mut state = self.state.lock().await;

        let Some(index) = state
            .in_flight
            .iter()
            .position(|(token, _)| *token == message.token)
        else {
            return Err(BusError::Disposition {
                action: "dead-letter",
                entity: self.entity.clone(),
                reason: "the message is not in flight".to_string(),
            });
        };
        let (_, held) = state.in_flight.remove(index);

        let options = || DeadLetterOptions {
            dead_letter_reason: Some(dead_letter_text(reason)),
            dead_letter_error_description: Some(dead_letter_text(description)),
            properties_to_modify: None,
        };

        let result = match &mut state.inner {
            Inner::Queue(receiver) => receiver.dead_letter_message(&held, options()).await,
            Inner::Session(receiver) => receiver.dead_letter_message(&held, options()).await,
        };
        drop(state);

        result.map_err(|error| BusError::Disposition {
            action: "dead-letter",
            entity: self.entity.clone(),
            reason: error.to_string(),
        })
    }

    /// Start renewing this receiver's session lock.
    ///
    /// Returns `None` for a queue receiver, which has no session to renew.
    ///
    /// **Stop the renewer before dropping the receiver**
    /// (`spec/03-message-bus.md` §5.1.4). The renewer locks the receiver
    /// briefly, so a handler that holds no lock does not block it — which is
    /// the arrangement that lets a slow message keep its session.
    #[must_use]
    pub fn renew_session_lock(&self) -> Option<LockRenewer> {
        if !self.has_session {
            return None;
        }
        let state = Arc::clone(&self.state);

        Some(LockRenewer::start(move || {
            let state = Arc::clone(&state);
            async move {
                let mut state = state.lock().await;
                match &mut state.inner {
                    Inner::Session(receiver) => receiver.renew_session_lock().await.is_ok(),
                    Inner::Queue(_) => false,
                }
            }
        }))
    }

    /// Close the receiver.
    ///
    /// # Errors
    ///
    /// [`BusError::Receive`] when disposal fails, which is worth logging and
    /// not worth acting on.
    pub async fn close(self) -> Result<(), BusError> {
        let entity = self.entity.clone();
        let Ok(state) = Arc::try_unwrap(self.state) else {
            // The renewer still holds a reference, which means §5.1.4 was
            // not honoured: it should have been stopped first.
            return Err(BusError::Receive {
                entity,
                reason: "the receiver is still shared; stop the lock renewer first".to_string(),
            });
        };

        let state = state.into_inner();
        let result = match state.inner {
            Inner::Queue(receiver) => answered(CLOSE_LIMIT, receiver.dispose()).await,
            Inner::Session(receiver) => answered(CLOSE_LIMIT, receiver.dispose()).await,
        };

        result.map_err(|reason| BusError::Receive { entity, reason })
    }
}

/// Turn one of ours into one of theirs.
fn to_service_bus(message: &Outgoing, destination: &str) -> Result<ServiceBusMessage, BusError> {
    let mut outgoing = ServiceBusMessage::new(message.body.clone());

    if let Some(id) = &message.message_id {
        outgoing
            .set_message_id(id.clone())
            .map_err(|error| BusError::Send {
                destination: destination.to_string(),
                attempts: 1,
                reason: error.to_string(),
                disposition: Disposition::Fatal,
            })?;
    }

    if let Some(session) = &message.session_id {
        outgoing
            .set_session_id(session.clone())
            .map_err(|error| BusError::Send {
                destination: destination.to_string(),
                attempts: 1,
                reason: error.to_string(),
                disposition: Disposition::Fatal,
            })?;
    }

    // spec/03-message-bus.md §3.1.1 — an empty map is sent as absent.
    // spec/04-observability.md §4.6.1 — every message sent goes through here, so
    // none leaves without the trace it was sent in.
    let properties = ihb_telemetry::otel::inject(&message.properties);
    if !properties.is_empty() {
        let mut builder = ApplicationProperties::builder();
        for (key, value) in properties {
            builder = builder.insert(key, value);
        }
        *outgoing.application_properties_mut() = Some(builder.build());
    }

    Ok(outgoing)
}

/// Decode AMQP application properties into string values (`spec/03-message-bus.md` §4.2).
///
/// UTF-8 `Binary` bytes are decoded strictly (non-UTF-8 bytes are excluded per
/// `spec/index.md` §0.6); numeric, boolean, and null values are excluded per
/// §4.2 and `spec/04-observability.md` §4.6.4. `Uuid` and `Timestamp` values
/// are stringified.
fn decode_properties(raw: &ApplicationProperties) -> Properties {
    use fe2o3_amqp_types::primitives::SimpleValue;

    let mut properties = Properties::new();
    for (key, value) in &raw.0 {
        let decoded = match value {
            SimpleValue::String(text) => Some(text.clone()),
            SimpleValue::Symbol(sym) => Some(sym.as_str().to_string()),
            SimpleValue::Char(ch) => Some(ch.to_string()),
            SimpleValue::Binary(bytes) => {
                std::str::from_utf8(bytes.as_ref()).ok().map(str::to_string)
            }
            SimpleValue::Timestamp(ts) => Some(ts.milliseconds().to_string()),
            SimpleValue::Uuid(uuid) => Some(format_amqp_uuid(uuid.as_inner())),
            SimpleValue::Null
            | SimpleValue::Bool(_)
            | SimpleValue::Ubyte(_)
            | SimpleValue::Ushort(_)
            | SimpleValue::Uint(_)
            | SimpleValue::Ulong(_)
            | SimpleValue::Byte(_)
            | SimpleValue::Short(_)
            | SimpleValue::Int(_)
            | SimpleValue::Long(_)
            | SimpleValue::Float(_)
            | SimpleValue::Double(_)
            | SimpleValue::Decimal32(_)
            | SimpleValue::Decimal64(_)
            | SimpleValue::Decimal128(_)
            | SimpleValue::Described(_) => None,
        };
        if let Some(text) = decoded {
            properties.insert(key.clone(), text);
        }
    }
    properties
}

/// Format a 16-byte AMQP UUID in canonical hyphenated lowercase hex.
fn format_amqp_uuid(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(36);

    for (idx, byte) in bytes.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decode all non-null AMQP application properties into strings for BusWatch
/// inspection (`spec/03-message-bus.md` §4.2, `spec/14-buswatch.md` §5.3).
fn decode_peeked_properties(raw: &ApplicationProperties) -> Properties {
    use fe2o3_amqp_types::primitives::SimpleValue;

    let mut properties = Properties::new();
    for (key, value) in &raw.0 {
        let decoded = match value {
            SimpleValue::Null => None,
            SimpleValue::String(text) => Some(text.clone()),
            SimpleValue::Symbol(sym) => Some(sym.as_str().to_string()),
            SimpleValue::Char(ch) => Some(ch.to_string()),
            SimpleValue::Binary(bytes) => {
                std::str::from_utf8(bytes.as_ref()).ok().map(str::to_string)
            }
            SimpleValue::Bool(v) => Some(v.to_string()),
            SimpleValue::Ubyte(v) => Some(v.to_string()),
            SimpleValue::Ushort(v) => Some(v.to_string()),
            SimpleValue::Uint(v) => Some(v.to_string()),
            SimpleValue::Ulong(v) => Some(v.to_string()),
            SimpleValue::Byte(v) => Some(v.to_string()),
            SimpleValue::Short(v) => Some(v.to_string()),
            SimpleValue::Int(v) => Some(v.to_string()),
            SimpleValue::Long(v) => Some(v.to_string()),
            SimpleValue::Float(v) => Some(v.0.to_string()),
            SimpleValue::Double(v) => Some(v.0.to_string()),
            SimpleValue::Timestamp(ts) => Some(ts.milliseconds().to_string()),
            SimpleValue::Uuid(uuid) => Some(format_amqp_uuid(uuid.as_inner())),
            SimpleValue::Decimal32(d) => Some(format!("{d:?}")),
            SimpleValue::Decimal64(d) => Some(format!("{d:?}")),
            SimpleValue::Decimal128(d) => Some(format!("{d:?}")),
            SimpleValue::Described(d) => Some(format!("{d:?}")),
        };
        if let Some(text) = decoded {
            properties.insert(key.clone(), text);
        }
    }
    properties
}

/// Read raw body bytes or record a structural extraction error (`spec/index.md` §0.8).
fn extract_body<E>(result: Result<&[u8], E>) -> (Vec<u8>, Option<String>) {
    result.map_or_else(
        |_| {
            (
                Vec::new(),
                Some("AMQP body could not be read as binary data".to_string()),
            )
        },
        |bytes| (bytes.to_vec(), None),
    )
}

/// Turn one of theirs into one of ours.
fn to_incoming(message: &ServiceBusReceivedMessage, token: Token) -> Incoming {
    let properties = message
        .application_properties()
        .map_or_else(Properties::new, decode_properties);
    let (body, body_error) = extract_body(message.body());

    Incoming {
        body,
        body_error,
        message_id: message.message_id().map(|id| id.to_string()),
        session_id: message.session_id().map(str::to_string),
        properties,
        delivery_count: message.delivery_count(),
        token,
    }
}

/// Convert a peeked message into the type of `spec/14-buswatch.md` §4.2.
///
/// Uses [`decode_peeked_properties`] (`spec/03-message-bus.md` §4.2).
fn to_peeked(message: &ServiceBusPeekedMessage) -> Peeked {
    let properties = message
        .application_properties()
        .map_or_else(Properties::new, decode_peeked_properties);
    let (body, body_error) = extract_body(message.body());

    Peeked {
        body,
        body_error,
        sequence: message.sequence_number(),
        enqueued_at: message
            .enqueued_time()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| message.enqueued_time().to_string()),
        message_id: message.message_id().map(|id| id.to_string()),
        session_id: message.session_id().map(str::to_string),
        properties,
        delivery_count: message.delivery_count(),
        correlation_id: message.correlation_id().map(|id| id.to_string()),
        content_type: message.content_type().map(str::to_string),
        subject: message.subject().map(str::to_string),
    }
}

/// Whether renewal ended cleanly.
///
/// A convenience for the receive loop, which wants to log the difference
/// between "the batch finished" and "we lost the session".
#[must_use]
pub const fn renewal_was_clean(ended: Ended) -> bool {
    matches!(ended, Ended::Stopped)
}

impl MessageSink for LiveSender {
    /// [`LiveSender::send`], with its retry and its classification.
    async fn send(&self, message: Outgoing) -> Result<(), BusError> {
        Self::send(self, message).await
    }

    /// [`LiveSender::send_batch`]: one Service Bus batch per fitting group,
    /// so a failed attempt does not leave half a page on the queue.
    async fn send_batch(&self, messages: Vec<Outgoing>) -> Result<(), BusError> {
        Self::send_batch(self, messages).await.map(|_sent| ())
    }

    /// [`LiveSender::send_batch_tracked`]: returns confirmed count on partial failure.
    async fn send_batch_tracked(&self, messages: Vec<Outgoing>) -> Result<usize, BatchSendError> {
        Self::send_batch_tracked(self, messages).await
    }

    fn entity(&self) -> &str {
        &self.entity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_broker_that_never_answers_is_a_closed_connection_not_a_wait() {
        // spec/03-message-bus.md §1.4c.
        let never = std::future::pending::<Result<(), BusError>>();
        let reason = answered(OPEN_LIMIT, never).await.unwrap_err();
        assert!(reason.contains("120 seconds"), "{reason}");
        let error = BusError::Connect {
            namespace: "n".into(),
            reason,
        };
        assert!(error.needs_rebuild(), "{error}");
        assert!(!error.is_permanent(), "{error}");

        // An answer is passed on as it came.
        let held = answered(CLOSE_LIMIT, async {
            Err::<(), _>("session-cannot-be-locked")
        })
        .await;
        assert_eq!(held.unwrap_err(), "session-cannot-be-locked");
        assert_eq!(
            answered(CLOSE_LIMIT, async { Ok::<_, String>(7) }).await,
            Ok(7)
        );
    }

    #[test]
    fn a_dead_letter_text_is_cut_to_what_the_broker_takes() {
        // spec/03-message-bus.md §5.2.5: characters, not bytes.
        assert_eq!(dead_letter_text("MappingFailed"), "MappingFailed");
        assert_eq!(dead_letter_text(&"ŵ".repeat(5000)), "ŵ".repeat(4096));
    }

    #[test]
    fn the_receive_wait_matches_the_specification() {
        // spec/03-message-bus.md §5.1.2, §5.1.5d
        assert_eq!(MAX_WAIT, Duration::from_secs(60));
        assert_eq!(SESSION_RECEIVE_WAIT, Duration::from_secs(15));
        assert_eq!(DRAINED_SESSION_WAIT, Duration::from_secs(1));
    }

    #[test]
    fn an_outgoing_message_carries_its_identity_and_properties() {
        let mut properties = Properties::new();
        properties.insert("CorrelationId".into(), "3f6d".into());

        let outgoing = to_service_bus(
            &Outgoing::new("MSH|^~\\&|252")
                .with_message_id("MSG1")
                .with_session("phw-to-mpi")
                .with_properties(properties),
            "target-queue",
        )
        .unwrap();

        assert_eq!(outgoing.message_id().as_deref(), Some("MSG1"));
        assert_eq!(outgoing.session_id(), Some("phw-to-mpi"));
        assert!(outgoing.application_properties().is_some());
    }

    #[test]
    fn an_empty_property_map_is_sent_as_absent() {
        // spec/03-message-bus.md §3.1.1
        let outgoing = to_service_bus(&Outgoing::new("x"), "target-queue").unwrap();
        assert!(outgoing.application_properties().is_none());
    }

    #[test]
    fn a_message_without_a_session_has_none() {
        let outgoing = to_service_bus(&Outgoing::new("x"), "target-queue").unwrap();
        assert_eq!(outgoing.session_id(), None);
        assert_eq!(outgoing.message_id(), None);
    }

    #[test]
    fn an_overlong_id_reports_the_destination_and_is_fatal() {
        let overlong = "x".repeat(200);
        let msg_err = to_service_bus(&Outgoing::new("x").with_message_id(overlong.clone()), "q1")
            .unwrap_err();
        assert!(matches!(
            msg_err,
            BusError::Send {
                ref destination,
                attempts: 1,
                disposition: Disposition::Fatal,
                ..
            } if destination == "q1"
        ));

        let sess_err =
            to_service_bus(&Outgoing::new("x").with_session(overlong), "q2").unwrap_err();
        assert!(matches!(
            sess_err,
            BusError::Send {
                ref destination,
                attempts: 1,
                disposition: Disposition::Fatal,
                ..
            } if destination == "q2"
        ));
    }

    #[test]
    fn decode_properties_decodes_utf8_binary_symbol_char_uuid_timestamp_and_excludes_primitives() {
        // spec/03-message-bus.md §4.2 and spec/04-observability.md §4.6.4.
        use fe2o3_amqp_types::primitives::{SimpleValue, Symbol, Timestamp, Uuid};

        let mut builder = ApplicationProperties::builder();
        builder = builder.insert("str_val", "hello");
        builder = builder.insert(
            "bin_utf8",
            SimpleValue::Binary(b"00-abc-01".to_vec().into()),
        );
        builder = builder.insert("bin_invalid", SimpleValue::Binary(vec![0xff, 0xfe].into()));
        builder = builder.insert("sym_val", SimpleValue::Symbol(Symbol::from("SYM")));
        builder = builder.insert("char_val", SimpleValue::Char('Y'));
        builder = builder.insert(
            "ts_val",
            SimpleValue::Timestamp(Timestamp::from_milliseconds(1_700_000_000_000)),
        );
        builder = builder.insert(
            "uuid_val",
            SimpleValue::Uuid(Uuid::from([
                0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 1, 2, 3, 4, 5, 6, 7, 8,
            ])),
        );
        builder = builder.insert("int_val", 42_i32);
        builder = builder.insert("bool_val", true);
        builder = builder.insert("null_val", SimpleValue::Null);
        let built = builder.build();

        let decoded = decode_properties(&built);
        assert_eq!(decoded.get("str_val").map(String::as_str), Some("hello"));
        assert_eq!(
            decoded.get("bin_utf8").map(String::as_str),
            Some("00-abc-01")
        );
        assert_eq!(decoded.get("sym_val").map(String::as_str), Some("SYM"));
        assert_eq!(decoded.get("char_val").map(String::as_str), Some("Y"));
        assert_eq!(
            decoded.get("ts_val").map(String::as_str),
            Some("1700000000000")
        );
        assert_eq!(
            decoded.get("uuid_val").map(String::as_str),
            Some("12345678-9abc-def0-0102-030405060708")
        );
        assert!(!decoded.contains_key("bin_invalid"));
        assert!(!decoded.contains_key("int_val"));
        assert!(!decoded.contains_key("bool_val"));
        assert!(!decoded.contains_key("null_val"));

        let peeked = decode_peeked_properties(&built);
        assert_eq!(peeked.get("int_val").map(String::as_str), Some("42"));
        assert_eq!(peeked.get("bool_val").map(String::as_str), Some("true"));
        assert_eq!(
            peeked.get("uuid_val").map(String::as_str),
            Some("12345678-9abc-def0-0102-030405060708")
        );
        assert!(!peeked.contains_key("null_val"));
    }

    #[test]
    fn a_clean_renewal_is_only_a_stop() {
        // Anything else means the session was lost, which the receive loop
        // logs differently.
        assert!(renewal_was_clean(Ended::Stopped));
        assert!(!renewal_was_clean(Ended::Expired));
        assert!(!renewal_was_clean(Ended::Failed));
    }
}
