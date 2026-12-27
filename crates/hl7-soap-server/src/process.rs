//! What happens to one SOAP request.
//!
//! Implements `spec/08-hl7-soap-server.md` §3, §4 and §5.
//!
//! # Every failure is a fault, and every fault is a status
//!
//! §3.1 pairs each failure with an HTTP status and a SOAP fault code, and
//! the pairing is not decorative: a 400 tells the sender not to retry, a
//! 500 tells it to, and a 403 tells it to talk to someone. Getting one
//! wrong turns a configuration problem into an infinite retry loop, or a
//! transient outage into a discarded message.
//!
//! So [`Fault`] is carried out of every step, and the HTTP layer only ever
//! renders it. No step here decides a status by itself.
//!
//! # Fault strings never carry field values
//!
//! §5.4, which is `spec/index.md` §0.8 applied to a public endpoint. A SOAP
//! fault goes back over the network to the sender and, in practice, into
//! their logs. The schema-validation fault carries a reason and a path and
//! nothing else.

use hl7_2_soap::envelope::Envelope;
use hl7_2_soap::fault::Fault;
use ihb_bus::message::Outgoing;
use ihb_bus::metadata::Tracking;
use ihb_bus::sink::MessageSink;
use ihb_bus::store::StoreEvent;
use ihb_telemetry::events::EventLogger;
use ihb_telemetry::metrics::Metrics;

use crate::config::Config;

/// The application property naming the trigger event (§3.8).
pub const MESSAGE_TYPE: &str = "MessageType";

/// The `validation_result` on every rejection (§3.3).
const REJECTED: &str = "SOAP request rejected";

/// The `validation_result` on the catch-all (§3.3).
const UNHANDLED: &str = "Unhandled SOAP server error";

/// Mints the per-message values, so a test can fix them.
///
/// The two values are the only non-determinism in [`Processor::process`];
/// pulling them behind a trait lets the integration tests assert on whole
/// events and stored messages rather than patterns.
pub trait Mint: Send + Sync {
    /// A fresh correlation id, unique per request (a v4 UUID in production).
    fn correlation_id(&self) -> String;
    /// Now, as the ISO 8601 string `spec/index.md` §0.7 prescribes.
    fn received_at(&self) -> String;
}

/// A UUID and the real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealMint;

impl Mint for RealMint {
    fn correlation_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
    fn received_at(&self) -> String {
        ihb_telemetry::clock::Clock::now_iso8601(&ihb_telemetry::clock::SystemClock)
    }
}

/// What a successful request produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// `MSH-10`, for the success envelope and the Service Bus message id.
    pub control_id: String,
}

/// One request's journey, minus HTTP.
///
/// `E` is the egress sink, `S` the message-store sink and `M` the [`Mint`];
/// all generic so the tests substitute in-memory sinks and a fixed clock
/// without any dynamic dispatch (`MessageSink` is not dyn-compatible).
/// Shared across connections behind an `Arc`, so it holds no per-request
/// state.
pub struct Processor<E, S, M = RealMint> {
    /// This deployment.
    config: Config,
    /// Where a validated message goes.
    egress: E,
    /// Where the audit copy goes. `None` when `MESSAGE_STORE_ENABLED` is not
    /// true (`spec/02-configuration.md` §2.1.2).
    store: Option<S>,
    /// Structured events (`MESSAGE_RECEIVED` and so on), redacting message
    /// content when `HL7_LOG_REDACTION_ENABLED` is true.
    events: EventLogger,
    /// Counters, dimensioned by health board and peer service only; never by
    /// anything taken from the message.
    metrics: Metrics,
    /// Correlation ids and timestamps.
    mint: M,
}

impl<E: MessageSink, S: MessageSink> Processor<E, S, RealMint> {
    /// A processor using the real clock.
    pub fn new(config: Config, egress: E, store: Option<S>) -> Self {
        Self::with_mint(config, egress, store, RealMint)
    }
}

