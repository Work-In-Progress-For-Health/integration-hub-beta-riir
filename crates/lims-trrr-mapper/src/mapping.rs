//! The TRRR identifier mappings: LIMS to NHS association, and patient merge.
//!
//! Implements `spec/09-transformers.md` §11.3. Upstream:
//! `transformers/lims_trrr_mapper/lims_trrr_mapper/identifier_mapper.py`
//! (`#467`; written as `db_sender_trrr`'s mapper in `#458`, and ported to
//! `db-sender` then).
//!
//! A pure function from a message to the parameters of one TRRR stored
//! procedure, or to a refusal, so every rule is tested without a broker.
//! **No identifier appears in a refusal**: each message names what was
//! missing, never a value (`spec/10-senders.md` §7.5).
//!
//! Identifiers are read as `CX.1` / `CX.4.1` only:
//!
//! - an authority is `CX.4.1`; the compacted `ID^AUTH` layout that
//!   `db-sender`'s `ids` accepts is *not* an authority here;
//! - authorities compare **exactly**, `ids` ignores case;
//! - identifier text is kept as received, never trimmed, so a leading zero or
//!   a padded value reaches the procedure unchanged.
//!
//! Two shapes of message arrive, pipe-delimited ER7 and HL7 v2 XML.

use serde_json::{Map, Value};

/// Why a message could not be mapped. The reason is fixed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    /// Always [`MAPPING_FAILED`].
    pub reason: &'static str,
    /// What was missing. Never a value from the message.
    pub description: String,
}

/// Dead-letter reason for every message the mapping cannot use.
pub const MAPPING_FAILED: &str = "MappingFailed";

/// The fixed WLIMS authority of the `A31` (`ADT_A05`) variant.
pub const LIMS_A05_AUTHORITY: &str = "328";

/// The authority of an NHS number.
pub const NHS_AUTHORITY: &str = "NHS";

/// What one deployment asks of the message (`TRRR_MAPPING_TYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    /// `A31` or `A40`: link a LIMS identifier to an NHS number.
    NhsIdUpdate,
    /// `A40`: replace a superseded identifier with the surviving one.
    Merge,
}

impl Mapping {
    /// `NHS_ID_UPDATE` or `MERGE`, case-insensitive and trimmed.
    ///
    /// There is **no default**: each deployment of this image is one or the
    /// other, and silently picking one would publish the wrong request type
    /// (upstream `app_config.py`).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_uppercase().as_str() {
            "NHS_ID_UPDATE" => Some(Self::NhsIdUpdate),
            "MERGE" => Some(Self::Merge),
            _ => None,
        }
    }

    /// The name used in logs and events.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NhsIdUpdate => "NHS_ID_UPDATE",
            Self::Merge => "MERGE",
        }
    }
}

/// The parameters of one TRRR procedure call, all text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrrrRequest {
    /// `(LIMSIdentifier, NewIdentifier, NewIdentifierAssigningAuthority)`.
    Association {
        /// The sending LIMS's local identifier.
        lims_identifier: String,
        /// The NHS number.
        new_identifier: String,
        /// Always `NHS`.
        new_authority: String,
    },
    /// `(OldIdentifier, OldIdentifierAssigningAuthority, NewIdentifier,
    /// NewIdentifierAssigningAuthority)`.
    Merge {
        /// `MRG-1.1`, as received.
        old_identifier: String,
        /// `MRG-1.4.1`, as received.
        old_authority: String,
        /// The `PID-3` identifier of the old authority.
        new_identifier: String,
        /// The same authority.
        new_authority: String,
    },
}

impl TrrrRequest {
    /// The JSON object `db-sender` reads (`spec/10-senders.md` §7.10): the
    /// field names are the procedure parameter names, and only a merge has
    /// `OldIdentifier`, which is how a sender tells the two apart.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut object = Map::new();
        let mut put = |name: &str, value: &str| {
            object.insert(name.to_string(), Value::String(value.to_string()));
        };
        match self {
            Self::Association {
                lims_identifier,
                new_identifier,
                new_authority,
            } => {
                put("LIMSIdentifier", lims_identifier);
                put("NewIdentifier", new_identifier);
                put("NewIdentifierAssigningAuthority", new_authority);
            }
            Self::Merge {
                old_identifier,
                old_authority,
                new_identifier,
                new_authority,
            } => {
                put("OldIdentifier", old_identifier);
                put("OldIdentifierAssigningAuthority", old_authority);
                put("NewIdentifier", new_identifier);
                put("NewIdentifierAssigningAuthority", new_authority);
            }
        }
        Value::Object(object).to_string()
    }
}

