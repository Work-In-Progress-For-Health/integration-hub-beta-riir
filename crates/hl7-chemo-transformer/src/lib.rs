#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): denied for the whole
// crate. Tests may use plain operators and indexing (RCA-EXC-5).
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::integer_division,
        clippy::unreachable,
        clippy::float_arithmetic,
        clippy::float_cmp,
        clippy::lossy_float_literal
    )
)]
//! ChemoCare → MPI.
//!
//! Implements `spec/09-transformers.md` §4.
//!
//! Unlike PHW, this one **rebuilds** the message: it maps named fields into
//! a fresh message and copies nothing else except the non-specific segments
//! of §4.6. A field not in §4's tables does not reach MPI.
//!
//! Where it fits: one hop between the `hl7-server` ingress queue and the MPI
//! egress queue, run by [`ihb_transformer::main_loop::run`]. It is pure and
//! synchronous (no network call, unlike the core-reference transformer), so
//! every behaviour is covered by the golden-file tests in `tests/golden.rs`.
//!
//! # The health-board prefix
//!
//! The one piece of real business logic here is §4.3.2, and it is worth
//! reading before changing anything: `PID-3[2].1` becomes
//! `{health_board}{pid2}`, and an unrecognised sending application leaves
//! it **unset** rather than falling back. That is deliberate — a fabricated
//! patient identifier routed into MPI is worse than a missing one.

use hl7_2::Message;
use ihb_fields::{
    MULTIPLE_PATIENT_GROUPS, copy, copy_range, copy_segment, has_multiple_patient_groups,
    listed_segments, read, segment_count, set, trim_trailing_separators,
};
use ihb_transformer::{TransformError, Transformer};

/// `msh3` to the prefix `PID-3[2].1` carries
/// (`spec/09-transformers.md` §4.3.2, `pid_mapper.py ::
/// HEALTH_BOARD_MAPPING`).
pub const HEALTH_BOARDS: &[(&str, &str)] = &[
    ("224", "VCC"),
    ("212", "BCUCC"),
    ("192", "SWWCC"),
    ("245", "SEWCC"),
];

/// Segments §4.6 copies verbatim, in this order.
///
/// The order is the output order: `skeleton` lays the segments out from this
/// list, so reordering it reorders what MPI receives.
pub const NON_SPECIFIC: &[&str] = &[
    "PV1", "PV2", "OBX", "AL1", "DG1", "PR1", "GT1", "IN1", "IN2", "IN3",
];

/// The prefix for a sending application, or `None` when it is not one of
/// the four (`spec/09-transformers.md` §4.3.2).
///
/// # Examples
///
/// ```
/// use hl7_chemo_transformer::health_board;
///
/// assert_eq!(health_board("224"), Some("VCC"));
/// assert_eq!(health_board("245"), Some("SEWCC"));
///
/// // Not one of the four. The identifier is left unset rather than
/// // invented — see the module documentation.
/// assert_eq!(health_board("999"), None);
/// assert_eq!(health_board(""), None);
/// ```
#[must_use]
pub fn health_board(msh3: &str) -> Option<&'static str> {
    HEALTH_BOARDS
        .iter()
        .find(|(code, _)| *code == msh3)
        .map(|(_, prefix)| *prefix)
}

/// The ChemoCare mapping (§4).
///
/// A unit struct: the mapping holds no configuration and no per-message
/// state, so the same value can be reused for every message.
#[derive(Debug, Default)]
pub struct Chemo;

impl Chemo {
    /// Map one message into a freshly built one (§4).
    ///
    /// Segments are emitted in §4's order (`MSH`, `EVN`, `PID`, `PD1`, `NK1`,
    /// then [`NON_SPECIFIC`]); a segment the source lacks is absent from the
    /// output, not emitted empty. Trailing separators are trimmed last so the
    /// output matches the Python's `hl7apy` serialisation byte for byte.
    ///
    /// # Errors
    ///
    /// [`TransformError::Rejected`] for a message about more than one patient
    /// (§2.2.4), [`TransformError::Parse`] if the skeleton cannot be parsed, or
    /// [`TransformError`] when a mapped field cannot be written. A failure
    /// copying a [`NON_SPECIFIC`] segment is *not* an error (§4.6.1).
    /// Messages in the error carry paths, never field values.
    pub fn map(&self, message: &Message) -> Result<Message, TransformError> {
        // §2.2.4 — §4.3 maps *the* `PID`; a second would be dropped.
        if has_multiple_patient_groups(message) {
            return Err(TransformError::Rejected(
                MULTIPLE_PATIENT_GROUPS.to_string(),
            ));
        }

        let mut out = ihb_validation::parse(&skeleton(message))
            .map_err(|error| TransformError::Parse(error.to_string()))?;

        map_msh(message, &mut out)?;

        // A no-op when the source has no `EVN`.
        copy_segment(message, &mut out, "EVN", 1);
        if has(message, "PID") {
            map_pid(message, &mut out)?;
        }
        if has(message, "PD1") {
            map_pd1(message, &mut out)?;
        }
        // §2.2.3 — every next of kin, not the first alone.
        for occurrence in 1..=segment_count(message, "NK1") {
            map_nk1(message, &mut out, occurrence)?;
        }

        // §4.6 — verbatim, and a failure here must not fail the transform.
        for name in NON_SPECIFIC {
            // §2.2.3 — every occurrence.
            for occurrence in 1..=segment_count(message, name) {
                if !copy_segment(message, &mut out, name, occurrence) {
                    // §4.6.1's exact wording; the required mapping has already
                    // completed and the message is still worth forwarding.
                    tracing::warn!("Error copying segment {name}: the output has no place for it");
                }
            }
        }

        trim_trailing_separators(&mut out);
        Ok(out)
    }
}

