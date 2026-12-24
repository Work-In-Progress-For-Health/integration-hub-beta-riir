//! The HL7 v2 checks (`§11.4.1`, `§11.4.2`).

use ihb_validation::{Flow, ValidationError, codes, grammar, resolver};

use super::dates::is_hl7;
use super::{Issues, Profile};
use crate::nhs_number::is_valid_nhs_number;

/// The namespace of HL7 v2.xml.
pub(super) const XML_NAMESPACE: &str = "urn:hl7-org:v2xml";

/// The separators every sender here uses.
const ENCODING: &str = "^~\\&";

/// The releases there are.
const VERSIONS: [&str; 8] = ["2.3", "2.3.1", "2.4", "2.5", "2.5.1", "2.6", "2.7", "2.8"];

/// The release RISP sends.
const RISP_VERSION: &str = "2.5.1";

/// The triggers RISP sends to MPI, and the one facility that sends them.
const RISP_ADT: ([&str; 3], &str) = (["A28", "A31", "A40"], "349");

/// The structures RISP sends to WRRS, and the facilities that send them.
const RISP_RESULTS: ([&str; 2], [&str; 9]) = (
    ["ORU_R01", "OMG_O19"],
    [
        "350", "351", "352", "353", "354", "355", "356", "357", "358",
    ],
);

/// One segment, split into fields.
struct Segment<'a> {
    /// The line it is on, from 1.
    line: usize,
    /// The fields; the first is the segment's code.
    fields: Vec<&'a str>,
}

impl<'a> Segment<'a> {
    /// The segment's code.
    fn code(&self) -> &'a str {
        self.fields.first().copied().unwrap_or_default()
    }

    /// Field `number`, trimmed; empty when it is not there. `MSH-1` is the
    /// separator itself, so `MSH` fields are one place to the left.
    fn field(&self, number: usize) -> &'a str {
        let at = if self.code() == "MSH" {
            number.checked_sub(1)
        } else {
            Some(number)
        };
        at.and_then(|at| self.fields.get(at))
            .map_or("", |field| field.trim())
    }
}

/// The header's values that the later checks need.
struct Header<'a> {
    /// The line `MSH` is on.
    line: usize,
    /// The component separator.
    component: char,
    /// The repetition separator.
    repetition: char,
    /// `MSH-3.1`.
    sender: &'a str,
    /// `MSH-9.1`.
    code: &'a str,
    /// `MSH-9.2`.
    trigger: &'a str,
    /// `MSH-9.3`, or the two above joined.
    structure: String,
    /// `MSH-12.1`.
    version: &'a str,
}

/// Check an ER7 message, and return what it is. `prefix` goes before each
/// path, for a message carried inside something else.
pub(super) fn check(content: &str, profile: Profile, prefix: &str, issues: &mut Issues) -> String {
    let normalised = content.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<(usize, &str)> = (1..)
        .zip(normalised.split('\n'))
        .filter(|(_, text)| !text.trim().is_empty())
        .collect();
    let first = lines.first().copied().unwrap_or((1, ""));
    let Some(separator) = first
        .1
        .strip_prefix("MSH")
        .and_then(|rest| rest.chars().next())
        .filter(|c| !c.is_alphanumeric())
    else {
        issues.error(
            "HL7-MSH-MISSING",
            format!("{prefix}MSH"),
            Some(first.0),
            "an HL7 message must begin with MSH and a field separator",
        );
        return "HL7".to_owned();
    };
    let segments: Vec<Segment<'_>> = lines
        .iter()
        .map(|(line, text)| Segment {
            line: *line,
            fields: text.split(separator).collect(),
        })
        .collect();
    let Some(msh) = segments.first() else {
        return "HL7".to_owned();
    };
    let header = check_header(msh, prefix, issues);

    for segment in &segments {
        if !codes::is_segment(segment.code()) {
            // Not quoted: a line that is not a segment is often the rest of an
            // address (`spec/06-validation.md` §8.2a).
            issues.error(
                "HL7-SEG-ID",
                format!("{prefix}segment"),
                Some(segment.line),
                "this line does not begin with a segment code",
            );
        } else if segment.code() == "PID" {
            check_pid(segment, &header, prefix, issues);
        }
    }
    let present: Vec<&str> = segments.iter().map(Segment::code).collect();
    check_segments(&present, &header, prefix, issues);

    // The Hub's own validators read `\r`, as MLLP delivers it.
    let text: Vec<&str> = lines.iter().map(|(_, text)| *text).collect();
    check_profile(&text.join("\r"), profile, &present, &header, prefix, issues);

    if header.code.is_empty() {
        "HL7".to_owned()
    } else {
        // Shaped like a code, or not repeated.
        format!(
            "HL7 {}^{}",
            codes::structure(header.code),
            codes::structure(header.trigger)
        )
    }
}

