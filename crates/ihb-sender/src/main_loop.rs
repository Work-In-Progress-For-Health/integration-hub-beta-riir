//! Assembling and running a sender service.
//!
//! Implements `spec/10-senders.md` §1.1 and §5.

// Startup calls `azservicebus`, whose futures are about 32 KB.
// `ihb_bus::live` records why that is allowed rather than boxed away.
#![allow(clippy::large_futures)]

use std::process::ExitCode;

use ihb_bus::connection::Endpoint;
use ihb_bus::live::{LiveBus, LiveSender};
use ihb_bus::message::Incoming;
use ihb_bus::sink::MessageSink;
use ihb_bus::worker::{self, Decision, Finished, Handler, LiveSource};
use ihb_runtime::shutdown::Shutdown;
use ihb_telemetry::events::EventLogger;
use ihb_telemetry::metrics::Metrics;

use crate::config::{Config, Variant};
use crate::pipeline::{Context, Delivery, Settlement, process_one};
use crate::throttle::{Throttle, batch_size};

/// Read the configuration, connect, and run until shutdown.
///
/// `build` is handed the configuration and returns the transport — MLLP or
/// SOAP — so this function does not need to know which service it is
/// running.
pub async fn run<D, F>(variant: Variant, default_service: &str, build: F) -> ExitCode
where
    D: Delivery,
    F: FnOnce(&Config) -> Result<D, String>,
{
    let config = match Config::from_env(variant) {
        Ok(config) => config,
        Err(errors) => {
            eprintln!("{default_service}: configuration is not usable:\n{errors}");
            return ExitCode::FAILURE;
        }
    };

    let telemetry = ihb_telemetry::otel::configure(&ihb_telemetry::otel::Config::from_env(
        default_service,
        "ERROR",
    ));

    // `spec/18-deployment.md` §4.3 — a configured CA bundle that cannot be
    // used stops the service here, rather than becoming a TLS failure in
    // whichever component happens to need it first.
    if !ihb_tls::startup_check() {
        return ExitCode::FAILURE;
    }
    if let Some(queue) = config.message_store_unused_queue.as_deref() {
        // spec/02-configuration.md §2.1.2c — the default changed upstream, so
        // a queue name with the store off is the silent failure to avoid.
        tracing::warn!(
            queue,
            "MESSAGE_STORE_QUEUE_NAME is set but MESSAGE_STORE_ENABLED is not true; \
             no message will be stored"
        );
    }
    tracing::info!(
        ingress = %config.ingress.entity(),
        store = ?config.message_store_queue,
        batch = config.max_batch_size,
        rate = ?config.max_messages_per_minute,
        export_enabled = telemetry.export_enabled,
        "sender starting"
    );

    let Some((throttle, batch)) = pacing(&config) else {
        return ExitCode::FAILURE;
    };

    let delivery = match build(&config) {
        Ok(delivery) => delivery,
        Err(reason) => {
            tracing::error!(%reason, "the delivery client could not be built");
            return ExitCode::FAILURE;
        }
    };

    let Some(bus) = connect(&config).await else {
        return ExitCode::FAILURE;
    };

    let Ok(store) = open_store(&bus, &config).await else {
        return ExitCode::FAILURE;
    };

    let address = config.health_check;
    let health =
        match ihb_health::HealthCheck::start(&address.ip().to_string(), address.port()).await {
            Ok(check) => check,
            Err(error) => {
                tracing::error!(%error, %address, "could not start the health check");
                return ExitCode::FAILURE;
            }
        };

    let events = EventLogger::new(&config.workflow_id, &config.microservice_id)
        .with_redaction(config.redaction_enabled);
    let metrics = Metrics::new(
        &config.workflow_id,
        &config.microservice_id,
        &config.health_board,
        &config.peer_service,
    );

    let shutdown = Shutdown::new();
    shutdown.listen_for_signals();

    let source = LiveSource::new(&bus, config.receives_from());
    let mut deliver = Deliver {
        delivery,
        throttle,
        context: Context {
            store: store.as_ref(),
            // §2.5 — the fallback for the store event's session, used only
            // when the message carries none. Replay puts the message back on
            // the flow it came from, which is the session it arrived on when
            // the receiver accepts any.
            store_session_id: config
                .ingress
                .session_id()
                .or(config.replay_session_id.as_deref())
                .unwrap_or_default()
                .to_string(),
            microservice_id: config.microservice_id.clone(),
            peer_service: config.peer_service.clone(),
            events: &events,
            metrics: &metrics,
        },
    };
    let finished = worker::run(&source, &mut deliver, batch, &metrics, &shutdown.watcher()).await;

    health.stop().await;
    if finished == Finished::Unhealthy {
        return ExitCode::FAILURE;
    }
    tracing::info!("sender stopped");
    ExitCode::SUCCESS
}

