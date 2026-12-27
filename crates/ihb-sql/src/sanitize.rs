//! Redacting values SQL Server echoes into its own messages.
//!
//! Implements `spec/10-senders.md` §7.4 and `spec/12-message-store.md` §2.3
//! (`spec/index.md` §0.8). Upstream: `db_client.py :: sanitize_error_message`
//! (Caldicott principle 3).
//!
//! Some server errors quote the offending parameter: a conversion error
//! (`245`) quotes the value, a duplicate key (`2627`/`2601`) quotes the key,
//! and a truncation (`2628`) quotes the data. When the parameter carries a
//! clinical message or identifier, an unsanitised error would carry patient
//! data into a dead-letter description, alert, or log line.
//!
//! Written by hand rather than with a regex crate so the workspace stays thin
//! (`agents/workspace.md`) and scanning cannot backtrack quadratically on a
//! hostile message.

/// What replaces a redacted value.
const MASK: &str = "***";

/// Redact echoed parameter values from a SQL Server error message (`§7.4`, `§2.3`).
///
/// If a split cannot be proved to land on a UTF-8 boundary inside the text,
/// the **whole message** is replaced with `***` so an unredacted tail cannot
/// leak (`§7.4`, RCA-P-9).
///
/// # Examples
///
/// ```
/// use ihb_sql::sanitize_sql_error;
///
/// assert_eq!(
///     sanitize_sql_error("Conversion failed when converting the varchar value '9999999999' to data type int."),
///     "Conversion failed when converting the varchar value '***' to data type int.",
/// );
/// assert_eq!(
///     sanitize_sql_error("The duplicate key value is (9999999999, DOE (extra))."),
///     "The duplicate key value is (***).",
/// );
/// assert_eq!(sanitize_sql_error(""), "");
/// ```
#[must_use]
pub fn sanitize_sql_error(message: &str) -> String {
    redact(message).unwrap_or_else(|Unsplittable| MASK.to_string())
}

/// The three redactions in turn, or `Unsplittable` if any cut failed.
fn redact(message: &str) -> Result<String, Unsplittable> {
    if message.to_ascii_lowercase().contains("login failed") {
        return Err(Unsplittable);
    }
    let step = redact_parenthesised(message, "the duplicate key value is")?;
    let step = redact_quoted(&step, "truncated value:")?;
    redact_conversion_value(&step)
}

/// A split or arithmetic step that could not be proved safe.
struct Unsplittable;

/// `text` cut at byte `at`.
fn cut(text: &str, at: usize) -> Result<(&str, &str), Unsplittable> {
    text.split_at_checked(at).ok_or(Unsplittable)
}

/// The part of `whole` before its suffix `suffix`.
fn before<'a>(whole: &'a str, suffix: &str) -> Result<&'a str, Unsplittable> {
    let length = whole.len().checked_sub(suffix.len()).ok_or(Unsplittable)?;
    Ok(cut(whole, length)?.0)
}

