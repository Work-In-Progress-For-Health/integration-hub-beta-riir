//! Checking messages: `spec/ultra7-test-message-sender.md` `§11`.
//!
//! The upstream cases (`tests/test_validation.py`, `#489`) without its window,
//! and the ones that hold the tool to the Hub's own code.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use ihb_validation::Flow;
use ultra7::model::{Endpoint, EndpointKind, Message, MessageFormat, Project};
use ultra7::storage::ProjectStore;
use ultra7::validate::{
    Profile, Report, Severity, WPAS_EVENT_CODES, intended_format, profile_for, validate,
};

/// A file under `local/`.
fn local(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../local")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn check(content: &str, profile: Profile) -> Report {
    validate(content, intended_format(content), profile, None)
}

fn codes(report: &Report) -> Vec<&'static str> {
    report.issues.iter().map(|issue| issue.code).collect()
}

/// Assert that every one of `expected` was found.
#[track_caller]
fn assert_found(report: &Report, expected: &[&str]) {
    let found = codes(report);
    for code in expected {
        assert!(found.contains(code), "no {code} in\n{}", report.render("m"));
    }
}

fn mllp(port: u16) -> Endpoint {
    Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        ..Endpoint::default()
    }
}

fn rest(url: &str) -> Endpoint {
    Endpoint {
        kind: EndpointKind::Rest,
        url: url.into(),
        ..Endpoint::default()
    }
}

/// `§11.2.1`: the port of each local MLLP server gives the schema that server
/// is configured with, read from its own env file.
#[test]
fn an_mllp_port_gives_the_schema_its_server_uses() {
    let mut seen = 0;
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../local")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if !name.ends_with("-hl7-server.env") {
            continue;
        }
        let text = local(&name);
        let value = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .map(|value| value.trim_matches('"').to_owned())
        };
        let port: u16 = value("PORT").unwrap().parse().unwrap();
        let flow = value("HL7_VALIDATION_FLOW").and_then(|flow| Profile::from_name(&flow));
        // `mpi` has field rules and no schema, and the LIMS server is not MLLP.
        let expected = flow.unwrap_or(Profile::Auto);
        assert_eq!(profile_for(&mllp(port)), expected, "{name}");
        seen += 1;
    }
    assert!(seen > 6, "only {seen} servers");
}

#[test]
fn a_url_gives_its_profile() {
    for (url, profile) in [
        ("http://127.0.0.1:8084/ingest", Profile::Proms),
        ("http://127.0.0.1:8085/hl7MessageReceiver", Profile::Risp),
        (
            "http://127.0.0.1:8086/fhir/r4/$process-message",
            Profile::Fhir,
        ),
        ("http://localhost:abc/ingest", Profile::Auto),
        ("", Profile::Auto),
    ] {
        assert_eq!(profile_for(&rest(url)), profile, "{url}");
    }
}

/// `§11.4`: what the Hub accepts has no errors here. Every sample, checked as
/// the flow it is a sample of.
#[test]
fn the_sample_messages_are_valid_for_their_flows() {
    for (file, profile) in [
        ("phw-to-mpi.sample.hl7", Profile::Flow(Flow::Phw)),
        ("pms-to-mpi.sample.hl7", Profile::Flow(Flow::Phw)),
        ("cav-pms-to-wcrs.sample.hl7", Profile::Flow(Flow::Phw)),
        ("cav-pms-to-wrrs.sample.hl7", Profile::Flow(Flow::Phw)),
        ("cav-pms-to-trrr.sample.hl7", Profile::Flow(Flow::Phw)),
        ("paris-to-mpi.sample.hl7", Profile::Flow(Flow::Paris)),
        ("chemocare-to-mpi.sample.hl7", Profile::Flow(Flow::Chemo)),
        ("pims-to-mpi.sample.hl7", Profile::Flow(Flow::Pims)),
        ("mosaiq-to-mpi.sample.hl7", Profile::Flow(Flow::Mosaiq)),
        ("mpi-outbound-pharmacy.sample.hl7", Profile::Auto),
        ("lims-to-mpi.sample.xml", Profile::Auto),
        ("wpas-to-proms.sample.xml", Profile::Proms),
    ] {
        let report = check(&local(&format!("sample_messages/{file}")), profile);
        assert!(report.is_valid(), "{}", report.render(file));
    }
}

