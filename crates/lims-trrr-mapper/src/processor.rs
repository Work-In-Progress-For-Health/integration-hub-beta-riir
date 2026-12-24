//! One inbound message to one TRRR request, or a dead letter.
//!
//! Implements `spec/09-transformers.md` §11.5 and §11.6. Upstream:
//! `lims_trrr_mapper/application.py` (`process_message`).
//!
//! Separated from the receive loop so it runs against `ihb_bus::FakeBus`
//! with no broker.

use ihb_bus::message::{Incoming, Outgoing};
use ihb_bus::metadata::{LogValues, Properties, correlation_id_for_event};
use ihb_bus::sink::MessageSink;
use ihb_telemetry::events::EventLogger;

use crate::mapping::{self, MAPPING_FAILED, Mapping};
use crate::msh::extract_msh_for_logging;

/// Application property carrying `MSH-10` to the senders, so they can log a
/// request without its payload (`§11.5`).
pub const MESSAGE_CONTROL_ID_KEY: &str = "MessageControlId";

/// Application property carrying `MSH-9`. The upstream value is kept when
/// present (an `A40` stays `A40`); this fills it in only when missing.
pub const MESSAGE_TYPE_KEY: &str = "MessageType";

/// Dead-letter reason for a body that is not valid UTF-8.
///
/// Upstream raises `UnicodeDecodeError` out of the handler; the bytes can
/// never become valid, so retrying only burns the delivery count
/// (`spec/index.md` §0.6).
pub const ENCODING_REASON: &str = "InvalidEncoding";

/// What to do with the inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    /// The request was published. Complete it.
    Complete,
    /// The publish failed. Abandon it, and everything behind it in the batch,
    /// for redelivery (`§11.6`). Publishing is the only side effect, so a
    /// retry is safe.
    Abandon,
    /// It can never be mapped. Dead-letter it and carry on with the batch.
    DeadLetter {
        /// The dead-letter reason.
        reason: String,
        /// The description: names what was missing, never a value.
        description: String,
    },
}

/// The properties of the published request: the inbound tracking properties,
/// then `MessageControlId`, then `MessageType` unless the inbound had one
/// (`§11.5`; upstream `build_egress_properties`).
///
/// # Examples
///
/// ```
/// use ihb_bus::metadata::Properties;
/// use lims_trrr_mapper::processor::egress_properties;
///
/// let mut incoming = Properties::new();
/// incoming.insert("MessageType".into(), "A40".into());
/// let out = egress_properties(&incoming, "C1", "ADT^A40^ADT_A39");
/// assert_eq!(out["MessageType"], "A40", "the upstream value wins");
/// assert_eq!(out["MessageControlId"], "C1");
/// ```
#[must_use]
pub fn egress_properties(
    incoming: &Properties,
    control_id: &str,
    message_type: &str,
) -> Properties {
    let mut properties = incoming.clone();
    properties.insert(MESSAGE_CONTROL_ID_KEY.into(), control_id.into());
    properties
        .entry(MESSAGE_TYPE_KEY.to_string())
        .or_insert_with(|| message_type.to_string());
    properties
}

