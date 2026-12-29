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
//! PHW → MPI.
//!
//! Implements `spec/09-transformers.md` §3.
//!
//! Where it fits: one hop between the `hl7-server` ingress queue and the MPI
//! egress queue, run by [`ihb_transformer::main_loop::run`].
//!
//! The lightest of the three: it copies the message and normalises two
//! timestamps. Both normalisations are reported in the audit text, which is
//! the only way an operator can tell that a message reaching MPI is not
//! byte-identical to the one PHW sent.

pub mod datetime;

use hl7_2::Message;
use ihb_fields::{
    MULTIPLE_PATIENT_GROUPS, copy, copy_range, copy_segment, has_multiple_patient_groups, read, set,
};
use ihb_transformer::{TransformError, Transformer};

use crate::datetime::{date_of_death, normalise};

/// Segments this transformer maps by name; everything else is copied in
/// source order (`spec/09-transformers.md` §3).
///
/// Also the order of the output's first three segments (see `skeleton`).
const HANDLED: [&str; 3] = ["MSH", "EVN", "PID"];

/// What a timestamp's rule did to it, for the audit text of §3.5.
///
/// Deliberately **not** the values: this type is what the audit text is built
/// from, and a date of death is patient data (`spec/index.md` §0.8). Holding
/// only the outcome means no later wording can leak one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The value forwarded to MPI differs from the one that arrived.
    Changed,
    /// The rule ran and the value was already in the form MPI takes.
    Unchanged,
}

impl Outcome {
    /// The outcome of a rule that turned `from` into `to`.
    fn of(from: &str, to: &str) -> Self {
        if from == to {
            Self::Unchanged
        } else {
            Self::Changed
        }
    }

    /// The word used in the audit text (§3.5).
    const fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
        }
    }
}

/// What §3.4 and §3.6 changed, if anything.
///
/// `spec/09-transformers.md` §3.5.1: the Python stores these on the
/// transformer instance between `transform_message` and
/// `get_processed_audit_text`. Returning them instead keeps the runtime
/// from carrying per-message state on a shared object — which matters the
/// moment two messages are ever in flight together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// `MSH-7.1`, per §3.4; `None` when it was absent in the source.
    pub datetime: Option<Outcome>,
    /// `PID-29.1`, per §3.6; `None` when the source was blank.
    pub date_of_death: Option<Outcome>,
}

impl Applied {
    /// Whether either transformation ran; the audit text switches to the
    /// §3.5 form when it did.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.datetime.is_some() || self.date_of_death.is_some()
    }

    /// The audit text of §3.5, or `None` when neither ran.
    ///
    /// Details are joined by `"; "`, message time first, then date of death.
    /// It names the field and whether it changed, never the value (§3.5.2):
    /// the text goes to the event log.
    #[must_use]
    pub fn audit_text(&self) -> Option<String> {
        if !self.any() {
            return None;
        }

        let mut details = Vec::new();
        if let Some(outcome) = self.datetime {
            details.push(format!(
                "DateTime transformed (MSH-7.1 {})",
                outcome.as_str()
            ));
        }
        if let Some(outcome) = self.date_of_death {
            details.push(format!(
                "Date of death transformed (PID-29.1 {})",
                outcome.as_str()
            ));
        }

        Some(format!(
            "HL7 transformations applied: {}",
            details.join("; ")
        ))
    }
}

/// The PHW mapping.
///
/// # Examples
///
/// ```
/// use hl7_phw_transformer::Phw;
/// use ihb_transformer::Transformer;
///
/// let message = ihb_validation::parse(
///     "MSH|^~\\&|252|252|100|100|2025-05-05 23:23:32||ADT^A31^ADT_A05|M1|P|2.5\r\
///      EVN||20250502092900\r\
///      PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M",
/// )?;
///
/// let mut phw = Phw::default();
/// let out = phw.transform(&message)?;
///
/// // §3.4 — the space-separated timestamp is normalised.
/// assert_eq!(ihb_fields::read(&out, "MSH-7.1"), "20250505232332");
///
/// // §3.5 — and the change is reported, without the timestamp.
/// assert_eq!(
///     phw.processed_audit_text(&message),
///     "HL7 transformations applied: \
///      DateTime transformed (MSH-7.1 changed)"
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Default)]
pub struct Phw {
    /// What the last [`Transformer::transform`] changed.
    ///
    /// Held only so [`Transformer::processed_audit_text`] can report it,
    /// because the trait's signature does not carry a result through. §3.5.1
    /// is about not keeping this on a *shared* object; a transformer is
    /// owned by one runtime and sees one message at a time, so this is safe
    /// — and [`Phw::transform_reporting`] is the version that returns it
    /// directly, which is what the tests use.
    applied: Applied,
}

