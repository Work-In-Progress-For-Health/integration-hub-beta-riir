//! Which text out of a message an error may name.
//!
//! Implements `spec/06-validation.md` §8.2a.
//!
//! A segment tag, a message structure and an HL7 version are codes, not
//! patient data, and naming them is what makes an error useful. But they are
//! also *text the sender wrote*: a line of a wrapped address where a segment
//! should start has a "tag" too. So each is named only when it has the shape
//! of the code it should be, and otherwise [`UNRECOGNISED`] stands in for it.

/// What an error says in place of text that is not the code it should be.
pub const UNRECOGNISED: &str = "unrecognised";

/// Whether every character is an upper-case letter or a digit, and there are
/// `length` of them.
fn is_code(text: &str, length: std::ops::RangeInclusive<usize>) -> bool {
    length.contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Whether `text` is shaped like a segment code: `PID`, `PV1`, `ZU1`.
#[must_use]
pub fn is_segment(text: &str) -> bool {
    is_code(text, 3..=3) && text.starts_with(|c: char| c.is_ascii_uppercase())
}

/// `text` if it is shaped like a segment code, else [`UNRECOGNISED`].
///
/// # Examples
///
/// ```
/// use ihb_validation::codes::segment;
///
/// assert_eq!(segment("PV1"), "PV1");
/// assert_eq!(segment("FLAT 2, THE OLD MILL"), "unrecognised");
/// ```
#[must_use]
pub fn segment(text: &str) -> &str {
    if is_segment(text) { text } else { UNRECOGNISED }
}

/// `text` if it is shaped like a message structure or a trigger, else
/// [`UNRECOGNISED`].
///
/// # Examples
///
/// ```
/// use ihb_validation::codes::structure;
///
/// assert_eq!(structure("ADT_A05"), "ADT_A05");
/// assert_eq!(structure("A28"), "A28");
/// assert_eq!(structure("SURNAME_FORENAME"), "unrecognised");
/// ```
#[must_use]
pub fn structure(text: &str) -> &str {
    let known = match text.split_once('_') {
        Some((code, trigger)) => is_code(code, 3..=3) && is_code(trigger, 2..=3),
        None => is_code(text, 3..=3),
    };
    if known { text } else { UNRECOGNISED }
}

/// `text` if it is shaped like an HL7 version, else [`UNRECOGNISED`].
///
/// # Examples
///
/// ```
/// use ihb_validation::codes::version;
///
/// assert_eq!(version("2.5.1"), "2.5.1");
/// assert_eq!(version("1980.01.02"), "unrecognised");
/// ```
#[must_use]
pub fn version(text: &str) -> &str {
    let known = text.split('.').count() <= 4
        && text
            .split('.')
            .all(|part| matches!(part.len(), 1..=2) && part.bytes().all(|b| b.is_ascii_digit()));
    if known { text } else { UNRECOGNISED }
}