/// Take one inbound message through `§11.5`.
///
/// Never panics. A send failure is an [`Disposition::Abandon`], never a
/// completion: completing a message whose request was not published would
/// lose it silently (`AGENTS.md`).
///
/// # Examples
///
/// ```
/// use ihb_bus::fake::FakeBus;
/// use ihb_bus::message::Outgoing;
/// use ihb_telemetry::events::EventLogger;
/// use lims_trrr_mapper::{Disposition, Mapping, process_one};
///
/// # tokio_test::block_on(async {
/// let bus = FakeBus::new();
/// bus.send("in", Outgoing::new(
///     "MSH|^~\\&|328|328|||2026||ADT^A31^ADT_A05|C1|P|2.5\r\
///      PID|1||007^^^328~9999999999^^^NHS",
/// ))?;
/// let message = bus.receive("in", 1).remove(0);
/// let sink = bus.sender("mapped");
/// let events = EventLogger::new("lims-to-trrr", "lims_trrr_nhsid_mapper");
///
/// let outcome = process_one(&message, &sink, Some("lims-trrr-mapped"), Mapping::NhsIdUpdate, &events).await;
///
/// assert_eq!(outcome, Disposition::Complete);
/// assert!(bus.all_sent("mapped")[0].text().unwrap().contains("LIMSIdentifier"));
/// # Ok::<(), ihb_bus::BusError>(())
/// # }).unwrap();
/// ```
pub async fn process_one<E: MessageSink>(
    message: &Incoming,
    egress: &E,
    egress_session_id: Option<&str>,
    mapping: Mapping,
    events: &EventLogger,
) -> Disposition {
    let values = LogValues::from_properties(&message.properties);
    let correlation = correlation_id_for_event(&values.correlation_id);
    let mapping_name = mapping.as_str();

    if let Some(body_error) = &message.body_error {
        tracing::error!(correlation_id = %values.correlation_id, "message body is unreadable: {body_error}");
        return Disposition::DeadLetter {
            reason: ENCODING_REASON.into(),
            description: format!(
                "Message body could not be read - CorrelationId: {}",
                values.correlation_id
            ),
        };
    }

    let Ok(body) = std::str::from_utf8(&message.body) else {
        tracing::error!(correlation_id = %values.correlation_id, "message body is not valid UTF-8");
        return Disposition::DeadLetter {
            reason: ENCODING_REASON.into(),
            description: format!(
                "Message body is not valid UTF-8 - CorrelationId: {}",
                values.correlation_id
            ),
        };
    };

    // The MSH only, for every log and event below (`§11.4`).
    let msh = extract_msh_for_logging(body);
    tracing::info!(
        mapping = mapping_name,
        correlation_id = %values.correlation_id,
        control_id = %msh.control_id,
        message_type = %msh.message_type,
        "LIMS message received for TRRR mapping"
    );
    events.log_message_received(
        &msh.msh_text,
        Some(&format!("Message received for TRRR {mapping_name} mapping")),
        correlation,
    );

    // A message that cannot be mapped (no LIMS authority, no NHS identifier,
    // no MRG, ...) can never succeed on redelivery.
    let request = match mapping::map(body, mapping) {
        Ok(request) => request,
        Err(rejected) => {
            events.log_message_failed(
                &msh.msh_text,
                &format!(
                    "TRRR {mapping_name} mapping failed: {}",
                    rejected.description
                ),
                None,
                correlation,
            );
            tracing::error!(
                mapping = mapping_name,
                reason = rejected.reason,
                control_id = %msh.control_id,
                message_type = %msh.message_type,
                "TRRR mapping failed; dead-lettering: {}",
                rejected.description
            );
            return Disposition::DeadLetter {
                reason: MAPPING_FAILED.to_string(),
                description: rejected.description,
            };
        }
    };

    // No message id: an `A40` is mapped twice, by the NHS-ID mapper and the
    // merge mapper, and one id would let duplicate detection drop the second
    // request. Upstream sets none either.
    let outgoing = Outgoing::new(request.to_json())
        .with_optional_session(egress_session_id)
        .with_properties(egress_properties(
            &message.properties,
            &msh.control_id,
            &msh.message_type,
        ));
    if let Err(error) = egress.send(outgoing).await {
        tracing::error!(
            mapping = mapping_name,
            control_id = %msh.control_id,
            %error,
            "failed to publish the TRRR request; abandoning for retry"
        );
        return Disposition::Abandon;
    }

    events.log_message_processed(
        &msh.msh_text,
        Some(&format!(
            "TRRR {mapping_name} request published to {}",
            egress.entity()
        )),
        correlation,
    );
    tracing::info!(
        mapping = mapping_name,
        control_id = %msh.control_id,
        "TRRR request published"
    );
    Disposition::Complete
}

/// Process a batch in order, stopping at the first abandon (`spec/09` §1.7):
/// anything behind it was never attempted and the caller abandons it too.
pub async fn process_batch<E: MessageSink>(
    batch: &[Incoming],
    egress: &E,
    egress_session_id: Option<&str>,
    mapping: Mapping,
    events: &EventLogger,
) -> Vec<Disposition> {
    let mut outcomes = Vec::with_capacity(batch.len());
    for message in batch {
        let outcome = process_one(message, egress, egress_session_id, mapping, events).await;
        let stop = outcome == Disposition::Abandon;
        outcomes.push(outcome);
        if stop {
            break;
        }
    }
    outcomes
}

