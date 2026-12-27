//! One message, from receipt to disposition.
//!
//! Implements `spec/10-senders.md` §8.5, §8.6 and §8.9. Upstream:
//! `rest_sender/application.py :: _process_message`.

use ihb_bus::message::Incoming;
use ihb_bus::metadata::{LogValues, correlation_id_for_event};
use ihb_telemetry::events::EventLogger;
use ihb_telemetry::metrics::Metrics;

use crate::cdr;
use crate::client::{Clock, Profile, RestClient};
use crate::error::DeliveryError;
use crate::http::Transport;

/// Dead-letter reason for a body that is not a message Bundle.
pub const INVALID_BUNDLE_REASON: &str = "InvalidFhirBundle";

/// Dead-letter reason for a delivery Promptly refused for good.
pub const REJECTED_REASON: &str = "PromptlyRejected";

/// Dead-letter reason for a body that is not an HL7 v2 message (`§8.9`).
pub const INVALID_HL7_REASON: &str = "InvalidHl7Message";

/// Dead-letter reason for a message the CDR refused for good.
pub const CDR_REJECTED_REASON: &str = "CdrRejected";

/// Dead-letter reason for a message Promptly accepted and then did not
/// confirm. An operator asks Promptly before sending it again (`§8.2a`).
pub const UNCONFIRMED_REASON: &str = "PromptlyUnconfirmed";

/// The longest dead-letter description (`spec/10-senders.md` §8.5).
pub const MAX_DEAD_LETTER_DESCRIPTION: usize = 1000;

/// What to do with the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    /// The receiver has it. Complete it.
    Complete,
    /// Not delivered, and worth trying again. Abandon it, and everything
    /// behind it in the batch (`spec/03-message-bus.md` §5.2.2).
    Abandon,
    /// It can never be delivered. Dead-letter it and carry on.
    DeadLetter {
        /// The reason.
        reason: String,
        /// Why, for the operator. Never the message.
        description: String,
    },
}

/// Check that `body` is a FHIR `Bundle` of type `message`, before spending a
/// request on it.
///
/// # Errors
///
/// The reason, in upstream's words.
///
/// # Examples
///
/// ```
/// use rest_sender::processor::validate_bundle;
///
/// assert!(validate_bundle(r#"{"resourceType":"Bundle","type":"message"}"#).is_ok());
/// assert!(validate_bundle(r#"{"resourceType":"Bundle","type":"collection"}"#).is_err());
/// assert!(validate_bundle("<xml/>").is_err());
/// ```
pub fn validate_bundle(body: &str) -> Result<(), String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| format!("Message body is not valid JSON: {error}"))?;
    let is_message_bundle = value
        .get("resourceType")
        .and_then(serde_json::Value::as_str)
        == Some("Bundle")
        && value.get("type").and_then(serde_json::Value::as_str) == Some("message");
    if is_message_bundle {
        Ok(())
    } else {
        Err("Message body is not a FHIR Bundle of type 'message'".to_string())
    }
}

/// What the audit events carry in place of the message (`§8.6`).
///
/// Upstream logs all of it. It is a patient record, and `AGENTS.md` forbids
/// patient data in a log, so the events carry its size.
fn audit_text(profile: Profile, body_len: usize) -> String {
    let what = match profile {
        Profile::FhirAsync => "FHIR Bundle",
        Profile::CdrHl7Base64 => "HL7 message",
    };
    format!("{what}, {body_len} bytes (content not logged)")
}

/// Refuse a body the receiver could not take, before spending a request on it.
fn validate(profile: Profile, body: &str) -> Result<(), String> {
    match profile {
        Profile::FhirAsync => validate_bundle(body),
        Profile::CdrHl7Base64 => cdr::validate_message(body),
    }
}

/// The dead-letter reasons for a body that is not a message of the profile's
/// kind, and for one the receiver refused.
const fn reasons(profile: Profile) -> (&'static str, &'static str) {
    match profile {
        Profile::FhirAsync => (INVALID_BUNDLE_REASON, REJECTED_REASON),
        Profile::CdrHl7Base64 => (INVALID_HL7_REASON, CDR_REJECTED_REASON),
    }
}

