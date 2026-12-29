//! Checking a message against its flow's schema, and against a release.
//!
//! Implements `spec/06-validation.md` §3.3, §6 and §8.3.

use hl7_2::validate::Kind;
use hl7_2::{Builder, Message, Options, Severity, Version};

use crate::codes;
use crate::convert;
use crate::error::ValidationError;
use crate::flow::Flow;
use crate::repair;
use crate::structure::{self, TriggerMapping};

/// The HL7 releases this workspace validates against
/// (`spec/06-validation.md` §6.1).
pub const SUPPORTED_VERSIONS: [&str; 4] = ["2.4", "2.5", "2.5.1", "2.6"];

/// The outcome of validating a message, with the v2.xml it produced.
///
/// Both together, because the ingress path needs both and converting twice
/// is wasted work on every message
/// (`spec/06-validation.md` §8.3). The XML is present **even when the
/// message is invalid**: a rejected message is exactly the one an operator
/// wants to look at, and it is stored
/// (`spec/07-hl7-server.md` §3.4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationResult {
    /// The v2.xml rendering.
    pub xml: String,
    /// The structure identifier this was validated as.
    pub structure_id: String,
    /// `MSH-9.1`, or empty.
    pub message_type: String,
    /// `MSH-9.2`, or empty.
    pub trigger_event: String,
    /// `MSH-10`, or empty.
    pub message_control_id: String,
    /// Whether the message conforms.
    pub is_valid: bool,
    /// Why not, when it does not.
    pub error: Option<ValidationError>,
}

impl ValidationResult {
    /// Whether the message conforms.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use ihb_validation::{Flow, validate_and_convert};
    ///
    /// let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
    ///            EVN||20250502092900\r\
    ///            PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r\
    ///            PV1||U";
    /// let result = validate_and_convert(er7, Flow::Phw, None)?;
    /// assert!(result.is_ok());
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.is_valid
    }
}

/// Validate a message against its flow's schema, and return the v2.xml.
///
/// A schema failure is reported **in the result**, not as an `Err`: the
/// caller needs the XML either way. An `Err` here means the message could
/// not be read at all, or the flow has no schema for it.
///
/// # Errors
///
/// - [`ValidationError::Parse`] — the ER7 could not be read.
/// - [`ValidationError::Structure`] — no structure and no trigger.
/// - [`ValidationError::NoSchema`] — this flow has no schema for that
///   structure.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_validation::{Flow, validate_and_convert};
///
/// // A PHW message missing its required PID segment.
/// let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
///            EVN||20250502092900\r\
///            PV1||U";
/// let result = validate_and_convert(er7, Flow::Phw, None)?;
///
/// assert!(!result.is_ok());
/// assert!(result.error.unwrap().to_string().contains("PID"));
/// // The XML is still there, so the message can be stored and inspected.
/// assert!(result.xml.contains("ADT_A05"));
/// # Ok(())
/// # }
/// ```
pub fn validate_and_convert(
    er7: &str,
    flow: Flow,
    trigger_mapping: Option<&TriggerMapping>,
) -> Result<ValidationResult, ValidationError> {
    let message = parse(er7)?;
    validate_and_convert_parsed(&message, flow, trigger_mapping)
}

/// [`validate_and_convert`] for a message that is already parsed.
///
/// The ingress path parses once and then validates, converts and reads
/// header fields from the same message; parsing again per step was measurable
/// in the Python and is why it grew these variants.
///
/// # Errors
///
/// As [`validate_and_convert`], minus the parse failure.
pub fn validate_and_convert_parsed(
    message: &Message,
    flow: Flow,
    trigger_mapping: Option<&TriggerMapping>,
) -> Result<ValidationResult, ValidationError> {
    let resolved = structure::resolve(message, trigger_mapping)?;
    validate_resolved(message, flow, resolved)
}

/// Validate the ER7 from a v2.xml payload against its declared structure
/// (`spec/06-validation.md` `§1.1`, `§3.3`).
///
/// # Errors
///
/// A parse error or any failure of [`validate_payload_parsed`].
pub fn validate_payload(
    er7: &str,
    flow: Flow,
    declared: &str,
) -> Result<ValidationResult, ValidationError> {
    validate_payload_parsed(&parse(er7)?, flow, declared)
}