impl Transformer for Chemo {
    fn name(&self) -> &'static str {
        // The Python's class is `ChemocareTransformer` and its audit text
        // says "Chemocare", not "ChemoCare". Operators match on it.
        "Chemocare"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        self.map(message)
    }
}

/// §4.1 — `MSH`: copies the sender, receiver, time and control fields,
/// forces `MSH-9.3` to `ADT_A05` and `MSH-12.1` to `2.5`.
fn map_msh(source: &Message, target: &mut Message) -> Result<(), TransformError> {
    for path in [
        "MSH-3.1", "MSH-4.1", "MSH-5.1", "MSH-6.1", "MSH-7.1", "MSH-8",
    ] {
        copy(source, target, path)?;
    }
    copy(source, target, "MSH-9.1")?;
    copy(source, target, "MSH-9.2")?;
    // §4.1 — a literal, because ChemoCare sends `ADT^A28` with no structure
    // and MPI validates against `ADT_A05`.
    set(target, "MSH-9.3", "ADT_A05")?;

    copy(source, target, "MSH-10")?;
    copy(source, target, "MSH-11")?;
    // §2.5 and §4.1 — the message is re-versioned. ChemoCare speaks 2.4;
    // MPI is addressed at 2.5.
    set(target, "MSH-12.1", "2.5")?;

    copy_range(source, target, "MSH", 13, 21)?;
    Ok(())
}

/// §4.3 — `PID`, including the health-board prefix.
///
/// Each `copy` is a no-op for an empty source value (`spec/09-transformers.md`
/// §2.1), so absent fields stay absent in the output.
fn map_pid(source: &Message, target: &mut Message) -> Result<(), TransformError> {
    copy(source, target, "PID-1")?;

    // §4.3.1 — both derived values fall back to the whole field, because
    // ChemoCare sends `PID-2` as a bare value in some messages and as a
    // `CX` in others.
    let pid2 = first_non_empty(source, "PID-2.1", "PID-2");
    let msh3 = first_non_empty(source, "MSH-3.1", "MSH-3");

    // §4.3.3 — both repetitions exist unconditionally, with their authority
    // and type codes, even when no identifier value is available. MPI reads
    // the type codes to know which identifier is which.
    set(target, "PID-3[1].4.1", "NHS")?;
    set(target, "PID-3[1].5", "NH")?;
    set(target, "PID-3[2].4.1", &msh3)?;
    set(target, "PID-3[2].5", "PI")?;

    if !pid2.is_empty() {
        set(target, "PID-3[1].1", &pid2)?;

        // §4.3.2 — and only when the sending application is one of the
        // four. An unrecognised one leaves this unset.
        if let Some(prefix) = health_board(&msh3) {
            set(target, "PID-3[2].1", &format!("{prefix}{pid2}"))?;
        }
    }

    copy(source, target, "PID-5.1.1")?;
    for component in 2..=8 {
        copy(source, target, &format!("PID-5.{component}"))?;
    }
    copy(source, target, "PID-5.9.1")?;
    copy(source, target, "PID-5.10")?;
    copy(source, target, "PID-5.11")?;

    copy(source, target, "PID-6.1.1")?;
    copy(source, target, "PID-7")?;
    copy(source, target, "PID-8")?;
    copy(source, target, "PID-9.1.1")?;
    copy(source, target, "PID-10.1")?;

    copy(source, target, "PID-11.1.1")?;
    for component in [2, 3, 4, 5, 7, 8] {
        copy(source, target, &format!("PID-11.{component}"))?;
    }

    // §4.3 — every repetition of `PID-13`, three components each. Written
    // per repetition because §2.2.1 forbids the whole-field route, and per
    // component because only .1, .2 and .4 are mapped.
    let phones = repetition_count(source, "PID-13");
    for index in 1..=phones {
        for component in [1, 2, 4] {
            copy(source, target, &format!("PID-13[{index}].{component}"))?;
        }
    }
    // The Python adds a destination repetition per source repetition
    // whether or not it carries anything, so a field ending in `~` keeps
    // its empty last repetition. `copy` alone would drop it.
    ihb_fields::ensure_repetitions(target, "PID-13", phones);

    copy(source, target, "PID-14.1")?;
    copy(source, target, "PID-14.2")?;
    copy(source, target, "PID-17.1")?;
    copy(source, target, "PID-22.1")?;
    copy(source, target, "PID-29.1")?;
    copy(source, target, "PID-32")?;

    Ok(())
}