impl<E: MessageSink, S: MessageSink, M: Mint> Processor<E, S, M> {
    /// A processor with an explicit [`Mint`].
    pub fn with_mint(config: Config, egress: E, store: Option<S>, mint: M) -> Self {
        let events = EventLogger::new(&config.workflow_id, &config.microservice_id)
            .with_redaction(config.redaction_enabled);
        let metrics = Metrics::new(
            &config.workflow_id,
            &config.microservice_id,
            &config.health_board,
            &config.peer_service,
        );
        Self {
            config,
            egress,
            store,
            events,
            metrics,
            mint,
        }
    }

    /// This deployment's configuration.
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// Take one SOAP request through §3.
    ///
    /// `request` is the whole envelope as received: it is what the
    /// `MESSAGE_RECEIVED` event carries (step 1) and what the message store
    /// keeps as `RawPayload` (step 12).
    ///
    /// # Errors
    ///
    /// The [`Fault`] for whichever step failed, carrying the status §3.1
    /// gives it.
    pub async fn process(&self, request: &str) -> Result<Accepted, Fault> {
        // ---- Steps 1 and 2, before anything can fail. ------------------
        self.events.log_message_received(request, None, None);
        self.metrics.message_received();

        match self.process_inner(request).await {
            Ok(accepted) => Ok(accepted),
            Err(fault) => {
                // §3.3 — every fault emits both events, with the fault
                // string and the same validation result. The catch-all is
                // told apart by its code rather than by a separate path.
                let result = if fault.code == "Server" {
                    UNHANDLED
                } else {
                    REJECTED
                };
                self.events
                    .log_validation_result(request, &fault.reason, false, None);
                self.events
                    .log_message_failed(request, &fault.reason, Some(result), None);
                tracing::error!(code = %fault.code, status = fault.status, reason = %fault.reason,
                    "SOAP request rejected");
                Err(fault)
            }
        }
    }

    /// Check the configured authority without exposing a PID field (§4, §5.4).
    fn authorize(&self, payload: &hl7_2_soap::xml::Element) -> Result<(), Fault> {
        // Only MSH-3 and MSH-4 may be quoted (§5.4). Keep the source
        // alongside the value so the PID fallback never enters a fault.
        let header = payload
            .text_at(&["MSH", "MSH.3", "HD.1"])
            .or_else(|| payload.text_at(&["MSH", "MSH.4", "HD.1"]));
        let authority = header
            .or_else(|| payload.text_at(&["PID", "PID.3", "CX.4", "HD.1"]))
            .ok_or_else(|| {
                // §4.1.
                Fault::validation("Unable to determine assigning authority from payload.")
            })?;
        if !self
            .config
            .allowed_authorities
            .iter()
            .any(|a| a == authority)
        {
            let Some(authority) = header else {
                return Err(Fault::authorization(
                    "Assigning authority at PID.3/CX.4/HD.1 is not authorised.",
                ));
            };
            return Err(Fault::authorization(format!(
                "Assigning authority '{authority}' is not authorised. Allowed values: {}",
                sorted(&self.config.allowed_authorities)
            )));
        }

        Ok(())
    }