#[test]
fn hl7_faults_are_found_with_their_lines() {
    let report = check("PID|1||9990000018", Profile::Auto);
    assert_eq!(codes(&report), ["HL7-MSH-MISSING"]);

    let report = check(
        "MSH|^~\\&|PHW|SITE|MPI|DHCW|BADDATE||ADT^A40||P|\n\
         PID|1||9434765910^^^NHS^NH||TEST^CARYS||19850614|F\n\
         BADSEG|1|foo",
        Profile::Auto,
    );
    assert_found(
        &report,
        &[
            "HL7-MSH7-FORMAT",
            "HL7-MSH10-EMPTY",
            "HL7-MSH12-EMPTY",
            "NHS-MOD11",
            "HL7-SEG-MISSING",
            "HL7-SEG-ID",
        ],
    );
    let line = |code| report.issues.iter().find(|i| i.code == code).unwrap().line;
    assert_eq!(line("NHS-MOD11"), Some(2));
    assert_eq!(line("HL7-SEG-ID"), Some(3));
}

/// `§11.5`: a finding does not repeat what is in the message.
#[test]
fn a_report_quotes_no_patient_data() {
    let hl7 = "MSH|^~\\&|PHW|SITE|MPI|DHCW|20260101||ADT^A31^ADT_A05|1|P|2.5\r\
               PID|1||9434765910^^^NHS^NH||SURNAMEX^FORENAMEX||1985-06-14|F\r\
               12 SECRETROAD|x";
    let xml = "<PromsEventRequest><eventCode>BOGUSX</eventCode><nhsNumber>9434765910</nhsNumber>\
               <dateOfBirth>14 June 1985</dateOfBirth></PromsEventRequest>";
    let json = r#"{"resourceType":"Patient","birthDate":"14 June 1985",
        "identifier":[{"system":"https://fhir.nhs.uk/Id/nhs-number","value":"9434765910"}]}"#;
    for (content, profile) in [
        (hl7, Profile::Flow(Flow::Phw)),
        (hl7, Profile::Standard),
        (hl7, Profile::Risp),
        (xml, Profile::Proms),
        (json, Profile::Fhir),
    ] {
        let text = check(content, profile).render("m");
        assert!(text.contains("NHS-MOD11"), "{text}");
        for secret in [
            "943476",
            "SURNAMEX",
            "FORENAMEX",
            "1985",
            "SECRETROAD",
            "BOGUSX",
        ] {
            assert!(!text.contains(secret), "{secret} in\n{text}");
        }
    }
}

