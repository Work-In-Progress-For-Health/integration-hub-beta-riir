//! Payloads the upstream fixtures do not cover, against the Python's output.
//!
//! Implements `spec/16-proms-transformer.md` §8.1a. Each payload is one
//! message with one thing changed: a field missing, blank, aliased or
//! unreadable, a board unknown, a code retired. The expected bundles were
//! captured from the Python at upstream `9411113` with the UUID factory of
//! §4.4, so a rule nobody thought to name in a unit test is still checked.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_docs_in_private_items
)]

use std::collections::BTreeMap;

use xml_fhir_proms_transformer::identity::SequentialUuids;
use xml_fhir_proms_transformer::reference_data::StaticResolver;
use xml_fhir_proms_transformer::transform::transform;

/// One payload and what the Python made of it: a bundle, or `__error__`.
#[derive(serde::Deserialize)]
struct Case {
    xml: String,
    python: serde_json::Value,
}

/// Where this port fails on purpose and the Python sends a `booked`
/// appointment with no time (§6.6.1).
fn is_the_unreadable_booking_deviation(name: &str) -> bool {
    name.strip_prefix("PREOP: ").is_some_and(|case| {
        matches!(
            case,
            "time only" | "unreadable time" | "unreadable date" | "date is a datetime"
        )
    })
}

#[test]
fn every_edge_case_matches_the_python() {
    let cases: BTreeMap<String, Case> =
        serde_json::from_str(include_str!("corpus/edge-cases.json")).unwrap();
    let (mut bundles, mut failures, mut deviations) = (0, 0, 0);

    for (name, case) in &cases {
        let ours = transform(
            &case.xml,
            &SequentialUuids::new(),
            &StaticResolver,
            &|_| None,
            None,
        );

        if case.python.get("__error__").is_some() {
            assert!(ours.is_err(), "{name}: the Python fails and this did not");
            failures += 1;
        } else if is_the_unreadable_booking_deviation(name) {
            assert!(ours.is_err(), "{name}: §6.6.1");
            deviations += 1;
        } else {
            let ours = ours.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(ours, case.python, "{name}");
            bundles += 1;
        }
    }

    // So that a corpus regenerated empty, or half empty, does not pass.
    assert_eq!((bundles, failures, deviations), (116, 22, 4));
}