impl Phw {
    /// Transform, returning what was rewritten.
    ///
    /// The honest signature. [`Transformer::transform`] wraps it.
    ///
    /// # Errors
    ///
    /// [`TransformError`] when the message is about more than one patient
    /// (§2.2.4), when `MSH-7.1` does not parse (§3.4 step 3), or when a field
    /// cannot be written.
    pub fn transform_reporting(
        &self,
        message: &Message,
    ) -> Result<(Message, Applied), TransformError> {
        // §2.2.4 — §3.3 maps *the* `PID`. A second would be dropped while its
        // `MRG` was still forwarded.
        if has_multiple_patient_groups(message) {
            return Err(TransformError::Rejected(
                MULTIPLE_PATIENT_GROUPS.to_string(),
            ));
        }

        // A skeleton to build into, carrying the segments §3 says the
        // output has, in the order it says. `hl7apy` builds a message by
        // adding segments as each mapper runs; `hl7-2` writes into a
        // message that already has them, so the shape is decided here and
        // filled in below.
        //
        // `MSH-1`/`MSH-2` come from parsing the header, which is why §3.1's
        // table starts at `MSH-3`.
        let mut out = ihb_validation::parse(&skeleton(message))
            .map_err(|error| TransformError::Parse(error.to_string()))?;

        let mut applied = Applied::default();

        // ---- §3.1 MSH ------------------------------------------------
        copy_range(message, &mut out, "MSH", 3, 6)?;

        // §3.1.1 — `MSH-7` is handled explicitly rather than inside a
        // range, so that an absent source timestamp leaves the field
        // absent. In the Python that mattered because a new message
        // auto-populated it; here nothing is auto-populated (§2.6), and the
        // exclusion is kept so the two produce the same message.
        let source_datetime = read(message, "MSH-7.1");
        if !source_datetime.is_empty() {
            let normalised = normalise("MSH-7.1", &source_datetime)?;
            set(&mut out, "MSH-7.1", &normalised)?;
            applied.datetime = Some(Outcome::of(&source_datetime, &normalised));
        }

        copy_range(message, &mut out, "MSH", 8, 21)?;

        // §3.1 — `MSH-12[0]`, first repetition, failures ignored. The
        // Python wraps this in a bare `except`, and the range above has
        // already copied `MSH-12`; this is a belt-and-braces line that
        // must not be allowed to fail the transform.
        let _ = copy(message, &mut out, "MSH-12[1]");

        // ---- §3.2 EVN ------------------------------------------------
        // A no-op when the source has no `EVN`.
        copy_segment(message, &mut out, "EVN", 1);

        // ---- §3.3 PID ------------------------------------------------
        if has_segment(message, "PID") {
            copy_range(message, &mut out, "PID", 1, 28)?;

            let source_death = read(message, "PID-29.1");
            if ihb_fields::is_explicit_null(message, "PID-29.1") {
                out.set_null("PID-29.1")?;
                applied.date_of_death = Some(Outcome::Unchanged);
            } else if !source_death.trim().is_empty() {
                let mapped = date_of_death(&source_death);
                // §3.6. Literal quote data also decodes to two quotes.
                // Only the withdrawal marker requests a new deletion.
                if source_death
                    .trim()
                    .eq_ignore_ascii_case(datetime::RESURRECTED)
                {
                    out.set_null("PID-29.1")?;
                } else {
                    set(&mut out, "PID-29.1", &mapped)?;
                }
                applied.date_of_death = Some(Outcome::of(&source_death, &mapped));
            }

            copy_range(message, &mut out, "PID", 30, 39)?;
        }

        // ---- Everything else, in source order ------------------------
        copy_other_segments(message, &mut out);

        // The message was built field by field, so it carries trailing
        // separators from wherever a source field had them. The Python's
        // `hl7apy` drops those on the way out; `spec/09-transformers.md`
        // §6.6 compares byte for byte, so this does too.
        ihb_fields::trim_trailing_separators(&mut out);

        Ok((out, applied))
    }
}