/// One `PID-3` or `MRG-1` repetition: `CX.1` and `CX.4.1`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Cx {
    /// `CX.1`, as received.
    value: String,
    /// `CX.4.1`, trimmed.
    authority: String,
}

/// Whether a value says nothing: blank, or HL7's explicit null
/// (`spec/09-transformers.md` §11.3.3).
///
/// The null means "clear what you hold", which no TRRR procedure can be asked
/// to do; as an identifier it is two quote characters.
fn is_missing(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || value == "\"\""
}

impl Cx {
    /// A repetition as read, or `None` when it carries no identifier. A null
    /// authority becomes an absent one.
    fn read(value: String, authority: String) -> Option<Self> {
        if is_missing(&value) {
            return None;
        }
        let authority = if is_missing(&authority) {
            String::new()
        } else {
            authority
        };
        Some(Self { value, authority })
    }
}

/// The fields the mapping needs, read from either format.
#[derive(Debug, Default)]
struct Parsed {
    /// `MSH-3.1`: the sender, and the LIMS authority of an `A40`.
    sending_application: String,
    /// `MSH-9.2`.
    trigger_event: String,
    /// Every `PID-3` repetition that has an identifier, in order.
    identifiers: Vec<Cx>,
    /// Every `MRG-1` repetition that has an identifier, in order.
    old: Vec<Cx>,
    /// How many `PID` segments the message has.
    pid_segments: usize,
    /// How many `MRG` segments the message has.
    mrg_segments: usize,
}

/// A refusal with the fixed reason.
fn refuse(description: impl Into<String>) -> Rejected {
    Rejected {
        reason: MAPPING_FAILED,
        description: description.into(),
    }
}

/// Map `body` for `mapping`.
///
/// Routing is done by the subscription, so every message that arrives is
/// mapped; one that cannot be mapped can never succeed on redelivery and is
/// refused (`§7.10`).
///
/// # Errors
///
/// [`Rejected`] with reason [`MAPPING_FAILED`] for an empty or malformed body,
/// an unsupported trigger, a second `PID` or `MRG`, a missing or ambiguous
/// identifier, or a merge of an identifier into itself.
///
/// # Examples
///
/// ```
/// use lims_trrr_mapper::mapping::{Mapping, TrrrRequest, map};
///
/// let a31 = "MSH|^~\\&|328|328|||2026||ADT^A31^ADT_A05|C1|P|2.5\rPID|1||007^^^328~9999999999^^^NHS";
/// assert_eq!(
///     map(a31, Mapping::NhsIdUpdate)?,
///     TrrrRequest::Association {
///         lims_identifier: "007".into(),
///         new_identifier: "9999999999".into(),
///         new_authority: "NHS".into(),
///     }
/// );
/// # Ok::<(), lims_trrr_mapper::mapping::Rejected>(())
/// ```
pub fn map(body: &str, mapping: Mapping) -> Result<TrrrRequest, Rejected> {
    let parsed = parse(body)?;
    let trigger = parsed.trigger_event.to_uppercase();
    let unsupported = || {
        refuse(format!(
            "Unsupported trigger event: {}",
            if parsed.trigger_event.is_empty() {
                "UNKNOWN"
            } else {
                &parsed.trigger_event
            }
        ))
    };

    match (mapping, trigger.as_str()) {
        (Mapping::Merge, "A40") => merge(&parsed),
        // The sending application names the LIMS authority.
        (Mapping::NhsIdUpdate, "A40") => {
            if parsed.sending_application.is_empty() {
                return Err(refuse("Missing sending LIMS authority"));
            }
            association(&parsed, &parsed.sending_application)
        }
        (Mapping::NhsIdUpdate, "A31") => association(&parsed, LIMS_A05_AUTHORITY),
        _ => Err(unsupported()),
    }
}

/// The first identifier of `authority`, exactly as received.
fn first_for<'a>(identifiers: &'a [Cx], authority: &str) -> Option<&'a str> {
    identifiers
        .iter()
        .find(|cx| cx.authority == authority)
        .map(|cx| cx.value.as_str())
}

