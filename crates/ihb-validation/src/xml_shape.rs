//! Refusing a v2.xml document the converter would have to guess about.
//!
//! Implements `spec/06-validation.md` §5.4 and §5.10.
//!
//! `hl7-2-from-xml-into-er7` never fails on an element it cannot place. It
//! puts one whose name has no position into the *next free* position, keeps
//! only the first of two components with the same position, and drops text
//! beside child elements and anything below a subcomponent. Each of those
//! turns a sender's mistake into a message that says something the sender did
//! not write, and forwards it. So the document is checked first, and what
//! cannot be placed exactly is refused.
//!
//! No reason here names an element or quotes text: both are the sender's.
//! The location is built only from a checked segment code and positions
//! (`spec/06-validation.md` §8.2a).

use std::collections::BTreeSet;

use hl7_2_from_xml_into_er7::er7::escape::{Escape, escape, escapes};
use hl7_2_from_xml_into_er7::er7::{Field, Message, Segment, Separators};
use hl7_2_from_xml_into_er7::xml::Element;

use crate::codes;
use crate::error::ValidationError;

/// The highest position the converter honours; a higher one it would move.
const MAX_POSITION: usize = 10_000;

/// How many positions a whole document may ask for.
///
/// The converter fills every position below the highest one named, so a
/// component numbered 10,000 costs 10,000. The largest real message is some
/// thousands; this is what stops a small document from asking for gigabytes.
const MAX_SLOTS: usize = 500_000;

/// The segments whose first two fields are the delimiters themselves.
const HEADERS: [&str; 3] = ["MSH", "FHS", "BHS"];

/// A refusal, with a structural reason.
fn refuse<T>(reason: impl std::fmt::Display) -> Result<T, ValidationError> {
    Err(ValidationError::xml(reason))
}

/// Whether the element carries text that is not layout.
fn has_text(node: &Element) -> bool {
    !node.text.trim().is_empty()
}

/// A position as the encoding rules write it: decimal, no sign, no leading
/// zero. `str::parse` alone would take `+1` and `01`.
fn position(digits: &str) -> Option<usize> {
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n <= MAX_POSITION)
}

/// Check every element below `root` against the shape v2.xml gives it.
///
/// # Errors
///
/// [`ValidationError::Xml`] with a structural reason.
pub fn check(root: &Element) -> Result<(), ValidationError> {
    let mut walk = Walk {
        slots: MAX_SLOTS,
        seen_segment: false,
    };
    walk.group(root)
}

/// The running state of one check.
struct Walk {
    /// Positions still available, of [`MAX_SLOTS`].
    slots: usize,
    /// Whether a segment has been seen, so a second header can be told apart.
    seen_segment: bool,
}

impl Walk {
    /// The root or a group: segments and further groups, and nothing else.
    fn group(&mut self, node: &Element) -> Result<(), ValidationError> {
        if has_text(node) {
            return refuse("text outside a field");
        }
        for child in &node.children {
            // `spec/06-validation.md` §10.2.2: a group name has a dot, a
            // segment code never does.
            if child.local_name().contains('.') {
                self.group(child)?;
            } else {
                self.segment(child)?;
            }
        }
        Ok(())
    }

    /// A segment: fields, each named for the segment and its position.
    fn segment(&mut self, node: &Element) -> Result<(), ValidationError> {
        let code = node.local_name();
        if !codes::is_segment(code) {
            return refuse("an element where a segment belongs is not named by a segment code");
        }
        if has_text(node) {
            return refuse(format!("{code} carries text outside a field"));
        }
        if HEADERS.contains(&code) {
            if self.seen_segment {
                return refuse(format!("{code} is a header and is not the first segment"));
            }
            check_delimiters(node, code)?;
        }
        self.seen_segment = true;

        let mut highest = 0;
        for field in &node.children {
            let number = field
                .local_name()
                .strip_prefix(code)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(position);
            let Some(number) = number else {
                return refuse(format!(
                    "an element in {code} is not named for one of its field positions"
                ));
            };
            highest = highest.max(number);
            self.parts(field, &format!("{code}-{number}"), Level::Component)?;
        }
        self.reserve(highest)
    }