/// `MSH`: what every receiver needs to route and acknowledge a message.
fn check_header<'a>(msh: &Segment<'a>, prefix: &str, issues: &mut Issues) -> Header<'a> {
    let line = Some(msh.line);
    let path = |field: &str| format!("{prefix}MSH-{field}");
    let encoding = msh.field(2);
    let mut separators = encoding.chars();
    let component = separators.next().unwrap_or('^');
    let repetition = separators.next().unwrap_or('~');
    let first = |field: usize| {
        msh.field(field)
            .split(component)
            .next()
            .unwrap_or("")
            .trim()
    };

    if encoding.chars().count() != 4 {
        issues.error(
            "HL7-MSH2-ENC",
            path("2"),
            line,
            "there must be four encoding characters",
        );
    } else if encoding != ENCODING {
        issues.warning(
            "HL7-MSH2-ENC",
            path("2"),
            line,
            format!("the encoding characters are not the usual {ENCODING}"),
        );
    }
    for (field, name) in [
        (3, "sending application"),
        (5, "receiving application"),
        (7, "date and time"),
        (11, "processing id"),
    ] {
        if msh.field(field).is_empty() {
            issues.warning(
                "HL7-MSH-EMPTY",
                path(&field.to_string()),
                line,
                format!("the {name} is empty"),
            );
        }
    }
    if !msh.field(7).is_empty() && !is_hl7(first(7)) {
        // A warning: PHW sends `2025-05-05 23:23:32`, the Hub accepts it, and
        // its transformer puts it right (`spec/06-validation.md` §3.3.2a).
        issues.warning(
            "HL7-MSH7-FORMAT",
            path("7"),
            line,
            "this is not an HL7 date and time",
        );
    }
    let mut kind = msh.field(9).split(component).map(str::trim);
    let code = kind.next().unwrap_or("");
    let trigger = kind.next().unwrap_or("");
    let declared = kind.next().unwrap_or("");
    if code.is_empty() || trigger.is_empty() {
        issues.error(
            "HL7-MSH9-MISSING",
            path("9"),
            line,
            "the message type must have a code and a trigger, as ADT^A01",
        );
    }
    if msh.field(10).is_empty() {
        issues.error(
            "HL7-MSH10-EMPTY",
            path("10"),
            line,
            "the control id is empty, so no acknowledgement can name the message",
        );
    }
    let version = first(12);
    check_codes(first(11), version, msh.line, prefix, issues);
    let structure = if !declared.is_empty() {
        declared.to_owned()
    } else if code.is_empty() || trigger.is_empty() {
        String::new()
    } else {
        format!("{code}_{trigger}")
    };
    Header {
        line: msh.line,
        component,
        repetition,
        sender: first(3),
        code,
        trigger,
        structure,
        version,
    }
}

/// `MSH-11` and `MSH-12`: values from a short list.
fn check_codes(processing: &str, version: &str, line: usize, prefix: &str, issues: &mut Issues) {
    let line = Some(line);
    let path = |field: &str| format!("{prefix}MSH-{field}");
    if !processing.is_empty() && !["P", "T", "D"].contains(&processing) {
        issues.warning(
            "HL7-MSH11-VALUE",
            path("11"),
            line,
            "the processing id is not P, T or D",
        );
    }
    if version.is_empty() {
        issues.error(
            "HL7-MSH12-EMPTY",
            path("12"),
            line,
            "the HL7 version is empty",
        );
    } else if !VERSIONS.contains(&version) {
        issues.warning(
            "HL7-MSH12-VERSION",
            path("12"),
            line,
            format!("the HL7 version is not one of {}", VERSIONS.join(", ")),
        );
    }
}

/// `PID`: the identifiers, and the date of birth.
fn check_pid(pid: &Segment<'_>, header: &Header<'_>, prefix: &str, issues: &mut Issues) {
    let line = Some(pid.line);
    if pid.field(3).is_empty() {
        issues.warning(
            "HL7-PID3-EMPTY",
            format!("{prefix}PID-3"),
            line,
            "there is no patient identifier",
        );
    }
    for (repeat, identifier) in (1_usize..).zip(pid.field(3).split(header.repetition)) {
        let mut parts = identifier.split(header.component).map(str::trim);
        let number = parts.next().unwrap_or("");
        let authority = parts.nth(2).unwrap_or("").to_uppercase();
        let kind = parts.next().unwrap_or("").to_uppercase();
        let is_nhs = authority.contains("NHS") || kind == "NH" || kind == "NHS";
        if is_nhs && !number.is_empty() && !is_valid_nhs_number(number) {
            bad_nhs_number(format!("{prefix}PID-3[{repeat}]"), pid.line, issues);
        }
    }
    let born = pid
        .field(7)
        .split(header.component)
        .next()
        .unwrap_or("")
        .trim();
    if !born.is_empty() && !is_hl7(born) {
        issues.warning(
            "HL7-PID7-FORMAT",
            format!("{prefix}PID-7"),
            line,
            "this is not an HL7 date",
        );
    }
    // `PID-19` held the NHS number before `PID-3` could repeat.
    let old = pid.field(19);
    if old.chars().any(|c| c.is_ascii_digit())
        && old.chars().all(|c| c.is_ascii_digit() || c == ' ')
        && !is_valid_nhs_number(old)
    {
        bad_nhs_number(format!("{prefix}PID-19"), pid.line, issues);
    }
}

