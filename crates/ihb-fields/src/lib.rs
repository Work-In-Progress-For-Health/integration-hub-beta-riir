//! Reading, copying and formatting HL7 v2 fields.
//!
//! Implements `spec/09-transformers.md` §2 and `spec/03-message-bus.md`
//! §4.1.
//!
//! The Python's `field_utils_lib` exists because `hl7apy` makes reading a
//! nested field a minefield of exceptions — `ChildNotFound`, `AttributeError`,
//! `IndexError` — and every mapper would otherwise be wrapped in `try`. Its
//! helpers all mean "read this if it is there, and do not blow up if it is
//! not".
//!
//! `hl7-2` already answers a missing path with `Ok(None)`, so most of that
//! disappears. What remains, and what this crate is, is the *vocabulary the
//! mapping tables are written in*:
//!
//! | Table says | Function |
//! |---|---|
//! | **read** | [`read`] — a value, or `""` |
//! | **copy** | [`copy`] — copy only if the source is non-empty |
//! | **copy range a..=b** | [`copy_range`] — fields `a` to `b`, repetitions and all |
//! | **set** | [`set`] — write unconditionally |
//!
//! Reading them as a vocabulary rather than as utilities is the point:
//! `spec/09-transformers.md` §3–§5 are tables of a few hundred rows, and a
//! row translates to one call.
//!
//! # The rule that catches people
//!
//! [`copy`] leaves the destination **untouched** when the source is empty —
//! it does not clear it. Half the PIMS and ChemoCare mapping rows depend on
//! that, because they set a default first and then copy over it. See
//! [`copy`] for the worked example.
//!
//! # Examples
//!
//! ```
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use ihb_fields::{copy, read};
//!
//! let source = ihb_validation::parse("MSH|^~\\&|252|252|100|100|20260729||ADT^A28|MSG1|P|2.5\rPID|1||X^^^NHS")?;
//! let mut target = ihb_validation::parse("MSH|^~\\&|||||||ADT^A28|MSG2|P|2.5\rPID|")?;
//!
//! assert_eq!(read(&source, "MSH-3"), "252");
//! assert_eq!(read(&source, "PID-99"), "", "a missing field reads as empty");
//!
//! copy(&source, &mut target, "PID-3.1")?;
//! assert_eq!(read(&target, "PID-3.1"), "X");
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
// A test asserts; asserting is what `unwrap` and `panic` are for. The lints
// stay on for everything the container actually runs.
// See spec/17-testing-and-quality.md §2.3.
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

use hl7_2::er7::escape::{Escape, escape, escapes};
use hl7_2::er7::{Repetition, Separators};
use hl7_2::{Error, Message};

pub mod msh;
pub mod timestamp;

/// Read a field, component or subcomponent, or `""` when it is not there.
///
/// The Python's `get_hl7_field_value`. Returning `""` rather than an
/// `Option` is deliberate and matches it: a mapping table asks "is there a
/// value here?", and every caller would otherwise write the same
/// `unwrap_or_default`.
///
/// A malformed path also reads as `""`. That is the one place this differs
/// from being merely lenient, and it is right for the same reason: a path in
/// a mapping table is a constant, so a malformed one is a programming error
/// that shows up in the crate's own tests, not something a message can
/// trigger at three in the morning.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::read;
///
/// let message = ihb_validation::parse(
///     "MSH|^~\\&|252|252|100|100|20260729||ADT^A28|MSG1|P|2.5\r\
///      PID|1||8888888^^^252^PI||SURNAME^FORENAME",
/// )?;
///
/// assert_eq!(read(&message, "MSH-3"), "252");
/// assert_eq!(read(&message, "PID-5.1"), "SURNAME");
/// assert_eq!(read(&message, "PID-3.5"), "PI");
///
/// // Absent, out of range, or an unknown segment: all empty.
/// assert_eq!(read(&message, "PID-99"), "");
/// assert_eq!(read(&message, "ZZZ-1"), "");
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn read(message: &Message, path: &str) -> String {
    message.get(path).ok().flatten().unwrap_or_default()
}

/// Read a field, or `None` when it is absent or empty.
///
/// For the handful of places that genuinely need to tell "absent" from
/// "present but empty" — mostly guard conditions in the PIMS mapping, where
/// a repetition is mapped only if it carries a value.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::read_some;
///
/// let message = ihb_validation::parse("MSH|^~\\&|252\rPID|1||^^^NHS")?;
///
/// assert_eq!(read_some(&message, "MSH-3").as_deref(), Some("252"));
/// assert_eq!(read_some(&message, "PID-3.1"), None, "present but empty");
/// assert_eq!(read_some(&message, "PID-99"), None, "absent");
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn read_some(message: &Message, path: &str) -> Option<String> {
    message
        .get(path)
        .ok()
        .flatten()
        .filter(|value| !value.is_empty())
}

/// The sending application as the `SourceSystem` property carries it: the
/// first component of `MSH-3`.
///
/// `MSH-3` is an `HD`, so a sender may write `APP^1.2.3.4^ISO`; the property
/// is the application name, not the composite. Falls back to the whole field,
/// then to empty (upstream `69548eb`, #465: `msh_3.msh_3_1`, then
/// `msh_3.hd_1`, then `msh_3`).
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::source_system;
///
/// assert_eq!(source_system(&ihb_validation::parse("MSH|^~\\&|COMP_APP^1.2.3.4^ISO|FAC")?), "COMP_APP");
/// assert_eq!(source_system(&ihb_validation::parse("MSH|^~\\&|SIMPLE|FAC")?), "SIMPLE");
/// assert_eq!(source_system(&ihb_validation::parse("MSH|^~\\&||FAC")?), "");
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn source_system(message: &Message) -> String {
    read_some(message, "MSH-3.1")
        .or_else(|| read_some(message, "MSH-3"))
        .unwrap_or_default()
}

