//! Routing an `eventCode` to a bundle shape.
//!
//! Implements `spec/16-proms-transformer.md` §2.2 and §2.4.1.
//!
//! # Ten types, ten codes
//!
//! Upstream #512 and #514 to #517 moved every event WPAS really sends onto
//! the Promptly WPAS Integration IG and gave surgery, pre-admission and
//! discharge the codes WPAS uses (`SURGERY`, `TOCOMEIN`, `DISCHARGE`). The
//! `PREOP-*` codes are still placeholders, and the bare `PREOP` survives as a
//! **legacy alias** of `PREOP-AS` ([`LEGACY_ALIASES`]) (§10.7).
//!
//! The collision `spec/16-proms-transformer.md` §9.8 recorded — a discharge
//! arriving as `SURGERY` becoming a `Procedure` — is therefore confined to
//! the bare `PREOP`.

/// The clinical resource a bundle carries (§2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clinical {
    /// A referral.
    ServiceRequest,
    /// A performed procedure.
    Procedure,
    /// A scheduled, rescheduled or cancelled appointment.
    Appointment,
    /// An admission, pre-admission, outpatient visit or discharge.
    Encounter,
}

impl Clinical {
    /// The FHIR resource type name, as written in `resourceType` and in a
    /// bundle entry's `fullUrl` reference type.
    #[must_use]
    pub const fn resource_type(self) -> &'static str {
        match self {
            Self::ServiceRequest => "ServiceRequest",
            Self::Procedure => "Procedure",
            Self::Appointment => "Appointment",
            Self::Encounter => "Encounter",
        }
    }
}

/// Which entries a bundle carries (§3), and so whether it follows the
/// Promptly WPAS Integration IG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// The IG Referral: referrer, consultant and organisation, no location.
    Referral,
    /// The IG Procedure and cancelled Appointment: the clinical resource and
    /// the consultant `Practitioner`.
    WithConsultant,
    /// The IG Encounter: the clinical resource and nothing after it.
    ClinicalOnly,
    /// The older shape, kept by the `PREOP` placeholders until WPAS and
    /// Promptly agree their codes: practitioner, organisation, location.
    Standard,
}

impl Shape {
    /// Whether this shape claims the WPAS IG's profiles, event system and
    /// lowercase event codes (upstream's `MessageType.wpas_ig`).
    #[must_use]
    pub const fn is_ig(self) -> bool {
        !matches!(self, Self::Standard)
    }
}

/// One routed message type (§2.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageType {
    /// The `eventCode` that selects it.
    pub code: &'static str,
    /// The Python's name for it, which appears in log lines.
    pub name: &'static str,
    /// `MessageHeader.eventCoding.code`: the IG's own code for an IG bundle,
    /// which several events share (§2.4.1).
    pub event_code: &'static str,
    /// `MessageHeader.eventCoding.display`.
    pub event_display: &'static str,
    /// The clinical resource this bundle carries.
    pub clinical: Clinical,
    /// The entries this bundle carries (§3).
    pub shape: Shape,
    /// `MessageHeader.definition`, appended to the definition base. `None`
    /// for an IG bundle: the IG has no `MessageDefinition`.
    pub definition_suffix: Option<&'static str>,
    /// `Appointment.status`, where the bundle has one.
    pub appointment_status: Option<&'static str>,
}

/// `MessageHeader.eventCoding.system` of a bundle that is not an IG one.
pub const EVENT_SYSTEM: &str = "https://fhir.promptly.health/wpas/CodeSystem/wpas-event-codes";

/// The base `MessageHeader.definition` is appended to; the per-type tail is
/// [`MessageType::definition_suffix`].
pub const DEFINITION_BASE: &str = "https://fhir.promptly.health/wpas/MessageDefinition/wpas";

