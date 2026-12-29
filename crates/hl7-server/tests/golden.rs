//! Every flow's sample message, through the whole server, against the
//! Python's own output.
//!
//! Implements `spec/07-hl7-server.md` §9.8.
//!
//! Two claims, and they are not equally important.
//!
//! **The forwarded bytes are the received bytes.** This is the one that
//! matters clinically: `hl7-server` does not transform, it validates and
//! forwards, so whatever MPI eventually receives must be byte-for-byte what
//! the source system sent. Asserted for all six samples.
//!
//! **The `XmlPayload` carries what the Python's did.** The message store's
//! XML is an audit and diagnostic record. It is compared against the XML the
//! Python actually produced, captured in
//! `ihb-validation/tests/corpus/python-verdicts.json` (`spec/06-validation.md`
//! §7).
//!
//! # Why the comparison is canonical rather than byte-for-byte
//!
//! The two serialise the same content differently and always will:
//!
//! | | Python (`xmlschema`) | Rust (`hl7-2-from-er7-into-xml`) |
//! | --- | --- | --- |
//! | Declaration | none | `<?xml version="1.0" encoding="UTF-8"?>` |
//! | Namespace | `ns0:` prefix on every element | default `xmlns=` |
//! | Whitespace | none | indented, one element per line |
//!
//! None of that changes what the document says, and neither form is more
//! correct. So the comparison reduces both to a sequence of
//! (depth, local name, leaf text) in the v2.xml namespace. Only layout
//! between elements is discarded. Spaces in a leaf are data.
//!
//! It is recorded as a deviation nonetheless
//! (`spec/06-validation.md` §8.4), because a consumer that string-matches
//! on `<ns0:PID.3>` in the stored column would stop finding it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hl7_server::config::Config;
use hl7_server::pipeline::{Mint, Pipeline};
use ihb_bus::fake::{FakeBus, FakeSender};

/// The egress queue.
const EGRESS: &str = "egress";

/// The message-store queue.
const STORE: &str = "messagestore";

/// The Python's captured behaviour (`spec/06-validation.md` §7).
///
/// Read from `ihb-validation`'s corpus rather than copied, so there is one
/// capture of the Python in the workspace and not two that can disagree.
const CORPUS: &str = include_str!("../../ihb-validation/tests/corpus/python-verdicts.json");

/// Fixed values, so the whole store event can be asserted on.
struct FixedMint;

impl Mint for FixedMint {
    fn correlation_id(&self) -> String {
        "fixed-correlation-id".to_string()
    }
    fn received_at(&self) -> String {
        "2026-08-21T09:15:00+00:00".to_string()
    }
    fn ack_timestamp(&self) -> String {
        "20260821091500".to_string()
    }
}

/// One flow's deployment, as `spec/01-architecture.md` §2.2 configures it.
struct Deployment {
    /// The sample file's name, which is also its corpus key prefix.
    sample: &'static str,
    /// `HL7_VALIDATION_FLOW`.
    flow: &'static str,
    /// `HL7_VERSION`.
    version: &'static str,
    /// `SENDING_APP`, empty where the flow does not restrict it.
    sending_app: &'static str,
    /// The corpus's flow name, where it differs from `flow`.
    ///
    /// `mpi-outbound-pharmacy.sample.hl7` has no `mpi` schema group to be
    /// captured against — `spec/01-architecture.md` §2.2.1 says the `mpi`
    /// flow suppresses flow-schema validation entirely — so the Python
    /// capture ran it through `mosaiq`. `None` means there is no comparable
    /// Python XML and only the forwarded bytes are checked.
    corpus_flow: Option<&'static str>,
}

/// Every flow this server is deployed as.
const DEPLOYMENTS: &[Deployment] = &[
    Deployment {
        sample: "phw-to-mpi.sample.hl7",
        flow: "phw",
        version: "2.5",
        sending_app: "252",
        corpus_flow: Some("phw"),
    },
    Deployment {
        sample: "paris-to-mpi.sample.hl7",
        flow: "paris",
        version: "2.5.1",
        sending_app: "169",
        corpus_flow: Some("paris"),
    },
    Deployment {
        sample: "chemocare-to-mpi.sample.hl7",
        flow: "chemo",
        version: "2.4",
        sending_app: "245,212,192,224",
        corpus_flow: Some("chemo"),
    },
    Deployment {
        sample: "pims-to-mpi.sample.hl7",
        flow: "pims",
        version: "2.3.1",
        // Per-site, so the allow-list is not set for this flow.
        sending_app: "",
        corpus_flow: Some("pims"),
    },
    Deployment {
        sample: "mosaiq-to-mpi.sample.hl7",
        flow: "mosaiq",
        version: "2.5",
        sending_app: "285",
        corpus_flow: Some("mosaiq"),
    },
    Deployment {
        sample: "mpi-outbound-pharmacy.sample.hl7",
        flow: "mpi",
        version: "2.5",
        sending_app: "100",
        corpus_flow: None,
    },
];

