//! Payload validators.
//!
//! Implements `spec/19-rest-servers.md` §9.5.
//!
//! # Two kinds of failure, kept apart
//!
//! A payload that does not conform is the sender's problem and a 400
//! ([`Fault::Validation`]). A deployment that allows a structure its schema
//! group has no schema for is the **operator's** problem and a 500
//! ([`Fault::Request`] with `Server.Configuration`): the sender did nothing
//! wrong, and retrying will work once someone fixes the deployment. Collapsing
//! the two turns a configuration error into a message silently discarded as
//! invalid, which is why upstream reports them differently.

use std::path::{Path, PathBuf};

use ihb_validation::{
    Flow, structure, validate_payload, validate_standard_parsed, xml_to_er7, xsd,
};

use crate::adapter::RequestError;

/// Why validation stopped a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The payload is invalid: always a 400 `Client.Validation`.
    Validation(String),
    /// A request-level or configuration failure with its own status.
    Request(RequestError),
}

/// Which validator a deployment uses (`VALIDATOR_TYPE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Validator {
    /// `none`: no schema validation.
    None,
    /// `hl7-xsd`: a flow's schemas, through its dictionary
    /// (`spec/19-rest-servers.md` §9.5.1).
    Hl7Xsd {
        /// `VALIDATION_SCHEMA`.
        flow: Flow,
        /// `ALLOWED_HL7_STRUCTURES`.
        allowed_structures: Vec<String>,
    },
    /// `hl7apy`: the message's own release (`spec/19-rest-servers.md` §9.5.2).
    Hl7Standard {
        /// `ALLOWED_HL7_STRUCTURES`.
        allowed_structures: Vec<String>,
    },
    /// `xsd`: an arbitrary schema file.
    Xsd {
        /// `VALIDATION_SCHEMA`.
        path: PathBuf,
    },
}

impl Validator {
    /// The name `VALIDATOR_TYPE` spells it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Hl7Xsd { .. } => "hl7-xsd",
            Self::Hl7Standard { .. } => "hl7apy",
            Self::Xsd { .. } => "xsd",
        }
    }

    /// Validate a payload.
    ///
    /// # Errors
    ///
    /// [`Fault`], with no field value in its text.
    ///
    /// # Examples
    ///
    /// ```
    /// use rest_server::validator::Validator;
    ///
    /// // `none` accepts anything, by design (spec/19 §9.5).
    /// assert!(Validator::None.validate("<anything/>", Some("anything")).is_ok());
    /// ```
    pub fn validate(&self, payload_xml: &str, structure_id: Option<&str>) -> Result<(), Fault> {
        self.validate_and_retain_er7(payload_xml, structure_id)
            .map(drop)
    }

    /// The HL7 validators already converted the payload. Keep that exact
    /// ER7 for step 6 (`§9.2`), before any validation-only repairs.
    pub(crate) fn validate_and_retain_er7(
        &self,
        payload_xml: &str,
        structure_id: Option<&str>,
    ) -> Result<Option<String>, Fault> {
        match self {
            Self::None => Ok(None),
            Self::Hl7Xsd {
                flow,
                allowed_structures,
            } => validate_hl7_xsd(*flow, allowed_structures, payload_xml, structure_id).map(Some),
            Self::Hl7Standard { allowed_structures } => {
                validate_hl7_standard(allowed_structures, payload_xml, structure_id).map(Some)
            }
            Self::Xsd { path } => validate_xsd(path, payload_xml).map(|()| None),
        }
    }
}

/// An allow-list as the fault text renders it: sorted, comma-space separated.
fn sorted(values: &[String]) -> String {
    let mut sorted: Vec<&str> = values.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.join(", ")
}

/// `hl7_xsd_validator.py`.
fn validate_hl7_xsd(
    flow: Flow,
    allowed: &[String],
    payload_xml: &str,
    structure_id: Option<&str>,
) -> Result<String, Fault> {
    let structure_id = non_empty(structure_id)?;

    if !allowed.is_empty() && !allowed.iter().any(|a| a == structure_id) {
        return Err(unsupported(structure_id, allowed));
    }

    if !flow.has_structure(structure_id) {
        return Err(Fault::Request(RequestError::new(
            "Server.Configuration",
            format!(
                "Schema mapping is not configured for group '{}' and structure '{structure_id}'.",
                flow.as_str()
            ),
            500,
        )));
    }

    let failed = |error: ihb_validation::ValidationError| {
        Fault::Validation(format!("Payload schema validation failed: {error}"))
    };
    let er7 = xml_to_er7(payload_xml).map_err(failed)?;
    validate_payload(&er7, flow, structure_id).map_err(failed)?;
    Ok(er7)
}