/// The `DateDeath` property: `PID-29.1`, or `""` when it says the patient is
/// not dead.
///
/// `spec/03-message-bus.md` §4.1a, upstream `#525`. A subscription filter tests
/// this property for a value, so an HL7 null (`""`, "delete this field") or
/// MPI's `RESURREC`, a death recorded in error, read as a death.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::date_of_death;
///
/// let with = |value: &str| {
///     ihb_validation::parse(&format!("MSH|^~\\&|A\rPID{}{value}", "|".repeat(29)))
/// };
/// assert_eq!(date_of_death(&with(" 20241231 ")?), "20241231");
/// assert_eq!(date_of_death(&with("Resurrec")?), "");
/// assert_eq!(date_of_death(&with("\"\"")?), "");
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn date_of_death(message: &Message) -> String {
    let value = present(&read(message, "PID-29.1"));
    if value.eq_ignore_ascii_case("RESURREC") {
        String::new()
    } else {
        value
    }
}

/// The `ReasonDeath` property: `PID-30`, or `""` for an HL7 null.
///
/// `spec/03-message-bus.md` §4.1a, upstream `#525`.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::reason_of_death;
///
/// let with = |value: &str| {
///     ihb_validation::parse(&format!("MSH|^~\\&|A\rPID{}{value}", "|".repeat(30)))
/// };
/// assert_eq!(reason_of_death(&with(" Y ")?), "Y");
/// assert_eq!(reason_of_death(&with("\"\"")?), "");
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn reason_of_death(message: &Message) -> String {
    present(&read(message, "PID-30"))
}

/// `value` without surrounding white space, or `""` for an HL7 null.
fn present(value: &str) -> String {
    match value.trim() {
        r#""""# => String::new(),
        value => value.to_string(),
    }
}

/// Every repetition of a field.
///
/// The mapping tables say "every repetition" for `PID-13` in both the PIMS
/// and ChemoCare transformers, and for the assigning-authority extraction of
/// [`authority_codes`].
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::repetitions;
///
/// let message = ihb_validation::parse("MSH|^~\\&|252\rPID|1||||||||||||555-1111~555-2222")?;
///
/// assert_eq!(repetitions(&message, "PID-13"), ["555-1111", "555-2222"]);
/// assert!(repetitions(&message, "PID-99").is_empty());
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn repetitions(message: &Message, path: &str) -> Vec<String> {
    // A malformed path reads as no repetitions, for the reason [`read`] gives:
    // paths are constants.
    message.repetitions(path).ok().unwrap_or_default()
}

/// Write a value, whatever was there before.
///
/// The mapping tables' **set**: a literal, or a value the mapper computed.
///
/// # Errors
///
/// [`Error`] when the path cannot be written — a malformed path, or a
/// structure the message cannot grow into.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::{read, set};
///
/// let mut message = ihb_validation::parse("MSH|^~\\&|252\rPID|1")?;
///
/// set(&mut message, "PID-3.4.1", "NHS")?;
/// assert_eq!(read(&message, "PID-3.4.1"), "NHS");
/// # Ok(())
/// # }
/// ```
pub fn set(message: &mut Message, path: &str, value: &str) -> Result<(), Error> {
    message.set(path, value)
}

/// Copy one path from a source message to the same path in a target — but
/// **only when the source has a value**.
///
/// The Python's `set_nested_field`, and the mapping tables' **copy**.
///
/// The conditional part is the whole point, and it is easy to get wrong.
/// Consider the ChemoCare `PID-3` rows, which set an authority code and then
/// copy an identifier over it:
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::{copy, read, set};
///
/// let empty_source = ihb_validation::parse("MSH|^~\\&|252\rPID|1")?;
/// let mut target = ihb_validation::parse("MSH|^~\\&|252\rPID|1")?;
///
/// set(&mut target, "PID-3.4.1", "NHS")?;
/// copy(&empty_source, &mut target, "PID-3.4.1")?;
///
/// // The default survives: an empty source does not clear the target.
/// assert_eq!(read(&target, "PID-3.4.1"), "NHS");
/// # Ok(())
/// # }
/// ```
///
/// Had this cleared the target, every ChemoCare message without an
/// identifier would lose its `NHS` authority code and route nowhere.
///
/// # Errors
///
/// [`Error`] when the target path cannot be written. A source that has
/// nothing is not an error; it is the no-op above.
pub fn copy(source: &Message, target: &mut Message, path: &str) -> Result<(), Error> {
    copy_to(source, target, path, path)
}

/// [`copy`], where the value lands somewhere other than where it came from.
///
/// The PIMS mapping needs this: `PD1-4[1].1` in the source becomes `PD1-3.3`
/// in the target (`spec/09-transformers.md` §5.4).
///
/// # Errors
///
/// As [`copy`].
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::{copy_to, read};
///
/// let source = ihb_validation::parse("MSH|^~\\&|252\rPID|1||ABC")?;
/// let mut target = ihb_validation::parse("MSH|^~\\&|252\rPID|1")?;
///
/// copy_to(&source, &mut target, "PID-3", "PID-4")?;
/// assert_eq!(read(&target, "PID-4"), "ABC");
/// # Ok(())
/// # }
/// ```
pub fn copy_to(source: &Message, target: &mut Message, from: &str, to: &str) -> Result<(), Error> {
    // Repetition by repetition, never as one value.
    //
    // `Message::set` escapes what it is given, which is correct: a `~`
    // inside a value is data and must survive as an escape sequence. But it
    // means writing a whole field back as `"555-1111~555-2222"` produces
    // ONE repetition containing a literal tilde rather than two
    // repetitions, silently losing a phone number or an identifier. The
    // Python copied "rep-by-rep" for exactly this reason
    // (`copy_segment_fields_in_range`).
    //
    // A path that already pins down a repetition, or goes deeper than the
    // field, has nothing to iterate and is written directly.
    if is_field_path(from) {
        copy_whole_field(source, target, from, to);
        return Ok(());
    }

    // A component or a repetition is structure as well, one level down:
    // `set` would turn the `&` of `ANN&X` into `\T\` (§2.2.2e).
    if let Some(text) = structure_at(source, target, from, to) {
        return if text.is_empty() {
            Ok(()) // §2.1 — nothing to say leaves the target untouched.
        } else {
            target.set_er7(to, &text)
        };
    }

    // An explicit null decodes to the empty string, so `read_some` reports
    // nothing and the copy would drop it. The two mean opposite things —
    // "clear what you hold" against "I am saying nothing" — and PIMS sends
    // `""` in `PID-5.3` on every message.
    if is_explicit_null(source, from) {
        return target.set_null(to);
    }

    read_some(source, from).map_or(Ok(()), |value| target.set(to, &value))
}