/// §4.4 — `PD1`: only `PD1-3` and `PD1-4` components are carried; the rest
/// of the segment does not reach MPI.
fn map_pd1(source: &Message, target: &mut Message) -> Result<(), TransformError> {
    for component in [1, 3, 4, 5, 7, 9] {
        copy(source, target, &format!("PD1-3.{component}"))?;
    }
    copy(source, target, "PD1-3.6.1")?;
    copy(source, target, "PD1-3.8.1")?;

    for component in [1, 3, 4, 6] {
        copy(source, target, &format!("PD1-4.{component}"))?;
    }
    copy(source, target, "PD1-4.2.1")?;
    Ok(())
}

/// §4.5 — one `NK1`: name, relationship, address and phone components only.
/// `occurrence` is 1-based, the same in source and target (§2.2.3).
fn map_nk1(
    source: &Message,
    target: &mut Message,
    occurrence: usize,
) -> Result<(), TransformError> {
    for path in ["2.2", "2.7", "2.1.1", "3.1", "4.2", "4.7", "4.1.1", "5.1"] {
        copy(source, target, &format!("NK1[{occurrence}]-{path}"))?;
    }
    Ok(())
}

/// The first of two paths that reads non-empty (§4.3.1); empty when both are.
fn first_non_empty(message: &Message, primary: &str, fallback: &str) -> String {
    let value = read(message, primary);
    if value.is_empty() {
        read(message, fallback)
    } else {
        value
    }
}

/// How many repetitions a field has (an absent field has none or one,
/// per `ihb_fields::repetitions`).
fn repetition_count(message: &Message, path: &str) -> usize {
    ihb_fields::repetitions(message, path).len()
}

/// Whether the message carries this segment.
fn has(message: &Message, name: &str) -> bool {
    message.segments().any(|segment| segment.name == name)
}