/// `hl7apy_validator.py`, with `hl7-2` for hl7apy.
fn validate_hl7_standard(
    allowed: &[String],
    payload_xml: &str,
    structure_id: Option<&str>,
) -> Result<String, Fault> {
    let declared = non_empty(structure_id)?;

    let er7 = xml_to_er7(payload_xml).map_err(|error| {
        tracing::error!(%error, "could not convert the payload to ER7 for validation");
        Fault::Validation("Unable to convert XML payload to ER7 format for validation.".to_string())
    })?;
    let message = ihb_validation::parse(&er7).map_err(|error| {
        tracing::error!(%error, "could not parse the converted payload");
        Fault::Validation(
            "Unable to parse converted ER7 payload for structure verification.".to_string(),
        )
    })?;

    // The structure the message itself names, not the one the envelope's
    // element claims: `xml_to_er7` converts whatever segments sit under the
    // root regardless of the root's own name, so a payload could declare an
    // allowed root while its MSH-9 names a disallowed structure.
    let actual =
        structure::resolve(&message, None).map_or_default(|resolved| resolved.structure_id);
    if actual != declared {
        let actual = if actual.is_empty() {
            "unknown"
        } else {
            // `spec/06-validation.md` §8.2a: `MSH-9` is text the sender wrote.
            ihb_validation::codes::structure(&actual)
        };
        return Err(Fault::Validation(format!(
            "Declared message structure '{declared}' does not match the structure \
             '{actual}' specified in MSH.9 of the payload."
        )));
    }
    if !allowed.is_empty() && !allowed.iter().any(|a| a == &actual) {
        return Err(unsupported(&actual, allowed));
    }

    let version = ihb_fields::read(&message, "MSH-12");
    validate_standard_parsed(&message, &version)
        .map_err(|error| Fault::Validation(format!("Payload validation failed: {error}")))?;
    Ok(er7)
}

/// `xsd_validator.py`.
fn validate_xsd(path: &Path, payload_xml: &str) -> Result<(), Fault> {
    match xsd::validate_file(payload_xml, path) {
        Ok(report) => xsd_decision(&report),
        Err(ihb_validation::ValidationError::Schema { .. }) => Err(Fault::Validation(format!(
            "Configured schema file '{}' could not be read",
            path.display()
        ))),
        Err(error) => Err(Fault::Validation(format!(
            "Payload schema validation failed: {error}"
        ))),
    }
}

/// Surface disagreement without logging the document or either engine's
/// findings. The primary decides in both directions (spec/06 §9.1).
fn xsd_decision(report: &xsd::Report) -> Result<(), Fault> {
    if !report.engines_agreed() {
        tracing::warn!(
            xsd_schema = ?report.primary,
            uppsala = ?report.secondary,
            "XSD validation engines disagree"
        );
    }
    if report.is_valid() {
        return Ok(());
    }
    Err(Fault::Validation(format!(
        "Payload schema validation failed: {}",
        report
            .first_reason()
            .unwrap_or("the payload does not conform to the schema")
    )))
}

/// The structure id, or the fault for its absence.
fn non_empty(structure_id: Option<&str>) -> Result<&str, Fault> {
    structure_id.filter(|id| !id.is_empty()).ok_or_else(|| {
        Fault::Validation("Unable to determine HL7 message structure from payload.".to_string())
    })
}