/// §2.4.1's table: one entry per **type**, in the order of upstream's
/// `message_types.py`.
///
/// Each type's [`MessageType::code`] is its canonical code; the legacy bare
/// `PREOP` reaches its type through [`LEGACY_ALIASES`].
pub const MESSAGE_TYPES: [MessageType; 9] = [
    MessageType {
        code: "REFERRAL",
        name: "REFERRAL",
        event_code: "REFERRAL",
        event_display: "Patient Referral",
        clinical: Clinical::ServiceRequest,
        shape: Shape::Referral,
        definition_suffix: None,
        appointment_status: None,
    },
    MessageType {
        code: "SURGERY",
        name: "SURGERY_PERFORMED",
        event_code: "procedure",
        event_display: "Procedure",
        clinical: Clinical::Procedure,
        shape: Shape::WithConsultant,
        definition_suffix: None,
        appointment_status: None,
    },
    MessageType {
        code: "PREOP-AS",
        name: "APPOINTMENT_SCHEDULED",
        event_code: "PREOP-AS",
        event_display: "Appointment Scheduled",
        clinical: Clinical::Appointment,
        shape: Shape::Standard,
        definition_suffix: Some("/appointment"),
        appointment_status: Some("booked"),
    },
    MessageType {
        code: "INPATIENT",
        name: "INPATIENT_ADMISSION",
        event_code: "encounter",
        event_display: "Encounter",
        clinical: Clinical::Encounter,
        shape: Shape::ClinicalOnly,
        definition_suffix: None,
        appointment_status: None,
    },
    MessageType {
        code: "CANCELLED",
        name: "APPOINTMENT_CANCELLED",
        event_code: "appointment",
        event_display: "Appointment",
        clinical: Clinical::Appointment,
        shape: Shape::WithConsultant,
        definition_suffix: None,
        appointment_status: Some("cancelled"),
    },
    MessageType {
        code: "TOCOMEIN",
        name: "PREADMISSION",
        event_code: "encounter",
        event_display: "Encounter",
        clinical: Clinical::Encounter,
        shape: Shape::ClinicalOnly,
        definition_suffix: None,
        appointment_status: None,
    },
    MessageType {
        code: "PREOP-VIS",
        name: "OUTPATIENT_VISIT",
        event_code: "PREOP-VIS",
        event_display: "Outpatient Visit",
        clinical: Clinical::Encounter,
        shape: Shape::Standard,
        definition_suffix: Some("/outpatient"),
        appointment_status: None,
    },
    MessageType {
        code: "DISCHARGE",
        name: "DISCHARGE",
        event_code: "encounter",
        event_display: "Encounter",
        clinical: Clinical::Encounter,
        shape: Shape::ClinicalOnly,
        definition_suffix: None,
        appointment_status: None,
    },
    MessageType {
        code: "PREOP-AR",
        name: "APPOINTMENT_RESCHEDULE",
        event_code: "PREOP-AR",
        event_display: "Appointment Reschedule",
        clinical: Clinical::Appointment,
        shape: Shape::Standard,
        definition_suffix: Some("/appointment-reschedule"),
        appointment_status: Some("booked"),
    },
];

/// Codes that select a type whose canonical [`MessageType::code`] differs
/// (§2.4.1).
///
/// Upstream keeps the bare `PREOP` "as a legacy fallback, routed to the
/// original Appointment Scheduled scenario".
pub const LEGACY_ALIASES: [(&str, &str); 1] = [("PREOP", "PREOP-AS")];

/// The type a routing key selects, canonical code or legacy alias.
fn find(key: &str) -> Option<&'static MessageType> {
    let canonical = LEGACY_ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map_or(key, |(_, canonical)| *canonical);

    MESSAGE_TYPES.iter().find(|t| t.code == canonical)
}

/// Why a payload could not be routed (§2.3).
///
/// Whether a code was there, and not what it said: the code and the root tag
/// are whatever the sender wrote, and this is logged (§2.3.1).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "cannot route the WPAS message: {}. Expected one of: {expected}",
    if *has_event_code { "its eventCode is not one of ours" } else { "it has no eventCode" }
)]
pub struct RoutingError {
    /// Whether the payload carried an event code at all (§2.5.7).
    pub has_event_code: bool,
    /// Every routable code, legacy aliases included, sorted (§2.4.3).
    pub expected: String,
}