    /// The components of a field, or the subcomponents of a component.
    fn parts(
        &mut self,
        parent: &Element,
        location: &str,
        level: Level,
    ) -> Result<(), ValidationError> {
        if parent.children.is_empty() {
            return Ok(());
        }
        if has_text(parent) {
            return refuse(format!("{location} carries text beside its elements"));
        }

        let mut data_type = None;
        let mut seen = BTreeSet::new();
        for part in &parent.children {
            let named = part
                .local_name()
                .rsplit_once('.')
                .and_then(|(prefix, digits)| Some((prefix, position(digits)?)));
            let Some((prefix, number)) = named else {
                return refuse(format!(
                    "an element in {location} is not named for a position"
                ));
            };
            // Either the bare form, named for its parent (`PID.5.1`), or the
            // form named for the data type (`XPN.1`), where every sibling is
            // a part of the same type.
            if prefix != parent.local_name() {
                let is_type = prefix.starts_with(|c: char| c.is_ascii_uppercase())
                    && prefix
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
                if !is_type || *data_type.get_or_insert(prefix) != prefix {
                    return refuse(format!(
                        "an element in {location} is not named for a part of its data type"
                    ));
                }
            }
            if !seen.insert(number) {
                return refuse(format!("{location} gives position {number} twice"));
            }
            match level {
                Level::Component => {
                    self.parts(part, &format!("{location}.{number}"), Level::Subcomponent)?;
                }
                Level::Subcomponent if first_part(part).is_none() => {
                    return refuse(format!(
                        "{location}.{number} carries elements below a subcomponent"
                    ));
                }
                Level::Subcomponent => {}
            }
        }
        self.reserve(seen.last().copied().unwrap_or(0))
    }

    /// Take `count` positions out of what is left.
    fn reserve(&mut self, count: usize) -> Result<(), ValidationError> {
        match self.slots.checked_sub(count) {
            Some(left) => {
                self.slots = left;
                Ok(())
            }
            None => refuse("the document asks for more positions than a message may have"),
        }
    }
}

/// The text of an element, or of its first part when that is all it has.
///
/// `None` when it has any other part: ER7 has nowhere to put one.
fn first_part(node: &Element) -> Option<&str> {
    match node.children.as_slice() {
        [] => Some(&node.text),
        [only] if !has_text(node) => {
            let (_, digits) = only.local_name().rsplit_once('.')?;
            (position(digits) == Some(1)).then(|| first_part(only))?
        }
        _ => None,
    }
}

/// Give each subcomponent the text of its first part.
///
/// v2.xml nests deeper than ER7 can: a date range inside an address is
/// `XAD.12`, `DR.1`, `TS.1`. ER7 stops at the subcomponent, which is then the
/// first part's value, but the converter drops everything below it
/// (`spec/06-validation.md` §5.10.4). Call after [`check`], which refuses a
/// subcomponent with any part but the first.
pub fn fold(node: &mut Element) {
    for child in &mut node.children {
        if child.local_name().contains('.') {
            fold(child);
            continue;
        }
        let components = child.children.iter_mut().flat_map(|f| &mut f.children);
        for subcomponent in components.flat_map(|c| &mut c.children) {
            if let Some(text) = first_part(subcomponent).map(ToString::to_string) {
                subcomponent.text = text;
                subcomponent.children.clear();
            }
        }
    }
}

/// What the children of an element are.
#[derive(Clone, Copy)]
enum Level {
    /// Children of a field.
    Component,
    /// Children of a component.
    Subcomponent,
}

/// `MSH.1` and `MSH.2`, which the converter copies out unescaped.
///
/// Anything but the delimiters there would reach the ER7 as structure: more
/// fields, or more segments, than the document has elements for.
fn check_delimiters(node: &Element, code: &str) -> Result<(), ValidationError> {
    let only = |number: usize| {
        let name = format!("{code}.{number}");
        let mut found = node.children.iter().filter(|c| c.local_name() == name);
        match (found.next(), found.next()) {
            (Some(field), None) if field.children.is_empty() => Some(field.text.as_str()),
            _ => None,
        }
    };
    let invalid = |c: char| c.is_alphanumeric() || c.is_whitespace() || c.is_control();
    let Some(separator) = only(1)
        .and_then(|text| text.parse::<char>().ok())
        .filter(|&c| !invalid(c))
    else {
        return refuse(format!("{code}-1 is not one field separator"));
    };
    // Four encoding characters, and the truncation character of HL7 2.7.
    let usable = only(2).is_some_and(|text| {
        text.chars().count() <= 5 && !text.contains(|c| c == separator || invalid(c))
    });
    if usable {
        Ok(())
    } else {
        refuse(format!("{code}-2 is not a set of encoding characters"))
    }
}