/// The encoded text at `from`, in the target's delimiters, when `from` and
/// `to` name the same level and that level still has structure below it
/// (`spec/09-transformers.md` §2.2.2e).
///
/// `None` when the copy is of a value rather than of structure: a
/// subcomponent, or a move to a different level. `Some("")` when the levels
/// match and the source has nothing there.
fn structure_at(source: &Message, target: &Message, from: &str, to: &str) -> Option<String> {
    let (from, to) = (Position::parse(from)?, Position::parse(to)?);
    if from.subcomponent.is_some()
        || to.subcomponent.is_some()
        || from.component.is_some() != to.component.is_some()
    {
        return None;
    }

    let repetition = source
        .raw()
        .segment_at(from.segment, from.occurrence)
        .and_then(|segment| segment.field(from.field))
        .and_then(|field| field.repetition(from.repetition.unwrap_or(1)));
    let Some(repetition) = repetition else {
        return Some(String::new());
    };

    let mut part = from.component.map_or_else(
        || repetition.clone(),
        // The other components are left behind.
        |component| Repetition {
            components: repetition
                .component(component)
                .cloned()
                .into_iter()
                .collect(),
        },
    );
    if part
        .components
        .iter()
        .all(|component| component.subcomponents.iter().all(|s| s.raw.is_empty()))
    {
        return Some(String::new());
    }
    recode(
        std::slice::from_mut(&mut part),
        source.separators(),
        target.separators(),
    );
    Some(part.to_er7(target.separators()))
}

/// Rewrite parsed text from one delimiter set to another
/// (`spec/09-transformers.md` §2.2.2f).
///
/// The structure is already split, so only the leaves change: a character that
/// was data under `from` may be a delimiter under `to`, and an escape sequence
/// is spelt with the escape character of its own message. Token by token rather
/// than decode-then-encode, because decoding leaves `\.br\` and its kind in
/// place and encoding would then escape their backslashes.
fn recode(repetitions: &mut [Repetition], from: &Separators, to: &Separators) {
    let same = from.field == to.field
        && from.component == to.component
        && from.repetition == to.repetition
        && from.escape == to.escape
        && from.subcomponent == to.subcomponent;
    if same {
        return; // Byte for byte, which is what the goldens compare.
    }
    for leaf in repetitions
        .iter_mut()
        .flat_map(|repetition| &mut repetition.components)
        .flat_map(|component| &mut component.subcomponents)
    {
        let mut out = String::with_capacity(leaf.raw.len());
        for token in escapes(&leaf.raw, from) {
            match token {
                Escape::Text(text) | Escape::Unterminated(text) => {
                    out.push_str(&escape(text, to));
                }
                sequence => sequence.write_er7(&mut out, to),
            }
        }
        leaf.raw = out;
    }
}

/// How many segments of this name a message has.
///
/// # Examples
///
/// ```
/// let message = ihb_validation::parse("MSH|^~\\&|252\rPID|1\rAL1|1\rAL1|2")?;
/// assert_eq!(ihb_fields::segment_count(&message, "AL1"), 2);
/// assert_eq!(ihb_fields::segment_count(&message, "OBX"), 0);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn segment_count(message: &Message, name: &str) -> usize {
    message
        .segments()
        .filter(|segment| segment.name == name)
        .count()
}

/// The refusal text of `spec/09-transformers.md` §2.2.4. Names no value.
pub const MULTIPLE_PATIENT_GROUPS: &str = "Multiple patient groups are not supported";

/// Whether a message is about more than one patient: more than one `PID`, or
/// more than one `MRG` (`spec/09-transformers.md` §2.2.4).
///
/// Every mapping here addresses *the* `PID`. Asked before mapping, so the
/// second patient is refused rather than dropped without a word.
///
/// # Examples
///
/// ```
/// use ihb_fields::has_multiple_patient_groups;
///
/// let one = ihb_validation::parse("MSH|^~\\&|252\rPID|1\rMRG|A")?;
/// assert!(!has_multiple_patient_groups(&one));
///
/// let two = ihb_validation::parse("MSH|^~\\&|252\rPID|1\rMRG|A\rPID|2\rMRG|B")?;
/// assert!(has_multiple_patient_groups(&two));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn has_multiple_patient_groups(message: &Message) -> bool {
    segment_count(message, "PID") > 1 || segment_count(message, "MRG") > 1
}

/// The segments of a source that `names` lists, one entry per occurrence, in
/// the order of `names` (`spec/09-transformers.md` §2.2.3).
///
/// `IN1`, `IN2` and `IN3` are one repeating group in HL7, so they are placed
/// together where the first of them is listed and keep their source order:
/// sorting them by name would part an `IN2` from the `IN1` it extends.
///
/// # Examples
///
/// ```
/// let source = ihb_validation::parse(
///     "MSH|^~\\&|252\rIN1|1\rIN2|1\rIN1|2\rIN2|2\rAL1|1\rOBX|1\rAL1|2\rZZZ|1",
/// )?;
///
/// assert_eq!(
///     ihb_fields::listed_segments(&source, &["OBX", "AL1", "IN1", "IN2", "IN3"]),
///     ["OBX", "AL1", "AL1", "IN1", "IN2", "IN1", "IN2"]
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use]
pub fn listed_segments<'a>(source: &'a Message, names: &[&str]) -> Vec<&'a str> {
    let mut found: Vec<(usize, &str)> = source
        .segments()
        .filter(|segment| names.contains(&segment.name.as_str()))
        .filter_map(|segment| {
            let name = segment.name.as_str();
            let group = if matches!(name, "IN2" | "IN3") && names.contains(&"IN1") {
                "IN1"
            } else {
                name
            };
            let rank = names.iter().position(|listed| *listed == group)?;
            Some((rank, name))
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank); // Stable: source order within a rank.
    found.into_iter().map(|(_, name)| name).collect()
}

