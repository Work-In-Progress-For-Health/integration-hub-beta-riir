//! Every fixture, against the Python's own output, byte for byte.
//!
//! Implements `spec/09-transformers.md` §6.6.
//!
//! # How the corpus was made
//!
//! `tests/corpus/python-golden.json` was captured once, by running the
//! Python transformer in its own virtualenv over every message available
//! to it — the fixtures in its test suite and its flow's file in
//! `local/sample_messages/`. Each entry holds the input, the ER7 the Python
//! produced, and the audit text it reported.
//!
//! **Do not re-capture it to make a test pass.** A disagreement means the
//! Rust is wrong, or a deviation has been agreed and recorded in
//! `plan.md` §9. This is the same rule as `spec/06-validation.md` §7's
//! corpus, for the same reason: a golden file regenerated from the code it
//! is meant to check is not a check.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hl7_phw_transformer::Phw;

/// The Python's captured behaviour.
const CORPUS: &str = include_str!("corpus/python-golden.json");

/// Every case, as (name, input, expected output, expected audit text).
fn cases() -> Vec<(String, String, String, String)> {
    let corpus: serde_json::Value = serde_json::from_str(CORPUS).expect("the corpus parses");
    corpus
        .as_object()
        .expect("the corpus is an object")
        .iter()
        .filter_map(|(name, case)| {
            Some((
                name.clone(),
                case["input"].as_str()?.to_string(),
                case.get("output")?.as_str()?.to_string(),
                case.get("audit").and_then(|v| v.as_str())?.to_string(),
            ))
        })
        .collect()
}

#[test]
fn the_corpus_is_not_empty() {
    // A golden test over nothing passes silently, which is the worst
    // outcome available to it.
    assert!(cases().len() >= 2, "the corpus should hold every fixture");
}

#[test]
fn every_message_transforms_exactly_as_the_python_did() {
    // spec/09-transformers.md §6.6.
    for (name, input, expected, _) in cases() {
        let message = ihb_validation::parse(&input)
            .unwrap_or_else(|error| panic!("{name}: the input parses: {error}"));

        let (out, _) = Phw::default()
            .transform_reporting(&message)
            .unwrap_or_else(|error| panic!("{name}: {error}"));

        assert_eq!(
            out.to_er7(),
            expected,
            "{name}: the transformed message differs from the Python's"
        );
    }
}

#[test]
fn every_audit_text_reports_what_the_python_reported_without_the_dates() {
    // spec/09-transformers.md §3.5.2. The Python's text quotes the message
    // time and the date of death, so this is a recorded deviation rather than
    // a byte-for-byte match: the same transformations must be reported, for
    // the same fields and with the same verdict, and no value may appear.
    use ihb_transformer::Transformer;

    for (name, input, _, theirs) in cases() {
        let message = ihb_validation::parse(&input).unwrap();
        let mut phw = Phw::default();
        phw.transform(&message).unwrap();
        let ours = phw.processed_audit_text(&message);

        let Some(details) = theirs.strip_prefix("HL7 transformations applied: ") else {
            assert_eq!(ours, theirs, "{name}: §1.5's default is unchanged");
            continue;
        };
        let expected: Vec<String> = details
            .split("; ")
            .map(|detail| {
                let (what, values) = detail.split_once(" transformed from ").unwrap();
                let (from, to) = values.split_once(" to ").unwrap();
                let field = if what == "DateTime" {
                    "MSH-7.1"
                } else {
                    "PID-29.1"
                };
                let verdict = if from == to { "unchanged" } else { "changed" };
                assert!(!ours.contains(from), "{name}: the source value leaked");
                assert!(!ours.contains(to), "{name}: the new value leaked");
                format!("{what} transformed ({field} {verdict})")
            })
            .collect();
        assert_eq!(
            ours,
            format!("HL7 transformations applied: {}", expected.join("; ")),
            "{name}"
        );
    }
}