/// Validate parsed ER7 against the structure selected by the XML root.
///
/// Implements `spec/08-hl7-soap-server.md` `§3.9` and
/// `spec/19-rest-servers.md` `§9.5.1`. Resolve an absent MSH-9.3 by
/// trigger before comparing (`spec/06-validation.md` `§2`).
///
/// # Errors
///
/// Reject a conflicting structure before selecting a dictionary grammar.
/// Return schema failures directly because XML ingress already has the
/// sender's original XML and must never forward a failed validation.
pub fn validate_payload_parsed(
    message: &Message,
    flow: Flow,
    declared: &str,
) -> Result<ValidationResult, ValidationError> {
    let resolved = structure::resolve(message, None)?;
    if resolved.structure_id != declared {
        return Err(ValidationError::schema(
            "MSH-9",
            "the message structure does not match the XML root",
        ));
    }
    let result = validate_resolved(message, flow, resolved)?;
    match result.error {
        Some(error) => Err(error),
        None => Ok(result),
    }
}

/// Validate and render using the same structure resolution at both ingresses.
fn validate_resolved(
    message: &Message,
    flow: Flow,
    resolved: structure::Resolved,
) -> Result<ValidationResult, ValidationError> {
    if !flow.has_structure(&resolved.structure_id) {
        return Err(ValidationError::NoSchema {
            flow: flow.as_str().to_string(),
            structure: codes::structure(&resolved.structure_id).to_string(),
            available: available(flow),
        });
    }

    // The Python's conversion supplies a required-but-missing EVN or PV1
    // before validating, so a message without one is accepted with the
    // segment invented. Doing it here, on a copy, keeps that behaviour while
    // leaving what gets forwarded untouched. See spec/06-validation.md §4.6.
    let (repaired, _supplied) =
        repair::supply_required_segments(message, flow, &resolved.structure_id)?;
    let repaired_er7 = repaired.to_er7();

    let outcome = check(&repaired_er7, flow);
    let xml = if outcome.is_some() {
        convert::rejected_xml(&repaired_er7, flow, &resolved)?
    } else {
        convert::er7_to_xml_for_flow(&repaired_er7, flow, resolved.override_structure.as_deref())?
    };

    Ok(ValidationResult {
        xml,
        structure_id: resolved.structure_id,
        message_type: resolved.message_type,
        trigger_event: resolved.trigger_event,
        message_control_id: message.get("MSH-10").ok().flatten().unwrap_or_default(),
        is_valid: outcome.is_none(),
        error: outcome,
    })
}

/// Validate against a flow's schema, discarding the XML.
///
/// # Errors
///
/// As [`validate_and_convert`], plus [`ValidationError::Schema`] when the
/// message does not conform — because a caller that did not ask for the XML
/// wants the failure as an error rather than a field to remember to check.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_validation::{Flow, validate_flow};
///
/// let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
///            EVN||20250502092900\r\
///            PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r\
///            PV1||U";
/// validate_flow(er7, Flow::Phw, None)?;
/// # Ok(())
/// # }
/// ```
pub fn validate_flow(
    er7: &str,
    flow: Flow,
    trigger_mapping: Option<&TriggerMapping>,
) -> Result<(), ValidationError> {
    let result = validate_and_convert(er7, flow, trigger_mapping)?;
    result.error.map_or(Ok(()), Err)
}

/// Validate a message against a standard HL7 release.
///
/// Selected by `HL7_VALIDATION_STANDARD`, and separate from the flow schema:
/// a flow's schema says what that sender may send, and this says what the
/// release permits at all.
///
/// # Errors
///
/// - [`ValidationError::UnsupportedVersion`] — not one of
///   [`SUPPORTED_VERSIONS`].
/// - [`ValidationError::Parse`] — the ER7 could not be read.
/// - [`ValidationError::Standard`] — the message does not conform.
///
/// # Examples
///
/// ```
/// use ihb_validation::validate_standard;
///
/// let error = validate_standard("MSH|^~\\&|A", "2.9").unwrap_err();
/// assert!(error.to_string().contains("Supported versions: 2.4, 2.5, 2.5.1, 2.6"));
/// ```
pub fn validate_standard(er7: &str, version: &str) -> Result<(), ValidationError> {
    check_version_supported(version)?;
    let message = parse(er7)?;
    validate_standard_parsed(&message, version)
}