/// The sample messages, as the wire carries them.
///
/// `include_str!` needs a literal, so they are listed rather than read from
/// the directory — which also means adding a sample without adding it here
/// is visible rather than silent.
fn sample(name: &str) -> String {
    let raw = match name {
        "phw-to-mpi.sample.hl7" => {
            include_str!("../../../local/sample_messages/phw-to-mpi.sample.hl7")
        }
        "paris-to-mpi.sample.hl7" => {
            include_str!("../../../local/sample_messages/paris-to-mpi.sample.hl7")
        }
        "chemocare-to-mpi.sample.hl7" => {
            include_str!("../../../local/sample_messages/chemocare-to-mpi.sample.hl7")
        }
        "pims-to-mpi.sample.hl7" => {
            include_str!("../../../local/sample_messages/pims-to-mpi.sample.hl7")
        }
        "mosaiq-to-mpi.sample.hl7" => {
            include_str!("../../../local/sample_messages/mosaiq-to-mpi.sample.hl7")
        }
        "mpi-outbound-pharmacy.sample.hl7" => {
            include_str!("../../../local/sample_messages/mpi-outbound-pharmacy.sample.hl7")
        }
        other => panic!("no sample named {other}"),
    };
    // The files on disk use `\n`; the wire uses `\r` (`spec/index.md` §0.6).
    raw.trim_end().replace("\r\n", "\n").replace('\n', "\r")
}

/// Run one sample through the whole pipeline.
async fn run(deployment: &Deployment) -> (FakeBus, String, String) {
    let mut pairs: Vec<(String, String)> = [
        ("WORKFLOW_ID", "golden"),
        ("MICROSERVICE_ID", "hl7-server-golden"),
        ("HEALTH_BOARD", "GOLD"),
        ("PEER_SERVICE", "MPI"),
        ("EGRESS_QUEUE_NAME", EGRESS),
        ("EGRESS_SESSION_ID", "golden-session"),
        ("MESSAGE_STORE_QUEUE_NAME", STORE),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    pairs.push(("HL7_VALIDATION_FLOW".into(), deployment.flow.into()));
    pairs.push(("HL7_VERSION".into(), deployment.version.into()));
    if !deployment.sending_app.is_empty() {
        pairs.push(("SENDING_APP".into(), deployment.sending_app.into()));
    }

    let config = Config::from_pairs(pairs).expect("the deployment configuration is complete");
    let bus = FakeBus::new();
    let pipeline: Pipeline<FakeSender, FakeSender, FixedMint> = Pipeline::with_mint(
        config,
        bus.sender(EGRESS),
        Some(bus.sender(STORE)),
        FixedMint,
    );

    let message = sample(deployment.sample);
    let ack = pipeline
        .handle(&message)
        .await
        .unwrap_or_else(|error| panic!("{} should be accepted: {error}", deployment.sample));

    (bus, message, ack)
}

/// Reduce a v2.xml document to the information it carries.
///
/// Use an XML reader so character references compare as text and a
/// misplaced closing tag cannot disappear from the comparison.
fn canonical(xml: &str) -> Vec<(usize, String, String)> {
    let document = roxmltree::Document::parse(xml).expect("well-formed audit XML");
    document
        .descendants()
        .filter(roxmltree::Node::is_element)
        .map(|element| {
            let tag = element.tag_name();
            assert_eq!(tag.namespace(), Some("urn:hl7-org:v2xml"));
            let mut text: String = element
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|node| node.text())
                .collect();
            if element.children().any(|child| child.is_element()) {
                assert!(text.trim().is_empty(), "mixed content");
                text.clear();
            }
            (element.ancestors().count(), tag.name().to_owned(), text)
        })
        .collect()
}

/// The Python's XML for one corpus case.
fn python_xml(sample: &str, flow: &str) -> String {
    let corpus: serde_json::Value = serde_json::from_str(CORPUS).expect("the corpus parses");
    corpus[format!("{sample}|{flow}|as-is")]["xml"]
        .as_str()
        .unwrap_or_else(|| panic!("no Python capture for {sample}|{flow}|as-is"))
        .to_string()
}

