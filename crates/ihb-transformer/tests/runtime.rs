//! The runtime of §1, against a fake bus.
//!
//! Implements `spec/09-transformers.md` §6.7.
//!
//! Two claims, and both are about things that are invisible when they go
//! wrong:
//!
//! - **The incoming application properties are forwarded unchanged**
//!   (§1.3.1). A transformer that rebuilt them would produce a perfectly
//!   valid message with a fresh correlation id, and the audit trail from
//!   the hospital's socket to MPI would simply stop at this hop. Nothing
//!   would error.
//! - **A failure abandons rather than completes** (§1.7), and takes the
//!   rest of the batch with it. A transformer that completed a message it
//!   could not map would discard it silently.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hl7_2::Message;
use ihb_bus::fake::{FakeBus, FakeSender};
use ihb_bus::message::{Incoming, Outgoing};
use ihb_bus::metadata::{Properties, Tracking};
use ihb_bus::sink::MessageSink;
use ihb_transformer::config::Config;
use ihb_transformer::{Outcome, Runtime, TransformError, Transformer};

/// The queue transformed messages go to.
const EGRESS: &str = "mpi-sender-ingress";

/// The queue they arrive on.
const INGRESS: &str = "phw-transformer-ingress";

const MESSAGE: &str = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                       EVN||20250502092900\r\
                       PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M";

/// A transformer that renames the sending application, or refuses.
struct Renamer {
    /// Whether to fail every message.
    refuse: bool,
}

impl Transformer for Renamer {
    fn name(&self) -> &'static str {
        "Test"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        if self.refuse {
            return Err(TransformError::field("MSH-3.1", "refusing, for the test"));
        }
        let mut out = message.clone();
        out.set("MSH-3.1", "MAPPED")?;
        Ok(out)
    }
}

fn config() -> Config {
    Config::from_pairs([
        ("WORKFLOW_ID", "phw-to-mpi"),
        ("MICROSERVICE_ID", "hl7-phw-transformer"),
        ("HEALTH_BOARD", "PHW"),
        ("PEER_SERVICE", "MPI"),
        ("INGRESS_QUEUE_NAME", INGRESS),
        ("EGRESS_QUEUE_NAME", EGRESS),
        ("EGRESS_SESSION_ID", "phw-to-mpi"),
    ])
    .expect("the test configuration is complete")
}

/// The tracking metadata an ingress server would have minted.
fn tracking() -> Properties {
    Tracking {
        correlation_id: "minted-at-ingress".into(),
        received_at: "2026-08-21T09:15:00+00:00".into(),
        source_system: "252".into(),
        workflow_id: "phw-to-mpi".into(),
    }
    .to_properties()
}

/// A received message carrying `properties`, via the fake bus so the shape
/// is the one a real receive produces.
async fn received(body: &str, properties: Properties) -> Incoming {
    let bus = FakeBus::new();
    bus.sender(INGRESS)
        .send(
            Outgoing::new(body)
                .with_message_id("M1")
                .with_properties(properties),
        )
        .await
        .unwrap();
    bus.receive(INGRESS, 1).pop().expect("one message")
}

/// A runtime over a fresh fake bus.
fn runtime(refuse: bool) -> (Runtime<Renamer, FakeSender>, FakeBus) {
    let bus = FakeBus::new();
    let runtime = Runtime::new(config(), Renamer { refuse }, bus.sender(EGRESS));
    (runtime, bus)
}

#[tokio::test]
async fn the_incoming_properties_are_forwarded_unchanged() {
    // spec/09-transformers.md §1.3.1 and §6.7. The whole point of the hop
    // preserving them is that one correlation id spans the journey.
    let (mut runtime, bus) = runtime(false);
    let message = received(MESSAGE, tracking()).await;

    let outcomes = runtime.process_batch(std::slice::from_ref(&message)).await;
    assert_eq!(outcomes, vec![Outcome::Handled]);

    let sent = bus.all_sent(EGRESS);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].properties,
        tracking(),
        "forwarded as received, not rebuilt"
    );
    assert_eq!(sent[0].properties["CorrelationId"], "minted-at-ingress");
}