/// The output's segment layout as bare ER7 (`MSH|^~\&|` then `NAME|` per
/// segment), in §4's order, containing only segments the source has.
///
/// Built up front because `hl7-2` writes into segments that already exist;
/// `hl7apy` added them as each mapper ran.
fn skeleton(source: &Message) -> String {
    let mut names: Vec<&str> = vec!["MSH"];
    for name in ["EVN", "PID", "PD1"] {
        if has(source, name) {
            names.push(name);
        }
    }
    // §2.2.3 — one place per occurrence.
    names.extend(listed_segments(source, &["NK1"]));
    names.extend(listed_segments(source, NON_SPECIFIC));

    names
        .into_iter()
        .map(|name| {
            if name == "MSH" {
                "MSH|^~\\&|".to_string()
            } else {
                format!("{name}|")
            }
        })
        .collect::<Vec<_>>()
        .join("\r")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_of_the_health_board_table() {
        // spec/09-transformers.md §4.3.2 and §6.3.
        assert_eq!(health_board("224"), Some("VCC"));
        assert_eq!(health_board("212"), Some("BCUCC"));
        assert_eq!(health_board("192"), Some("SWWCC"));
        assert_eq!(health_board("245"), Some("SEWCC"));
    }

    #[test]
    fn an_unmapped_health_board_leaves_the_identifier_unset() {
        // §4.3.2 and §6.3 — the case worth having a test for. A fabricated
        // identifier routed into MPI is worse than a missing one.
        let source = ihb_validation::parse(
            "MSH|^~\\&|999|999|100|100|20250624161510||ADT^A28|M1|P|2.4\r\
             PID|1|1000000001^^^^NH",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap();

        assert_eq!(
            read(&out, "PID-3[1].1"),
            "1000000001",
            "the NHS number is kept"
        );
        assert_eq!(read(&out, "PID-3[2].1"), "", "but nothing is invented");
        assert_eq!(
            read(&out, "PID-3[2].4.1"),
            "999",
            "the authority is still set"
        );
        assert_eq!(read(&out, "PID-3[2].5"), "PI");
    }

    #[test]
    fn the_health_board_prefix_is_applied_to_the_identifier() {
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\r\
             PID|1|1000000001^^^^NH",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap();

        assert_eq!(read(&out, "PID-3[2].1"), "VCC1000000001");
    }

    #[test]
    fn both_pid3_repetitions_exist_even_with_no_identifier() {
        // §4.3.3 — MPI reads the type codes to know which identifier is
        // which, so they are set whether or not a value is available.
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\rPID|1",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap();

        assert_eq!(read(&out, "PID-3[1].4.1"), "NHS");
        assert_eq!(read(&out, "PID-3[1].5"), "NH");
        assert_eq!(read(&out, "PID-3[2].4.1"), "224");
        assert_eq!(read(&out, "PID-3[2].5"), "PI");
        assert_eq!(read(&out, "PID-3[1].1"), "");
        assert_eq!(read(&out, "PID-3[2].1"), "");
    }

    #[test]
    fn pid2_and_msh3_fall_back_to_the_whole_field() {
        // §4.3.1 — ChemoCare sends `PID-2` as a bare value in some messages
        // and as a `CX` in others.
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\r\
             PID|1|9999999999",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap();
        assert_eq!(read(&out, "PID-3[1].1"), "9999999999");
        assert_eq!(read(&out, "PID-3[2].1"), "VCC9999999999");
    }

    #[test]
    fn the_message_is_reversioned_and_given_a_structure() {
        // §4.1 — ChemoCare speaks 2.4 and sends `ADT^A28` with no
        // structure; MPI is addressed at 2.5 and validates `ADT_A05`.
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\rPID|1",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap();

        assert_eq!(read(&out, "MSH-9.1"), "ADT");
        assert_eq!(read(&out, "MSH-9.2"), "A28");
        assert_eq!(read(&out, "MSH-9.3"), "ADT_A05");
        assert_eq!(read(&out, "MSH-12.1"), "2.5");
    }

    #[test]
    fn a_message_with_no_pid_is_still_mapped() {
        // §4.3 — "skipped entirely when the source has no PID".
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\rPV1||U",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap();

        assert!(!out.to_er7().contains("\rPID"), "{}", out.to_er7());
        assert!(out.to_er7().contains("PV1||U"), "{}", out.to_er7());
    }

    #[test]
    fn every_occurrence_of_a_repeating_segment_is_kept() {
        // spec/09-transformers.md §2.2.3 — only the first of each used to
        // reach MPI, with nothing logged.
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\rPID|1\r\
             NK1|1|ONE^ANN|MTH\rNK1|2|TWO^BOB|FTH\r\
             OBX|1|ST|A||first\rOBX|2|ST|B||second\r\
             AL1|1|DA|PEN\rAL1|2|FA|NUT\rDG1|1||X\rDG1|2||Y\r\
             IN1|1|P1\rIN2|1|E1\rIN1|2|P2\rIN2|2|E2",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap().to_er7();

        let tail: Vec<&str> = out.split('\r').skip(2).collect();
        assert_eq!(
            tail,
            [
                "NK1||ONE^ANN|MTH",
                "NK1||TWO^BOB|FTH",
                "OBX|1|ST|A||first",
                "OBX|2|ST|B||second",
                "AL1|1|DA|PEN",
                "AL1|2|FA|NUT",
                "DG1|1||X",
                "DG1|2||Y",
                // An `IN2` stays behind the `IN1` it extends.
                "IN1|1|P1",
                "IN2|1|E1",
                "IN1|2|P2",
                "IN2|2|E2",
            ]
        );
    }

    #[test]
    fn a_name_component_keeps_its_subcomponents() {
        // spec/09-transformers.md §2.2.2e.
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A28|M1|P|2.4\rPID|1||||SMITH^ANN&X",
        )
        .unwrap();

        let out = Chemo.map(&source).unwrap().to_er7();

        assert!(out.contains("SMITH^ANN&X"), "{out}");
    }

    #[test]
    fn more_than_one_patient_is_refused() {
        // spec/09-transformers.md §2.2.4.
        let source = ihb_validation::parse(
            "MSH|^~\\&|224|224|100|100|20250624161510||ADT^A40|M1|P|2.4\r\
             PID|1|AAA111\rPID|2|BBB222",
        )
        .unwrap();

        assert_eq!(
            Chemo.map(&source).unwrap_err(),
            TransformError::Rejected("Multiple patient groups are not supported".to_string())
        );
    }

    #[test]
    fn the_audit_name_is_the_pythons_spelling() {
        // The Python's class is `ChemocareTransformer` and its audit text
        // reads "Chemocare". An operator's saved search matches on it.
        assert_eq!(Chemo.name(), "Chemocare");
    }
}