/// `§11.4.2`: a flow profile gives the server's own answer, and a structure
/// the flow has no schema for is an error, because the server refuses it.
#[test]
fn a_flow_profile_applies_the_flows_schema() {
    let good = local("sample_messages/phw-to-mpi.sample.hl7");
    let without_pid: String = good
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .filter(|line| !line.starts_with("PID"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_found(
        &check(&without_pid, Profile::Flow(Flow::Phw)),
        &["HL7-SCHEMA"],
    );

    let other = good.replace("ADT^A31^ADT_A05", "ORU^R01^ORU_R01");
    let report = check(&other, Profile::Flow(Flow::Phw));
    assert_found(&report, &["HL7-SCHEMA"]);
    assert!(!report.is_valid());

    let old = good.replace("|P|2.5|", "|P|2.3.1|");
    assert_found(&check(&old, Profile::Standard), &["HL7-STANDARD"]);
}

fn risp(sender: &str, kind: &str, version: &str, body: &str) -> String {
    format!("MSH|^~\\&|{sender}|7A3|MPI|DHCW|20260115093000||{kind}|000001|P|{version}\r{body}")
}

const PERSON: &str = "PID|1||9990000018^^^NHS^NH||TEST^CARYS||19850614|F";

/// `§11.4.2`: the RISP rules here are a copy. This holds them to the rules
/// `hl7-rest-server` applies.
#[test]
fn the_risp_rules_are_the_servers() {
    let merge = format!("EVN|A40\r{PERSON}\rMRG|1^^^NHS^NH");
    for sender in ["349", "350", "358", "359", "328", "", "+355"] {
        for kind in [
            "ADT^A28^ADT_A05",
            "ADT^A40",
            "ADT^A01",
            "ORU^R01",
            "OMG^O19^OMG_O19",
            "^A31",
        ] {
            for version in ["2.5.1", "2.5"] {
                let er7 = risp(sender, kind, version, &merge);
                let message = ihb_validation::parse(&er7).unwrap();
                let server = hl7_rest_server::rules::check_risp(&message).is_ok();
                let here = !codes(&check(&er7, Profile::Risp))
                    .iter()
                    .any(|code| code.starts_with("RISP-"));
                assert_eq!(here, server, "{sender:?} {kind} {version}");
            }
        }
    }
}

#[test]
fn a_risp_result_is_matched_to_its_schema() {
    let body = format!("{PERSON}\rPV1|1|O\rOBR|1||RAD1|CHEST\rOBX|1|TX|IMP||Text||||||F");
    let good = risp("350", "ORU^R01^ORU_R01", "2.5.1", &body);
    let report = check(&good, Profile::Risp);
    assert!(report.is_valid(), "{}", report.render("good"));

    let bad = format!("{good}\rZZZ|UNEXPECTED");
    assert_found(&check(&bad, Profile::Risp), &["HL7-SCHEMA"]);
}

#[test]
fn a_risp_envelope_is_opened() {
    let er7 = risp(
        "349",
        "ADT^A28^ADT_A05",
        "2.5.1",
        &format!("EVN|A28\r{PERSON}"),
    );
    let envelope = |text: &str| {
        serde_json::to_string_pretty(&serde_json::json!({ "messageContent": text })).unwrap()
    };
    let report = check(&envelope(&er7), Profile::Risp);
    assert!(report.is_valid(), "{}", report.render("good"));
    assert_eq!(report.kind, "JSON with HL7 ADT^A28");

    let report = check(&envelope(&er7.replace("|349|", "|328|")), Profile::Auto);
    assert_found(&report, &["RISP-MSH3"]);
    assert_eq!(report.issues[0].line, Some(2), "the line that carries it");

    for bad in [
        "{}",
        r#"{"messageContent": 123}"#,
        r#"{"messageContent": "  "}"#,
    ] {
        assert!(!check(bad, Profile::Risp).is_valid(), "{bad}");
    }
}

const HEADER: &str = r#"{"fullUrl":"urn:uuid:h","resource":{"resourceType":"MessageHeader",
    "eventCoding":{"code":"REFERRAL"},"source":{"endpoint":"urn:x"}}}"#;

#[test]
fn a_fhir_bundle_is_checked_as_json() {
    let good = format!(
        r#"{{"resourceType":"Bundle","type":"message","entry":[{HEADER},
        {{"fullUrl":"urn:uuid:p","resource":{{"resourceType":"Patient","name":[{{"text":"x"}}],
          "birthDate":"1985-01-15"}}}},
        {{"fullUrl":"urn:uuid:s","resource":{{"resourceType":"ServiceRequest","status":"active",
          "intent":"order","subject":{{"reference":"urn:uuid:p"}}}}}}]}}"#
    );
    let report = check(&good, Profile::Auto);
    assert_eq!(
        (report.kind.as_str(), codes(&report)),
        ("FHIR Bundle", vec![])
    );

    let bad = good
        .replace(&format!("{HEADER},"), "")
        .replace("1985-01-15", "15-01-1985")
        .replace(r#""intent":"order","#, "")
        .replace(
            r#""reference":"urn:uuid:p""#,
            r#""reference":"urn:uuid:nobody""#,
        );
    let report = check(&bad, Profile::Auto);
    assert_found(
        &report,
        &[
            "FHIR-MESSAGE-FIRST",
            "FHIR-DATE-FORMAT",
            "FHIR-REQUIRED",
            "FHIR-REF-UNRESOLVED",
        ],
    );
    assert!(report.issues.iter().all(|issue| issue.line.is_some()));
}

#[test]
fn a_request_or_response_entry_needs_no_resource() {
    for good in [
        r#"{"resourceType":"Bundle","type":"transaction","entry":[{"request":{"method":"DELETE","url":"Patient/1"}}]}"#,
        r#"{"resourceType":"Bundle","type":"transaction-response","entry":[{"response":{"status":"204"}}]}"#,
    ] {
        assert!(check(good, Profile::Fhir).is_valid(), "{good}");
    }
    let post =
        r#"{"resourceType":"Bundle","type":"transaction","entry":[{"request":{"method":"POST"}}]}"#;
    assert_found(&check(post, Profile::Fhir), &["FHIR-ENTRY-RESOURCE"]);
}