/// Preserve field separators on empty segments (`§5.6`) and complete
/// escape sequences from SOAP input (`§5.10.7`). The reverse
/// converter assumes XML came from its sibling and has already had separator
/// and hex escapes decoded. A sender can instead supply them verbatim.
///
/// Visit just the affected values in the reconstructed tree. Replacing text
/// in the rendered ER7 would also change literal data and header delimiters.
pub(crate) fn prepare_for_render(
    root: &Element,
    message: &mut Message,
) -> Result<(), ValidationError> {
    let mut segments = message.segments.iter_mut();
    visit_group(root, &mut segments, &message.separators)?;
    if segments.next().is_some() {
        return Err(misplaced());
    }
    Ok(())
}

/// Fail closed if reconstruction ever stops matching the checked positions.
fn misplaced() -> ValidationError {
    ValidationError::xml("the reconstructed message differs from the XML positions")
}

/// Groups disappear in ER7, leaving segments in document order (§5.1).
fn visit_group(
    group: &Element,
    segments: &mut std::slice::IterMut<'_, Segment>,
    separators: &Separators,
) -> Result<(), ValidationError> {
    for node in &group.children {
        if node.local_name().contains('.') {
            visit_group(node, segments, separators)?;
            continue;
        }
        let segment = segments
            .next()
            .filter(|s| s.name == node.local_name())
            .ok_or_else(misplaced)?;
        if node.children.is_empty() {
            // The renderer emits a separator for each field. Without one
            // it would write a bare tag. Headers cannot be empty (§5.10.6).
            segment.fields.push(Field::default());
        } else if has_escape(node, separators.escape) {
            visit_fields(node, segment, separators)?;
        }
    }
    Ok(())
}

/// Whether any leaf below this segment needs the SOAP escape rules.
fn has_escape(node: &Element, marker: char) -> bool {
    node.text.contains(marker) || node.children.iter().any(|child| has_escape(child, marker))
}

/// A field, component or subcomponent's checked one-based position (§5.4).
fn number(node: &Element) -> Result<usize, ValidationError> {
    node.local_name()
        .rsplit_once('.')
        .and_then(|(_, n)| position(n))
        .ok_or_else(misplaced)
}

/// A leaf with no child elements occupies the first position itself (§5.2).
fn parts(node: &Element) -> impl Iterator<Item = Result<(usize, &Element), ValidationError>> {
    let leaf = node.children.is_empty().then_some(Ok((1, node)));
    leaf.into_iter()
        .chain(node.children.iter().map(|part| Ok((number(part)?, part))))
}

/// Fields can be interleaved. Consume each field's repetitions in source
/// order (§5.3), looking up both levels below them by number (§5.4).
fn visit_fields(
    node: &Element,
    segment: &mut Segment,
    separators: &Separators,
) -> Result<(), ValidationError> {
    let mut fields: Vec<_> = segment
        .fields
        .iter_mut()
        .map(|field| field.repetitions.iter_mut())
        .collect();
    for field in &node.children {
        let n = number(field)?;
        if n <= 2 && HEADERS.contains(&node.local_name()) {
            continue;
        }
        let repetition = n
            .checked_sub(1)
            .and_then(|i| fields.get_mut(i)?.next())
            .ok_or_else(misplaced)?;
        for component in parts(field) {
            let (c, component) = component?;
            for part in parts(component) {
                let (s, leaf) = part?;
                if leaf.text.contains(separators.escape) {
                    let value = repetition
                        .component_mut(c)
                        .and_then(|part| part.subcomponent_mut(s))
                        .ok_or_else(misplaced)?;
                    value.raw = encode_leaf(&leaf.text, separators)?;
                }
            }
        }
    }
    Ok(())
}