/// Take one message through `§8.5`.
///
/// The message is **completed only when the receiver said it has it**
/// (`spec/10-senders.md` §1.1).
pub async fn process_one<T: Transport, C: Clock>(
    message: &Incoming,
    client: &mut RestClient<T, C>,
    events: &EventLogger,
    metrics: &Metrics,
) -> Disposition {
    let values = LogValues::from_properties(&message.properties);
    let correlation = correlation_id_for_event(&values.correlation_id);
    let profile = client.profile();
    let receiver = profile.receiver();
    let (invalid, _) = reasons(profile);

    if let Some(body_error) = &message.body_error {
        tracing::error!(correlation_id = %values.correlation_id, "message body is unreadable: {body_error}");
        return Disposition::DeadLetter {
            reason: invalid.into(),
            description: "Message body could not be read as bytes".into(),
        };
    }

    let Ok(body) = std::str::from_utf8(&message.body) else {
        tracing::error!(correlation_id = %values.correlation_id, "message body is not valid UTF-8");
        return Disposition::DeadLetter {
            reason: invalid.into(),
            description: "Message body is not valid UTF-8".into(),
        };
    };
    let audit = audit_text(profile, body.len());

    tracing::info!(
        correlation_id = %values.correlation_id,
        workflow_id = %values.workflow_id,
        source_system = %values.source_system,
        profile = profile.as_str(),
        "message received for REST sending"
    );
    events.log_message_received(
        &audit,
        Some(&format!(
            "Message received for REST sending ({})",
            profile.as_str()
        )),
        correlation,
    );

    if let Err(reason) = validate(profile, body) {
        events.log_message_failed(
            &audit,
            &truncate(&reason, MAX_DEAD_LETTER_DESCRIPTION),
            Some(&format!("Invalid payload for {receiver} - dead-lettered")),
            correlation,
        );
        return Disposition::DeadLetter {
            reason: invalid.into(),
            description: truncate(&reason, MAX_DEAD_LETTER_DESCRIPTION),
        };
    }

    match client.send(body).await {
        Ok(()) => {
            metrics.message_sent();
            events.log_message_processed(
                &audit,
                Some(&format!("Message delivered to {receiver}")),
                correlation,
            );
            tracing::info!(correlation_id = %values.correlation_id, receiver, "message delivered");
            Disposition::Complete
        }
        Err(error) => {
            let (why, disposition) = failed(profile, &error);
            tracing::error!(correlation_id = %values.correlation_id, %error, "{why}");
            events.log_message_failed(&audit, &error.to_string(), Some(&why), correlation);
            disposition
        }
    }
}

/// What a failed delivery is called, and what becomes of the message
/// (`§8.2`). `ALERT` is what the alert rule for bad credentials matches.
fn failed(profile: Profile, error: &DeliveryError) -> (String, Disposition) {
    let receiver = profile.receiver();
    let (_, rejected) = reasons(profile);
    let dead_letter = |reason: &str| Disposition::DeadLetter {
        reason: reason.into(),
        description: truncate(&error.to_string(), MAX_DEAD_LETTER_DESCRIPTION),
    };
    match error {
        DeliveryError::Permanent { .. } => (
            format!("{receiver} rejected the message - dead-lettered"),
            dead_letter(rejected),
        ),
        DeliveryError::Unconfirmed { .. } => (
            format!(
                "{receiver} accepted the message but the outcome is unconfirmed - dead-lettered, not resent"
            ),
            dead_letter(UNCONFIRMED_REASON),
        ),
        DeliveryError::Authorization { .. } => (
            format!("ALERT: {receiver} credential/authorisation failure"),
            Disposition::Abandon,
        ),
        DeliveryError::Transient(_) => (
            format!("Delivery to {receiver} failed"),
            Disposition::Abandon,
        ),
    }
}

