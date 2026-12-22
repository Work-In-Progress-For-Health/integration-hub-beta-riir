//! Every message this estate has a sample of still converts, both ways.
//!
//! Implements `spec/06-validation.md` §5.10: the check refuses what the
//! converter would guess about, and must refuse nothing else.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::Path;

use ihb_validation::convert::{er7_to_xml, er7_to_xml_for_flow, xml_to_er7};
use ihb_validation::{Flow, parse};
use serde_json::Value;

/// The captured Python behaviour, XML included.
const CORPUS: &str = include_str!("corpus/python-verdicts.json");

#[test]
fn every_sample_message_converts_to_xml_and_back() {
    let samples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/sample_messages");
    let mut converted = 0;
    for entry in std::fs::read_dir(samples).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "hl7") {
            continue;
        }
        let er7 = std::fs::read_to_string(&path)
            .unwrap()
            .trim_end()
            .replace("\r\n", "\n")
            .replace('\n', "\r");
        let xml = er7_to_xml(&er7).unwrap();
        let back = xml_to_er7(&xml).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let (before, after) = (parse(&er7).unwrap(), parse(&back).unwrap());
        assert_eq!(before.get("MSH-10"), after.get("MSH-10"));
        assert_eq!(before.get("PID-3.1"), after.get("PID-3.1"));
        converted += 1;
    }
    assert!(converted >= 6, "only {converted} samples were found");
}

#[test]
fn every_document_of_the_corpus_converts() {
    // Both the XML this workspace writes, shaped by the flow schema, and the
    // XML the Python wrote for the same message.
    let cases: BTreeMap<String, Value> = serde_json::from_str(CORPUS).unwrap();
    let mut converted = 0;
    for (key, case) in cases {
        if case["verdict"] != "valid" {
            continue;
        }
        let flow: Flow = case["flow"].as_str().unwrap().parse().unwrap();
        let xml = er7_to_xml_for_flow(case["er7"].as_str().unwrap(), flow, None).unwrap();
        xml_to_er7(&xml).unwrap_or_else(|e| panic!("{key}: {e}"));
        converted += 1;
        for (name, value) in case.as_object().unwrap() {
            if let Some(python) = value.as_str().filter(|text| text.contains("</")) {
                xml_to_er7(python).unwrap_or_else(|e| panic!("{key}, {name}: {e}"));
                converted += 1;
            }
        }
    }
    assert!(converted >= 12, "only {converted} documents were converted");
}

#[test]
fn positions_past_the_dictionary_are_written_bare_and_still_convert() {
    // The forward converter names a part it has no type for after its parent,
    // so typed and bare names meet in one field (§5.10.2).
    let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
               PID|||1^2^3^4&5&6&7&8^5^6^7^8^9^10^11^12^13^14^15~B||S&a&b&c&d&e&f&g^F\r\
               ZZ1|a^b&c";
    let back = xml_to_er7(&er7_to_xml(er7).unwrap()).unwrap();
    assert_eq!(back.trim_end(), er7);
}