/// [`validate_standard`] for a message that is already parsed.
///
/// Additionally checks that the message's own `MSH-12` agrees with the
/// requested release, which [`validate_standard`] cannot do without
/// re-reading the header (`spec/06-validation.md` §6.2).
///
/// # Errors
///
/// As [`validate_standard`], plus [`ValidationError::VersionMismatch`].
pub fn validate_standard_parsed(message: &Message, version: &str) -> Result<(), ValidationError> {
    check_version_supported(version)?;

    let declared = message
        .get("MSH-12")
        .ok()
        .flatten()
        .unwrap_or_default()
        .trim()
        .to_string();

    if !declared.is_empty() && declared != version {
        return Err(ValidationError::VersionMismatch {
            actual: codes::version(&declared).to_string(),
            requested: version.to_string(),
        });
    }

    errors_of(message)
        .into_iter()
        .next()
        .map_or(Ok(()), |first| {
            Err(ValidationError::Standard {
                version: version.to_string(),
                reason: described(first).1,
            })
        })
}

/// Parse an ER7 message, mapping the failure to this crate's error.
///
/// # Errors
///
/// [`ValidationError::Parse`].
pub fn parse(er7: &str) -> Result<Message, ValidationError> {
    read_message(er7, None).map_err(parse_error)
}