impl Transformer for Phw {
    fn name(&self) -> &'static str {
        "PHW"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        let (out, applied) = self.transform_reporting(message)?;
        self.applied = applied;
        Ok(out)
    }

    /// §3.5 — the transformation detail, or §1.5's default.
    fn processed_audit_text(&self, message: &Message) -> String {
        self.applied.audit_text().unwrap_or_else(|| {
            format!(
                "{} transformation applied for SENDING_APP: {}",
                self.name(),
                match read(message, "MSH-3.1").as_str() {
                    "" => "UNKNOWN".to_string(),
                    value => value.to_string(),
                }
            )
        })
    }
}

/// The output's segments, in the order §3 gives: `MSH`, `EVN`, `PID`, then
/// every other source segment in source order.
///
/// Only segments the source actually has are included. A transformer that
/// emitted an empty `EVN` for a message that never had one would be adding
/// information, and MPI reads `EVN` for the event it is being told about.
fn skeleton(source: &Message) -> String {
    let mut names: Vec<&str> = Vec::new();

    for handled in HANDLED {
        if handled == "MSH" || source.segments().any(|segment| segment.name == handled) {
            names.push(handled);
        }
    }
    for segment in source.segments() {
        if !HANDLED.contains(&segment.name.as_str()) {
            names.push(&segment.name);
        }
    }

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

/// Whether the message carries a segment with this name (any position).
fn has_segment(message: &Message, name: &str) -> bool {
    message.segments().any(|segment| segment.name == name)
}

/// Copy every segment this transformer does not map by name, in source
/// order. Each occurrence of a repeating segment (e.g. `AL1`, `OBX`, `NK1`)
/// is written to its corresponding occurrence in `target`.
fn copy_other_segments(source: &Message, target: &mut Message) {
    let mut occurrences: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for segment in source.segments() {
        if HANDLED.contains(&segment.name.as_str()) {
            continue;
        }
        let count = occurrences.entry(segment.name.clone()).or_insert(0);
        let Some(occurrence) = count.checked_add(1) else {
            continue;
        };
        *count = occurrence;
        copy_segment(source, target, &segment.name, occurrence);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_than_one_patient_is_refused_without_naming_either() {
        // spec/09-transformers.md §2.2.4 — the second `PID` used to be dropped
        // while both `MRG` segments were forwarded.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A40^ADT_A39|M1|P|2.5\r\
                   EVN||20250505232332\r\
                   PID|1||AAA111^^^252^PI||ALPHA^ANN\rMRG|OLDA^^^252^PI\r\
                   PID|2||BBB222^^^252^PI||BRAVO^BOB\rMRG|OLDB^^^252^PI";
        let error = Phw::default()
            .transform_reporting(&ihb_validation::parse(er7).unwrap())
            .unwrap_err();
        assert_eq!(
            error,
            TransformError::Rejected("Multiple patient groups are not supported".to_string())
        );

        // One patient and one `MRG` is an ordinary merge.
        let one = er7.split("\rPID|2").next().unwrap();
        let (out, _) = Phw::default()
            .transform_reporting(&ihb_validation::parse(one).unwrap())
            .unwrap();
        assert!(out.to_er7().contains("MRG|OLDA"), "{}", out.to_er7());
    }

    #[test]
    fn neither_the_audit_text_nor_an_error_carries_a_date() {
        // spec/09-transformers.md §3.5.2 and spec/index.md §0.8.4.
        let good = "MSH|^~\\&|252|252|100|100|2025-05-05 23:23:32||ADT^A31^ADT_A05|M1|P|2.5\r\
                    EVN||20250505232332\r\
                    PID|1||P1||||||||||||||||||||||||||2024-02-03";
        let mut phw = Phw::default();
        let message = ihb_validation::parse(good).unwrap();
        phw.transform(&message).unwrap();
        assert_eq!(
            phw.processed_audit_text(&message),
            "HL7 transformations applied: DateTime transformed (MSH-7.1 changed); \
             Date of death transformed (PID-29.1 unchanged)"
        );

        let bad = good.replace("2025-05-05 23:23:32", "05/05/2025");
        let error = Phw::default()
            .transform_reporting(&ihb_validation::parse(&bad).unwrap())
            .unwrap_err();
        assert!(error.to_string().contains("MSH-7.1"), "{error}");
        assert!(!format!("{error} {error:?}").contains("05/05/2025"));
    }

    #[test]
    fn a_sender_with_other_delimiters_keeps_its_field_boundaries() {
        // spec/09-transformers.md §2.2.2f — `|` is data to this sender. Copied
        // raw under our header it split `PID-5` in two and moved every later
        // field along by one.
        let er7 = "MSH$%~\\&$252$252$100$100$20250505232332$$ADT%A28%ADT_A05$M1$P$2.5\r\
                   EVN$$20250505232332\r\
                   PID$1$$P1%%%252%PI$$O|BRIEN%ANN&X$$19990101$F\r\
                   AL1$1$DA$%A|B";
        let (out, _) = Phw::default()
            .transform_reporting(&ihb_validation::parse(er7).unwrap())
            .unwrap();

        // Read back from the wire, which is where the loss showed.
        let wire = ihb_validation::parse(&out.to_er7()).unwrap();
        assert_eq!(read(&wire, "PID-5.1"), "O|BRIEN");
        assert_eq!(read(&wire, "PID-5.2.2"), "X");
        assert_eq!(read(&wire, "PID-7"), "19990101");
        assert_eq!(read(&wire, "PID-8"), "F");
        assert_eq!(read(&wire, "PID-3.4"), "252");
        assert_eq!(read(&wire, "AL1-3.2"), "A|B");
    }

    #[test]
    fn repeating_non_handled_segments_keep_every_occurrence() {
        // spec/09-transformers.md §3 — all other segments keep source order and fields.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A28^ADT_A05|M1|P|2.5\r\
                   EVN||20250505232332\r\
                   PID|1||P1\r\
                   AL1|1|DA|^PENICILLIN\r\
                   AL1|2|FA|^PEANUTS";
        let message = ihb_validation::parse(er7).unwrap();
        let (out, _) = Phw::default().transform_reporting(&message).unwrap();
        let rendered = out.to_er7();
        assert!(rendered.contains("AL1|1|DA|^PENICILLIN"), "{rendered}");
        assert!(rendered.contains("AL1|2|FA|^PEANUTS"), "{rendered}");
    }

    #[test]
    fn inbound_explicit_null_in_pid_29_survives() {
        // spec/09-transformers.md §2.2.2d, §3.6.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                   EVN||20250505232332\r\
                   PID|1||P1||||||||||||||||||||||||||\"\"";
        let message = ihb_validation::parse(er7).unwrap();
        let (out, applied) = Phw::default().transform_reporting(&message).unwrap();
        assert_eq!(applied.date_of_death, Some(Outcome::Unchanged));
        assert!(
            ihb_fields::is_explicit_null(&out, "PID-29.1"),
            "{}",
            out.to_er7()
        );
    }

    #[test]
    fn a_withdrawal_and_literal_quotes_have_different_wire_values() {
        // spec/09-transformers.md §3.6, §2.2.2d
        for (value, expected, outcome) in [
            (" resurrec ", "\"\"", Outcome::Changed),
            (r"\X2222\", r"\X2222\", Outcome::Unchanged),
        ] {
            let input = format!(
                "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                 PID{}{value}|UK",
                "|".repeat(29)
            );
            let source = ihb_validation::parse(&input).unwrap();
            let (out, applied) = Phw::default().transform_reporting(&source).unwrap();
            assert_eq!(applied.date_of_death, Some(outcome));
            assert_eq!(
                out.to_er7()
                    .split('\r')
                    .find(|s| s.starts_with("PID|"))
                    .and_then(|pid| pid.split('|').nth(29)),
                Some(expected)
            );
        }
    }

    #[test]
    fn whitespace_only_pid_29_and_extra_subfields_are_dropped() {
        // spec/09-transformers.md §3.6 row 1.
        let ws = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                  EVN||20250505232332\r\
                  PID|1||P1||||||||||||||||||||||||||   |UK";
        let (out_ws, applied_ws) = Phw::default()
            .transform_reporting(&ihb_validation::parse(ws).unwrap())
            .unwrap();
        assert!(applied_ws.date_of_death.is_none());
        assert_eq!(ihb_fields::read(&out_ws, "PID-29"), "");

        let extra = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                     EVN||20250505232332\r\
                     PID|1||P1||||||||||||||||||||||||||20200101^EXTRA";
        let (out_extra, _) = Phw::default()
            .transform_reporting(&ihb_validation::parse(extra).unwrap())
            .unwrap();
        assert!(
            !out_extra.to_er7().contains("EXTRA"),
            "{}",
            out_extra.to_er7()
        );
    }
}