/// The byte offset of the ASCII `needle` in `haystack`, ignoring ASCII case.
/// A match of ASCII bytes cannot start inside a multi-byte character.
fn find_ignoring_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return None;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// `needle` (case-insensitive), optional whitespace, `(`..`)` becomes `(***)`.
///
/// Tracks nesting depth so nested parentheses inside the echoed key value do
/// not close the mask early.
fn redact_parenthesised(text: &str, needle: &str) -> Result<String, Unsplittable> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = find_ignoring_case(rest, needle) {
        let (head, from_needle) = cut(rest, found)?;
        let (matched, tail) = cut(from_needle, needle.len())?;
        let after_ws = tail.trim_start();
        out.push_str(head);
        out.push_str(matched);
        if let Some(inside) = after_ws.strip_prefix('(') {
            let mut depth = 1usize;
            let mut close_offset = None;
            for (offset, ch) in inside.char_indices() {
                match ch {
                    '(' => {
                        depth = depth.checked_add(1).ok_or(Unsplittable)?;
                    }
                    ')' => {
                        depth = depth.checked_sub(1).ok_or(Unsplittable)?;
                        if depth == 0 {
                            close_offset = Some(offset);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(close) = close_offset {
                out.push_str(before(tail, after_ws)?);
                out.push('(');
                out.push_str(MASK);
                rest = cut(inside, close)?.1;
                if !matches!(rest.trim_end(), ")" | ").") {
                    return Err(Unsplittable);
                }
                continue;
            }
        }
        return Err(Unsplittable);
    }
    out.push_str(rest);
    Ok(out)
}

/// `needle` (case-insensitive), optional whitespace, then a single-quoted
/// string (`''` is an escaped quote) becomes `'***'`.
fn redact_quoted(text: &str, needle: &str) -> Result<String, Unsplittable> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = find_ignoring_case(rest, needle) {
        let (head, from_needle) = cut(rest, found)?;
        let (matched, tail) = cut(from_needle, needle.len())?;
        let after_ws = tail.trim_start();
        out.push_str(head);
        out.push_str(matched);
        let after = after_quoted(after_ws).ok_or(Unsplittable)?;
        if !matches!(after.trim_end(), "" | ".") {
            return Err(Unsplittable);
        }
        out.push_str(before(tail, after_ws)?);
        push_masked_quote(&mut out);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// `'***'`.
fn push_masked_quote(out: &mut String) {
    out.push('\'');
    out.push_str(MASK);
    out.push('\'');
}

/// `converting [the] [type] value '..'`: the quoted text becomes `'***'`.
fn redact_conversion_value(text: &str) -> Result<String, Unsplittable> {
    const NEEDLE: &str = "converting";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = find_ignoring_case(rest, NEEDLE) {
        let (head, from_needle) = cut(rest, found)?;
        let (matched, tail) = cut(from_needle, NEEDLE.len())?;
        out.push_str(head);
        out.push_str(matched);
        if let Some(from_quote) = conversion_quote(tail)? {
            let after = after_quoted(from_quote).ok_or(Unsplittable)?;
            let suffix = after.trim_end().to_ascii_lowercase();
            if !suffix.is_empty() && !suffix.starts_with(" to ") {
                return Err(Unsplittable);
            }
            out.push_str(before(tail, from_quote)?);
            push_masked_quote(&mut out);
            rest = after;
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// The text starting at the opening quote of a `converting ... value '`
/// clause, given the text after `converting`.
fn conversion_quote(text: &str) -> Result<Option<&str>, Unsplittable> {
    let mut rest = text;
    let mut words: Vec<&str> = Vec::new();
    loop {
        let trimmed = rest.trim_start();
        if trimmed.len() == rest.len() {
            return Ok(None);
        }
        let word_length = trimmed
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(trimmed.len());
        if word_length == 0 {
            return Ok(None);
        }
        let (word, after) = cut(trimmed, word_length)?;
        if word.eq_ignore_ascii_case("value") {
            let valid = match words.as_slice() {
                [] | [_] => true,
                [first, _] => first.eq_ignore_ascii_case("the"),
                _ => false,
            };
            let at_quote = after.trim_start();
            let spaced = at_quote.len() != after.len();
            return Ok((valid && spaced && at_quote.starts_with('\'')).then_some(at_quote));
        }
        words.push(word);
        if words.len() > 2 {
            return Ok(None);
        }
        rest = after;
    }
}

/// What follows the single-quoted string at the start of `text` (`''` inside
/// is an escaped quote), or `None` when `text` does not start with one or it
/// is unterminated.
fn after_quoted(text: &str) -> Option<&str> {
    let mut rest = text.strip_prefix('\'')?;
    loop {
        let (_, from_quote) = rest.split_at_checked(rest.find('\'')?)?;
        let after = from_quote.strip_prefix('\'')?;
        match after.strip_prefix('\'') {
            Some(escaped) => rest = escaped,
            None => return Some(after),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversion_failure_is_masked() {
        let raw = "[22018] [Microsoft][ODBC Driver 18 for SQL Server][SQL Server]Conversion failed \
                   when converting the varchar value '9999999999' to data type int.";
        let clean = sanitize_sql_error(raw);
        assert!(!clean.contains("9999999999"), "{clean}");
        assert!(
            clean.contains("converting the varchar value '***' to data type int."),
            "{clean}"
        );
    }

    #[test]
    fn a_duplicate_key_is_masked() {
        let raw = "Violation of PRIMARY KEY constraint 'PK_Msg'. Cannot insert duplicate key in object \
                   'dbo.Messages'. The duplicate key value is (9999999999, DOE, 1980-01-01).";
        let clean = sanitize_sql_error(raw);
        assert!(
            !clean.contains("DOE") && !clean.contains("9999999999"),
            "{clean}"
        );
        assert!(
            clean.contains("The duplicate key value is (***)."),
            "{clean}"
        );
        assert!(clean.contains("'PK_Msg'"), "{clean}");
    }

    #[test]
    fn nested_parentheses_in_duplicate_key_do_not_close_early() {
        let raw =
            "Cannot insert duplicate key. The duplicate key value is (SMITH (JOHN), 9999999999).";
        let clean = sanitize_sql_error(raw);
        assert!(!clean.contains("9999999999"), "{clean}");
        assert!(!clean.contains("SMITH"), "{clean}");
        assert_eq!(
            clean,
            "Cannot insert duplicate key. The duplicate key value is (***)."
        );
    }

    #[test]
    fn a_truncation_is_masked() {
        let raw = "String or binary data would be truncated in table 'DRS.dbo.Messages', column \
                   'Payload'. Truncated value: '<ADT_A39><PID><PID.5>PATIENT_SECRET_DATA</PID.5></PID></ADT_A39>'.";
        let clean = sanitize_sql_error(raw);
        assert!(!clean.contains("PATIENT_SECRET_DATA"), "{clean}");
        assert!(clean.contains("Truncated value: '***'."), "{clean}");
    }

    #[test]
    fn a_doubled_quote_does_not_end_the_value_early() {
        let clean =
            sanitize_sql_error("converting the varchar value 'O''BRIEN-123' to data type int");
        assert_eq!(clean, "converting the varchar value '***' to data type int");
    }

    #[test]
    fn the_optional_words_are_optional() {
        assert_eq!(
            sanitize_sql_error("when converting varchar value 'S3CRET' to int"),
            "when converting varchar value '***' to int"
        );
        assert_eq!(
            sanitize_sql_error("when converting value 'S3CRET' to int"),
            "when converting value '***' to int"
        );
    }

    #[test]
    fn matching_is_case_insensitive() {
        let clean = sanitize_sql_error("THE DUPLICATE KEY VALUE IS (SECRET).");
        assert_eq!(clean, "THE DUPLICATE KEY VALUE IS (***).");
    }

    #[test]
    fn ambiguous_sql_values_are_suppressed() {
        for raw in [
            "converting the varchar value 'SENTINEL",
            "Truncated value: 'O'SENTINEL'.",
            "converting varchar value 'O'SENTINEL' to int",
            "The duplicate key value is (x)SENTINEL).",
            "Login failed for user 'SENTINEL'.",
        ] {
            assert_eq!(sanitize_sql_error(raw), MASK);
        }
    }

    #[test]
    fn a_message_with_nothing_to_hide_is_unchanged() {
        let raw = "Could not find stored procedure 'dbo.prQueueMessage'.";
        assert_eq!(sanitize_sql_error(raw), raw);
        assert_eq!(sanitize_sql_error(""), "");
    }

    #[test]
    fn non_ascii_text_does_not_panic() {
        let raw = "Für 日本 converting the varchar value 'ä' to int, truncated value: 'ö'";
        let clean = sanitize_sql_error(raw);
        assert!(!clean.contains('ä') && !clean.contains('ö'), "{clean}");
    }

    #[test]
    fn whitespace_before_the_bracket_is_kept_and_open_brackets_fail_closed() {
        assert_eq!(
            sanitize_sql_error("the duplicate key value is \t (SECRET)."),
            "the duplicate key value is \t (***)."
        );
        let open = "the duplicate key value is (SECRET never closed";
        assert_eq!(sanitize_sql_error(open), MASK);
    }

    #[test]
    fn every_occurrence_is_masked_not_just_the_first() {
        let clean = sanitize_sql_error(
            "converting varchar value 'A1' x converting the int value 'B2' y truncated value: 'C3'",
        );
        assert!(
            !clean.contains("A1") && !clean.contains("B2") && !clean.contains("C3"),
            "{clean}"
        );
        assert_eq!(clean, MASK, "ambiguous multi-value error");
    }
}