/// Select a message type (§2.1, §2.1.1, §2.3).
///
/// The event code first, then the root tag as a fallback. A legacy bare
/// `PREOP` resolves to the suffixed type.
///
/// # Errors
///
/// [`RoutingError`] when neither resolves — §2.3 makes that a failed
/// transform, so the message is abandoned rather than turned into a bundle
/// nobody asked for.
///
/// # Examples
///
/// ```
/// use xml_fhir_proms_transformer::message_type::{resolve, Clinical};
///
/// let referral = resolve(Some("REFERRAL"), "PromsEventRequest").unwrap();
/// assert_eq!(referral.clinical, Clinical::ServiceRequest);
///
/// // §2.4.1 — the bare legacy code routes to the original scenario.
/// assert_eq!(resolve(Some("PREOP"), "").unwrap().code, "PREOP-AS");
///
/// // §2.3 — anything else fails, and the message names what would work.
/// let error = resolve(Some("UNKNOWN_TYPE"), "PromsEventRequest").unwrap_err();
/// assert!(error.to_string().contains("REFERRAL"), "{error}");
/// ```
pub fn resolve(
    event_code: Option<&str>,
    root_tag: &str,
) -> Result<&'static MessageType, RoutingError> {
    for candidate in [event_code.unwrap_or_default(), root_tag] {
        let key = candidate.trim().to_ascii_uppercase();
        if key.is_empty() {
            continue;
        }
        if let Some(found) = find(&key) {
            return Ok(found);
        }
    }

    // §2.4.3: the Python lists `sorted(MESSAGE_TYPES_BY_CODE)`, whose keys
    // are the canonical codes *and* the legacy one.
    let mut expected: Vec<&str> = MESSAGE_TYPES
        .iter()
        .map(|t| t.code)
        .chain(LEGACY_ALIASES.iter().map(|(alias, _)| *alias))
        .collect();
    expected.sort_unstable();

    Err(RoutingError {
        has_event_code: event_code.is_some_and(|code| !code.trim().is_empty()),
        expected: expected.join(", "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_of_the_routing_table() {
        // spec/16-proms-transformer.md §2.4.1 and §8.2.
        let expected = [
            (
                "REFERRAL",
                Clinical::ServiceRequest,
                Shape::Referral,
                "REFERRAL",
                "Patient Referral",
                None,
            ),
            (
                "SURGERY",
                Clinical::Procedure,
                Shape::WithConsultant,
                "procedure",
                "Procedure",
                None,
            ),
            (
                "PREOP-AS",
                Clinical::Appointment,
                Shape::Standard,
                "PREOP-AS",
                "Appointment Scheduled",
                Some("/appointment"),
            ),
            (
                "INPATIENT",
                Clinical::Encounter,
                Shape::ClinicalOnly,
                "encounter",
                "Encounter",
                None,
            ),
            (
                "CANCELLED",
                Clinical::Appointment,
                Shape::WithConsultant,
                "appointment",
                "Appointment",
                None,
            ),
            (
                "TOCOMEIN",
                Clinical::Encounter,
                Shape::ClinicalOnly,
                "encounter",
                "Encounter",
                None,
            ),
            (
                "PREOP-VIS",
                Clinical::Encounter,
                Shape::Standard,
                "PREOP-VIS",
                "Outpatient Visit",
                Some("/outpatient"),
            ),
            (
                "DISCHARGE",
                Clinical::Encounter,
                Shape::ClinicalOnly,
                "encounter",
                "Encounter",
                None,
            ),
            (
                "PREOP-AR",
                Clinical::Appointment,
                Shape::Standard,
                "PREOP-AR",
                "Appointment Reschedule",
                Some("/appointment-reschedule"),
            ),
        ];

        assert_eq!(expected.len(), MESSAGE_TYPES.len());
        for (code, clinical, shape, event_code, display, suffix) in expected {
            let found =
                resolve(Some(code), "PromsEventRequest").unwrap_or_else(|e| panic!("{code}: {e}"));

            assert_eq!(found.code, code);
            assert_eq!(found.clinical, clinical, "{code}");
            assert_eq!(found.shape, shape, "{code}");
            assert_eq!(found.event_code, event_code, "{code}");
            assert_eq!(found.event_display, display, "{code}");
            assert_eq!(found.definition_suffix, suffix, "{code}");
        }
    }

    #[test]
    fn the_retired_codes_no_longer_route() {
        // §10.7 — three placeholders, and the earlier name for `TOCOMEIN`. Upstream
        // dropped them, and a message carrying one fails rather than being
        // filed as something it may not be.
        for code in ["SURGERY-PROC", "SURGERY-PERF", "SURGERY-DN", "PREREAD"] {
            assert!(resolve(Some(code), "PromsEventRequest").is_err(), "{code}");
        }
    }

    #[test]
    fn the_legacy_bare_preop_routes_to_the_original_scenario() {
        // §2.4.1 — a legacy fallback, NOT an alias of the newer scenarios.
        assert_eq!(resolve(Some("PREOP"), "").unwrap().code, "PREOP-AS");
        assert_eq!(
            resolve(Some("preop"), "").unwrap().name,
            "APPOINTMENT_SCHEDULED"
        );
    }

    #[test]
    fn the_appointment_types_differ_in_status() {
        // §2.4.
        let status = |code| resolve(Some(code), "").unwrap().appointment_status;

        assert_eq!(status("PREOP-AS"), Some("booked"));
        assert_eq!(status("PREOP-AR"), Some("booked"));
        assert_eq!(status("CANCELLED"), Some("cancelled"));
    }

    #[test]
    fn only_the_preop_placeholders_keep_the_older_shape_and_a_definition() {
        // §3 and §6.2 — the IG has no MessageDefinition, and its event codes
        // are lowercase.
        for message_type in &MESSAGE_TYPES {
            let placeholder = message_type.code.starts_with("PREOP");
            assert_eq!(
                message_type.shape.is_ig(),
                !placeholder,
                "{}",
                message_type.code
            );
            assert_eq!(
                message_type.definition_suffix.is_some(),
                placeholder,
                "{}",
                message_type.code
            );
        }
    }

    #[test]
    fn a_code_is_matched_case_insensitively_and_trimmed() {
        // §2.5.7 upper-cases before routing, and a payload can carry
        // whitespace around a value.
        for code in ["referral", "REFERRAL", " Referral ", "ReFeRrAl"] {
            assert_eq!(resolve(Some(code), "").unwrap().code, "REFERRAL", "{code}");
        }
    }

    #[test]
    fn an_unknown_code_fails_and_says_what_would_have_worked() {
        // §2.3 — the message is abandoned, so the error is the only thing
        // an operator gets.
        let error = resolve(Some("UNKNOWN_TYPE"), "PromsEventRequest").unwrap_err();

        // §2.3.1 — told apart from having none, and not quoted.
        assert!(error.has_event_code);
        assert!(!resolve(None, "WpasMessage").unwrap_err().has_event_code);
        let rendered = error.to_string();
        assert!(!rendered.contains("UNKNOWN_TYPE"), "{rendered}");
        assert!(rendered.contains("not one of ours"), "{rendered}");
        // §2.4.3 — the sorted key list, the bare legacy code included.
        assert!(
            rendered.ends_with(
                "CANCELLED, DISCHARGE, INPATIENT, PREOP, PREOP-AR, PREOP-AS, PREOP-VIS, \
                 REFERRAL, SURGERY, TOCOMEIN"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn the_root_tag_is_a_fallback_that_never_resolves_in_practice() {
        // §2.1.1 — the code does consult it, and no real root is one of
        // the codes, so it always falls through to §2.3's failure.
        assert!(resolve(None, "PromsEventRequest").is_err());
        assert!(resolve(None, "WpasMessage").is_err());

        // It *would* resolve if a root happened to be a code, which is why
        // the fallback is described rather than dismissed.
        assert_eq!(resolve(None, "REFERRAL").unwrap().code, "REFERRAL");
    }

    #[test]
    fn no_event_code_and_no_root_is_a_failure_rather_than_a_default() {
        // Defaulting to any type would emit a bundle asserting something
        // about a patient on the strength of an empty payload.
        assert!(resolve(None, "").is_err());
        assert!(resolve(Some(""), "").is_err());
        assert!(resolve(Some("   "), "  ").is_err());
    }

    #[test]
    fn no_two_types_share_a_routing_code() {
        // §2.4.2 — every type has a code of its own, so the collision §9.8
        // recorded cannot recur for canonical codes. An alias must not shadow
        // a canonical code either.
        for (alias, canonical) in LEGACY_ALIASES {
            assert!(MESSAGE_TYPES.iter().all(|t| t.code != alias), "{alias}");
            assert!(
                MESSAGE_TYPES.iter().any(|t| t.code == canonical),
                "{canonical}"
            );
        }
        let mut codes: Vec<&str> = MESSAGE_TYPES.iter().map(|t| t.code).collect();
        codes.sort_unstable();
        let count = codes.len();
        codes.dedup();

        assert_eq!(codes.len(), count, "two types share an eventCode");
    }

    #[test]
    fn the_event_coding_system_and_definition_base_are_promptlys() {
        // These reach `MessageHeader`, which Promptly validates.
        assert!(EVENT_SYSTEM.starts_with("https://fhir.promptly.health/wpas/CodeSystem/"));
        assert!(
            DEFINITION_BASE.starts_with("https://fhir.promptly.health/wpas/MessageDefinition/")
        );

        for message_type in &MESSAGE_TYPES {
            assert!(
                message_type
                    .definition_suffix
                    .is_none_or(|suffix| suffix.starts_with('/')),
                "{} would concatenate badly",
                message_type.code
            );
        }
    }
}