/// Read the header before applying the deployment's version policy
/// (`spec/07-hl7-server.md` `§3.1`, `§4.3`). The parser now requires a
/// recognised release even for a NACK or a transformer's empty destination.
/// In those two version error cases only, retain the previous 2.5 dictionary
/// selection (`spec/06-validation.md` `§6.2a`). Replace the builder's entire
/// wire message, including separators, so no builder default reaches MSH.
fn read_message(text: &str, flow: Option<Flow>) -> Result<Message, hl7_2::Error> {
    let options = Options {
        dictionary: flow.map(Flow::dictionary),
        ..Options::new()
    };
    match hl7_2::parse_with_options(text, &options) {
        Err(hl7_2::Error::MissingVersion | hl7_2::Error::BadVersion(_)) => {}
        result => return result,
    }

    // Apply the same file/line normalisation as hl7_2::parse_with_options.
    let normalized = text
        .split(['\r', '\n'])
        .map(|line| line.trim_start_matches('\u{feff}').trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\r");
    let raw = hl7_2::er7::parse(&normalized)?;
    let builder = match options.dictionary {
        Some(dictionary) => Builder::with_dictionary(Version::V2_5, dictionary)?,
        None => Builder::new(Version::V2_5)?,
    };
    let mut message = builder.build()?;
    *message.raw_mut() = raw;
    Ok(message)
}

/// Keep the fixed diagnostics of §6.4. The parser's header detail can
/// include a character taken directly from the message (§8.2a).
fn parse_error(error: hl7_2::Error) -> ValidationError {
    match error {
        hl7_2::Error::Empty | hl7_2::Error::MissingMsh => ValidationError::parse(error),
        hl7_2::Error::BadMshHeader(_) => ValidationError::parse("malformed MSH header"),
        _ => ValidationError::parse("invalid HL7 message"),
    }
}

/// Parse an ER7 message under a flow's dictionary.
///
/// # Errors
///
/// [`ValidationError::Parse`].
pub fn parse_for_flow(er7: &str, flow: Flow) -> Result<Message, ValidationError> {
    read_message(er7, Some(flow)).map_err(parse_error)
}

/// Validate a message against a flow's schema, returning the first problem.
fn check(er7: &str, flow: Flow) -> Option<ValidationError> {
    let message = match parse_for_flow(er7, flow) {
        Ok(message) => message,
        Err(error) => return Some(error),
    };

    errors_of(&message).into_iter().next().map(|first| {
        let (path, reason) = described(first);
        ValidationError::schema(path, reason)
    })
}

/// A diagnostic's path and detail, with nothing of the message in either.
///
/// Of the kinds that count (see [`counts_against_a_flow_schema`]) only
/// `SegmentUnknown` takes its text from the message: it names the segment. A
/// line that is not a segment at all, such as the second line of a wrapped
/// address, has a "name" as well, and it is whatever came before the first
/// field separator (`spec/06-validation.md` §8.2a).
fn described(diagnostic: hl7_2::Diagnostic) -> (String, String) {
    if diagnostic.kind == Kind::SegmentUnknown
        && !diagnostic
            .path
            .rsplit_once('[')
            .is_some_and(|(name, _)| codes::is_segment(name))
    {
        return (
            codes::UNRECOGNISED.to_string(),
            "the message carries a segment whose name is not a segment code".to_string(),
        );
    }
    (diagnostic.path, diagnostic.detail)
}

/// The `Error`-severity diagnostics that count against a message.
///
/// **`ValueFormat` is excluded**, and this is the single most consequential
/// line in the crate (`spec/06-validation.md` §3.3.2a).
///
/// `hl7-2` checks that a value matches its data type — that a `DTM` parses
/// as a timestamp, that an `NM` is numeric. The flow XSDs do not: every
/// primitive in them is `<xsd:restriction base="xsd:string"/>`, so
/// `xmlschema` never looked at a value's shape and the Python's verdict never
/// depended on one. Including these would reject messages that are flowing
/// through production today — starting with the PHW sample, whose `MSH-7` is
/// `2025-05-05 23:23:32`, the very value the PHW transformer exists to
/// normalise.
///
/// It is also what keeps [`ValidationError`] free of patient data:
/// `ValueFormat` is the only diagnostic kind whose text embeds the value it
/// is complaining about.
fn errors_of(message: &Message) -> Vec<hl7_2::Diagnostic> {
    message
        .validate()
        .into_iter()
        .filter(counts_against_a_flow_schema)
        .collect()
}

/// Whether a diagnostic makes a message invalid *for a flow schema*.
///
/// Two adjustments to `hl7-2`'s own severities, and both come from the same
/// place: a flow dictionary was compiled from an XSD that **enumerates
/// exactly what that sender may send**, which is a stronger claim than a
/// bundled release's tables make.
///
/// **`ValueFormat` is excluded**, though `hl7-2` calls it an error. See
/// `spec/06-validation.md` §3.3.2a: the XSDs declare every primitive as an
/// unconstrained `xsd:string`, so `xmlschema` never checked a value's shape.
/// Including these would reject the PHW sample, whose `MSH-7` is
/// `2025-05-05 23:23:32` — the very value the PHW transformer exists to
/// normalise. It is also the only diagnostic kind whose text embeds the
/// value it is complaining about, so excluding it is what keeps
/// [`ValidationError`] free of patient data.
///
/// **`SegmentUnknown` and `StructureMismatch` are included**, though
/// `hl7-2` calls them warnings. Its reasoning is sound for a bundled release
/// — an unrecognised segment is usually a local extension rather than a
/// malformed message — but a flow XSD lists the segments that flow permits,
/// so one it does not list is a schema violation. A local Z-segment arrives
/// as `StructureMismatch`, detailed as "the message also carries local
/// Z-segments, which no structure describes". The Python rejects both, and
/// accepting them would mean forwarding to MPI a message production
/// currently bounces. See `spec/06-validation.md` §3.3.2c.
fn counts_against_a_flow_schema(diagnostic: &hl7_2::Diagnostic) -> bool {
    match diagnostic.kind {
        Kind::ValueFormat => false,
        Kind::SegmentUnknown | Kind::StructureMismatch => true,
        _ => diagnostic.severity == Severity::Error,
    }
}

/// Reject a release this workspace does not validate against.
fn check_version_supported(version: &str) -> Result<(), ValidationError> {
    if SUPPORTED_VERSIONS.contains(&version) {
        Ok(())
    } else {
        Err(ValidationError::UnsupportedVersion {
            version: codes::version(version).to_string(),
            supported: SUPPORTED_VERSIONS.join(", "),
        })
    }
}

/// A flow's structures, for [`ValidationError::NoSchema`].
fn available(flow: Flow) -> String {
    let structures = flow.structures();
    if structures.is_empty() {
        "<none>".to_string()
    } else {
        structures.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PHW message that conforms.
    const PHW: &str = concat!(
        "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r",
        "EVN||20250502092900\r",
        "PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r",
        "PV1||U"
    );

    #[test]
    fn refused_headers_keep_the_parse_prefix_without_quoting_input() {
        // spec/06-validation.md §6.4, §8.2a
        let message = "MSH|^~Q&|";
        for result in [parse(message), parse_for_flow(message, Flow::Phw)] {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Unable to parse ER7 message: malformed MSH header"
            );
        }
    }

    #[test]
    fn a_conforming_message_validates() {
        let result = validate_and_convert(PHW, Flow::Phw, None).unwrap();
        assert!(result.is_ok(), "{:?}", result.error);
        assert_eq!(result.structure_id, "ADT_A05");
        assert_eq!(result.message_type, "ADT");
        assert_eq!(result.trigger_event, "A31");
        assert_eq!(result.message_control_id, "M1");
    }

    #[test]
    fn payload_structure_comparison_includes_inferred_structures() {
        // spec/06 §2.1–§2.4, §3.3, §8.2a. Compare the resolved structure,
        // preserving A31 carried by A05 even when MSG.3 is absent.
        let inferred = PHW.replace("^ADT_A05", "");
        let validated = validate_payload(&inferred, Flow::Phw, "ADT_A05").unwrap();
        assert_eq!(validated.trigger_event, "A31");
        for er7 in [inferred, PHW.replace("ADT_A05", "PRIVATE_SENTINEL")] {
            let error = validate_payload(&er7, Flow::Phw, "ADT_A39").unwrap_err();
            assert_eq!(
                error.to_string(),
                "the message structure does not match the XML root (path: MSH-9)"
            );
        }
    }

    #[test]
    fn a_missing_required_segment_fails() {
        // spec/06-validation.md §3.3.2 — a structural error counts.
        let without_pid: String = PHW
            .split('\r')
            .filter(|s| !s.starts_with("PID"))
            .collect::<Vec<_>>()
            .join("\r");

        let result = validate_and_convert(&without_pid, Flow::Phw, None).unwrap();
        assert!(!result.is_ok());
        assert!(result.error.unwrap().to_string().contains("PID"));
    }

    #[test]
    fn the_xml_is_produced_even_when_the_message_is_invalid() {
        // spec/06-validation.md §8.3, spec/07-hl7-server.md §3.4.4 — a
        // rejected message is the one an operator wants to look at.
        let without_pid: String = PHW
            .split('\r')
            .filter(|s| !s.starts_with("PID"))
            .collect::<Vec<_>>()
            .join("\r");

        let result = validate_and_convert(&without_pid, Flow::Phw, None).unwrap();
        assert!(!result.is_ok());
        assert!(result.xml.contains("ADT_A05"));
    }

    #[test]
    fn a_value_that_is_not_its_declared_type_does_not_fail_validation() {
        // spec/06-validation.md §3.3.2a — the finding the Phase 0 probe
        // turned up. MSH-7 here is not a valid DTM, and the PHW transformer
        // exists to normalise exactly this. Rejecting it would break the
        // flow.
        let odd_datetime = PHW.replace("20250505232332", "2025-05-05 23:23:32");
        let result = validate_and_convert(&odd_datetime, Flow::Phw, None).unwrap();
        assert!(
            result.is_ok(),
            "a ValueFormat diagnostic must not fail a message: {:?}",
            result.error
        );
    }

    #[test]
    fn a_structural_error_still_fails_after_the_value_format_exclusion() {
        // The exclusion must not have thrown out the baby: structural
        // diagnostics are still errors.
        let odd_and_broken = PHW
            .replace("20250505232332", "2025-05-05 23:23:32")
            .split('\r')
            .filter(|s| !s.starts_with("PID"))
            .collect::<Vec<_>>()
            .join("\r");

        let result = validate_and_convert(&odd_and_broken, Flow::Phw, None).unwrap();
        assert!(!result.is_ok());
    }

    #[test]
    fn a_structure_the_flow_has_no_schema_for_is_an_error() {
        // spec/06-validation.md §3.1.2
        let a03 = PHW.replace("ADT^A31^ADT_A05", "ADT^A03^ADT_A03");
        let error = validate_and_convert(&a03, Flow::Phw, None).unwrap_err();

        let text = error.to_string();
        assert!(text.contains("ADT_A03"), "{text}");
        assert!(text.contains("Available: ADT_A05, ADT_A39"), "{text}");
    }

    #[test]
    fn an_unparseable_message_is_an_error_not_a_verdict() {
        let error = validate_and_convert("not a message", Flow::Phw, None).unwrap_err();
        assert!(error.to_string().starts_with("Unable to parse ER7 message"));
    }

    #[test]
    fn validate_flow_reports_a_failure_as_an_error() {
        let without_pid: String = PHW
            .split('\r')
            .filter(|s| !s.starts_with("PID"))
            .collect::<Vec<_>>()
            .join("\r");

        assert!(validate_flow(&without_pid, Flow::Phw, None).is_err());
        assert!(validate_flow(PHW, Flow::Phw, None).is_ok());
    }

    #[test]
    fn an_unsupported_release_is_rejected_before_anything_else() {
        // spec/06-validation.md §6.1 — including for input that would not
        // have parsed, so the version check is unambiguously first.
        let error = validate_standard("nonsense", "2.9").unwrap_err();
        assert!(matches!(error, ValidationError::UnsupportedVersion { .. }));
    }

    #[test]
    fn every_supported_release_is_accepted_as_a_release() {
        // spec/06-validation.md §6.1
        for version in SUPPORTED_VERSIONS {
            assert!(check_version_supported(version).is_ok(), "{version}");
        }
        assert!(check_version_supported("2.3.1").is_err());
    }

    #[test]
    fn a_declared_release_that_disagrees_is_a_mismatch() {
        // spec/06-validation.md §6.2
        let message = hl7_2::parse(PHW).unwrap();
        let error = validate_standard_parsed(&message, "2.4").unwrap_err();
        assert_eq!(
            error.to_string(),
            "Message version 2.5 does not match requested version 2.4"
        );
    }

    #[test]
    fn choosing_a_dictionary_never_supplies_a_header_field() {
        // spec/06-validation.md §6.2a, spec/07-hl7-server.md §3.1.2.
        // Exercise a non-default delimiter set, an absent processing id,
        // and both forms of an omitted version.
        for suffix in ["", "$", "$unknown", "$\"\""] {
            let wire = format!("MSH$%~/&$252$252$100$100$20260729$$ADT%A31$M1${suffix}\rPID$$$1");
            let file = format!("\u{feff}{}\r\n", wire.replace('\r', "\r\n"));
            let plain = parse(&file).unwrap();
            let scoped = parse_for_flow(&file, Flow::Phw).unwrap();
            assert_eq!(plain.version(), Version::V2_5);
            assert_eq!(scoped.dictionary().name(), "phw");
            for message in [plain, scoped] {
                assert_eq!(message.to_er7(), wire);
                assert_eq!(message.get("MSH-9.2").unwrap().as_deref(), Some("A31"));
            }
        }
    }

    #[test]
    fn a_message_with_no_declared_release_is_not_a_mismatch() {
        // An absent MSH-12 cannot disagree with anything.
        let no_version = PHW.replace("|P|2.5", "|P|");
        let message = parse(&no_version).unwrap();
        assert!(!matches!(
            validate_standard_parsed(&message, "2.5"),
            Err(ValidationError::VersionMismatch { .. })
        ));
    }
}
