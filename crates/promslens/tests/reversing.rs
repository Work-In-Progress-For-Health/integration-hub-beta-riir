//! `spec/promslens.md` `§2`, `§3` and `§5`, on messages made here.

use promslens::bundle::{self, BundleError};
use promslens::compare::{Reach, Settings, compare, effects, forward};
use promslens::reverse::{Reversed, reverse};
use serde_json::{Value, json};

/// A `PromsEventRequest` of these fields.
fn event(fields: &[(&str, &str)]) -> String {
    let fields: Vec<String> = fields
        .iter()
        .map(|(tag, value)| format!("<{tag}>{value}</{tag}>"))
        .collect();
    format!("<PromsEventRequest>{}</PromsEventRequest>", fields.concat())
}

/// The Bundle the transformer makes of these fields, reversed.
fn there_and_back(fields: &[(&str, &str)]) -> Reversed {
    reverse(&forward(&event(fields), &Settings::default()).unwrap())
}

/// A Bundle of these resources.
fn bundle_of(resources: &[Value]) -> Value {
    let entries: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
    json!({"resourceType": "Bundle", "type": "message", "entry": entries})
}

#[test]
fn an_event_after_the_referral_keeps_its_pathway() {
    // §3.4: upstream's tool does not read `basedOn`, and loses it.
    for code in ["SURGERY", "INPATIENT", "TOCOMEIN", "DISCHARGE", "CANCELLED"] {
        let back = there_and_back(&[
            ("system_id", "149"),
            ("eventCode", code),
            ("pathway", "TEST-PATHWAY"),
            ("activityNotekey", "TEST-NOTE"),
            ("appointmentDate", "2026-07-01"),
            ("appointmentTime", "10:30"),
        ]);
        assert_eq!(back.fields["pathway"], "TEST-PATHWAY", "{code}");
        assert_eq!(back.fields["eventCode"], code);
        assert_eq!(back.fields["system_id"], "149");
    }
}

#[test]
fn a_summer_appointment_keeps_its_clock_time() {
    let fields = [
        ("eventCode", "CANCELLED"),
        ("activityNotekey", "TEST-NOTE"),
        ("appointmentDate", "2026-07-01"),
        ("appointmentTime", "10:30:15"),
    ];
    let back = there_and_back(&fields);
    assert_eq!(back.fields["appointmentDate"], "2026-07-01");
    assert_eq!(back.fields["appointmentTime"], "10:30:15");
}

#[test]
fn a_code_no_event_makes_is_left_out_and_not_invented() {
    // §3.3: upstream answers <eventCode>APPOINTMENT</eventCode>.
    for clinical in [
        json!({"resourceType": "Appointment", "status": "booked"}),
        json!({"resourceType": "Encounter", "status": "finished", "class": {"code": "AMB"}}),
        json!({"resourceType": "Patient"}),
    ] {
        for code in ["appointment", "encounter", "TESTCODE"] {
            let back = reverse(&bundle_of(&[
                json!({"resourceType": "MessageHeader", "eventCoding": {"code": code}}),
                clinical.clone(),
            ]));
            assert!(!back.fields.contains_key("eventCode"), "{code}");
            assert!(!back.notes.is_empty());
        }
    }
}

#[test]
fn a_board_is_known_by_its_name_when_the_endpoint_was_replaced() {
    // §3.3: WPAS_SOURCE_ENDPOINT_149 replaces the address that ends with the id.
    let settings = Settings {
        source: Some("https://source.example.nhs.wales/wpas".to_string()),
        destination: Some("https://promptly.example.nhs.wales/fhir".to_string()),
    };
    let xml = event(&[
        ("system_id", "149"),
        ("eventCode", "REFERRAL"),
        ("crn", "TEST1"),
    ]);
    let bundle = forward(&xml, &settings).unwrap();
    let back = reverse(&bundle);
    assert_eq!(back.fields["system_id"], "149");
    // §5.2: and neither address is a difference.
    assert!(compare(&bundle, &xml).unwrap().differences.is_empty());
}

#[test]
fn a_board_is_known_by_its_identifier_systems() {
    let back = reverse(&bundle_of(&[json!({
        "resourceType": "Patient",
        "identifier": [{"system": "https://fhir.sbuhb.nhs.wales/Id/pas-identifier", "value": "TEST1"}],
    })]));
    assert_eq!(back.fields["system_id"], "108");
    assert_eq!(back.fields["crn"], "TEST1");
}

#[test]
fn what_cannot_be_recovered_is_noted_without_quoting_it() {
    let back = there_and_back(&[
        ("system_id", "149"),
        ("eventCode", "REFERRAL"),
        ("patientFirstname", "TESTFIRST"),
        ("patientMiddlename", "TESTMIDDLE"),
        ("streetRoadName", "TESTSTREET"),
        ("DOD", "TESTDATE"),
    ]);
    assert_eq!(back.fields["patientFirstname"], "TESTFIRST");
    assert_eq!(back.fields["patientMiddlename"], "TESTMIDDLE");
    assert_eq!(back.fields["DOD"], "UNKNOWN");
    let notes = back.notes.join("\n");
    for tag in ["patientMiddlename", "streetRoadName", "DOD"] {
        assert!(notes.contains(tag), "{notes}");
    }
    assert!(!notes.contains("TEST"), "{notes}");
}

#[test]
fn the_xml_is_escaped() {
    let mut back = Reversed::default();
    back.fields
        .insert("patientSurname", "A & <B>\r".to_string());
    let xml = back.to_xml();
    let document = roxmltree::Document::parse(&xml).unwrap();
    let surname = document
        .descendants()
        .find(|n| n.has_tag_name("patientSurname"))
        .unwrap();
    assert_eq!(surname.text(), Some("A & <B>\r"));
}