/// Encode literal runs and a lone escape character as data. Check the entire
/// result, including sequence selectors, before allowing it into one ER7 leaf.
fn encode_leaf(text: &str, separators: &Separators) -> Result<String, ValidationError> {
    let mut raw = String::with_capacity(text.len());
    for token in escapes(text, separators) {
        match token {
            Escape::Text(run) | Escape::Unterminated(run) => raw.push_str(&escape(run, separators)),
            sequence => sequence.write_er7(&mut raw, separators),
        }
    }
    if raw.contains([
        separators.field,
        separators.component,
        separators.repetition,
        separators.subcomponent,
        '\r',
        '\n',
    ]) {
        return refuse("an escape sequence in a field holds a delimiter");
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use crate::xml_to_er7;

    /// A document with `body` after a usable header.
    fn document(body: &str) -> String {
        format!(
            "<ADT_A05><MSH><MSH.1>|</MSH.1><MSH.2>^~\\&amp;</MSH.2><MSH.10>M1</MSH.10></MSH>{body}</ADT_A05>"
        )
    }

    /// Convert `body` and return everything after the header.
    fn convert(body: &str) -> Result<String, String> {
        xml_to_er7(&document(body))
            .map(|er7| er7.split('\r').skip(1).collect::<Vec<_>>().join("\r"))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn what_has_an_exact_place_converts() {
        // `spec/06-validation.md` §5.10.2, §5.10.3: typed and bare names, a
        // repeating field, a group, elements out of order, a layout space.
        for (body, expected) in [
            (
                "<PID><PID.5><XPN.1><FN.1>S</FN.1></XPN.1><XPN.2>F</XPN.2></PID.5></PID>",
                "PID|||||S^F",
            ),
            (
                "<PID><PID.5><PID.5.1>S</PID.5.1><PID.5.2>F</PID.5.2></PID.5></PID>",
                "PID|||||S^F",
            ),
            (
                "<PID><PID.3><CX.4>N</CX.4><CX.1>1</CX.1></PID.3><PID.3><CX.1>2</CX.1></PID.3></PID>",
                "PID|||1^^^N~2",
            ),
            (
                "<ADT_A05.X>\n <PID>\n <PID.8>M</PID.8>\n </PID>\n</ADT_A05.X>",
                "PID||||||||M",
            ),
            ("<PID><PID.8>M</PID.8><PID.3/></PID>", "PID||||||||M"),
            (
                "<PID><PID.99>x</PID.99></PID>",
                &format!("PID{}x", "|".repeat(99)),
            ),
        ] {
            assert_eq!(convert(body).as_deref(), Ok(expected), "{body}");
        }
    }

    #[test]
    fn empty_segments_keep_their_place_and_separator() {
        // spec/06-validation.md §5.1, §5.6–§5.8.4. Even when the last
        // field disappears, the segment is still part of the message.
        let body = concat!(
            "<EVN/><ADT_A05.PATIENT><PID><PID.1>1</PID.1></PID>",
            "<NK1><NK1.2><XPN.1/></NK1.2></NK1><NK1/></ADT_A05.PATIENT>",
            "<PV1></PV1>",
        );
        let xml = document(body);
        let expected = "MSH|^~\\&||||||||M1\rEVN|\rPID|1\rNK1|\rNK1|\rPV1|";
        assert_eq!(xml_to_er7(&xml).unwrap(), expected);
        assert_eq!(
            xml_to_er7(&xml.replace('|', "$")).unwrap(),
            expected.replace('|', "$")
        );
    }

    #[test]
    fn empty_headers_still_count_as_headers() {
        // spec/06-validation.md §5.10.6. Padding cannot conceal a second
        // header or a segment that preceded the first header.
        for body in [
            "<MSH/>",
            "<BHS><BHS.1/></BHS>",
            "<ADT_A05.X><FHS/></ADT_A05.X>",
        ] {
            assert!(convert(body).is_err());
        }
        assert!(xml_to_er7(&document("").replace("<MSH>", "<PID/><MSH>")).is_err());
    }

    #[test]
    fn a_deletion_stays_at_the_level_named_in_xml() {
        // spec/06-validation.md §4.7.1, §5.2 and §5.8.2. Removing padding
        // must not turn deletion of the first part into deletion of its parent.
        for (value, expected) in [
            (r#""""#, r#""""#),
            (r#"<XPN.1>""</XPN.1><XPN.2/>"#, r#"""^"#),
            (r#"<XPN.1><FN.1>""</FN.1></XPN.1>"#, r#"""&"#),
            (r#"<XPN.1>""</XPN.1><XPN.2>A</XPN.2>"#, r#"""^A"#),
            (r"<XPN.1>\X2222\</XPN.1>", r"\X2222\"),
        ] {
            let body = format!("<PID><PID.5>{value}</PID.5></PID>");
            assert_eq!(convert(&body), Ok(format!("PID|||||{expected}")));
        }
    }

    #[test]
    fn encoded_values_stay_in_their_own_repetition_and_position() {
        // spec/06-validation.md §5.1–§5.4 and §5.10.7.
        let body = concat!(
            r"<ADT_A05.X><PID><PID.5>one</PID.5><PID.3>\S\</PID.3>",
            r"<PID.5><XPN.3>\T\</XPN.3><XPN.1><FN.2>\Q\|</FN.2>",
            r"<FN.1>\E\</FN.1></XPN.1></PID.5></PID></ADT_A05.X>",
            r"<PID><PID.5>a\R\b\F\</PID.5></PID>",
        );
        assert_eq!(
            convert(body).as_deref(),
            Ok(concat!(
                r"PID|||\S\||one~\E\&\Q\\F\^^\T\",
                "\r",
                r"PID|||||a\R\b\F\"
            ))
        );
        let custom = document("<PID><PID.5>a/F/b$</PID.5></PID>")
            .replace('|', "$")
            .replace('\\', "/");
        assert!(xml_to_er7(&custom).unwrap().ends_with("PID$$$$$a/F/b/F/"));
        // The dot that selects a formatting command can itself be the
        // field separator. Checking just the command body would miss it.
        let conflict = document(r"<PID><PID.5>\.br\</PID.5></PID>").replace('|', ".");
        assert!(xml_to_er7(&conflict).is_err());
    }

    #[test]
    fn encoded_sequences_survive_xml_ingress() {
        // spec/06-validation.md §5.2 and §5.10.7. Re-escaping a separator
        // escape would turn a single character into three at the receiver.
        for value in [r"a\F\b", r"\X4142\", r"\H\bold\N\", r"\Zlocal\", r#""""#] {
            let body = format!("<OBX><OBX.5>{value}</OBX.5></OBX>");
            assert_eq!(convert(&body), Ok(format!("OBX|||||{value}")));
        }
        // Header segments (MSH/FHS/BHS) keep fields 1 and 2 literal and
        // preserve escapes in fields >= 3 at their exact positions.
        let msh = concat!(
            r"<ADT_A05><MSH><MSH.1>|</MSH.1><MSH.2>^~\&amp;</MSH.2>",
            r"<MSH.3><HD.1>APP\T\1</HD.1></MSH.3>",
            r"<MSH.10>ID\F\1</MSH.10></MSH></ADT_A05>",
        );
        assert_eq!(xml_to_er7(msh).unwrap(), r"MSH|^~\&|APP\T\1|||||||ID\F\1");
    }

    #[test]
    fn padding_cannot_hide_a_second_root_or_malformed_markup() {
        // spec/06-validation.md §5.8.2 and §5.10.5. Check the whole
        // document before deciding which elements are padding.
        let xml = document("<PID><PID.8>M</PID.8></PID>");
        for invalid in [
            format!("{xml}<extra/>"),
            format!("<extra></extra>{xml}"),
            document("<PID><PID.8>M</PID.8><PID.9 bad/></PID>"),
        ] {
            assert!(xml_to_er7(&invalid).is_err());
        }
        assert!(xml_to_er7(&format!("{xml}<!--ok--><?end ok?>")).is_ok());
    }

    #[test]
    fn what_the_converter_would_guess_about_is_refused() {
        // `spec/06-validation.md` §5.10.1 to §5.10.4. Before the check each of
        // these converted, with a value moved or dropped.
        for body in [
            // Not a position, or not this parent's.
            "<PID><PID.3><CX.1>B1</CX.1><CX.4x>328</CX.4x></PID.3></PID>",
            "<PID><PID.3b>1</PID.3b></PID>",
            "<PID><NHSNumber>1</NHSNumber></PID>",
            "<PID><PV1.3>1</PV1.3></PID>",
            "<PID><PID.03>1</PID.03></PID>",
            "<PID><PID.+3>1</PID.+3></PID>",
            "<PID><PID.0>1</PID.0></PID>",
            "<PID><PID.10001>1</PID.10001></PID>",
            "<PID><PID.3.1>1</PID.3.1></PID>",
            "<PID><PID.5><XPN.1>S</XPN.1><CX.2>F</CX.2></PID.5></PID>",
            "<PID><PID.5><PID.6.1>S</PID.6.1></PID.5></PID>",
            "<PID><PID.5>S<escape V=\".br\">x</escape></PID.5></PID>",
            r#"<PID><PID.5><escape V=".br"/></PID.5></PID>"#,
            "<PID><PID.5>S<XPN.1/></PID.5></PID>",
            // Twice in one place.
            "<PID><PID.3><CX.1>1</CX.1><CX.1>2</CX.1></PID.3></PID>",
            "<PID><PID.5><XPN.1><FN.1>1</FN.1><FN.1>2</FN.1></XPN.1></PID.5></PID>",
            // Text with nowhere to go.
            "<PID><PID.5>S<XPN.2>F</XPN.2></PID.5></PID>",
            "<PID>text<PID.8>M</PID.8></PID>",
            "text<PID><PID.8>M</PID.8></PID>",
            "<ADT_A05.X>text</ADT_A05.X>",
            // Below a subcomponent.
            "<PID><PID.5><XPN.1><FN.1><X.2>S</X.2></FN.1></XPN.1></PID.5></PID>",
            "<PID><PID.5><XPN.1><FN.1>S<X.1>T</X.1></FN.1></XPN.1></PID.5></PID>",
            // Not a segment.
            "<Patient><Patient.1>x</Patient.1></Patient>",
            "<pid><pid.8>M</pid.8></pid>",
        ] {
            assert!(convert(body).is_err(), "{body} gave {:?}", convert(body));
        }
    }

    #[test]
    fn a_date_inside_a_range_inside_a_name_is_kept() {
        // `spec/06-validation.md` §5.10.4. The LIMS payload has these
        // elements in every name and address, empty in the sample; filled in,
        // the converter dropped the dates.
        let range = "<PID><PID.5><XPN.1><FN.1>S</FN.1></XPN.1><XPN.10>\
                     <DR.1><TS.1>20240101</TS.1></DR.1><DR.2><TS.1>20241231</TS.1></DR.2>\
                     </XPN.10></PID.5></PID>";
        assert_eq!(
            convert(range).as_deref(),
            Ok("PID|||||S^^^^^^^^^20240101&20241231")
        );
        // ER7 has nowhere to put the precision.
        let second = range.replace("</TS.1></DR.1>", "</TS.1><TS.2>D</TS.2></DR.1>");
        assert!(convert(&second).is_err());
    }

    #[test]
    fn nothing_reaches_the_er7_as_structure_that_was_not_an_element() {
        // `spec/06-validation.md` §5.10.6 and §5.10.7.
        for body in [
            "<PID><PID.8>\\Za|b\\</PID.8></PID>",
            "<PID><PID.5><MSH.1>\\Za|b\\</MSH.1></PID.5></PID>",
            "<PID><PID.5><XPN.1><BHS.2>\\Za^b\\</BHS.2></XPN.1></PID.5></PID>",
            "<PID><PID.8>\\Z&#13;PID|1\\</PID.8></PID>",
            "<MSH><MSH.1>|</MSH.1><MSH.2>^~\\&amp;</MSH.2></MSH>",
        ] {
            assert!(convert(body).is_err(), "{body} gave {:?}", convert(body));
        }
        for (separator, encoding) in [
            ("|x", "^~\\&amp;"),
            (" ", "^~\\&amp;"),
            ("&#9;", "^~\\&amp;"),
            ("A", "^~\\&amp;"),
            ("|", "^^\\&amp;"),
            ("|", "^~\\&amp;|252|252"),
            ("|", "^~\\&amp;&#13;PID"),
            ("|", ""),
        ] {
            let xml = format!(
                "<ADT_A05><MSH><MSH.1>{separator}</MSH.1><MSH.2>{encoding}</MSH.2>\
                 <MSH.10>M1</MSH.10></MSH></ADT_A05>"
            );
            assert!(xml_to_er7(&xml).is_err(), "{xml}");
        }

        // A real sequence, a lone escape character and a delimiter as text
        // are data, and stay so.
        assert_eq!(
            convert("<PID><PID.8>a\\.br\\b|c\\d</PID.8></PID>").as_deref(),
            Ok("PID||||||||a\\.br\\b\\F\\c\\E\\d")
        );
    }

    #[test]
    fn a_small_document_cannot_ask_for_a_large_message() {
        // `spec/06-validation.md` §5.10.8.
        let field = "<PID.3><CX.10000>x</CX.10000></PID.3>".repeat(60);
        assert!(convert(&format!("<PID>{field}</PID>")).is_err());
    }
}