/// `Unsupported HL7 message structure …`.
fn unsupported(structure: &str, allowed: &[String]) -> Fault {
    Fault::Validation(format!(
        "Unsupported HL7 message structure '{structure}'. Allowed values: {}",
        sorted(allowed)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A conforming PHW `ADT_A05`, as v2.xml.
    fn phw_xml() -> String {
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                   EVN||20250502092900\r\
                   PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r\
                   PV1||U";
        ihb_validation::er7_to_xml_for_flow(er7, Flow::Phw, None).unwrap()
    }

    fn hl7_xsd(allowed: &[&str]) -> Validator {
        Validator::Hl7Xsd {
            flow: Flow::Phw,
            allowed_structures: allowed.iter().map(ToString::to_string).collect(),
        }
    }

    fn message(fault: &Fault) -> &str {
        match fault {
            Fault::Validation(message) => message,
            Fault::Request(error) => &error.message,
        }
    }

    #[test]
    fn none_accepts_anything() {
        // test_validators.py — NoOp.
        assert!(Validator::None.validate("garbage", None).is_ok());
    }

    #[test]
    fn hl7_xsd_accepts_a_conforming_payload() {
        // test_validators.py — hl7-xsd success.
        hl7_xsd(&["ADT_A05"])
            .validate(&phw_xml(), Some("ADT_A05"))
            .unwrap();
    }

    #[test]
    fn the_retained_wire_message_has_no_validation_only_repairs() {
        // spec/19 §9.2 steps 3 and 6, spec/06 §4.6. PHW supplies EVN
        // during validation. The receiver must see the original segment list.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                   PID|||1^^^252^PI||S^F\rPV1||U";
        let xml = ihb_validation::er7_to_xml(er7).unwrap();
        for validator in [hl7_xsd(&["ADT_A05"]), standard(&["ADT_A05"])] {
            let retained = validator
                .validate_and_retain_er7(&xml, Some("ADT_A05"))
                .unwrap();
            assert_eq!(retained.as_deref(), Some(er7));
        }
    }

    #[test]
    fn hl7_xsd_needs_a_structure() {
        let fault = hl7_xsd(&["ADT_A05"])
            .validate(&phw_xml(), None)
            .unwrap_err();
        assert_eq!(
            message(&fault),
            "Unable to determine HL7 message structure from payload."
        );
    }

    #[test]
    fn hl7_xsd_rejects_a_structure_off_the_allow_list_with_a_sorted_list() {
        // test_validators.py — unsupported structure; spec/19 §9.5.
        let fault = hl7_xsd(&["ADT_A39", "ADT_A05"])
            .validate(&phw_xml(), Some("ORU_R01"))
            .unwrap_err();
        assert_eq!(
            message(&fault),
            "Unsupported HL7 message structure 'ORU_R01'. Allowed values: ADT_A05, ADT_A39"
        );
        assert!(matches!(fault, Fault::Validation(_)));
    }

    #[test]
    fn an_allowed_structure_with_no_schema_is_a_500_configuration_fault() {
        // test_validators.py — the Server.Configuration case; spec/19 §9.5.
        let validator = Validator::Hl7Xsd {
            flow: Flow::Phw,
            allowed_structures: vec!["ZZZ_Z99".into()],
        };
        let Fault::Request(error) = validator.validate(&phw_xml(), Some("ZZZ_Z99")).unwrap_err()
        else {
            panic!("a configuration fault is not a validation failure");
        };
        assert_eq!(
            (error.code.as_str(), error.status),
            ("Server.Configuration", 500)
        );
        assert_eq!(
            error.message,
            "Schema mapping is not configured for group 'phw' and structure 'ZZZ_Z99'."
        );
    }

    #[test]
    fn hl7_xsd_rejects_a_payload_that_does_not_fit_its_schema() {
        // test_validators.py — schema failure → ValidationError.
        let without_pid = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                           EVN||20250502092900\rPV1||U";
        let xml = ihb_validation::er7_to_xml(without_pid).unwrap();
        let fault = hl7_xsd(&["ADT_A05"])
            .validate(&xml, Some("ADT_A05"))
            .unwrap_err();
        assert!(
            message(&fault).starts_with("Payload schema validation failed: "),
            "{fault:?}"
        );
        assert!(matches!(fault, Fault::Validation(_)));
    }

    fn standard(allowed: &[&str]) -> Validator {
        Validator::Hl7Standard {
            allowed_structures: allowed.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn hl7apy_accepts_a_message_that_conforms_to_its_release() {
        // test_validators.py — hl7apy success. A complete ADT_A05 for 2.5.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                   EVN||20250502092900\r\
                   PID|1||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r\
                   PV1|1|U";
        let xml = ihb_validation::er7_to_xml(er7).unwrap();
        standard(&["ADT_A05"])
            .validate(&xml, Some("ADT_A05"))
            .unwrap();
    }

    #[test]
    fn hl7apy_checks_the_structure_msh9_names_not_the_one_declared() {
        // spec/19 §9.5 — the allow-list bypass the Python's own comments
        // describe: an allowed root around a disallowed MSH-9.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                   EVN||20250502092900\rPID|1";
        let xml = ihb_validation::er7_to_xml(er7).unwrap();
        let fault = standard(&["ADT_A39"])
            .validate(&xml, Some("ADT_A39"))
            .unwrap_err();
        assert_eq!(
            message(&fault),
            "Declared message structure 'ADT_A39' does not match the structure 'ADT_A05' \
             specified in MSH.9 of the payload."
        );
    }

    #[test]
    fn hl7apy_enforces_the_allow_list_on_the_actual_structure() {
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
                   EVN||20250502092900\rPID|1";
        let xml = ihb_validation::er7_to_xml(er7).unwrap();
        let fault = standard(&["ADT_A39"])
            .validate(&xml, Some("ADT_A05"))
            .unwrap_err();
        assert_eq!(
            message(&fault),
            "Unsupported HL7 message structure 'ADT_A05'. Allowed values: ADT_A39"
        );
    }

    #[test]
    fn hl7apy_rejects_a_message_whose_release_is_not_one_it_can_check() {
        // spec/19 §9.5.2 — the release is the message's own MSH-12, and
        // 2.3.1 is not in `SUPPORTED_VERSIONS`.
        let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.3.1\r\
                   EVN||20250502092900\rPID|1\rPV1|1|U";
        let xml = ihb_validation::er7_to_xml(er7).unwrap();
        let fault = standard(&["ADT_A05"])
            .validate(&xml, Some("ADT_A05"))
            .unwrap_err();
        assert!(
            message(&fault).starts_with("Payload validation failed: "),
            "{fault:?}"
        );
        assert!(
            message(&fault).contains("Unsupported HL7 version"),
            "{fault:?}"
        );
    }

    #[test]
    fn hl7apy_cannot_convert_xml_that_is_not_hl7() {
        let fault = standard(&[])
            .validate("<ADT_A05/>", Some("ADT_A05"))
            .unwrap_err();
        assert!(message(&fault).starts_with("Unable to "), "{fault:?}");
    }

    fn partner_xsd() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rest-server-partner-{}.xsd", std::process::id()));
        std::fs::write(
            &path,
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
                 <xs:element name="Doc"><xs:complexType><xs:sequence>
                   <xs:element name="Id" type="xs:string"/>
                 </xs:sequence></xs:complexType></xs:element>
               </xs:schema>"#,
        )
        .unwrap();
        path
    }

    #[test]
    fn only_disagreements_are_logged_and_the_primary_always_decides() {
        // spec/06 §9.1 and §8.2a. Exercise both directions without relying
        // on a particular defect in either of the installed engines.
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;
        use xsd::Verdict::{Invalid, Valid};

        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl<'a> MakeWriter<'a> for Capture {
            type Writer = <Mutex<Vec<u8>> as MakeWriter<'a>>::Writer;
            fn make_writer(&'a self) -> Self::Writer {
                self.0.make_writer()
            }
        }
        let output = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Capture(Arc::clone(&output)))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for (primary, secondary) in [
                (Valid, Valid),
                (Invalid, Invalid),
                (Valid, Invalid),
                (Invalid, Valid),
            ] {
                let report = xsd::Report {
                    verdict: primary,
                    primary,
                    secondary,
                    findings: vec![xsd::Finding {
                        engine: xsd::Engine::Uppsala,
                        reason: "SECONDARY_SENTINEL".to_string(),
                    }],
                };
                let result = xsd_decision(&report);
                assert_eq!(result.is_ok(), primary == Valid);
                if let Err(fault) = result {
                    assert!(!message(&fault).contains("SECONDARY_SENTINEL"));
                }
            }
        });
        let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("XSD validation engines disagree").count(), 2);
        assert!(log.contains("xsd_schema=Valid uppsala=Invalid"));
        assert!(log.contains("xsd_schema=Invalid uppsala=Valid"));
        assert!(!log.contains("SECONDARY_SENTINEL"));
    }

    #[test]
    fn xsd_validates_against_the_configured_file() {
        // test_validators.py — xsd success and failure; spec/06 §11.1.
        let validator = Validator::Xsd {
            path: partner_xsd(),
        };
        validator
            .validate("<Doc><Id>1</Id></Doc>", Some("Doc"))
            .unwrap();

        let fault = validator
            .validate("<Doc><NEEDLE999>O'NEEDLE</NEEDLE999></Doc>", Some("Doc"))
            .unwrap_err();
        assert!(
            message(&fault).starts_with("Payload schema validation failed: "),
            "{fault:?}"
        );
        // spec/06 §8.2a, §11.1. The first diagnostic reaches an HTTP fault.
        assert!(!message(&fault).contains("NEEDLE"));
    }

    #[test]
    fn xsd_with_an_unreadable_schema_says_so() {
        // test_validators.py — the OSError case.
        let validator = Validator::Xsd {
            path: PathBuf::from("/does/not/exist.xsd"),
        };
        let fault = validator.validate("<Doc/>", Some("Doc")).unwrap_err();
        assert_eq!(
            message(&fault),
            "Configured schema file '/does/not/exist.xsd' could not be read"
        );
    }
}