#[cfg(test)]
#[allow(clippy::assert_is_empty, reason = "plain asserts read best in tests")]
mod tests {
    use super::*;
    use ihb_bus::BusError;
    use ihb_bus::fake::FakeBus;

    // Upstream `tests/test_application.py` (`#467`).
    const A31: &str = "MSH|^~\\&|328|328|||2026||ADT^A31^ADT_A05|CTRL31|P|2.5\rPID|1||0000123^^^328^PI~9999999999^^^NHS^NH||SECRET^PATIENT";
    const A40: &str = "MSH|^~\\&|SENDER|SENDER|||2026||ADT^A40^ADT_A39|CTRL40|P|2.5\rPID|1||0042^^^SENDER~9999999999^^^NHS||SECRET^PATIENT\rMRG|0007^^^SENDER";
    const SESSION: Option<&str> = Some("lims-trrr-mapped");

    fn props() -> Properties {
        let mut p = Properties::new();
        p.insert("CorrelationId".into(), "corr-1".into());
        p.insert("MessageType".into(), "A40".into());
        p
    }

    fn inbound(bus: &FakeBus, body: &str) -> Incoming {
        bus.send("in", Outgoing::new(body).with_properties(props()))
            .unwrap();
        bus.receive("in", 1).remove(0)
    }

    fn events() -> EventLogger {
        EventLogger::new("lims-to-trrr", "lims_trrr_nhsid_mapper")
    }