#[tokio::test]
async fn the_transformed_message_is_the_one_forwarded() {
    let (mut runtime, bus) = runtime(false);
    let message = received(MESSAGE, tracking()).await;

    runtime.process_batch(std::slice::from_ref(&message)).await;

    let body = String::from_utf8(bus.all_sent(EGRESS)[0].body.clone()).unwrap();
    assert!(body.starts_with("MSH|^~\\&|MAPPED|"), "{body}");
}

#[tokio::test]
async fn no_message_id_is_set_on_the_way_out() {
    // spec/09-transformers.md §1.3.2 — only ingress sets one. A
    // transformer that set it too would give MPI a message id minted by
    // the wrong hop.
    let (mut runtime, bus) = runtime(false);
    let message = received(MESSAGE, tracking()).await;

    runtime.process_batch(std::slice::from_ref(&message)).await;

    assert_eq!(bus.all_sent(EGRESS)[0].message_id, None);
    assert_eq!(
        bus.all_sent(EGRESS)[0].session_id.as_deref(),
        Some("phw-to-mpi"),
        "but the egress session is set from configuration"
    );
}

#[tokio::test]
async fn a_transform_failure_is_not_handled_and_forwards_nothing() {
    // spec/09-transformers.md §1.6's first row and §6.7.
    let (mut runtime, bus) = runtime(true);
    let message = received(MESSAGE, tracking()).await;

    let outcomes = runtime.process_batch(std::slice::from_ref(&message)).await;

    assert_eq!(outcomes.len(), 1);
    assert!(!outcomes[0].is_handled());
    let Outcome::NotHandled { reason } = &outcomes[0] else {
        panic!("expected a failure")
    };
    assert!(
        reason.starts_with("Failed to transform Test message:"),
        "§1.6's exact wording: {reason}"
    );

    assert_eq!(bus.all_sent(EGRESS), Vec::new());
}

#[tokio::test]
async fn a_failure_stops_the_rest_of_the_batch() {
    // spec/09-transformers.md §1.7, and the reason it exists: within a
    // session, order is the contract (spec/01 §6.2). A message that jumped
    // ahead of one that failed would reach MPI out of sequence — an older
    // update overwriting a newer one.
    let (mut runtime, bus) = runtime(true);

    let batch = vec![
        received(MESSAGE, tracking()).await,
        received(MESSAGE, tracking()).await,
        received(MESSAGE, tracking()).await,
    ];

    let outcomes = runtime.process_batch(&batch).await;

    assert_eq!(
        outcomes.len(),
        1,
        "the two behind it are not attempted, so they have no outcome"
    );
    assert!(!outcomes[0].is_handled());
    assert_eq!(bus.all_sent(EGRESS), Vec::new());
}

#[tokio::test]
async fn a_good_batch_is_processed_in_order() {
    let (mut runtime, bus) = runtime(false);

    let batch = vec![
        received(&MESSAGE.replace("|M1|", "|A|"), tracking()).await,
        received(&MESSAGE.replace("|M1|", "|B|"), tracking()).await,
        received(&MESSAGE.replace("|M1|", "|C|"), tracking()).await,
    ];

    let outcomes = runtime.process_batch(&batch).await;

    assert_eq!(outcomes.len(), 3);
    assert!(outcomes.iter().all(Outcome::is_handled));

    let ids: Vec<String> = bus
        .all_sent(EGRESS)
        .iter()
        .map(|message| {
            let body = String::from_utf8(message.body.clone()).unwrap();
            ihb_fields::read(&ihb_validation::parse(&body).unwrap(), "MSH-10")
        })
        .collect();

    assert_eq!(ids, ["A", "B", "C"], "order is preserved");
}

/// A transformer that refuses `A08` for good, as WDS does.
struct Refuser;