    /// Steps 3 to 16, with every failure a [`Fault`].
    async fn process_inner(&self, request: &str) -> Result<Accepted, Fault> {
        // ---- Step 3: the envelope and its single business payload. -----
        //
        // `hl7-2-soap` matches on local name only (§3.2) and produces the
        // §3.1 faults for a malformed document, a missing Envelope, a
        // missing Body, and a Body that does not hold exactly one element.
        //
        // That parser stops at the end of the first element, so anything
        // after it (a second envelope, say) would be dropped while the sender
        // was told all was well. §3.7 refuses it instead.
        hl7_2_soap::xml::parse_single(request)
            .map_err(|_| Fault::client("Malformed SOAP XML request."))?;
        let envelope: Envelope = hl7_2_soap::envelope::parse(request)?;
        let payload = envelope.payload()?;

        // ---- Steps 4 and 5: the payload's own element name. -------------
        let structure = hl7_2_soap::message::structure_id(payload).to_string();
        if !self
            .config
            .allowed_structures
            .iter()
            .any(|a| a == &structure)
        {
            return Err(Fault::validation(format!(
                "Unsupported HL7 message structure '{structure}'. Allowed values: {}",
                sorted(&self.config.allowed_structures)
            )));
        }

        // ---- Steps 6 and 7: the schema, then validation. ---------------
        let flow = self.config.schema_group;
        if !flow.has_structure(&structure) {
            // §3.1 — a 500 `Server.Configuration`, not a 400: the sender
            // did nothing wrong, and retrying will work once someone fixes
            // the deployment.
            return Err(Fault::configuration(
                "SOAP schema mapping is not configured.",
            ));
        }

        // The payload as it arrived, sliced from the request rather than
        // re-rendered from the parsed tree; see `crate::payload`. It is
        // compared with `payload`, so what is stored and forwarded below is
        // the element every check in this function reads (§3.6).
        let payload_xml = crate::payload::extract(request, payload)
            .ok_or_else(|| {
                // `hl7-2-soap` parsed it, so this can only mean the two
                // disagree about where the element is — which is a defect
                // here, not a malformed request, hence a 500.
                tracing::error!(
                    structure,
                    "the parsed payload could not be located in the request"
                );
                Fault::server("Unexpected server error while processing SOAP request.")
            })?
            .to_string();

        // ---- Step 9: the assigning authority. --------------------------
        //
        // Read before conversion, so an unauthorised sender is refused
        // before this process does any more work on its behalf.
        self.authorize(payload)?;

        // ---- Step 10: XML to ER7. --------------------------------------
        let er7 = ihb_validation::xml_to_er7(&payload_xml).map_err(|error| {
            // §3.1 fixes the fault string, so where the document was refused is
            // in the log only. The error names codes and positions, never text
            // from the message (`spec/06-validation.md` §8.2a).
            tracing::error!(%error, "unable to convert XML payload to ER7");
            Fault::validation("Unable to convert XML payload to ER7 format.")
        })?;

        // Validation of the converted message against the flow schema
        // (step 7). Done on the ER7 because that is what the dictionaries
        // of `spec/06-validation.md` §3 describe, and it is the form that
        // will actually be forwarded.
        let validated =
            ihb_validation::validate_and_convert(&er7, flow, None).map_err(|error| {
                tracing::error!(%error, "payload schema validation failed");
                Fault::validation(format!("Payload schema validation failed: {error}"))
            })?;
        if !validated.is_valid {
            let reason = validated.error.as_ref().map_or_else(
                || "the payload does not conform to its schema".to_string(),
                ToString::to_string,
            );
            return Err(Fault::validation(format!(
                "Payload schema validation failed: {reason}"
            )));
        }

        // ---- Step 8. ---------------------------------------------------
        self.events.log_validation_result(
            request,
            &format!("Payload validation passed for structure '{structure}'"),
            true,
            None,
        );

        // ---- Step 11: tracking metadata. -------------------------------
        let control_id = validated.message_control_id.clone();
        let message = ihb_validation::parse(&er7).map_err(|error| {
            tracing::error!(%error, "unable to read back the converted payload");
            Fault::validation("Unable to convert XML payload to ER7 format.")
        })?;
        let tracking = Tracking {
            correlation_id: self.mint.correlation_id(),
            received_at: self.mint.received_at(),
            source_system: ihb_fields::source_system(&message),
            workflow_id: self.config.workflow_id.clone(),
        };

        // ---- Step 12: the message store, non-blocking (§3.4). ----------
        //
        // Note which payload is which: `RawPayload` is the **whole SOAP
        // request**, not the ER7, because that is what arrived and what an
        // operator would need to reproduce the problem.
        self.store_message(request, &payload_xml, &tracking).await;

        // ---- Step 13: Service Bus. -------------------------------------
        let outgoing = outgoing(er7, &control_id, &validated.trigger_event, &tracking)
            .with_session(self.config.egress_session_id.clone());
        self.egress.send(outgoing).await.map_err(|error| {
            tracing::error!(%error, "failed to send the SOAP message to Service Bus");
            // A 500 `Server`: the sender's message was fine and retrying is
            // the right response, which is exactly what a 500 asks for.
            Fault::server("Unexpected server error while processing SOAP request.")
        })?;

        // ---- Steps 14 and 15. ------------------------------------------
        self.metrics.message_sent();
        self.events
            .log_message_processed(request, None, Some(&tracking.correlation_id));

        Ok(Accepted { control_id })
    }