/// The throttle, and the batch size it allows. `None` when the rate is
/// unusable, having logged why.
fn pacing(config: &Config) -> Option<(Throttle, u32)> {
    // §2.4.3 — a configured zero fails here rather than at the first
    // message.
    let throttle = match Throttle::per_minute(config.max_messages_per_minute) {
        Ok(throttle) => throttle,
        Err(error) => {
            tracing::error!(%error, "the throttle is not configured usably");
            return None;
        }
    };

    // §2.3 — reduce the batch so a whole one fits inside the lock-renewal
    // window, and say so when it is reduced.
    let batch = batch_size(config.max_batch_size, throttle.interval());
    if batch < config.max_batch_size {
        tracing::warn!(
            configured = config.max_batch_size,
            reduced_to = batch,
            window_seconds = crate::throttle::BATCH_WINDOW.as_secs(),
            interval = ?throttle.interval(),
            "the batch size was reduced so a whole batch fits inside the lock-renewal window"
        );
    }

    Some((throttle, batch))
}

/// Delivers each message (`spec/10-senders.md` §2).
///
/// One message at a time, so each is settled before the next is delivered.
struct Deliver<'a, D, S> {
    /// How a message reaches its destination.
    delivery: D,
    /// The rate limit.
    throttle: Throttle,
    /// Everything that does not change between messages.
    context: Context<'a, S>,
}

impl<D: Delivery, S: MessageSink> Handler for Deliver<'_, D, S> {
    async fn handle(&mut self, batch: &[Incoming]) -> Decision {
        let Some(message) = batch.first() else {
            return Decision::all(0, worker::Settlement::Abandon);
        };
        self.context.metrics.message_received();
        let settlement = process_one(
            &mut self.delivery,
            message,
            &mut self.throttle,
            &self.context,
        )
        .await;

        // §1.1 — a message that was not positively acknowledged is abandoned,
        // never completed. An `AR` rejection stops the batch (§3.7.1).
        // Undecodable bytes are terminal and do not block the next send.
        match settlement {
            Settlement::Delivered => Decision::one(worker::Settlement::Complete),
            Settlement::Retry => Decision::one(worker::Settlement::Abandon),
            Settlement::InvalidEncoding => Decision::one(worker::Settlement::DeadLetter {
                reason: "InvalidMessageEncoding".into(),
                description: "the message body is not valid UTF-8".into(),
            }),
            Settlement::DeadLetter {
                reason,
                description,
            } => Decision::one(worker::Settlement::DeadLetter {
                reason,
                description,
            })
            .and_stop(),
        }
    }
}

/// Connect to Service Bus. `None` means the error was already logged
/// (without the connection string, which is a `Secret`); the caller treats
/// that as a failed startup rather than panicking.
async fn connect(config: &Config) -> Option<LiveBus> {
    let endpoint = Endpoint::from_config(
        config
            .connection_string
            .as_ref()
            .map(ihb_config::Secret::expose),
        config.namespace.as_deref(),
    )
    .inspect_err(|error| tracing::error!(%error, "Service Bus is not configured"))
    .ok()?;

    LiveBus::connect(&endpoint)
        .await
        .inspect_err(|error| tracing::error!(%error, "could not reach Service Bus"))
        .ok()
}