impl Transformer for Refuser {
    fn name(&self) -> &'static str {
        "Test"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        if ihb_fields::read(message, "MSH-9.2") == "A08" {
            return Err(TransformError::DeadLetter {
                reason: "UnsupportedTriggerEvent",
                description: "unsupported trigger event 'A08'".into(),
            });
        }
        Ok(message.clone())
    }
}

#[tokio::test]
async fn a_message_refused_for_good_is_dead_lettered_and_the_next_one_goes_on() {
    // spec/09-transformers.md §1.6a.
    use ihb_bus::worker::{Handler, Settlement};

    let bus = FakeBus::new();
    let mut runtime = Runtime::new(config(), Refuser, bus.sender(EGRESS));
    let refused = received(&MESSAGE.replace("^A31", "^A08"), tracking()).await;
    let good = received(MESSAGE, tracking()).await;

    let outcomes = runtime.process_batch(&[refused.clone(), good]).await;
    assert_eq!(
        outcomes,
        [
            Outcome::DeadLetter {
                reason: "UnsupportedTriggerEvent".into(),
                description: "unsupported trigger event 'A08'".into(),
            },
            Outcome::Handled
        ]
    );
    assert_eq!(
        bus.all_sent(EGRESS).len(),
        1,
        "the refused one was not sent"
    );

    let decision = runtime.handle(&[refused]).await;
    assert_eq!(
        decision,
        ihb_bus::worker::Decision::one(Settlement::DeadLetter {
            reason: "UnsupportedTriggerEvent".into(),
            description: "unsupported trigger event 'A08'".into(),
        })
    );
    assert!(!decision.stops_the_batch());
}

#[test]
fn a_refusal_records_a_failure_event() {
    // spec/09-transformers.md §1.6a.
    let (_, events) = capture_batch(Refuser, &MESSAGE.replace("^A31", "^A08"));
    let expected = "Dead-lettering Test message (reason=UnsupportedTriggerEvent): \
                    unsupported trigger event 'A08'";
    assert!(
        events
            .iter()
            .any(|event| event.fields.values().any(|value| value.contains(expected))),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_message_with_no_properties_is_still_processed() {
    // spec/09-transformers.md §1.3 step 3 — the absent case is a warn, not
    // a failure. A message can reach a transformer without properties if it
    // was replayed or hand-injected, and dropping it would be worse.
    let (mut runtime, bus) = runtime(false);
    let message = received(MESSAGE, Properties::new()).await;

    let outcomes = runtime.process_batch(std::slice::from_ref(&message)).await;

    assert_eq!(outcomes, vec![Outcome::Handled]);
    assert!(bus.all_sent(EGRESS)[0].properties.is_empty());
}

#[tokio::test]
async fn a_body_that_is_not_utf8_is_refused() {
    // `spec/index.md` §0.6 forbids forwarding it. The Python decoded with
    // `errors="replace"` and mapped the replacement characters, which sends
    // MPI a corrupted record rather than none.
    let bus = FakeBus::new();
    bus.sender(INGRESS)
        .send(Outgoing::new(vec![0xFF, 0xFE, 0xFD]))
        .await
        .unwrap();
    let message = bus.receive(INGRESS, 1).pop().unwrap();

    let (mut runtime, egress) = runtime(false);
    let next = received(MESSAGE, tracking()).await;
    let outcomes = runtime.process_batch(&[message, next]).await;
    assert!(
        matches!(&outcomes[..], [Outcome::DeadLetter {reason, ..}, Outcome::Handled] if reason == "InvalidMessageEncoding")
    );
    assert_eq!(egress.all_sent(EGRESS).len(), 1);
}

/// A transformer that corrects one outgoing property, as PIMS does.
struct Retyper;

impl Transformer for Retyper {
    fn name(&self) -> &'static str {
        "Test"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        Ok(message.clone())
    }

    fn egress_properties(&self, incoming: &Properties, transformed: &Message) -> Properties {
        let mut properties = incoming.clone();
        properties.insert(
            "MessageType".into(),
            ihb_fields::read(transformed, "MSH-9.2"),
        );
        properties
    }
}

#[tokio::test]
async fn a_transformer_may_correct_an_outgoing_property() {
    // spec/09-transformers.md §1.3.3: the override's result is what is sent,
    // and every other incoming property is still carried (§1.3.1).
    let bus = FakeBus::new();
    let mut runtime = Runtime::new(config(), Retyper, bus.sender(EGRESS));
    let mut properties = tracking();
    properties.insert("MessageType".into(), "A04".into());
    let message = received(MESSAGE, properties).await;

    let outcomes = runtime.process_batch(std::slice::from_ref(&message)).await;
    assert_eq!(outcomes, vec![Outcome::Handled]);

    let sent = bus.all_sent(EGRESS);
    assert_eq!(sent[0].properties["MessageType"], "A31");
    assert_eq!(sent[0].properties["CorrelationId"], "minted-at-ingress");
}

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Once;

use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};