/// Copy one occurrence of a segment onto the same occurrence in the target,
/// whole (`spec/09-transformers.md` §2.2.3). `occurrence` is 1-based.
///
/// Trailing empty fields are left behind, so none are invented. Returns
/// whether it was written: `false` when either message has no such occurrence.
///
/// # Examples
///
/// ```
/// use ihb_fields::copy_segment;
///
/// let source = ihb_validation::parse("MSH|^~\\&|252\rAL1|1|DA\rAL1|2|FA||")?;
/// let mut target = ihb_validation::parse("MSH|^~\\&|252\rAL1|\rAL1|")?;
///
/// assert!(copy_segment(&source, &mut target, "AL1", 1));
/// assert!(copy_segment(&source, &mut target, "AL1", 2));
/// assert_eq!(target.to_er7(), "MSH|^~\\&|252\rAL1|1|DA\rAL1|2|FA");
///
/// assert!(!copy_segment(&source, &mut target, "AL1", 3));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn copy_segment(source: &Message, target: &mut Message, name: &str, occurrence: usize) -> bool {
    let Some(segment) = source.segment_at(name, occurrence) else {
        return false;
    };
    let mut fields = segment.fields.clone();
    while fields
        .last()
        .is_some_and(|field| field.repetitions.is_empty())
    {
        fields.pop();
    }
    let to = *target.separators();
    for field in &mut fields {
        recode(&mut field.repetitions, source.separators(), &to);
    }
    let Some(slot) = target.raw_mut().segment_at_mut(name, occurrence) else {
        return false;
    };
    slot.fields = fields;
    true
}

/// Copy a whole field by cloning its parsed structure.
///
/// # Why not write the value back
///
/// Because [`Message::set`] escapes, and escaping is right for a *value*
/// and wrong for *encoded text*. A field read as one string comes back
/// carrying its own separators — `8888888^^^252^PI~4444444444^^^NHS^NH` —
/// and writing that through `set` produces
/// `8888888\S\\S\\S\252\S\PI\R\…`: one repetition, one component,
/// every separator turned into an escape sequence. The message still parses.
/// It just says something entirely different, and MPI receives an
/// identifier that is one long nonsense string.
///
/// `spec/09-transformers.md` §2.2.1 states this for the repetition
/// separator. It is the same defect for `^` and `&`, and repetition-by-
/// repetition copying does not fix those — the separators are *inside* each
/// repetition.
///
/// So the field is not re-encoded at all. The parsed `er7::Field` is
/// cloned from source to target, which cannot lose or add a separator
/// because no text is written. The one exception is a source with other
/// delimiters, whose leaves are re-encoded (`recode`, §2.2.2f).
fn copy_whole_field(source: &Message, target: &mut Message, from: &str, to: &str) {
    let Some((from_segment, from_index)) = split_field_path(from) else {
        return;
    };
    let Some((to_segment, to_index)) = split_field_path(to) else {
        return;
    };

    let Some(field) = source
        .raw()
        .segment(from_segment)
        .and_then(|segment| segment.field(from_index))
    else {
        // §2.1 — a source that has nothing leaves the target untouched.
        return;
    };
    if field.repetitions.is_empty() {
        return;
    }

    let mut field = field.clone();
    recode(
        &mut field.repetitions,
        source.separators(),
        target.separators(),
    );
    let Some(segment) = target.raw_mut().segment_at_mut(to_segment, 1) else {
        return;
    };
    if segment.fields.len() < to_index {
        segment
            .fields
            .resize(to_index, hl7_2::er7::Field::default());
    }
    // Index 0 is not a field (they are 1-based): no-op, like every other
    // unusable path here, rather than an underflow.
    let Some(slot) = to_index
        .checked_sub(1)
        .and_then(|at| segment.fields.get_mut(at))
    else {
        return;
    };
    *slot = field;
}

/// `PID-13` becomes `("PID", 13)`. `None` for anything else.
///
/// The index is 1-based, as in the mapping tables. `None` (not a panic) for
/// a component path such as `PID-13.1` or a non-numeric index, so a typo in
/// a table row degrades to a no-op rather than aborting a clinical message.
fn split_field_path(path: &str) -> Option<(&str, usize)> {
    let (segment, index) = path.split_once('-')?;
    Some((segment, index.parse().ok()?))
}

/// Whether a path names a whole field, rather than a component, a
/// subcomponent, or one pinned repetition.
///
/// `PID-13` is a field; `PID-13.1`, `PID-13[2]` and `PID-5.1.1` are not.
/// Only a whole field can have repetitions to walk.
fn is_field_path(path: &str) -> bool {
    !path.contains('.') && !path.contains('[')
}

/// Copy a run of fields from one segment to another, inclusive of both ends.
///
/// The Python's `copy_segment_fields_in_range`, and the mapping tables'
/// **copy range a..=b**. Every repetition of every field is preserved,
/// because the field is copied whole — separators included — rather than
/// component by component.
///
/// An empty field in the range is skipped rather than written as empty, so
/// this composes with [`copy`]'s rule.
///
/// # Errors
///
/// [`Error`] when a target path cannot be written.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::{copy_range, read};
///
/// let source = ihb_validation::parse("MSH|^~\\&|252\rPID|1|A|B|C|D")?;
/// let mut target = ihb_validation::parse("MSH|^~\\&|252\rPID|")?;
///
/// // PID-2 to PID-4; PID-5 is left behind.
/// copy_range(&source, &mut target, "PID", 2, 4)?;
///
/// assert_eq!(read(&target, "PID-2"), "A");
/// assert_eq!(read(&target, "PID-4"), "C");
/// assert_eq!(read(&target, "PID-5"), "");
/// # Ok(())
/// # }
/// ```
pub fn copy_range(
    source: &Message,
    target: &mut Message,
    segment: &str,
    start: usize,
    end: usize,
) -> Result<(), Error> {
    for index in start..=end {
        let path = format!("{segment}-{index}");
        copy(source, target, &path)?;
    }
    Ok(())
}

/// The distinct assigning-authority codes in a `PID` field, in first-seen
/// order.
///
/// The Python's `get_cx_4_hd_1_segment_codes_from_pid_field`. Each
/// repetition of the field contributes its `CX.4.1`; blanks are skipped and
/// duplicates are dropped, keeping the order they first appeared in.
///
/// Feeds the MPI routing properties of `spec/03-message-bus.md` §4 and the
/// `mpi` flow's validation in `spec/07-hl7-server.md` §3.3.2.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::authority_codes;
///
/// let message = ihb_validation::parse(
///     "MSH|^~\\&|252\r\
///      PID|1||8888888^^^252^PI~4444444444^^^NHS^NH~9999^^^252^PI",
/// )?;
///
/// // 252 appears twice and is reported once, in the order it first arrived.
/// assert_eq!(authority_codes(&message, 3), ["252", "NHS"]);
/// assert!(authority_codes(&message, 2).is_empty());
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn authority_codes(message: &Message, field: usize) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();

    for value in repetitions(message, &format!("PID-{field}")) {
        // Component 4 of a CX is the assigning authority; its first
        // subcomponent is the namespace id. Split rather than re-query,
        // because `repetitions` has already pinned down which repetition
        // each value came from and a path query would lose that.
        let Some(authority) = value.split('^').nth(3) else {
            continue;
        };
        let code = authority.split('&').next().unwrap_or(authority).trim();

        if !code.is_empty() && !codes.iter().any(|seen| seen == code) {
            codes.push(code.to_string());
        }
    }

    codes
}