/// Process a batch in order.
///
/// An [`Disposition::Abandon`] is the last entry; the tail is left
/// unattempted and abandoned by the caller. A dead letter does not stop the
/// batch.
pub async fn process_batch<T: Transport, C: Clock>(
    batch: &[Incoming],
    client: &mut RestClient<T, C>,
    events: &EventLogger,
    metrics: &Metrics,
) -> Vec<Disposition> {
    let mut outcomes = Vec::with_capacity(batch.len());
    for message in batch {
        metrics.message_received();
        let outcome = process_one(message, client, events, metrics).await;
        let stop = outcome == Disposition::Abandon;
        outcomes.push(outcome);
        if stop {
            break;
        }
    }
    outcomes
}

/// At most `max` characters of `text`.
fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
#[allow(
    clippy::unnecessary_wraps,
    clippy::must_use_candidate,
    clippy::missing_panics_doc,
    clippy::unused_async_trait_impl,
    reason = "scripted test doubles: the trait's shape, and a panic is a failed test"
)]
mod tests {
    use super::*;
    use crate::auth::Auth;
    use crate::client::Settings;
    use crate::client::test_support::{FakeClock, FakeTransport};
    use crate::http::{Response, TransportError};
    use ihb_bus::fake::FakeBus;
    use ihb_bus::message::Outgoing;
    use ihb_config::Secret;

    const BUNDLE: &str = r#"{"resourceType":"Bundle","type":"message","entry":[{"resource":{"name":"SECRET_PATIENT"}}]}"#;
    const OK: &str = r#"{"resourceType":"OperationOutcome","issue":[{"severity":"information","code":"informational"}]}"#;

    fn reply(status: u16, body: &str) -> Result<Response, TransportError> {
        Ok(Response {
            status,
            headers: vec![],
            body: body.as_bytes().to_vec(),
        })
    }

    fn client(
        script: Vec<Result<Response, TransportError>>,
    ) -> RestClient<FakeTransport, FakeClock> {
        RestClient::new(
            "https://p.example/x",
            Auth::api_key(Secret::new("k")).unwrap(),
            Settings::default(),
            FakeTransport::new(script),
            FakeClock::new(),
        )
        .unwrap()
    }