/// The store event a run produced.
fn store_event(bus: &FakeBus) -> ihb_bus::store::StoreEvent {
    let stored = bus.all_sent(STORE);
    assert_eq!(stored.len(), 1, "exactly one store event");
    ihb_bus::store::StoreEvent::from_json(std::str::from_utf8(&stored[0].body).unwrap())
        .expect("the store event is the JSON the store service reads")
}

/// A known text difference by document position, element name and exact
/// Rust and Python values. Diagnostics report only the position.
type Difference = (usize, &'static str, &'static str, &'static str);

/// Inferred structure in the rendering (`§8.4.1`).
const CHEMO: &[Difference] = &[(26, "MSG.3", "ADT_A05", "")];

/// Commit 9df2515 changed the local sample after the capture (`§8.4.3`).
const LOCAL_PIMS: &[Difference] = &[(58, "CX.2", "1", "06")];

/// Compare all names, nesting and text in document order. A stale
/// exception fails just as an unexpected difference does.
fn compare(case: &str, rust: &str, python: &str, expected: &[Difference]) {
    let rust = canonical(rust);
    let python = canonical(python);
    assert_eq!(rust.len(), python.len(), "{case} element count");
    let mut differences = expected.iter();
    for (index, (r, p)) in rust.iter().zip(&python).enumerate() {
        assert!(
            r.0 == p.0 && r.1 == p.1,
            "{case} structure at element {index}"
        );
        if r.2 != p.2 {
            assert!(
                differences.next() == Some(&(index, r.1.as_str(), r.2.as_str(), p.2.as_str())),
                "{case} unexpected text difference at element {index}"
            );
        }
    }
    assert!(differences.next().is_none(), "{case} stale exception");
}

#[tokio::test]
async fn every_sample_is_forwarded_byte_for_byte() {
    // spec/07-hl7-server.md §9.8, and the claim that matters most: this
    // server validates and forwards, it does not transform. Whatever MPI
    // eventually receives is what the source system sent.
    for deployment in DEPLOYMENTS {
        let (bus, message, ack) = run(deployment).await;

        let sent = bus.all_sent(EGRESS);
        assert_eq!(sent.len(), 1, "{}", deployment.sample);
        assert_eq!(
            String::from_utf8_lossy(&sent[0].body),
            message,
            "{} must be forwarded unchanged",
            deployment.sample
        );

        // And it was acknowledged, which §5.3 says may only happen after
        // the forward succeeded.
        assert!(ack.contains("MSA|AA|"), "{}: {ack}", deployment.sample);
    }
}

#[tokio::test]
async fn the_message_id_is_the_control_id_for_every_flow() {
    // spec/07-hl7-server.md §6.3. Per flow rather than once, because the
    // control id is read from `MSH-10` and the samples differ in how much
    // of the header they populate.
    for deployment in DEPLOYMENTS {
        let (bus, message, _) = run(deployment).await;

        let expected = message
            .split('\r')
            .next()
            .and_then(|msh| msh.split('|').nth(9))
            .expect("every sample has an MSH-10");

        assert_eq!(
            bus.all_sent(EGRESS)[0].message_id.as_deref(),
            Some(expected),
            "{}",
            deployment.sample
        );
    }
}

#[tokio::test]
async fn the_stored_xml_carries_what_the_pythons_did() {
    // spec/07-hl7-server.md §9.8 and spec/06-validation.md §8.4.
    //
    // The local PIMS sample differs from the input in the capture.
    // The separate comparison below uses the original inputs throughout.
    for deployment in DEPLOYMENTS {
        let Some(corpus_flow) = deployment.corpus_flow else {
            continue;
        };

        let (bus, _, _) = run(deployment).await;
        let event = store_event(&bus);
        let ours = event
            .xml_payload
            .unwrap_or_else(|| panic!("{} should produce an XmlPayload", deployment.sample));

        let theirs = python_xml(deployment.sample, corpus_flow);
        let expected = match deployment.flow {
            "chemo" => CHEMO,
            "pims" => LOCAL_PIMS,
            _ => &[],
        };
        compare(deployment.sample, &ours, &theirs, expected);
    }
}

#[test]
fn render_the_original_inputs_against_the_original_python_xml() {
    // spec/06-validation.md §8.4.1–§8.4.3. Includes the original PIMS
    // status and the outbound sample under its capture schema (mosaiq).
    let corpus: serde_json::Value = serde_json::from_str(CORPUS).unwrap();
    let mut checked = 0;
    let mut inferred = 0;
    for (key, case) in corpus.as_object().unwrap() {
        let Some(xml) = case["xml"].as_str() else {
            continue;
        };
        let flow = case["flow"].as_str().unwrap();
        let result = ihb_validation::validate_and_convert(
            case["er7"].as_str().unwrap(),
            flow.parse().unwrap(),
            None,
        )
        .unwrap();
        let expected = if flow == "chemo" {
            inferred += 1;
            CHEMO
        } else {
            &[]
        };
        compare(key, &result.xml, xml, expected);
        checked += 1;
    }
    assert_eq!((checked, inferred), (24, 4));
}

#[tokio::test]
async fn the_mpi_flow_stores_xml_without_schema_validation() {
    // spec/01-architecture.md §2.2.1 — the `mpi` flow suppresses
    // flow-schema validation, so its XmlPayload comes from the
    // schema-unaware conversion of spec/07 §3.5. There is no Python XSD
    // capture to compare against, which is why `corpus_flow` is `None`;
    // what can be asserted is that an XmlPayload is still produced, because
    // §3.5's failure is non-fatal and could silently yield none.
    let deployment = DEPLOYMENTS
        .iter()
        .find(|d| d.flow == "mpi")
        .expect("the mpi flow is deployed");

    let (bus, _, _) = run(deployment).await;
    let event = store_event(&bus);

    let xml = event
        .xml_payload
        .expect("§3.5 should still produce an XmlPayload for the mpi flow");
    assert!(xml.contains("urn:hl7-org:v2xml"), "{xml}");

    // And the routing properties of §6.2 are on the forwarded message.
    let properties = &bus.all_sent(EGRESS)[0].properties;
    assert_eq!(properties["MessageType"], "A31");
    assert!(
        properties.contains_key("UpdateSources"),
        "the mpi flow adds all five routing properties"
    );
}

#[tokio::test]
async fn every_store_event_names_its_component_and_session() {
    // spec/12-message-store.md, via spec/07 §5 step 10. Replay restores a
    // message onto the session named here, so a wrong value sends a
    // replayed message down the wrong flow.
    for deployment in DEPLOYMENTS {
        let (bus, message, _) = run(deployment).await;
        let event = store_event(&bus);

        assert_eq!(event.raw_payload, message, "{}", deployment.sample);
        assert_eq!(event.correlation_id, "fixed-correlation-id");
        assert_eq!(event.processing_component, "hl7-server-golden");
        assert_eq!(event.target_system.as_deref(), Some("MPI"));
        assert_eq!(event.session_id, "golden-session", "{}", deployment.sample);
        assert_eq!(
            event.message_received_at, "2026-08-21T09:15:00+00:00",
            "{}",
            deployment.sample
        );
    }
}

#[test]
fn the_canonical_form_ignores_only_what_it_should() {
    // The comparison above is only as trustworthy as this function. Two
    // documents that differ in every way the two implementations actually
    // differ must compare equal; two that differ in content must not.
    let python = r#"<ns0:ADT_A05 xmlns:ns0="urn:hl7-org:v2xml"><ns0:MSH><ns0:MSH.1>|</ns0:MSH.1></ns0:MSH></ns0:ADT_A05>"#;
    let rust = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                <ADT_A05 xmlns=\"urn:hl7-org:v2xml\">\n  <MSH>\n    <MSH.1>|</MSH.1>\n  </MSH>\n</ADT_A05>";

    assert_eq!(
        canonical(python),
        canonical(rust),
        "prefix, declaration and indentation"
    );

    let different = rust.replace("<MSH.1>|</MSH.1>", "<MSH.1>^</MSH.1>");
    assert_ne!(canonical(python), canonical(&different), "but not the text");

    let padded = rust.replace(">|<", "> | <");
    assert_ne!(canonical(python), canonical(&padded));
    let encoded = rust.replace(">|<", ">&#124;<");
    assert_eq!(canonical(python), canonical(&encoded));
    let moved = rust.replace("<MSH>", "<MSH/>").replace("</MSH>", "");
    assert_ne!(canonical(python), canonical(&moved));

    let renamed = rust.replace("MSH.1", "MSH.2");
    assert_ne!(canonical(python), canonical(&renamed), "and not the names");
}