/// `NHS_ID_UPDATE`.
fn association(parsed: &Parsed, lims_authority: &str) -> Result<TrrrRequest, Rejected> {
    if parsed.pid_segments > 1 || parsed.mrg_segments > 1 {
        return Err(refuse("Multiple patient groups are not supported"));
    }
    let lims = first_for(&parsed.identifiers, lims_authority)
        .ok_or_else(|| refuse("Missing LIMS identifier"))?;
    let nhs = first_for(&parsed.identifiers, NHS_AUTHORITY)
        .ok_or_else(|| refuse("Missing NHS identifier"))?;
    Ok(TrrrRequest::Association {
        lims_identifier: lims.to_string(),
        new_identifier: nhs.to_string(),
        new_authority: NHS_AUTHORITY.to_string(),
    })
}

/// The superseded identifier (`spec/09-transformers.md` §11.3.1).
///
/// One `MRG-1` repetition is taken as it is. Of several, only the sending
/// LIMS's own can be told apart from the rest; anything else is refused,
/// because the wrong choice supersedes a live identifier.
fn superseded(parsed: &Parsed) -> Result<&Cx, Rejected> {
    match parsed.old.as_slice() {
        [] => Err(refuse("Missing old identifier")),
        [only] => Ok(only),
        several => {
            let mut from_sender = several.iter().filter(|cx| {
                !cx.authority.is_empty() && cx.authority == parsed.sending_application
            });
            from_sender
                .next()
                // The same identifier sent twice is not ambiguous.
                .filter(|first| from_sender.all(|other| other.value == first.value))
                .ok_or_else(|| refuse("Ambiguous old identifier"))
        }
    }
}

/// `MERGE`.
fn merge(parsed: &Parsed) -> Result<TrrrRequest, Rejected> {
    if parsed.pid_segments > 1 || parsed.mrg_segments > 1 {
        return Err(refuse("Multiple patient groups are not supported"));
    }
    let old = superseded(parsed)?;
    if old.authority.is_empty() {
        return Err(refuse("Missing old assigning authority"));
    }
    let new = first_for(&parsed.identifiers, &old.authority)
        .ok_or_else(|| refuse("Missing new identifier"))?;
    // §11.3.2 — trimmed only to compare: both are published as received.
    if old.value.trim() == new.trim() {
        return Err(refuse("Old and new identifiers are the same"));
    }
    Ok(TrrrRequest::Merge {
        old_identifier: old.value.clone(),
        old_authority: old.authority.clone(),
        new_identifier: new.to_string(),
        new_authority: old.authority.clone(),
    })
}

/// Read either format.
fn parse(body: &str) -> Result<Parsed, Rejected> {
    let cleaned = body.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return Err(refuse("Empty message body"));
    }
    if cleaned.starts_with('<') {
        parse_xml(cleaned)
    } else {
        Ok(parse_er7(cleaned))
    }
}

/// Extract HL7 field, component, repetition, and subcomponent delimiters from
/// the first `MSH` segment, falling back to `|^~&`.
fn msh_separators(normalised: &str) -> (char, char, char, char) {
    let Some(msh) = normalised.split('\r').find(|seg| {
        seg.starts_with("MSH") && seg.chars().nth(3).is_some_and(|c| !c.is_alphanumeric())
    }) else {
        return ('|', '^', '~', '&');
    };
    let Some(after_msh) = msh.get(3..) else {
        return ('|', '^', '~', '&');
    };
    let mut after_chars = after_msh.chars();
    let field = after_chars.next().unwrap_or('|');
    let enc = after_chars.as_str().split(field).next().unwrap_or("");
    let mut enc_chars = enc.chars();
    let comp = enc_chars.next().unwrap_or('^');
    let rep = enc_chars.next().unwrap_or('~');
    let _escape = enc_chars.next();
    let subcomp = enc_chars.next().unwrap_or('&');
    (field, comp, rep, subcomp)
}

/// Whether `segment` is an HL7 segment named `tag` (exact match or followed by `field_sep`).
fn is_segment(segment: &str, tag: &str, field_sep: char) -> bool {
    segment == tag
        || segment
            .strip_prefix(tag)
            .is_some_and(|rest| rest.starts_with(field_sep))
}

/// The authority of a `CX` component list: `CX.4.1`, trimmed.
fn er7_authority(components: &[&str], subcomp_sep: char) -> String {
    components.get(3).map_or_else(String::new, |c| {
        c.split(subcomp_sep).next().unwrap_or("").trim().to_string()
    })
}