    fn inbound(body: impl Into<Vec<u8>>) -> Incoming {
        let bus = FakeBus::new();
        let props = [("CorrelationId", "corr-1"), ("WorkflowID", "wpas-to-proms")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        bus.send("in", Outgoing::new(body).with_properties(props))
            .unwrap();
        bus.receive("in", 1).remove(0)
    }

    async fn run(
        body: &str,
        script: Vec<Result<Response, TransportError>>,
    ) -> (Disposition, usize) {
        let mut client = client(script);
        let outcome = process_one(
            &inbound(body),
            &mut client,
            &EventLogger::new("w", "m"),
            &Metrics::new("w", "m", "h", "p"),
        )
        .await;
        (outcome, client.transport_requests())
    }

    #[tokio::test]
    async fn a_confirmed_delivery_completes() {
        // spec/10-senders.md §8.5.
        let (outcome, requests) = run(BUNDLE, vec![reply(200, OK)]).await;
        assert_eq!(outcome, Disposition::Complete);
        assert_eq!(requests, 1);
    }

    #[tokio::test]
    async fn malformed_outcomes_never_confirm_delivery() {
        // spec/10 §8.1–§8.2a. Both the direct and wrapped forms can
        // arrive immediately or on a poll after acceptance.
        let memory = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_periodic_exporter(memory.clone())
            .build();
        let metrics = Metrics::new("w", "m", "h", "p").reporting_to(&provider);
        let events = EventLogger::new("w", "m");
        let message = inbound(BUNDLE);
        for malformed in [
            r#"{"resourceType":"Patient"}"#,
            r#"{"resourceType":"OperationOutcome","issue":{"severity":"error"}}"#,
            r#"{"resourceType":"OperationOutcome"}"#,
            r#"{"resourceType":"OperationOutcome","issue":[]}"#,
            r#"{"resourceType":"OperationOutcome","issue":[{}]}"#,
            r#"{"resourceType":"OperationOutcome","issue":[{"severity":"information"}]}"#,
            r#"{"resourceType":"OperationOutcome","issue":[{"severity":"unknown","code":"invalid"}]}"#,
        ] {
            let wrapper = format!(
                r#"{{"status":"DONE","details":{{"currentStage":"COMPLETE","operationOutcome":{malformed}}}}}"#
            );
            for body in [malformed, &wrapper] {
                let mut direct = client(vec![reply(200, body)]);
                assert_eq!(
                    process_one(&message, &mut direct, &events, &metrics).await,
                    Disposition::Abandon
                );
                assert_eq!(direct.transport_requests(), 1);
                let mut poll = client(vec![
                    reply(202, r#"{"statusUrl":"/s/1"}"#),
                    reply(200, body),
                ]);
                assert!(
                    matches!(process_one(&message, &mut poll, &events, &metrics).await,
                    Disposition::DeadLetter { reason, .. } if reason == "PromptlyUnconfirmed")
                );
                assert_eq!(poll.transport_requests(), 2);
            }
        }
        provider.force_flush().unwrap();
        let sent = || {
            memory
                .get_finished_metrics()
                .unwrap()
                .iter()
                .flat_map(opentelemetry_sdk::metrics::data::ResourceMetrics::scope_metrics)
                .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
                .any(|metric| metric.name() == ihb_telemetry::metrics::MESSAGES_SENT)
        };
        assert!(!sent());
        let mut valid = client(vec![reply(200, OK)]);
        assert_eq!(
            process_one(&message, &mut valid, &events, &metrics).await,
            Disposition::Complete
        );
        provider.force_flush().unwrap();
        assert!(sent());
    }

    #[tokio::test]
    async fn a_body_that_is_not_a_message_bundle_is_dead_lettered_without_a_request() {
        for body in [
            "not json",
            r#"{"resourceType":"Patient"}"#,
            r#"{"resourceType":"Bundle","type":"batch"}"#,
        ] {
            let (outcome, requests) = run(body, vec![]).await;
            let Disposition::DeadLetter { reason, .. } = outcome else {
                panic!("expected a dead letter for {body}");
            };
            assert_eq!(reason, "InvalidFhirBundle");
            assert_eq!(requests, 0);
        }
    }

    #[tokio::test]
    async fn unreadable_amqp_body_is_dead_lettered() {
        let mut msg = inbound(b"");
        msg.body_error = Some("AMQP body could not be read as binary data".to_string());
        let mut client = client(vec![]);
        let outcome = process_one(
            &msg,
            &mut client,
            &EventLogger::new("w", "m"),
            &Metrics::new("w", "m", "h", "p"),
        )
        .await;
        assert!(
            matches!(outcome, Disposition::DeadLetter { ref reason, .. } if reason == INVALID_BUNDLE_REASON)
        );
        assert_eq!(client.transport_requests(), 0);
    }

    #[tokio::test]
    async fn a_cdr_message_is_settled_as_a_bundle_is_with_the_cdr_reasons() {
        // spec/10-senders.md §8.9.2.
        const ER7: &str = "MSH|^~\\&|WDS\rPID|1||SECRET_PATIENT\r";
        let run = async |body: &str, script| {
            let mut client = RestClient::new(
                "https://gateway.example/cdr",
                Auth::api_key(Secret::new("k")).unwrap(),
                Settings {
                    profile: Profile::CdrHl7Base64,
                    ..Settings::default()
                },
                FakeTransport::new(script),
                FakeClock::new(),
            )
            .unwrap();
            let outcome = process_one(
                &inbound(body),
                &mut client,
                &EventLogger::new("w", "m"),
                &Metrics::new("w", "m", "h", "p"),
            )
            .await;
            (outcome, client.transport_requests())
        };

        let stored = reply(200, r#"{"name":"projects/p/messages/1"}"#);
        assert_eq!(run(ER7, vec![stored]).await, (Disposition::Complete, 1));
        assert_eq!(
            run(ER7, vec![reply(200, "{}")]).await.0,
            Disposition::Abandon
        );
        assert_eq!(run(ER7, vec![reply(403, "")]).await.0, Disposition::Abandon);

        for (body, script, reason, requests) in [
            (ER7, vec![reply(400, "SECRET_PATIENT")], "CdrRejected", 1),
            ("PID|1||SECRET_PATIENT", vec![], "InvalidHl7Message", 0),
            (" ", vec![], "InvalidHl7Message", 0),
            (BUNDLE, vec![], "InvalidHl7Message", 0),
        ] {
            let (outcome, sent) = run(body, script).await;
            assert_eq!(sent, requests);
            let Disposition::DeadLetter {
                reason: given,
                description,
            } = outcome
            else {
                panic!("expected a dead letter for {reason}");
            };
            assert_eq!(given, reason);
            assert!(!description.contains("SECRET_PATIENT"), "{description}");
        }
    }

    #[tokio::test]
    async fn a_body_that_is_not_utf8_is_dead_lettered() {
        let mut client = client(vec![]);
        let outcome = process_one(
            &inbound(b"\xff\xfe".to_vec()),
            &mut client,
            &EventLogger::new("w", "m"),
            &Metrics::new("w", "m", "h", "p"),
        )
        .await;
        assert!(matches!(outcome, Disposition::DeadLetter { .. }));
    }

    #[tokio::test]
    async fn a_rejection_is_dead_lettered_with_a_bounded_description_that_omits_the_bundle() {
        let (outcome, _) = run(
            BUNDLE,
            vec![reply(400, r#"{"resourceType":"OperationOutcome","issue":[{"severity":"error","code":"invalid"}]}"#)],
        )
        .await;
        let Disposition::DeadLetter {
            reason,
            description,
        } = outcome
        else {
            panic!("expected a dead letter");
        };
        assert_eq!(reason, "PromptlyRejected");
        assert!(
            description.starts_with("HTTP 400: error/invalid"),
            "{description}"
        );
        assert!(description.chars().count() <= MAX_DEAD_LETTER_DESCRIPTION);
        assert!(!description.contains("SECRET_PATIENT"));
    }

    #[tokio::test]
    async fn a_credential_failure_abandons() {
        assert_eq!(
            run(BUNDLE, vec![reply(403, "")]).await.0,
            Disposition::Abandon
        );
        assert_eq!(
            run(BUNDLE, vec![reply(401, "")]).await.0,
            Disposition::Abandon
        );
    }

    #[tokio::test]
    async fn a_message_promptly_accepted_is_never_abandoned() {
        // spec/10-senders.md §8.2a — an abandoned message is posted again.
        let accepted = reply(202, r#"{"traceId":"t-1","statusUrl":"/s/1"}"#);
        let (outcome, requests) = run(BUNDLE, vec![accepted, reply(403, "")]).await;
        assert_eq!(
            outcome,
            Disposition::DeadLetter {
                reason: "PromptlyUnconfirmed".into(),
                description: "Accepted but unconfirmed (traceId t-1, statusUrl \
                              https://p.example/s/1): HTTP 403: Forbidden"
                    .into(),
            }
        );
        assert_eq!(requests, 2);
    }

    #[tokio::test]
    async fn exhausted_retries_abandon() {
        let script = vec![reply(503, ""), reply(503, ""), reply(503, "")];
        assert_eq!(run(BUNDLE, script).await.0, Disposition::Abandon);
    }

    #[tokio::test]
    async fn the_batch_stops_at_an_abandon_but_not_at_a_dead_letter() {
        let events = EventLogger::new("w", "m");
        let metrics = Metrics::new("w", "m", "h", "p");

        let mut rejecting = client(vec![reply(400, ""), reply(400, "")]);
        let batch = vec![inbound(BUNDLE), inbound(BUNDLE)];
        let out = process_batch(&batch, &mut rejecting, &events, &metrics).await;
        assert_eq!(out.len(), 2);

        let mut failing = client(vec![reply(403, "")]);
        let out = process_batch(&batch, &mut failing, &events, &metrics).await;
        assert_eq!(out, [Disposition::Abandon]);
    }

    #[test]
    fn the_audit_text_carries_the_size_and_nothing_of_the_bundle() {
        let text = audit_text(Profile::FhirAsync, BUNDLE.len());
        assert!(!text.contains("SECRET_PATIENT"));
        assert!(text.contains(&BUNDLE.len().to_string()));
    }
}