    /// Step 12 — the audit copy. Never fatal (§3.4).
    async fn store_message(&self, request: &str, payload_xml: &str, tracking: &Tracking) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let event = StoreEvent {
            message_received_at: tracking.received_at.clone(),
            correlation_id: tracking.correlation_id.clone(),
            source_system: tracking.source_system.clone(),
            processing_component: self.config.microservice_id.clone(),
            target_system: Some(self.config.peer_service.clone()),
            raw_payload: request.to_string(),
            xml_payload: Some(payload_xml.to_string()),
            session_id: self.config.egress_session_id.clone(),
        };

        let json = match event.to_json() {
            Ok(json) => json,
            Err(error) => {
                tracing::error!(%error, "Failed to send SOAP message to message store");
                return;
            }
        };

        let outgoing = Outgoing::new(json)
            .with_message_id(tracking.correlation_id.clone())
            .with_session(self.config.egress_session_id.clone());

        if let Err(error) = store.send(outgoing).await {
            tracing::error!(%error, "Failed to send SOAP message to message store: {error}");
        }
    }
}

/// An allow-list as §3.1 renders it: sorted, comma-space separated.
///
/// Sorted so the fault string does not change when the environment variable
/// is reordered — a sender diffing responses should not see a difference
/// that means nothing.
fn sorted(values: &[String]) -> String {
    let mut sorted: Vec<&str> = values.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.join(", ")
}

/// The message as it is forwarded, without its session.
fn outgoing(er7: String, control_id: &str, trigger: &str, tracking: &Tracking) -> Outgoing {
    // §3.8 — set when there is one, **absent** otherwise: a subscription rule
    // on a property that exists differs from one on a property that does not.
    let mut properties = tracking.to_properties();
    if !trigger.is_empty() {
        properties.insert(MESSAGE_TYPE.to_string(), trigger.to_string());
    }
    let outgoing = Outgoing::new(er7).with_properties(properties);
    // The broker refuses an empty id, so without one there is none
    // (`spec/07-hl7-server.md` §6.3).
    if control_id.is_empty() {
        outgoing
    } else {
        outgoing.with_message_id(control_id)
    }
}

#[cfg(test)]
mod tests {
    use ihb_bus::error::BusError;
    use ihb_bus::fake::{FakeBus, FakeSender};
    use ihb_bus::retry::Disposition;

    use super::*;

    const EGRESS: &str = "lims-transformer-ingress";
    const STORE: &str = "messagestore";
    const LIMS: &str = include_str!("../../../local/sample_messages/lims-to-mpi.sample.xml");

    struct FixedMint;

    impl Mint for FixedMint {
        fn correlation_id(&self) -> String {
            "fixed-correlation-id".to_string()
        }
        fn received_at(&self) -> String {
            "2026-08-20T09:15:00+00:00".to_string()
        }
    }