/// Wrap a list of codes in pipes, for a Service Bus routing property.
///
/// Implements `spec/03-message-bus.md` §4.1.
///
/// The leading and trailing pipes are not decoration. The dashboard and the
/// message store query these properties with SQL `LIKE '%|108|%'`, and
/// without the delimiters `108` would match inside `1108` and `1084`. An
/// empty list renders as `""` rather than `"||"`, so an absent value is
/// absent rather than matching every query for the empty code.
///
/// # Examples
///
/// ```
/// use ihb_fields::pipe_wrap;
///
/// assert_eq!(pipe_wrap(&["252".to_string(), "109".to_string()]), "|252|109|");
/// assert_eq!(pipe_wrap(&["108".to_string()]), "|108|");
/// assert_eq!(pipe_wrap(&[]), "");
///
/// // The reason for the delimiters:
/// let wrapped = pipe_wrap(&["1084".to_string()]);
/// assert!(!wrapped.contains("|108|"));
/// ```
#[must_use]
pub fn pipe_wrap(values: &[String]) -> String {
    if values.is_empty() {
        String::new()
    } else {
        format!("|{}|", values.join("|"))
    }
}

/// HL7's explicit null: two literal double-quote characters.
///
/// It means "clear the value you hold", which is the opposite of an empty
/// field's "I am saying nothing about this". `hl7-2`'s
/// [`Message::get`](hl7_2::Message::get) decodes it to the empty string —
/// correctly, since decoded it *is* empty — so a reader that only asks for
/// the value cannot tell the two apart.
pub const EXPLICIT_NULL: &str = "\"\"";

/// Whether the value at `path` is HL7's explicit null.
///
/// Reads the parsed structure rather than the decoded value, because
/// decoding is exactly what loses the distinction.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::{is_explicit_null, read};
///
/// let message = ihb_validation::parse("MSH|^~\\&|252\rPID|1|\"\"||X")?;
///
/// // Both read as empty...
/// assert_eq!(read(&message, "PID-2"), "");
/// assert_eq!(read(&message, "PID-3"), "");
///
/// // ...but only one is a null.
/// assert!(is_explicit_null(&message, "PID-2"));
/// assert!(!is_explicit_null(&message, "PID-3"));
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn is_explicit_null(message: &Message, path: &str) -> bool {
    raw_at(message, path).is_some_and(|raw| raw == EXPLICIT_NULL)
}

/// The undecoded text at `path`, for the handful of decisions that cannot
/// be made from the decoded value.
///
/// Handles the path shapes the mapping tables of
/// `spec/09-transformers.md` use: `SEG-N`, `SEG-N[R]`, `SEG-N.C`,
/// `SEG-N[R].C`, `SEG-N.C.S` and `SEG-N[R].C.S`, and `SEG[O]` for the O-th
/// segment of that name.
fn raw_at<'a>(message: &'a Message, path: &str) -> Option<&'a str> {
    let at = Position::parse(path)?;
    let field = message
        .raw()
        .segment_at(at.segment, at.occurrence)?
        .field(at.field)?;
    let repetition = field.repetition(at.repetition.unwrap_or(1))?;
    // Absent means the first (`§3`); a supplied 0 is not a position, so it
    // reads as nothing, never as an underflow.
    let component = repetition.component(at.component.unwrap_or(1))?;
    let subcomponent = component.subcomponent(at.subcomponent.unwrap_or(1))?;

    Some(&subcomponent.raw)
}

/// A mapping-table path, split into its 1-based positions.
struct Position<'a> {
    /// The segment name, e.g. `PID`.
    segment: &'a str,
    /// `NK1[2]`: which segment of that name; the first when not given.
    occurrence: usize,
    /// The field number.
    field: usize,
    /// `[R]`, when the path pins one down.
    repetition: Option<usize>,
    /// `.C`, when the path goes that deep.
    component: Option<usize>,
    /// `.C.S`, when the path goes that deep.
    subcomponent: Option<usize>,
}

impl<'a> Position<'a> {
    /// `None` for anything that is not one of the shapes [`raw_at`] lists.
    fn parse(path: &'a str) -> Option<Self> {
        let (segment, rest) = path.split_once('-')?;
        let (segment, occurrence) = match segment.split_once('[') {
            Some((name, occurrence)) => (name, occurrence.trim_end_matches(']').parse().ok()?),
            None => (segment, 1),
        };
        let mut parts = rest.split('.');

        let field_part = parts.next()?;
        let (field, repetition) = match field_part.split_once('[') {
            Some((index, repetition)) => (
                index.parse().ok()?,
                Some(repetition.trim_end_matches(']').parse().ok()?),
            ),
            None => (field_part.parse().ok()?, None),
        };

        Some(Self {
            segment,
            occurrence,
            field,
            repetition,
            component: parts.next().and_then(|part| part.parse().ok()),
            subcomponent: parts.next().and_then(|part| part.parse().ok()),
        })
    }
}