#[derive(Debug, Clone)]
struct CapturedEvent {
    fields: BTreeMap<String, String>,
}

#[derive(Default)]
struct EventFieldVisitor(BTreeMap<String, String>);

impl Visit for EventFieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

thread_local! {
    /// What this thread has emitted, while it is capturing.
    static CAPTURED: RefCell<Option<Vec<CapturedEvent>>> = const { RefCell::new(None) };
}

/// The process's one subscriber, which hands each event to the thread that
/// emitted it.
///
/// Installed globally, not with `with_default`. `tracing` caches for the whole
/// process whether anyone wants a callsite, so a test that reached one while no
/// subscriber was in scope could switch it off for a test capturing at the same
/// moment: 78 failures in 300 runs on eight threads, none on one.
struct EventCapture;

impl Subscriber for EventCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = EventFieldVisitor::default();
        event.record(&mut visitor);
        CAPTURED.with_borrow_mut(|captured| {
            if let Some(events) = captured {
                events.push(CapturedEvent { fields: visitor.0 });
            }
        });
    }
    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

/// A transformer that overrides `processed_audit_text`, as `Phw` does for `§3.5`.
struct CustomAudit {
    seen_sending_app: String,
}

impl Transformer for CustomAudit {
    fn name(&self) -> &'static str {
        "Custom"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        self.seen_sending_app = ihb_fields::read(message, "MSH-3.1");
        Ok(message.clone())
    }

    fn processed_audit_text(&self, _message: &Message) -> String {
        format!("HL7 transformations applied: saw {}", self.seen_sending_app)
    }
}

/// A sink that always refuses sends.
struct FailingSink;

#[allow(clippy::unused_async_trait_impl)]
impl MessageSink for FailingSink {
    async fn send(&self, _message: Outgoing) -> Result<(), ihb_bus::error::BusError> {
        Err(ihb_bus::error::BusError::Send {
            destination: EGRESS.to_string(),
            attempts: 1,
            reason: "egress down".to_string(),
            disposition: ihb_bus::retry::Disposition::Retry,
        })
    }

    fn entity(&self) -> &str {
        EGRESS
    }
}

fn capture_batch<T: Transformer>(transformer: T, body: &str) -> (Vec<Outcome>, Vec<CapturedEvent>) {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(EventCapture).expect("the only subscriber");
    });
    // One thread, so every event lands in this thread's capture.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bus = FakeBus::new();
    let mut rt_runner = Runtime::new(config(), transformer, bus.sender(EGRESS));
    CAPTURED.set(Some(Vec::new()));
    let outcomes = rt.block_on(async {
        let message = received(body, tracking()).await;
        rt_runner
            .process_batch(std::slice::from_ref(&message))
            .await
    });
    (outcomes, CAPTURED.take().expect("this thread is capturing"))
}