    struct FailingSink(&'static str);

    #[allow(clippy::unused_async_trait_impl)]
    impl MessageSink for FailingSink {
        async fn send(&self, _message: Outgoing) -> Result<(), BusError> {
            Err(BusError::Send {
                destination: self.0.to_string(),
                attempts: 1,
                reason: "broker unavailable".to_string(),
                disposition: Disposition::Retry,
            })
        }

        fn entity(&self) -> &str {
            self.0
        }
    }

    fn base_config(extra: &[(&str, &str)]) -> Config {
        let mut pairs: Vec<(String, String)> = [
            ("WORKFLOW_ID", "lims-soapserver"),
            ("MICROSERVICE_ID", "hl7-soap-server"),
            ("HEALTH_BOARD", "WLIMS"),
            ("PEER_SERVICE", "MPI"),
            ("EGRESS_QUEUE_NAME", EGRESS),
            ("EGRESS_SESSION_ID", "lims-soapserver"),
            ("MESSAGE_STORE_QUEUE_NAME", STORE),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for (key, value) in extra {
            pairs.retain(|(name, _)| name != key);
            pairs.push(((*key).to_string(), (*value).to_string()));
        }
        Config::from_pairs(pairs).expect("test configuration is complete")
    }

    #[test]
    fn an_allow_list_renders_sorted_and_comma_spaced() {
        // spec/08-hl7-soap-server.md §3.1 — "sorted, comma-space".
        assert_eq!(
            sorted(&["ADT_A39".to_string(), "ADT_A05".to_string()]),
            "ADT_A05, ADT_A39"
        );
        assert_eq!(sorted(&["328".to_string()]), "328");
        assert_eq!(sorted(&[]), "");
    }

    #[tokio::test]
    async fn a_failing_egress_returns_a_500_server_fault_and_never_acknowledges() {
        // spec/08-hl7-soap-server.md §3.1 and AGENTS.md: never acknowledge a
        // message that was not delivered.
        let processor = Processor::with_mint(
            base_config(&[]),
            FailingSink(EGRESS),
            Option::<FakeSender>::None,
            FixedMint,
        );
        let fault = processor.process(LIMS).await.unwrap_err();
        assert_eq!(fault.status, 500);
        assert_eq!(fault.code, "Server");
        assert_eq!(
            fault.reason,
            "Unexpected server error while processing SOAP request."
        );
    }

    #[tokio::test]
    async fn a_failing_message_store_is_swallowed_and_the_message_still_delivers() {
        // spec/08-hl7-soap-server.md §3.4 and AGENTS.md: a failure to persist
        // is logged and swallowed; forwarding proceeds and succeeds.
        let bus = FakeBus::new();
        let processor = Processor::with_mint(
            base_config(&[("MESSAGE_STORE_ENABLED", "true")]),
            bus.sender(EGRESS),
            Some(FailingSink(STORE)),
            FixedMint,
        );
        let accepted = processor
            .process(LIMS)
            .await
            .expect("store failure must not block delivery");
        assert_ne!(accepted.control_id, "");
        assert_eq!(bus.all_sent(EGRESS).len(), 1);
    }

    #[tokio::test]
    async fn an_allowed_structure_with_no_schema_in_the_flow_is_a_500_configuration_fault() {
        // spec/08-hl7-soap-server.md §3.1: structure in ALLOWED_HL7_STRUCTURES
        // that is absent from the flow schema map is 500 Server.Configuration.
        let bus = FakeBus::new();
        let processor = Processor::with_mint(
            base_config(&[("ALLOWED_HL7_STRUCTURES", "ACK")]),
            bus.sender(EGRESS),
            Option::<FakeSender>::None,
            FixedMint,
        );
        let fault = processor
            .process("<Envelope><Body><ACK><MSH/></ACK></Body></Envelope>")
            .await
            .unwrap_err();
        assert_eq!(fault.status, 500);
        assert_eq!(fault.code, "Server.Configuration");
        assert_eq!(fault.reason, "SOAP schema mapping is not configured.");
        assert_eq!(bus.all_sent(EGRESS), [] as [ihb_bus::Incoming; 0]);
    }

    #[tokio::test]
    async fn a_schema_invalid_payload_is_a_400_without_echoing_patient_values() {
        // spec/08-hl7-soap-server.md §3.1, §5.4 and AGENTS.md rule 1.
        let bus = FakeBus::new();
        let processor = Processor::with_mint(
            base_config(&[]),
            bus.sender(EGRESS),
            Option::<FakeSender>::None,
            FixedMint,
        );
        let invalid = LIMS
            .replace("<ns0:PID>", "<ns0:PIDX>")
            .replace("</ns0:PID>", "</ns0:PIDX>")
            .replace("Lims2val", "SECRET_PATIENT_999");
        let fault = processor.process(&invalid).await.unwrap_err();
        assert_eq!(fault.status, 400);
        assert!(
            !fault.reason.contains("SECRET_PATIENT_999"),
            "{}",
            fault.reason
        );
        assert_eq!(bus.all_sent(EGRESS), [] as [ihb_bus::Incoming; 0]);
    }
}