/// Drop trailing empty components and subcomponents from every field.
///
/// Implements the normalisation the Python's `hl7apy` performs on the way
/// out, which `spec/09-transformers.md` §6.6 compares against byte for
/// byte.
///
/// # What it does
///
/// Within each repetition, a run of empty components at the **end** carries
/// no information and is removed. The same applies to subcomponents within
/// a component. Repetitions themselves are left alone.
///
/// ```text
/// ^^W00000^   becomes  ^^W00000     a trailing empty component
/// ^^          becomes  (empty)      every component empty
/// A^^H~^^^^^^ becomes  A^^H~        the second repetition empties
/// ```
///
/// # Why this exists rather than living in the serialiser
///
/// `er7` renders a message exactly as it parsed it, and that faithfulness
/// is the right default — it is what lets `hl7-server` forward a message
/// byte for byte (`spec/07-hl7-server.md` §9.8). A transformer is the one
/// place that *builds* a message rather than passing one through, and there
/// the trailing separators are an artefact of how it was built rather than
/// something a sender wrote.
///
/// Nothing is lost: HL7 states that trailing component delimiters are not
/// significant, so `^^W00000^` and `^^W00000` are the same value to every
/// conformant reader, MPI included.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::trim_trailing_separators;
///
/// let mut message = ihb_validation::parse("MSH|^~\\&|252\rPD1|||^^W00000^|G999999")?;
/// trim_trailing_separators(&mut message);
///
/// assert_eq!(message.to_er7(), "MSH|^~\\&|252\rPD1|||^^W00000|G999999");
/// # Ok(())
/// # }
/// ```
///
/// A repetition whose every component is empty becomes empty, but the
/// repetition itself stays — losing it would change how many identifiers a
/// field carries:
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::trim_trailing_separators;
///
/// let mut message = ihb_validation::parse("MSH|^~\\&|252\rPID|||A^^H~^^^^^^")?;
/// trim_trailing_separators(&mut message);
///
/// assert_eq!(message.to_er7(), "MSH|^~\\&|252\rPID|||A^^H~");
/// # Ok(())
/// # }
/// ```
pub fn trim_trailing_separators(message: &mut Message) {
    for segment in &mut message.raw_mut().segments {
        for field in &mut segment.fields {
            for repetition in &mut field.repetitions {
                for component in &mut repetition.components {
                    while component
                        .subcomponents
                        .last()
                        .is_some_and(|last| last.raw.is_empty())
                    {
                        component.subcomponents.pop();
                    }
                }
                while repetition
                    .components
                    .last()
                    .is_some_and(|last| last.subcomponents.iter().all(|s| s.raw.is_empty()))
                {
                    repetition.components.pop();
                }
            }
        }
    }
}