#[test]
fn a_bundle_is_read_as_logs_and_viewers_give_it() {
    let plain = json!({"resourceType": "Bundle", "type": "message"});
    let text = plain.to_string();
    let quoted = serde_json::to_string(&text).unwrap();
    let escaped = quoted.trim_matches('"');
    for form in [
        text.as_str(),
        quoted.as_str(),
        escaped,
        &format!("\n {text} \n"),
    ] {
        assert_eq!(bundle::read(form).unwrap(), plain, "{form}");
    }
    assert_eq!(bundle::read("[]"), Err(BundleError::NotABundle));
    let error = bundle::read("{\"resourceType\": TESTVALUE").unwrap_err();
    assert!(matches!(error, BundleError::NotJson { line: 1, .. }));
    assert!(!error.to_string().contains("TESTVALUE"));
}

#[test]
fn a_difference_names_the_field_behind_it() {
    let fields = [
        ("system_id", "149"),
        ("eventCode", "REFERRAL"),
        ("nhsNumber", "9434765919"),
        ("crn", "TEST1"),
        ("home_phone", "01"),
        ("mobile_phone", "02"),
        ("referrer_code", "TESTGP"),
        ("clinicianName", "TESTCONSULTANT"),
    ];
    let bundle = forward(&event(&fields), &Settings::default()).unwrap();
    let but = |tag: &str, value: Option<&str>| {
        let changed: Vec<(&str, &str)> = fields
            .iter()
            .filter_map(|(t, v)| {
                if *t == tag {
                    value.map(|v| (*t, v))
                } else {
                    Some((*t, *v))
                }
            })
            .collect();
        compare(&bundle, &event(&changed)).unwrap().differences
    };

    // §5.3: the field, and not also the board, which the identifier needs too.
    for (tag, path) in [
        ("nhsNumber", "Patient.identifier[nhs-number].value"),
        ("crn", "Patient.identifier[pas-identifier].value"),
        ("mobile_phone", "Patient.telecom[phone/mobile].value"),
        ("clinicianName", "Practitioner.name[0].text"),
    ] {
        let found = but(tag, Some("9434765870"));
        assert_eq!(found.len(), 1, "{found:#?}");
        assert_eq!(
            (found[0].path.as_str(), found[0].tags.as_slice()),
            (path, [tag.to_string()].as_slice())
        );
    }

    // Missing from the XML: still named, from the Bundle's side.
    let found = but("home_phone", None);
    assert!(!found.is_empty());
    for difference in found {
        assert_eq!(difference.from_xml, None);
        assert_eq!(difference.tags, ["home_phone"]);
        assert!(difference.path.starts_with("Patient.telecom[phone/home]."));
    }
}

#[test]
fn a_missing_entry_does_not_disturb_the_others() {
    let with = event(&[
        ("system_id", "149"),
        ("eventCode", "REFERRAL"),
        ("referrer_name", "TESTGP"),
        ("clinicianName", "TESTCONSULTANT"),
    ]);
    let without = with.replace("<referrer_name>TESTGP</referrer_name>", "");
    let bundle = forward(&with, &Settings::default()).unwrap();
    let found = compare(&bundle, &without).unwrap().differences;
    for difference in &found {
        assert!(
            difference.path.contains("Practitioner(referrer)")
                || difference.path.starts_with("ServiceRequest.requester.")
                || difference.path == "Bundle.entry",
            "{difference:?}"
        );
    }
    assert!(!found.is_empty());
}

#[test]
fn a_reference_to_nothing_is_a_difference() {
    let xml = event(&[
        ("eventCode", "REFERRAL"),
        ("clinicianName", "TESTCONSULTANT"),
    ]);
    let mut bundle = forward(&xml, &Settings::default()).unwrap();
    let request = bundle["entry"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|e| e["resource"]["resourceType"] == "ServiceRequest")
        .unwrap();
    request["resource"]["subject"]["reference"] =
        json!("urn:uuid:00000000-0000-4000-8000-000000000000");
    let found = compare(&bundle, &xml).unwrap().differences;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].path, "ServiceRequest.subject.reference");
}

#[test]
fn a_field_the_message_cannot_do_without_is_still_traced() {
    // §4.2: without them there is no Bundle to look at.
    let xml = event(&[
        ("system_id", "149"),
        ("eventCode", "CANCELLED"),
        ("activityNotekey", "TEST-NOTE"),
        ("appointmentDate", "2001-02-03"),
        ("appointmentTime", "04:05"),
        ("CONFIRM_APPT", "Y"),
        ("madeUpField", "x"),
    ]);
    let found = effects(&xml, &Settings::default()).unwrap();
    let paths = |tag: &str| match &found.iter().find(|e| e.tag == tag).unwrap().reach {
        Reach::Paths(paths) => paths.iter().cloned().collect::<Vec<_>>(),
        Reach::Decides => vec!["decides".to_string()],
    };
    assert_eq!(paths("eventCode"), ["decides"]);
    assert_eq!(
        paths("activityNotekey"),
        ["Appointment.identifier[wpas-appointment].value"]
    );
    assert_eq!(
        paths("appointmentDate"),
        ["Appointment.end", "Appointment.start"]
    );
    assert_eq!(
        paths("appointmentTime"),
        ["Appointment.end", "Appointment.start"]
    );
    // spec/16 §6.6: an IG bundle does not consult it.
    assert!(paths("CONFIRM_APPT").is_empty());
    assert!(paths("madeUpField").is_empty());
}