/// Read pipe-delimited ER7.
fn parse_er7(message: &str) -> Parsed {
    let mut parsed = Parsed::default();
    // Carriage-return delimited; CRLF and LF are tolerated from other producers.
    let normalised = message.replace("\r\n", "\r").replace('\n', "\r");
    let (field_sep, comp_sep, rep_sep, subcomp_sep) = msh_separators(&normalised);
    // Counted, not incremented (RCA-INT-1): no arithmetic on an external figure.
    let count = |prefix: &str| {
        normalised
            .split('\r')
            .filter(|segment| is_segment(segment, prefix, field_sep))
            .count()
    };
    parsed.pid_segments = count("PID");
    parsed.mrg_segments = count("MRG");
    for segment in normalised.split('\r') {
        if is_segment(segment, "MSH", field_sep) {
            let fields: Vec<&str> = segment.split(field_sep).collect();
            // MSH-3 is fields[2] and MSH-9 fields[8]: MSH-1 is the separator.
            if let Some(field) = fields.get(2) {
                parsed.sending_application = field
                    .split(comp_sep)
                    .next()
                    .unwrap_or("")
                    .split(subcomp_sep)
                    .next()
                    .unwrap_or("")
                    .trim()
                    .into();
            }
            if let Some(field) = fields.get(8)
                && let Some(trigger) = field.split(comp_sep).nth(1)
            {
                parsed.trigger_event = trigger.trim().to_string();
            }
        } else if is_segment(segment, "PID", field_sep) {
            let fields: Vec<&str> = segment.split(field_sep).collect();
            let Some(pid_3) = fields.get(3) else { continue };
            for repetition in pid_3.split(rep_sep) {
                let components: Vec<&str> = repetition.split(comp_sep).collect();
                // `split` always yields a first piece; `first` keeps the
                // read free of indexing (RCA-LEN-2).
                let Some(value) = components.first().copied() else {
                    continue;
                };
                parsed.identifiers.extend(Cx::read(
                    value.to_string(),
                    er7_authority(&components, subcomp_sep),
                ));
            }
        } else if is_segment(segment, "MRG", field_sep) {
            let fields: Vec<&str> = segment.split(field_sep).collect();
            let Some(mrg_1) = fields.get(1) else { continue };
            for repetition in mrg_1.split(rep_sep) {
                let components: Vec<&str> = repetition.split(comp_sep).collect();
                let Some(value) = components.first().copied() else {
                    continue;
                };
                parsed.old.extend(Cx::read(
                    value.to_string(),
                    er7_authority(&components, subcomp_sep),
                ));
            }
        }
    }
    parsed
}

/// A `roxmltree` node, shortened.
type Node<'a, 'b> = roxmltree::Node<'a, 'b>;

/// An element's name without its namespace.
fn name<'a>(node: Node<'a, '_>) -> &'a str {
    node.tag_name().name()
}

/// The first child element called `wanted`.
fn child<'a, 'b>(node: Node<'a, 'b>, wanted: &str) -> Option<Node<'a, 'b>> {
    node.children()
        .find(|c| c.is_element() && name(*c) == wanted)
}

/// An element's leading text (`ElementTree`'s `.text`), concatenated across text
/// nodes prior to the first child element so interspersed comments do not hide or
/// pollute it (`candidate.is_text()` skips comment nodes).
fn leading_text(node: Node<'_, '_>) -> Option<String> {
    let mut buf = String::new();
    let mut saw_text = false;
    for candidate in node.children().take_while(|c| !c.is_element()) {
        if candidate.is_text()
            && let Some(text) = candidate.text()
        {
            buf.push_str(text);
            saw_text = true;
        }
    }
    saw_text.then_some(buf)
}

/// `HD.1`: a nested `<HD.1>`, else the element's own text, trimmed.
fn hd1(node: Node<'_, '_>) -> String {
    for candidate in [
        child(node, "HD.1").and_then(leading_text),
        leading_text(node),
    ] {
        if let Some(text) = candidate
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return text.to_string();
        }
    }
    String::new()
}

/// A `CX` element's identifier and authority, or `None` when it has no
/// identifier.
fn xml_cx(node: Node<'_, '_>) -> Option<Cx> {
    Cx::read(
        child(node, "CX.1")
            .and_then(leading_text)
            .unwrap_or_default(),
        child(node, "CX.4").map_or_else(String::new, hd1),
    )
}

