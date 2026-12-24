//! The transformer's own messages, there and back (`spec/promslens.md` `§3.4`,
//! `§7`), as upstream's `test_transformer_drift.py`.

use std::collections::BTreeMap;

use promslens::compare::{Reach, Settings, compare, effects, forward};
use promslens::reverse::reverse;

/// Every WPAS message the transformer is tested with that it accepts.
fn messages() -> BTreeMap<String, String> {
    let corpus = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../xml-fhir-proms-transformer/tests/corpus/wpas-messages.json"
    );
    let all: BTreeMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(corpus).unwrap()).unwrap();
    let kept: BTreeMap<_, _> = all
        .into_iter()
        .filter(|(_, xml)| forward(xml, &Settings::default()).is_ok())
        .collect();
    assert!(kept.len() > 10, "only {} messages", kept.len());
    kept
}

#[test]
fn a_reversed_bundle_gives_the_same_bundle() {
    for (name, xml) in messages() {
        let bundle = forward(&xml, &Settings::default()).unwrap();
        let reversed = reverse(&bundle);
        let found = compare(&bundle, &reversed.to_xml())
            .unwrap_or_else(|e| panic!("{name}: {e} {:?}", reversed.notes));
        assert!(
            found.differences.is_empty(),
            "{name}: {:#?}",
            found.differences
        );
        // §4.2: nothing is recovered that the transformer would not use, but for
        // the board's code, which it reads only when it does not know the board.
        assert!(
            found.unused.iter().all(|tag| tag == "hbCode"),
            "{name}: {:?}",
            found.unused
        );
    }
}

#[test]
fn a_bundle_is_no_different_from_its_own_message() {
    for (name, xml) in messages() {
        let bundle = forward(&xml, &Settings::default()).unwrap();
        let found = compare(&bundle, &xml).unwrap();
        assert!(
            found.differences.is_empty(),
            "{name}: {:#?}",
            found.differences
        );
    }
}

#[test]
fn every_message_has_one_field_that_decides_its_kind() {
    for (name, xml) in messages() {
        let deciding = effects(&xml, &Settings::default())
            .unwrap()
            .into_iter()
            .filter(|effect| effect.reach == Reach::Decides)
            .count();
        assert_eq!(deciding, 1, "{name}");
    }
}