/// An NHS number whose check digit is wrong. The number is not repeated.
pub(super) fn bad_nhs_number(path: String, line: usize, issues: &mut Issues) {
    issues.error(
        "NHS-MOD11",
        path,
        Some(line),
        "this NHS number fails its check digit",
    );
}

/// The segments a message of this type cannot do without.
fn check_segments(present: &[&str], header: &Header<'_>, prefix: &str, issues: &mut Issues) {
    let trigger = header.trigger;
    let (needed, expected): (&[&str], &[&str]) = match (header.code, trigger) {
        ("ADT", "A39" | "A40") => (&["PID", "MRG"], &[]),
        ("ADT", "A01" | "A04" | "A05" | "A08" | "A28" | "A31") => (&["PID"], &["EVN"]),
        ("ADT", _) => (&["PID"], &[]),
        ("ORU", _) => (&["PID", "OBR"], &["OBX"]),
        _ => (&[], &[]),
    };
    for segment in needed.iter().filter(|s| !present.contains(s)) {
        issues.error(
            "HL7-SEG-MISSING",
            format!("{prefix}{segment}"),
            Some(header.line),
            format!("this type of message must have a {segment} segment"),
        );
    }
    for segment in expected.iter().filter(|s| !present.contains(s)) {
        issues.warning(
            "HL7-SEG-MISSING",
            format!("{prefix}{segment}"),
            Some(header.line),
            format!("this type of message usually has a {segment} segment"),
        );
    }
}

/// What the profile adds: the validation the Hub's server would do.
fn check_profile(
    er7: &str,
    profile: Profile,
    present: &[&str],
    header: &Header<'_>,
    prefix: &str,
    issues: &mut Issues,
) {
    let found = match profile {
        Profile::Flow(flow) => flow_schema(er7, flow).map_err(|e| ("HL7-SCHEMA", e)),
        Profile::Standard => {
            ihb_validation::validate_standard(er7, header.version).map_err(|e| ("HL7-STANDARD", e))
        }
        Profile::Risp => {
            check_risp(present, header, prefix, issues);
            return;
        }
        Profile::Auto | Profile::Fhir | Profile::Proms => return,
    };
    let Err((code, error)) = found else {
        return;
    };
    let (path, reason) = match error {
        ValidationError::Schema { path, reason } => (path, reason),
        other => ("message".to_owned(), other.to_string()),
    };
    // The validator stops at the first problem and names no line.
    issues.error(code, format!("{prefix}{path}"), None, reason);
}

/// The flow's schema, as `hl7-server` applies it.
fn flow_schema(er7: &str, flow: Flow) -> Result<(), ValidationError> {
    ihb_validation::validate_flow(er7, flow, None)
}

/// RISP's rules, as `hl7-rest-server` applies them (`spec/19-rest-servers.md`
/// §5.3, §6.4). Written out again here because that crate would bring its web
/// server and message bus with it; a test holds the two together.
fn check_risp(present: &[&str], header: &Header<'_>, prefix: &str, issues: &mut Issues) {
    let line = Some(header.line);
    if header.version != RISP_VERSION {
        issues.error(
            "RISP-VERSION",
            format!("{prefix}MSH-12"),
            line,
            format!("RISP messages must be HL7 {RISP_VERSION}"),
        );
    }
    let structure = header.structure.as_str();
    if RISP_ADT.0.contains(&header.trigger) {
        if header.sender != RISP_ADT.1 {
            issues.error(
                "RISP-MSH3",
                format!("{prefix}MSH-3"),
                line,
                format!(
                    "the sending facility of this message must be {}",
                    RISP_ADT.1
                ),
            );
        }
    } else if RISP_RESULTS.0.contains(&structure) {
        if !RISP_RESULTS.1.contains(&header.sender) {
            issues.error(
                "RISP-MSH3",
                format!("{prefix}MSH-3"),
                line,
                "the sending facility of this message must be from 350 to 358",
            );
        }
        let fits = resolver::custom_schema(RISP_VERSION, structure).map(|xsd| {
            grammar::load(xsd, structure)
                .map_err(|error| error.to_string())
                .and_then(|root| {
                    grammar::match_structure(&root, present).map_err(|error| error.to_string())
                })
        });
        if let Some(Err(reason)) = fits {
            issues.error("HL7-SCHEMA", format!("{prefix}message"), None, reason);
        }
    } else {
        issues.error(
            "RISP-TYPE",
            format!("{prefix}MSH-9"),
            line,
            "RISP sends ADT A28, A31 and A40, ORU_R01 and OMG_O19 only",
        );
    }
}