/// Read HL7 v2 XML, with or without a namespace.
fn parse_xml(message: &str) -> Result<Parsed, Rejected> {
    let document =
        roxmltree::Document::parse(message).map_err(|_| refuse("Malformed XML message"))?;
    let root = document.root_element();
    let mut parsed = Parsed::default();

    let msh = if name(root) == "MSH" {
        Some(root)
    } else {
        root.descendants()
            .find(|n| n.is_element() && name(*n) == "MSH")
    };
    if let Some(msh) = msh {
        if let Some(msh_3) = child(msh, "MSH.3") {
            parsed.sending_application = hd1(msh_3);
        }
        if let Some(trigger) = child(msh, "MSH.9")
            .and_then(|msh_9| child(msh_9, "MSG.2"))
            .and_then(leading_text)
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            parsed.trigger_event = trigger.to_string();
        }
    }

    let all = |wanted: &'static str| {
        root.descendants()
            .filter(move |n| n.is_element() && name(*n) == wanted)
    };
    parsed.pid_segments = all("PID").count();
    parsed.mrg_segments = all("MRG").count();

    for pid in all("PID") {
        for pid_3 in pid
            .children()
            .filter(|n| n.is_element() && name(*n) == "PID.3")
        {
            parsed.identifiers.extend(xml_cx(pid_3));
        }
    }

    for mrg in all("MRG") {
        for mrg_1 in mrg
            .children()
            .filter(|n| n.is_element() && name(*n) == "MRG.1")
        {
            parsed.old.extend(xml_cx(mrg_1));
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A31: &str = "MSH|^~\\&|328|328|||2026||ADT^A31^ADT_A05|C1|P|2.5\r\
                       PID|1||0000123^^^328^PI~9999999999^^^NHS^NH||SECRET^PATIENT";
    const A40: &str = "MSH|^~\\&|SENDER|SENDER|||2026||ADT^A40^ADT_A39|C2|P|2.5\r\
                       PID|1||0042^^^SENDER~9999999999^^^NHS\rMRG|0007^^^SENDER";

    fn reason(body: &str, mapping: Mapping) -> String {
        map(body, mapping).unwrap_err().description
    }

    #[test]
    fn an_a31_links_the_328_identifier_to_the_nhs_number_keeping_leading_zeroes() {
        assert_eq!(
            map(A31, Mapping::NhsIdUpdate).unwrap(),
            TrrrRequest::Association {
                lims_identifier: "0000123".into(),
                new_identifier: "9999999999".into(),
                new_authority: "NHS".into(),
            }
        );
    }

    #[test]
    fn an_a40_takes_its_lims_authority_from_msh_3() {
        assert_eq!(
            map(A40, Mapping::NhsIdUpdate).unwrap(),
            TrrrRequest::Association {
                lims_identifier: "0042".into(),
                new_identifier: "9999999999".into(),
                new_authority: "NHS".into(),
            }
        );
        // MSH-3 composite: only its first component names the authority.
        let composite = A40.replace("|SENDER|SENDER|", "|SENDER^1.2.3^ISO|SENDER|");
        assert!(map(&composite, Mapping::NhsIdUpdate).is_ok());
    }

    #[test]
    fn an_a40_with_no_sending_application_has_no_lims_authority() {
        let blank = A40.replace("|SENDER|SENDER|", "||SENDER|");
        assert_eq!(
            reason(&blank, Mapping::NhsIdUpdate),
            "Missing sending LIMS authority"
        );
    }

    #[test]
    fn a_merge_pairs_mrg_1_with_the_pid_3_of_the_same_authority() {
        assert_eq!(
            map(A40, Mapping::Merge).unwrap(),
            TrrrRequest::Merge {
                old_identifier: "0007".into(),
                old_authority: "SENDER".into(),
                new_identifier: "0042".into(),
                new_authority: "SENDER".into(),
            }
        );
    }

    #[test]
    fn an_a40_without_an_nhs_number_is_refused_for_association_but_merges() {
        let no_nhs = "MSH|^~\\&|SENDER|SENDER|||2026||ADT^A40|C|P|2.5\r\
                      PID|1||0042^^^SENDER\rMRG|0007^^^SENDER";
        assert_eq!(
            reason(no_nhs, Mapping::NhsIdUpdate),
            "Missing NHS identifier"
        );
        assert!(map(no_nhs, Mapping::Merge).is_ok());
    }

    #[test]
    fn each_instance_refuses_triggers_it_does_not_serve() {
        let a28 = A31.replace("A31", "A28");
        assert_eq!(
            reason(&a28, Mapping::NhsIdUpdate),
            "Unsupported trigger event: A28"
        );
        assert_eq!(
            reason(A31, Mapping::Merge),
            "Unsupported trigger event: A31"
        );
        assert_eq!(
            reason("MSH|^~\\&|a", Mapping::Merge),
            "Unsupported trigger event: UNKNOWN"
        );
    }

    #[test]
    fn a_merge_names_each_missing_value() {
        let msh = "MSH|^~\\&|S|S|||2026||ADT^A40|C|P|2.5\r";
        let run = |tail: &str| reason(&format!("{msh}{tail}"), Mapping::Merge);
        assert_eq!(run("PID|1||1^^^V"), "Missing old identifier");
        assert_eq!(run("PID|1||1^^^V\rMRG|"), "Missing old identifier");
        assert_eq!(
            run("PID|1||1^^^V\rMRG|2"),
            "Missing old assigning authority"
        );
        assert_eq!(run("PID|1||1^^^X\rMRG|2^^^V"), "Missing new identifier");
    }

    /// An `A40` from `SENDER` with this `PID-3` and `MRG-1`, in both formats.
    fn both_formats(pid_3: &[(&str, &str)], mrg_1: &[(&str, &str)]) -> [String; 2] {
        let er7 = |cxs: &[(&str, &str)]| {
            cxs.iter()
                .map(|(id, authority)| format!("{id}^^^{authority}"))
                .collect::<Vec<_>>()
                .join("~")
        };
        let xml = |tag: &str, cxs: &[(&str, &str)]| {
            cxs.iter()
                .map(|(id, authority)| {
                    format!("<{tag}><CX.1>{id}</CX.1><CX.4><HD.1>{authority}</HD.1></CX.4></{tag}>")
                })
                .collect::<Vec<_>>()
                .concat()
        };
        [
            format!(
                "MSH|^~\\&|SENDER|SENDER|||2026||ADT^A40^ADT_A39|C|P|2.5\rPID|1||{}\rMRG|{}",
                er7(pid_3),
                er7(mrg_1)
            ),
            format!(
                "<ADT_A39><MSH><MSH.3><HD.1>SENDER</HD.1></MSH.3><MSH.9><MSG.2>A40</MSG.2>\
                 </MSH.9></MSH><PATIENT><PID>{}</PID><MRG>{}</MRG></PATIENT></ADT_A39>",
                xml("PID.3", pid_3),
                xml("MRG.1", mrg_1)
            ),
        ]
    }

    const NEW: &[(&str, &str)] = &[("0042", "SENDER"), ("9999999999", "NHS")];

    #[test]
    fn a_repeating_mrg_1_supersedes_the_sending_lims_identifier() {
        // spec/09-transformers.md §11.3.1 — the first repetition used to win,
        // which published the NHS number as both old and new.
        for body in both_formats(NEW, &[("9999999999", "NHS"), ("0007", "SENDER")]) {
            let TrrrRequest::Merge {
                old_identifier,
                old_authority,
                new_identifier,
                ..
            } = map(&body, Mapping::Merge).unwrap()
            else {
                panic!("expected a merge");
            };
            assert_eq!(old_identifier, "0007", "{body}");
            assert_eq!(old_authority, "SENDER");
            assert_eq!(new_identifier, "0042");
        }
        // The same one twice says one thing.
        for body in both_formats(NEW, &[("0007", "SENDER"), ("0007", "SENDER")]) {
            assert!(map(&body, Mapping::Merge).is_ok(), "{body}");
        }
    }

    #[test]
    fn a_repeating_mrg_1_that_does_not_settle_it_is_refused() {
        // §11.3.1.
        for mrg_1 in [
            [("0007", "SENDER"), ("0008", "SENDER")],
            [("0007", "V1"), ("0008", "V2")],
            [("0007", ""), ("0008", "")],
        ] {
            for body in both_formats(NEW, &mrg_1) {
                assert_eq!(reason(&body, Mapping::Merge), "Ambiguous old identifier");
            }
        }
    }

    #[test]
    fn a_merge_of_an_identifier_into_itself_is_refused() {
        // §11.3.2 — trimmed to compare, as SQL Server's `=` ignores padding.
        for old in ["0042", "0042 "] {
            for body in both_formats(NEW, &[(old, "SENDER")]) {
                assert_eq!(
                    reason(&body, Mapping::Merge),
                    "Old and new identifiers are the same",
                    "{body}"
                );
            }
        }
    }

    #[test]
    fn an_explicit_null_is_a_missing_identifier() {
        // §11.3.3 — it was published as two quote characters.
        let null = "\"\"";
        for body in both_formats(NEW, &[(null, "SENDER")]) {
            assert_eq!(reason(&body, Mapping::Merge), "Missing old identifier");
        }
        for body in both_formats(NEW, &[("0007", null)]) {
            assert_eq!(
                reason(&body, Mapping::Merge),
                "Missing old assigning authority"
            );
        }
        for body in both_formats(&[(null, "SENDER"), (null, "NHS")], &[("0007", "SENDER")]) {
            assert_eq!(reason(&body, Mapping::Merge), "Missing new identifier");
            assert_eq!(
                reason(&body, Mapping::NhsIdUpdate),
                "Missing LIMS identifier"
            );
        }
        for body in both_formats(&[("0042", "SENDER"), (null, "NHS")], &[("0007", "SENDER")]) {
            assert_eq!(
                reason(&body, Mapping::NhsIdUpdate),
                "Missing NHS identifier"
            );
        }
        // A null beside a real one is ignored, not ambiguous.
        for body in both_formats(NEW, &[(null, "NHS"), ("0007", "SENDER")]) {
            assert!(map(&body, Mapping::Merge).is_ok(), "{body}");
        }
    }

    #[test]
    fn both_merge_and_association_refuse_more_than_one_patient_group() {
        let two = format!("{A40}\rPID|1||5^^^SENDER\rMRG|6^^^SENDER");
        assert_eq!(
            reason(&two, Mapping::Merge),
            "Multiple patient groups are not supported"
        );
        let two_pid = format!("{A31}\rPID|1||5^^^328");
        assert_eq!(
            reason(&two_pid, Mapping::NhsIdUpdate),
            "Multiple patient groups are not supported"
        );
        let two_mrg_xml = XML_A40.replace(
            "</PATIENT>",
            "<MRG><MRG.1><CX.1>0008</CX.1><CX.4><HD.1>SENDER</HD.1></CX.4></MRG.1></MRG></PATIENT>",
        );
        assert_eq!(
            reason(&two_mrg_xml, Mapping::NhsIdUpdate),
            "Multiple patient groups are not supported"
        );
    }

    #[test]
    fn the_compacted_layout_and_a_different_case_are_not_an_authority() {
        // `ids` would read `328` here, and `nhs` as `NHS`: TRRR does not.
        let compact = "MSH|^~\\&|328|328|||2026||ADT^A31|C|P|2.5\r\
                       PID|1||007^328~9999999999^^^NHS";
        assert_eq!(
            reason(compact, Mapping::NhsIdUpdate),
            "Missing LIMS identifier"
        );
        let lower = "MSH|^~\\&|328|328|||2026||ADT^A31|C|P|2.5\r\
                     PID|1||007^^^328~9999999999^^^nhs";
        assert_eq!(
            reason(lower, Mapping::NhsIdUpdate),
            "Missing NHS identifier"
        );
    }

    #[test]
    fn identifier_text_is_not_trimmed() {
        let padded = "MSH|^~\\&|328|328|||2026||ADT^A31|C|P|2.5\r\
                      PID|1|| 007 ^^^328~9999999999^^^NHS";
        let TrrrRequest::Association {
            lims_identifier, ..
        } = map(padded, Mapping::NhsIdUpdate).unwrap()
        else {
            panic!("expected an association");
        };
        assert_eq!(lims_identifier, " 007 ");
    }

    #[test]
    fn line_endings_do_not_matter() {
        let lf = A40.replace('\r', "\n");
        let crlf = A40.replace('\r', "\r\n");
        assert_eq!(
            map(&lf, Mapping::Merge).unwrap(),
            map(&crlf, Mapping::Merge).unwrap()
        );
    }

    const XML_A40: &str = "<ADT_A39 xmlns=\"urn:hl7-org:v2xml\"><MSH>\
        <MSH.3><HD.1>SENDER</HD.1></MSH.3>\
        <MSH.9><MSG.1>ADT</MSG.1><MSG.2>A40</MSG.2></MSH.9></MSH>\
        <PATIENT><PID>\
        <PID.3><CX.1>0042</CX.1><CX.4><HD.1>SENDER</HD.1></CX.4></PID.3>\
        <PID.3><CX.1>9999999999</CX.1><CX.4><HD.1>NHS</HD.1></CX.4></PID.3>\
        </PID><MRG><MRG.1><CX.1>0007</CX.1><CX.4><HD.1>SENDER</HD.1></CX.4></MRG.1></MRG>\
        </PATIENT></ADT_A39>";

    #[test]
    fn xml_is_read_with_the_same_rules() {
        assert_eq!(
            map(XML_A40, Mapping::Merge).unwrap(),
            TrrrRequest::Merge {
                old_identifier: "0007".into(),
                old_authority: "SENDER".into(),
                new_identifier: "0042".into(),
                new_authority: "SENDER".into(),
            }
        );
        assert_eq!(
            map(XML_A40, Mapping::NhsIdUpdate).unwrap(),
            TrrrRequest::Association {
                lims_identifier: "0042".into(),
                new_identifier: "9999999999".into(),
                new_authority: "NHS".into(),
            }
        );
    }

    #[test]
    fn an_empty_or_broken_body_is_refused_not_guessed_at() {
        assert_eq!(reason("  ", Mapping::Merge), "Empty message body");
        assert_eq!(
            reason("<MSH><oops", Mapping::Merge),
            "Malformed XML message"
        );
    }

    #[test]
    fn no_refusal_contains_an_identifier() {
        for body in [A31, A40, XML_A40] {
            for mapping in [Mapping::NhsIdUpdate, Mapping::Merge] {
                let broken = body.replace("NHS", "XXX").replace("MRG", "ZZZ");
                if let Err(rejected) = map(&broken, mapping) {
                    for secret in ["0007", "0042", "0000123", "9999999999", "SECRET"] {
                        assert!(
                            !rejected.description.contains(secret),
                            "{}",
                            rejected.description
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_json_is_the_contract_with_the_senders() {
        // `db-sender`'s `trrr::parse_request` reads exactly these names, and
        // tells a merge by `OldIdentifier` alone (spec/10 §7.10).
        let update = map(A31, Mapping::NhsIdUpdate).unwrap().to_json();
        let value: serde_json::Value = serde_json::from_str(&update).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "LIMSIdentifier": "0000123",
                "NewIdentifier": "9999999999",
                "NewIdentifierAssigningAuthority": "NHS",
            })
        );
        let merge = map(A40, Mapping::Merge).unwrap().to_json();
        let value: serde_json::Value = serde_json::from_str(&merge).unwrap();
        assert_eq!(value["OldIdentifier"], "0007");
        assert_eq!(value["OldIdentifierAssigningAuthority"], "SENDER");
        assert_eq!(value.as_object().unwrap().len(), 4);
    }

    #[test]
    fn mapping_types_are_read_without_a_default() {
        assert_eq!(
            Mapping::parse(" nhs_id_update "),
            Some(Mapping::NhsIdUpdate)
        );
        assert_eq!(Mapping::parse("Merge"), Some(Mapping::Merge));
        assert_eq!(Mapping::parse(""), None);
        assert_eq!(Mapping::parse("SPLIT"), None);
    }

    #[test]
    fn er7_containing_xml_like_note_still_parses_as_er7() {
        let with_note = format!("{A31}\rNTE|1||Contains literal <MSH text");
        assert!(map(&with_note, Mapping::NhsIdUpdate).is_ok());
    }

    #[test]
    fn utf8_bom_before_xml_maps_cleanly_and_comments_do_not_hide_leading_text() {
        let bom_xml = format!(
            "\u{feff}{}",
            XML_A40
                .replace("<HD.1>SENDER</HD.1>", "<HD.1><!-- comment -->SENDER</HD.1>")
                .replace("<CX.1>0042</CX.1>", "<CX.1><!-- c -->0042</CX.1>")
        );
        assert_eq!(
            map(&bom_xml, Mapping::Merge).unwrap(),
            TrrrRequest::Merge {
                old_identifier: "0007".into(),
                old_authority: "SENDER".into(),
                new_identifier: "0042".into(),
                new_authority: "SENDER".into(),
            }
        );
        assert_eq!(
            map(&bom_xml, Mapping::NhsIdUpdate).unwrap(),
            TrrrRequest::Association {
                lims_identifier: "0042".into(),
                new_identifier: "9999999999".into(),
                new_authority: "NHS".into(),
            }
        );
    }

    #[test]
    fn msh_3_subcomponents_short_msh2_and_pidx_segments_do_not_confuse_er7_parser() {
        let msg = "MSHX|ignored\rMSH|^~|SENDER&1.2.3&ISO|FAC|||2026||ADT^A40^ADT_A39|C2|P|2.5\r\
                   PID|1||0042^^^SENDER~9999999999^^^NHS\r\
                   PIDX|extra|data\r\
                   MRG|0007^^^SENDER";
        assert!(map(msg, Mapping::NhsIdUpdate).is_ok());
        assert!(map(msg, Mapping::Merge).is_ok());
    }
}