#[test]
fn processed_audit_text_names_sending_app_or_unknown() {
    // spec/09-transformers.md §1.5: "{name} transformation applied for SENDING_APP: {MSH-3.1}",
    // or `UNKNOWN` when `MSH-3.1` is empty.
    let (outcomes, events) = capture_batch(Renamer { refuse: false }, MESSAGE);
    assert_eq!(outcomes, vec![Outcome::Handled]);
    let processed = events
        .iter()
        .find(|e| e.fields.get("event_type").map(String::as_str) == Some("MESSAGE_PROCESSED"))
        .expect("MESSAGE_PROCESSED emitted");
    assert_eq!(
        processed
            .fields
            .get("validation_result")
            .map(String::as_str),
        Some("Test transformation applied for SENDING_APP: 252")
    );

    let no_app = MESSAGE.replacen("|252|252|", "|||", 1);
    let (outcomes, events) = capture_batch(Renamer { refuse: false }, &no_app);
    assert_eq!(outcomes, vec![Outcome::Handled]);
    let processed = events
        .iter()
        .find(|e| e.fields.get("event_type").map(String::as_str) == Some("MESSAGE_PROCESSED"))
        .expect("MESSAGE_PROCESSED emitted");
    assert_eq!(
        processed
            .fields
            .get("validation_result")
            .map(String::as_str),
        Some("Test transformation applied for SENDING_APP: UNKNOWN")
    );
}

#[test]
fn custom_processed_audit_text_from_transformer_reaches_the_event() {
    // spec/09-transformers.md §3.5: overrides like `Phw::processed_audit_text`
    // must reach `MESSAGE_PROCESSED` when driven by `Runtime::process_batch`.
    let (outcomes, events) = capture_batch(
        CustomAudit {
            seen_sending_app: String::new(),
        },
        MESSAGE,
    );
    assert_eq!(outcomes, vec![Outcome::Handled]);
    let processed = events
        .iter()
        .find(|e| e.fields.get("event_type").map(String::as_str) == Some("MESSAGE_PROCESSED"))
        .expect("MESSAGE_PROCESSED emitted");
    assert_eq!(
        processed
            .fields
            .get("validation_result")
            .map(String::as_str),
        Some("HL7 transformations applied: saw 252")
    );
}

#[tokio::test]
async fn unparseable_er7_or_failed_egress_returns_unexpected_and_forwards_nothing() {
    // spec/09-transformers.md §1.6 row 2 and §1.7.
    let (mut rt_runner, bus) = runtime(false);
    let bad = received("NOT_AN_HL7_MESSAGE", tracking()).await;
    let outcomes = rt_runner.process_batch(std::slice::from_ref(&bad)).await;
    assert!(matches!(
        outcomes.as_slice(),
        [Outcome::NotHandled { reason }] if reason.starts_with("Unexpected error during message processing:")
    ));
    assert_eq!(bus.all_sent(EGRESS), Vec::new());

    let mut failing_runner = Runtime::new(config(), Renamer { refuse: false }, FailingSink);
    let good = received(MESSAGE, tracking()).await;
    let outcomes = failing_runner
        .process_batch(std::slice::from_ref(&good))
        .await;
    assert!(matches!(
        outcomes.as_slice(),
        [Outcome::NotHandled { reason }] if reason.starts_with("Unexpected error during message processing:")
    ));
}

#[tokio::test]
async fn unreadable_amqp_body_returns_not_handled_and_forwards_nothing() {
    let (mut runner, bus) = runtime(false);
    let mut bad = received(MESSAGE, tracking()).await;
    bad.body.clear();
    bad.body_error = Some("AMQP body could not be read as binary data".to_string());

    let outcomes = runner.process_batch(std::slice::from_ref(&bad)).await;
    assert!(matches!(
        outcomes.as_slice(),
        [Outcome::NotHandled { reason }] if reason.contains("AMQP body")
    ));
    assert_eq!(bus.all_sent(EGRESS), Vec::new());
}