/// Open the message-store sender when `MESSAGE_STORE_QUEUE_NAME` is configured
/// (`spec/10-senders.md` §5.2: a `-subscription-sender` never writes the audit copy).
///
/// # Errors
///
/// Why it could not be opened, already logged.
async fn open_store(
    bus: &LiveBus,
    config: &Config,
) -> Result<Option<LiveSender>, ihb_bus::BusError> {
    let Some(queue) = config.message_store_queue.as_deref() else {
        return Ok(None);
    };
    bus.sender(queue)
        .await
        .inspect_err(|error| {
            tracing::error!(%error, queue, "could not open the message-store sender");
        })
        .map(Some)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::time::Duration;

    use ihb_bus::fake::{FakeBus, FakeSender};
    use ihb_bus::message::Outgoing;

    use super::*;
    use crate::pipeline::{DeliveryError, NackClass, Verdict};

    /// Answers from a script, then acknowledges everything.
    struct ScriptedDelivery {
        outcomes: VecDeque<Result<Verdict, DeliveryError>>,
        calls: usize,
    }

    impl Delivery for ScriptedDelivery {
        #[allow(clippy::unused_async_trait_impl, reason = "a fake answers at once")]
        async fn deliver(&mut self, _message: &str) -> Result<Verdict, DeliveryError> {
            self.calls += 1;
            self.outcomes.pop_front().unwrap_or_else(|| {
                Ok(Verdict::Accepted {
                    acknowledgement: "MSA|AA|M1".into(),
                })
            })
        }
    }

    const MSG: &str = "MSH|^~\\&|A|B|C|D|20250505||ADT^A31|M1|P|2.5";

    /// Run the container's own loop over three messages for `seconds`, with
    /// `first` as the answer to the first delivery.
    async fn run_for(seconds: u64, first: Result<Verdict, DeliveryError>) -> (FakeBus, usize) {
        run_with_first_body(seconds, first, MSG.as_bytes()).await
    }

    async fn run_with_first_body(
        seconds: u64,
        first: Result<Verdict, DeliveryError>,
        body: &[u8],
    ) -> (FakeBus, usize) {
        let bus = FakeBus::new();
        for id in ["1", "2", "3"] {
            bus.send(
                "in",
                Outgoing::new(if id == "1" { body } else { MSG.as_bytes() })
                    .with_message_id(id)
                    .with_session("s1"),
            )
            .unwrap();
        }
        let events = EventLogger::new("wf", "ms");
        let metrics = Metrics::new("wf", "ms", "PHW", "MPI");
        let store: FakeSender = bus.sender("store");
        let mut deliver = Deliver {
            delivery: ScriptedDelivery {
                outcomes: VecDeque::from([first]),
                calls: 0,
            },
            throttle: Throttle::per_minute(None).unwrap(),
            context: Context {
                store: Some(&store),
                store_session_id: "s1".to_string(),
                microservice_id: "ms".to_string(),
                peer_service: "MPI".to_string(),
                events: &events,
                metrics: &metrics,
            },
        };
        let shutdown = Shutdown::new();
        let watcher = shutdown.watcher();
        tokio::spawn(async move {
            // pause-ok: the clock is paused; this is virtual time.
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            shutdown.stop();
        });

        let source = bus.source("in");
        let finished = worker::run(&source, &mut deliver, 10, &metrics, &watcher).await;
        assert_eq!(finished, Finished::Stopped);
        assert_eq!(bus.in_flight("in"), Vec::new());
        (bus, deliver.delivery.calls)
    }

    /// The ids still waiting, in order, each with its delivery count.
    fn waiting(bus: &FakeBus) -> Vec<(String, Option<u32>)> {
        bus.pending("in")
            .into_iter()
            .map(|m| (m.message_id.unwrap(), m.delivery_count))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_utf8_is_set_aside_and_the_next_messages_are_delivered() {
        // spec/10 §2.1. Count calls through the real receive loop.
        let ack = Ok(Verdict::Accepted {
            acknowledgement: "MSA|AA|M1".into(),
        });
        let (bus, calls) = run_with_first_body(4, ack, &[0xff]).await;
        assert_eq!(calls, 2);
        assert_eq!(bus.dead_lettered("in").len(), 1);
        assert_eq!(bus.completed("in").len(), 2);
        assert_eq!(waiting(&bus).len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn trailing_messages_are_abandoned_on_retry_failure() {
        // spec/03-message-bus.md §5.2.2, §5.4.6 — the first message fails, so 2
        // and 3 are not attempted, and nothing is attempted again for 5 s.
        let down = Err(DeliveryError::Connection("down".into()));
        let (bus, calls) = run_for(4, down).await;
        assert_eq!(calls, 1, "trailing messages must not be attempted");
        assert_eq!(
            waiting(&bus),
            ["1", "2", "3"].map(|id| (id.to_string(), Some(2)))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_undelivered_batch_is_delivered_in_order_once_the_destination_is_back() {
        // spec/03-message-bus.md §5.4.6
        let down = Err(DeliveryError::Connection("down".into()));
        let (bus, calls) = run_for(6, down).await;
        assert_eq!(calls, 4);
        let done: Vec<_> = bus
            .completed("in")
            .into_iter()
            .map(|m| m.message_id)
            .collect();
        assert_eq!(done, ["1", "2", "3"].map(|id| Some(id.to_string())));
    }

    #[tokio::test(start_paused = true)]
    async fn trailing_messages_are_abandoned_on_dead_letter_failure() {
        // spec/10-senders.md §3.7.1 — the first message dead-letters, and the
        // rest of the batch waits.
        let nack = Verdict::Nack {
            class: NackClass::Reject,
            code: Some("AR".into()),
            reason: "rejected".into(),
            acknowledgement: "MSA|AR|M1".into(),
        };
        let (bus, calls) = run_for(4, Ok(nack)).await;
        assert_eq!(calls, 1, "trailing messages must not be attempted");
        assert_eq!(bus.dead_lettered("in").len(), 1);
        assert_eq!(
            waiting(&bus),
            ["2", "3"].map(|id| (id.to_string(), Some(2)))
        );
    }
}