/// Make sure a field has at least `count` repetitions, adding empty ones.
///
/// # Why an empty repetition is worth keeping
///
/// The Python's mappers create a destination repetition per source
/// repetition unconditionally (`new_segment.add_field(...)`), so a source
/// field ending in `~` — an empty last repetition — keeps it. [`copy`]
/// alone will not: it declines to write an empty value (§2.1 of
/// `spec/09-transformers.md`), so the repetition never comes into
/// existence and the rendered field is one `~` shorter.
///
/// That difference is visible to MPI. A repeating field's *count* is
/// information: `PID-13` with four repetitions where the fourth is blank
/// says something different from one with three.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::{ensure_repetitions, repetitions};
///
/// let mut message = ihb_validation::parse("MSH|^~\\&|252\rPID|||A")?;
/// ensure_repetitions(&mut message, "PID-3", 3);
///
/// assert_eq!(message.to_er7(), "MSH|^~\\&|252\rPID|||A~~");
/// assert_eq!(repetitions(&message, "PID-3").len(), 3);
/// # Ok(())
/// # }
/// ```
///
/// It never removes one, so a target that already has more keeps them:
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_fields::ensure_repetitions;
///
/// let mut message = ihb_validation::parse("MSH|^~\\&|252\rPID|||A~B~C")?;
/// ensure_repetitions(&mut message, "PID-3", 1);
///
/// assert_eq!(message.to_er7(), "MSH|^~\\&|252\rPID|||A~B~C");
/// # Ok(())
/// # }
/// ```
pub fn ensure_repetitions(message: &mut Message, path: &str, count: usize) {
    let Some((name, index)) = split_field_path(path) else {
        return;
    };
    let Some(segment) = message.raw_mut().segment_at_mut(name, 1) else {
        return;
    };
    if segment.fields.len() < index {
        segment.fields.resize(index, hl7_2::er7::Field::default());
    }
    let Some(field) = index
        .checked_sub(1)
        .and_then(|at| segment.fields.get_mut(at))
    else {
        return;
    };
    if field.repetitions.len() < count {
        field
            .repetitions
            .resize(count, hl7_2::er7::Repetition::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream `5673db8` (`hl7apy_fidelity`): hl7apy re-rendered a numeric
    /// field through `Decimal`, so `PID-3` `1000000001^03^^^NI` came out as
    /// `^3^`, and still does, because nothing installs that patch
    /// (`docs/upstream/hl7apy-fidelity-not-installed.md`). The Hub passes
    /// values through; one it did not set must not change. This parser keeps the text, and this pins it, including the
    /// forms a number would not render back as (`03`, `0003`, `+5`).
    #[test]
    fn numeric_looking_values_keep_their_text() -> Result<(), Box<dyn std::error::Error>> {
        let source = concat!(
            "MSH|^~\\&|252|252|100|100|20260729095037||ADT^A28^ADT_A05|MSG1|P|2.5\r",
            "PID|1||1000000001^03^^^NI~0003^+5^^^X||SURNAME^FORENAME||19990101|M\r",
        );
        let message = ihb_validation::parse(source)?;

        assert_eq!(read(&message, "PID-3.2"), "03");
        assert_eq!(read(&message, "PID-3.1"), "1000000001");
        assert_eq!(repetitions(&message, "PID-3")[1], "0003^+5^^^X");
        assert!(message.to_er7().contains("1000000001^03^^^NI~0003^+5^^^X"));
        Ok(())
    }

    /// A message with the shapes the mapping tables actually meet.
    const MESSAGE: &str = concat!(
        "MSH|^~\\&|252|252|100|100|20260729095037||ADT^A28^ADT_A05|MSG1|P|2.5\r",
        "PID|1||8888888^^^252^PI~4444444444^^^NHS^NH||SURNAME^FORENAME^M||19990101|M|||",
        "99 ROAD^PLACE^CITY^COUNTY^SA99 1XX||555-1111~555-2222\r",
        "PV1||N"
    );

    fn message() -> Message {
        ihb_validation::parse(MESSAGE).expect("the fixture parses")
    }

    fn blank() -> Message {
        ihb_validation::parse("MSH|^~\\&|||||||ADT^A28|MSG2|P|2.5\rPID|")
            .expect("the fixture parses")
    }

    #[test]
    fn reading_a_present_field_gives_its_value() {
        // spec/09-transformers.md §2.3
        let message = message();
        assert_eq!(read(&message, "MSH-3"), "252");
        assert_eq!(read(&message, "PID-5.1"), "SURNAME");
        assert_eq!(read(&message, "PID-7"), "19990101");
    }

    /// RCA-INT-1: positions are 1-based, so a 0 is nothing, never an underflow.
    #[test]
    fn a_zero_position_reads_as_nothing_and_writes_nowhere() {
        let mut message = message();
        for path in ["PID-0", "PID-5.0", "PID-5.1.0", "PID-5.0.1"] {
            assert_eq!(read(&message, path), "", "{path}");
        }
        let before = message.to_er7();
        ensure_repetitions(&mut message, "PID-0", 3);
        let source = ihb_validation::parse(MESSAGE).expect("the fixture parses");
        let _ = copy_to(&source, &mut message, "PID-5", "PID-0");
        assert_eq!(message.to_er7(), before, "nothing was written");
    }

    #[test]
    fn reading_anything_absent_gives_empty_rather_than_failing() {
        // spec/09-transformers.md §2.3 — the whole reason this exists.
        let message = message();
        assert_eq!(read(&message, "PID-99"), "");
        assert_eq!(read(&message, "ZZZ-1"), "");
        assert_eq!(read(&message, "PID-5.99"), "");
    }

    #[test]
    fn a_malformed_path_reads_as_empty_rather_than_panicking() {
        // A mapping-table path is a constant; a bad one is caught by this
        // crate's tests, not by a message at three in the morning.
        let message = message();
        assert_eq!(read(&message, "PID-0"), "");
        assert_eq!(read(&message, "nonsense"), "");
    }

    #[test]
    fn read_some_tells_absent_from_present_but_empty() {
        let message = ihb_validation::parse("MSH|^~\\&|252\rPID|1||^^^NHS").unwrap();
        assert_eq!(read_some(&message, "MSH-3").as_deref(), Some("252"));
        assert_eq!(read_some(&message, "PID-3.1"), None);
        assert_eq!(read_some(&message, "PID-99"), None);
    }

    #[test]
    fn every_repetition_is_reported() {
        // spec/09-transformers.md §4.3, §5.3 — PID-13, every repetition.
        let message = message();
        assert_eq!(repetitions(&message, "PID-13"), ["555-1111", "555-2222"]);
    }

    #[test]
    fn a_field_with_no_repetitions_reports_one_value() {
        let message = message();
        assert_eq!(repetitions(&message, "PID-7"), ["19990101"]);
    }

    #[test]
    fn copying_a_present_value_writes_it() {
        // spec/09-transformers.md §2.1
        let source = message();
        let mut target = blank();
        copy(&source, &mut target, "PID-5.1").unwrap();
        assert_eq!(read(&target, "PID-5.1"), "SURNAME");
    }

    #[test]
    fn copying_an_absent_value_leaves_the_target_alone() {
        // spec/09-transformers.md §2.1 — the rule the mapping tables lean on.
        let source = message();
        let mut target = blank();

        set(&mut target, "PID-3.4.1", "NHS").unwrap();
        copy(&source, &mut target, "PID-99").unwrap();

        assert_eq!(
            read(&target, "PID-3.4.1"),
            "NHS",
            "an absent source must not clear a default"
        );
    }

    #[test]
    fn copying_an_empty_value_leaves_the_target_alone() {
        // Present-but-empty counts as nothing to copy, as in the Python:
        // `if not field_content: return False`.
        let source = ihb_validation::parse("MSH|^~\\&|252\rPID|1||").unwrap();
        let mut target = blank();

        set(&mut target, "PID-3", "KEEP").unwrap();
        copy(&source, &mut target, "PID-3").unwrap();

        assert_eq!(read(&target, "PID-3"), "KEEP");
    }

    #[test]
    fn copying_can_land_somewhere_else() {
        // spec/09-transformers.md §5.4 — PD1-4[1].1 becomes PD1-3.3.
        let source = message();
        let mut target = blank();
        copy_to(&source, &mut target, "PID-5.1", "PID-6.1").unwrap();
        assert_eq!(read(&target, "PID-6.1"), "SURNAME");
    }

    #[test]
    fn a_range_copies_both_ends_inclusively() {
        // spec/09-transformers.md §2.2
        let source = ihb_validation::parse("MSH|^~\\&|252\rPID|1|A|B|C|D").unwrap();
        let mut target = blank();

        copy_range(&source, &mut target, "PID", 2, 4).unwrap();

        assert_eq!(read(&target, "PID-2"), "A");
        assert_eq!(read(&target, "PID-3"), "B");
        assert_eq!(read(&target, "PID-4"), "C");
        assert_eq!(read(&target, "PID-5"), "", "PID-5 is outside the range");
    }

    #[test]
    fn a_range_preserves_repetitions() {
        // spec/09-transformers.md §2.2 — "repetition by repetition".
        let source = message();
        let mut target = blank();

        copy_range(&source, &mut target, "PID", 13, 13).unwrap();

        assert_eq!(repetitions(&target, "PID-13"), ["555-1111", "555-2222"]);
    }

    #[test]
    fn a_copied_field_does_not_collapse_its_repetitions_on_the_wire() {
        // The defect this crate exists to avoid, and the reason `copy_to`
        // walks repetitions. Writing a whole field back through `set`
        // escapes the repetition separator, turning two phone numbers into
        // one nonsense value. The rendered message is what reaches the
        // wire, so that is what this asserts on.
        let source = message();
        let mut target = blank();

        copy(&source, &mut target, "PID-13").unwrap();

        let rendered = target.to_er7();
        assert!(
            rendered.contains("555-1111~555-2222"),
            "repetitions were collapsed: {rendered}"
        );
        assert!(
            !rendered.contains(r"\R\"),
            "the repetition separator was written as escaped data: {rendered}"
        );
    }

    #[test]
    fn a_copied_field_keeps_its_repetitions_addressable() {
        // Not just on the wire: a later mapper reading the target must see
        // two repetitions, not one value with a tilde in it.
        let source = message();
        let mut target = blank();

        copy(&source, &mut target, "PID-13").unwrap();

        assert_eq!(repetitions(&target, "PID-13"), ["555-1111", "555-2222"]);
    }

    #[test]
    fn only_a_whole_field_has_repetitions_to_walk() {
        assert!(is_field_path("PID-13"));
        assert!(!is_field_path("PID-13.1"));
        assert!(!is_field_path("PID-13[2]"));
        assert!(!is_field_path("PID-5.1.1"));
    }

    #[test]
    fn a_component_copy_still_goes_through_the_direct_path() {
        // A component cannot repeat, so it must not be routed through the
        // repetition walk — which would address `PID-5.1[1]` and mean
        // something different.
        let source = message();
        let mut target = blank();

        copy(&source, &mut target, "PID-5.1").unwrap();

        assert_eq!(read(&target, "PID-5.1"), "SURNAME");
    }

    #[test]
    fn a_component_copy_keeps_its_subcomponents() {
        // spec/09-transformers.md §2.2.2e — `set` would write `ANN\T\X`.
        let source = ihb_validation::parse("MSH|^~\\&|252\rPID|||||SMITH^ANN&X^\"\"").unwrap();
        let mut target = blank();

        for path in ["PID-5.1", "PID-5.2", "PID-5.3", "PID-5.4"] {
            copy(&source, &mut target, path).unwrap();
        }

        assert!(
            target.to_er7().ends_with("PID|||||SMITH^ANN&X^\"\""),
            "{}",
            target.to_er7()
        );
    }

    #[test]
    fn a_pinned_repetition_copy_keeps_its_components() {
        // spec/09-transformers.md §2.2.2e.
        let source = ihb_validation::parse("MSH|^~\\&|252|||||||||2.5^GBR").unwrap();
        let mut target = blank();

        copy(&source, &mut target, "MSH-12[1]").unwrap();

        assert_eq!(read(&target, "MSH-12.2"), "GBR");
    }

    #[test]
    fn a_copy_into_a_deeper_level_still_escapes() {
        // spec/09-transformers.md §2.2.2e and §5.3 — `PID-11.1` to
        // `PID-11.1.1`: there is no level left for `&` to divide.
        let source = ihb_validation::parse("MSH|^~\\&|252\rPID|||||||||||1 A&B").unwrap();
        let mut target = blank();

        copy_to(&source, &mut target, "PID-11.1", "PID-11.1.1").unwrap();

        assert_eq!(read(&target, "PID-11.1.1"), "1 A&B");
        assert!(target.to_er7().contains(r"1 A\T\B"), "{}", target.to_er7());
    }

    #[test]
    fn a_source_with_other_delimiters_is_re_encoded() {
        // spec/09-transformers.md §2.2.2f — `|` is data to this sender, and
        // `$` is data to us. Whole field, component and whole segment.
        let source =
            ihb_validation::parse("MSH$%~/&$252\rPID$$$$$O|BRIEN%A/F/B&C%/.br/\rAL1$1$X|Y")
                .unwrap();

        let mut field = blank();
        copy(&source, &mut field, "PID-5").unwrap();
        let mut component = blank();
        for path in ["PID-5.1", "PID-5.2", "PID-5.3"] {
            copy(&source, &mut component, path).unwrap();
        }
        for target in [&field, &component] {
            assert_eq!(read(target, "PID-5.1"), "O|BRIEN");
            assert_eq!(read(target, "PID-5.2.1"), "A|B", "the separator as data");
            assert_eq!(read(target, "PID-5.2.2"), "C");
            assert!(
                target
                    .to_er7()
                    .ends_with(r"PID|||||O\F\BRIEN^A\F\B&C^\.br\"),
                "{}",
                target.to_er7()
            );
        }

        let mut segment = ihb_validation::parse("MSH|^~\\&|252\rAL1|").unwrap();
        assert!(copy_segment(&source, &mut segment, "AL1", 1));
        assert!(segment.to_er7().ends_with(r"AL1|1|X\F\Y"));
    }

    #[test]
    fn a_range_skips_gaps_without_writing_empties() {
        let source = ihb_validation::parse("MSH|^~\\&|252\rPID|1||B").unwrap();
        let mut target = blank();

        set(&mut target, "PID-2", "KEEP").unwrap();
        copy_range(&source, &mut target, "PID", 2, 3).unwrap();

        assert_eq!(read(&target, "PID-2"), "KEEP", "the gap did not clear it");
        assert_eq!(read(&target, "PID-3"), "B");
    }

    #[test]
    fn authority_codes_are_deduplicated_in_first_seen_order() {
        // spec/03-message-bus.md §4, spec/07-hl7-server.md §3.3.2.
        let message = ihb_validation::parse(
            "MSH|^~\\&|252\rPID|1||8888888^^^252^PI~4444444444^^^NHS^NH~9999^^^252^PI",
        )
        .unwrap();
        assert_eq!(authority_codes(&message, 3), ["252", "NHS"]);
    }

    #[test]
    fn authority_codes_skip_repetitions_without_one() {
        let message =
            ihb_validation::parse("MSH|^~\\&|252\rPID|1||8888888^^^^PI~4444444444^^^NHS^NH")
                .unwrap();
        assert_eq!(authority_codes(&message, 3), ["NHS"]);
    }

    #[test]
    fn authority_codes_of_a_missing_field_are_empty() {
        // The MPI outbound validation depends on this being empty rather
        // than an error: spec/07-hl7-server.md §3.3.2.
        let message = message();
        assert_eq!(authority_codes(&message, 2), [] as [std::string::String; 0]);
        assert_eq!(
            authority_codes(&message, 99),
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn pipe_wrapping_delimits_both_ends() {
        // spec/03-message-bus.md §4.1
        assert_eq!(pipe_wrap(&["252".into(), "109".into()]), "|252|109|");
        assert_eq!(pipe_wrap(&["108".into()]), "|108|");
    }

    #[test]
    fn pipe_wrapping_an_empty_list_gives_an_empty_string() {
        // spec/03-message-bus.md §4.1 — not "||", which would match a
        // query for the empty code.
        assert_eq!(pipe_wrap(&[]), "");
    }

    #[test]
    fn pipe_wrapping_stops_a_substring_match() {
        // The entire reason the delimiters exist.
        assert!(!pipe_wrap(&["1084".into()]).contains("|108|"));
        assert!(!pipe_wrap(&["1108".into()]).contains("|108|"));
        assert!(pipe_wrap(&["108".into()]).contains("|108|"));
    }
}