    #[tokio::test]
    async fn an_a31_is_published_as_json_into_the_session_with_tracking_properties() {
        let bus = FakeBus::new();
        let message = inbound(&bus, A31);
        let sink = bus.sender("mapped");

        let outcome = process_one(&message, &sink, SESSION, Mapping::NhsIdUpdate, &events()).await;

        assert_eq!(outcome, Disposition::Complete);
        let sent = bus.all_sent("mapped");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].session_id.as_deref(), Some("lims-trrr-mapped"));
        assert_eq!(
            sent[0].message_id, None,
            "a duplicate-detection id would drop the second mapper's request"
        );
        let json: serde_json::Value = serde_json::from_str(&sent[0].text().unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "LIMSIdentifier": "0000123",
                "NewIdentifier": "9999999999",
                "NewIdentifierAssigningAuthority": "NHS",
            })
        );
        assert_eq!(sent[0].properties["MessageControlId"], "CTRL31");
        assert_eq!(sent[0].properties["CorrelationId"], "corr-1", "forwarded");
        assert_eq!(
            sent[0].properties["MessageType"], "A40",
            "the upstream value is kept"
        );
    }

    #[tokio::test]
    async fn a_cav_pms_merge_is_mapped_like_a_lims_one() {
        // spec/09-transformers.md §11.8 (upstream #488). The local sample, as
        // the wire carries it: `PID-3` has the PMS number and an NHS number.
        let sample = include_str!("../../../local/sample_messages/cav-pms-to-trrr.sample.hl7");
        let bus = FakeBus::new();
        let message = inbound(&bus, &sample.trim_end().replace('\n', "\r"));
        let sink = bus.sender("mapped");
        let session = Some("cav-trrr-id-update");

        let outcome = process_one(&message, &sink, session, Mapping::Merge, &events()).await;

        assert_eq!(outcome, Disposition::Complete);
        let sent = &bus.all_sent("mapped")[0];
        assert_eq!(sent.session_id.as_deref(), session);
        assert_eq!(sent.message_id, None, "§11.5");
        let json: serde_json::Value = serde_json::from_str(&sent.text().unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "OldIdentifier": "U692047",
                "OldIdentifierAssigningAuthority": "140",
                "NewIdentifier": "U363137",
                "NewIdentifierAssigningAuthority": "140",
            })
        );
    }

    #[tokio::test]
    async fn the_merge_mapper_publishes_a_merge_with_old_identifier() {
        let bus = FakeBus::new();
        let message = inbound(&bus, A40);
        let sink = bus.sender("mapped");

        let outcome = process_one(&message, &sink, SESSION, Mapping::Merge, &events()).await;

        assert_eq!(outcome, Disposition::Complete);
        let json: serde_json::Value =
            serde_json::from_str(&bus.all_sent("mapped")[0].text().unwrap()).unwrap();
        assert_eq!(json["OldIdentifier"], "0007");
        assert_eq!(json["NewIdentifier"], "0042");
        assert_eq!(json.as_object().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn message_type_is_filled_in_only_when_the_inbound_had_none() {
        let mut bare = Properties::new();
        bare.insert("CorrelationId".into(), "c".into());
        let out = egress_properties(&bare, "C", "ADT^A31^ADT_A05");
        assert_eq!(out["MessageType"], "ADT^A31^ADT_A05");
        assert_eq!(out["MessageControlId"], "C");
    }

    #[tokio::test]
    async fn a_message_that_cannot_be_mapped_is_dead_lettered_and_publishes_nothing() {
        let bus = FakeBus::new();
        // An A40 with no MRG, for the merge mapper.
        let message = inbound(
            &bus,
            "MSH|^~\\&|S|S|||2026||ADT^A40^ADT_A39|C|P|2.5\rPID|1||0042^^^S~9999999999^^^NHS",
        );
        let sink = bus.sender("mapped");

        let outcome = process_one(&message, &sink, SESSION, Mapping::Merge, &events()).await;

        assert_eq!(
            outcome,
            Disposition::DeadLetter {
                reason: "MappingFailed".into(),
                description: "Missing old identifier".into(),
            }
        );
        assert!(bus.all_sent("mapped").is_empty());
    }

    #[tokio::test]
    async fn a_failed_publish_abandons_and_never_completes() {
        let bus = FakeBus::new();
        let message = inbound(&bus, A31);
        let sink = bus.sender("mapped");
        bus.fail_next_send(BusError::Disposition {
            action: "send",
            entity: "mapped".into(),
            reason: "down".into(),
        });

        let outcome = process_one(&message, &sink, SESSION, Mapping::NhsIdUpdate, &events()).await;

        assert_eq!(outcome, Disposition::Abandon);
    }

    #[tokio::test]
    async fn a_body_that_is_not_utf8_is_dead_lettered_without_a_publish() {
        let bus = FakeBus::new();
        bus.send("in", Outgoing::new(vec![0xff, 0xfe, 0x00]))
            .unwrap();
        let message = bus.receive("in", 1).remove(0);
        let sink = bus.sender("mapped");

        let outcome = process_one(&message, &sink, SESSION, Mapping::Merge, &events()).await;

        assert!(
            matches!(outcome, Disposition::DeadLetter { ref reason, .. } if reason == "InvalidEncoding")
        );
        assert!(bus.all_sent("mapped").is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_amqp_body_is_dead_lettered_without_a_publish() {
        let bus = FakeBus::new();
        let mut message = inbound(&bus, A31);
        message.body.clear();
        message.body_error = Some("AMQP body could not be read as binary data".to_string());
        let sink = bus.sender("mapped");

        let outcome = process_one(&message, &sink, SESSION, Mapping::NhsIdUpdate, &events()).await;

        assert!(
            matches!(outcome, Disposition::DeadLetter { ref reason, .. } if reason == "InvalidEncoding")
        );
        assert!(bus.all_sent("mapped").is_empty());
    }

    #[tokio::test]
    async fn a_batch_stops_at_the_first_abandon_but_not_at_a_dead_letter() {
        let bus = FakeBus::new();
        bus.send("in", Outgoing::new("not hl7")).unwrap();
        bus.send("in", Outgoing::new(A31)).unwrap();
        let batch = bus.receive("in", 2);
        let sink = bus.sender("mapped");

        let outcomes = process_batch(&batch, &sink, SESSION, Mapping::NhsIdUpdate, &events()).await;

        assert_eq!(outcomes.len(), 2, "a dead letter does not stop the batch");
        assert!(matches!(outcomes[0], Disposition::DeadLetter { .. }));
        assert_eq!(outcomes[1], Disposition::Complete);
    }
}