#[test]
fn a_fhir_bundle_is_checked_as_xml() {
    let ns = r#"xmlns="http://hl7.org/fhir""#;
    let empty = format!(r#"<Bundle {ns}><type value="message"/></Bundle>"#);
    assert_eq!(codes(&check(&empty, Profile::Fhir)), ["FHIR-BUNDLE-EMPTY"]);

    let no_resource = format!(r#"<Bundle {ns}><type value="message"/><entry/></Bundle>"#);
    assert_found(
        &check(&no_resource, Profile::Fhir),
        &["FHIR-ENTRY-RESOURCE", "FHIR-MESSAGE-FIRST"],
    );
    assert_eq!(
        check(&format!("<MessageHeader {ns}/>"), Profile::Fhir).errors(),
        2
    );
    assert_eq!(
        check(&format!("<ServiceRequest {ns}/>"), Profile::Fhir).errors(),
        3
    );

    let bad = r#"<Bundle><type value="message"/><entry>
        <fullUrl value="urn:uuid:p"/><resource><Patient>
        <identifier><system value="https://fhir.nhs.uk/Id/nhs-number"/><value value="9434765910"/></identifier>
        <birthDate value="bad-date"/>
        <generalPractitioner><reference value="urn:uuid:nobody"/></generalPractitioner>
        </Patient></resource></entry></Bundle>"#;
    let report = check(bad, Profile::Auto);
    assert_found(
        &report,
        &[
            "FHIR-XML-NS",
            "FHIR-MESSAGE-FIRST",
            "NHS-MOD11",
            "FHIR-DATE-FORMAT",
            "FHIR-REF-UNRESOLVED",
        ],
    );
    let nhs = report
        .issues
        .iter()
        .find(|i| i.code == "NHS-MOD11")
        .unwrap();
    assert_eq!(nhs.line, Some(3));
}

/// `§11.4.4`: the event codes are the transformer's.
#[test]
fn the_wpas_event_codes_are_the_transformers() {
    use xml_fhir_proms_transformer::message_type::{LEGACY_ALIASES, MESSAGE_TYPES};
    let mut theirs: Vec<&str> = MESSAGE_TYPES
        .iter()
        .map(|kind| kind.code)
        .chain(LEGACY_ALIASES.iter().map(|(alias, _)| *alias))
        .collect();
    let mut ours = WPAS_EVENT_CODES.to_vec();
    theirs.sort_unstable();
    ours.sort_unstable();
    assert_eq!(ours, theirs);
}

#[test]
fn a_wpas_request_is_checked() {
    let good = "<PromsEventRequest><eventCode>REFERRAL</eventCode><UNIT_NUMBER>U1</UNIT_NUMBER>\
                <SURNAME>TEST</SURNAME><FORENAME>CARYS</FORENAME></PromsEventRequest>";
    let report = check(good, Profile::Auto);
    assert_eq!(
        (report.kind.as_str(), codes(&report)),
        ("WPAS REFERRAL", vec![])
    );

    let bad = "<PromsEventRequest><eventCode>BOGUS</eventCode>\n<nhsNumber>9434765910</nhsNumber>\
               <dateOfBirth>not-a-date</dateOfBirth></PromsEventRequest>";
    let report = check(bad, Profile::Proms);
    assert_found(
        &report,
        &[
            "PROMS-EVENT-UNKNOWN",
            "NHS-MOD11",
            "PROMS-DATE-FORMAT",
            "PROMS-NAME-MISSING",
        ],
    );
    assert_found(
        &check("<PromsEventRequest/>", Profile::Proms),
        &["PROMS-EVENT-MISSING", "PROMS-ID-MISSING"],
    );
}

#[test]
fn soap_is_opened_and_its_message_checked() {
    let soap = |body: &str| {
        format!(
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">{body}</s:Envelope>"#
        )
    };
    assert_found(
        &check(&soap("<s:Header/>"), Profile::Auto),
        &["SOAP-BODY-MISSING"],
    );

    let er7 =
        "<s:Body><Payload>MSH|^~\\&amp;|A|B|C|D|2026||ADT^A40|1|P|2.5\nPID|1||1</Payload></s:Body>";
    let report = check(&soap(er7), Profile::Auto);
    assert_eq!(report.kind, "SOAP with HL7 ADT^A40");
    assert_found(&report, &["HL7-SEG-MISSING"]);

    let none = check(&soap("<s:Body><a>x</a></s:Body>"), Profile::Flow(Flow::Phw));
    assert_found(&none, &["HL7-NOT-FOUND"]);
}

#[test]
fn text_that_does_not_parse_is_reported_as_what_it_was_meant_to_be() {
    let report = check("{\n\"broken\": ", Profile::Auto);
    assert_eq!(
        (codes(&report), report.issues[0].line),
        (vec!["JSON-SYNTAX"], Some(2))
    );
    assert_eq!(codes(&check("<a>\n<b></a>", Profile::Auto)), ["XML-SYNTAX"]);
    let dtd = "<!DOCTYPE a [<!ENTITY x \"y\">]><a>&x;</a>";
    assert_eq!(codes(&check(dtd, Profile::Auto)), ["XML-UNSAFE"]);
    assert_eq!(codes(&check("  \n", Profile::Auto)), ["EMPTY"]);
    assert!(check(r#"{"ok": true}"#, Profile::Auto).is_valid());
}

/// `§11.2`: a profile that cannot apply is an error, not a pass.
#[test]
fn a_profile_that_does_not_suit_the_message_is_refused() {
    let hl7 = local("sample_messages/phw-to-mpi.sample.hl7");
    assert_eq!(codes(&check(&hl7, Profile::Fhir)), ["PROFILE-FORMAT"]);
    assert_eq!(codes(&check(&hl7, Profile::Proms)), ["PROFILE-FORMAT"]);
    assert!(!check(r#"{"a": 1}"#, Profile::Flow(Flow::Phw)).is_valid());
    // What an endpoint suggests is only a suggestion.
    let endpoint = rest("http://h:8086/fhir");
    let report = validate(&hl7, MessageFormat::Hl7, Profile::Auto, Some(&endpoint));
    assert_eq!(report.profile, Profile::Auto);
}

/// Run the binary.
fn ultra7(dir: &std::path::Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ultra7"))
        .arg("--dir")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.code().unwrap(),
        String::from_utf8(text).unwrap(),
    )
}

/// `§11.1`, `§11.6`: the commands, and that `--validate` sends nothing when a
/// message has an error.
#[test]
fn the_commands_gate_on_errors() {
    let dir = std::env::temp_dir().join(format!("ultra7-validate-{}", uuid::Uuid::new_v4()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut project = Project::new("mix");
    project.endpoint = mllp(listener.local_addr().unwrap().port());
    project.messages = vec![
        Message::new("good", MessageFormat::Json, r#"{"ok": true}"#),
        Message::new("bad", MessageFormat::Hl7, "PID|1"),
    ];
    ProjectStore::new(dir.clone()).save(&project).unwrap();

    let (code, text) = ultra7(&dir, &["validate", "--project", "mix"]);
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("good: valid") && text.contains("bad: INVALID"),
        "{text}"
    );

    let (code, text) = ultra7(&dir, &["send", "mix", "--validate"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("nothing was sent"), "{text}");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "no connection was made"
    );

    let sample = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../local/sample_messages/phw-to-mpi.sample.hl7"
    );
    let (code, text) = ultra7(&dir, &["validate", sample, "--profile", "phw"]);
    assert_eq!(code, 0, "{text}");
    for usage in [
        &["validate"][..],
        &["validate", sample, "--profile", "nope"],
        &["validate", sample, "--project", "mix"],
    ] {
        assert_eq!(ultra7(&dir, usage).0, 2, "{usage:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_warning_does_not_make_a_message_invalid() {
    let report = check("MSH|^~\\&|||||||ZZZ^Z01|1|P|2.5", Profile::Auto);
    assert!(report.is_valid() && report.warnings() > 0);
    assert!(
        report
            .issues
            .iter()
            .all(|i| i.severity == Severity::Warning)
    );
}
