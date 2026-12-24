//! A FHIR Bundle back into WPAS XML (`spec/promslens.md` `§3`).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;
use xml_fhir_proms_transformer::fhir;
use xml_fhir_proms_transformer::message_type::{Clinical, MESSAGE_TYPES, MessageType, resolve};
use xml_fhir_proms_transformer::source_system::{SOURCE_SYSTEMS, UNKNOWN_SYSTEM_ID};

use crate::bundle::{Entry, REFERRER, entries};

/// The WPAS XML a Bundle came from, as far as the Bundle tells (`§3.1`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reversed {
    /// The XML fields. Patient data.
    pub fields: BTreeMap<&'static str, String>,
    /// What could not be recovered for certain (`§3.3`). Names fields, and
    /// quotes nothing.
    pub notes: Vec<String>,
}

/// The fields in the order they are written, by section (`§3.2`).
const SECTIONS: [(&str, &[&str]); 4] = [
    (
        "Event and routing",
        &[
            "system_id",
            "hbCode",
            "eventCode",
            "eventDate",
            "eventPathway",
            "pathway",
            "activityNotekey",
            "appointmentDate",
            "appointmentTime",
            "CONFIRM_APPT",
        ],
    ),
    (
        "Patient",
        &[
            "nhsNumber",
            "NHS_CERTIFICATION",
            "crn",
            "patientTitle",
            "patientFirstname",
            "patientMiddlename",
            "patientSurname",
            "gender",
            "dob",
            "DOD",
        ],
    ),
    (
        "Patient address and contact",
        &[
            "buildingName",
            "streetRoadName",
            "postTown",
            "postalCounty",
            "postCode",
            "home_phone",
            "work_phone",
            "mobile_phone",
            "email",
            "ethnic_origin_code",
            "ethnic_origin",
            "preferred_spoken_language_code",
            "spoken_language",
        ],
    ),
    (
        "Referrer and consultant",
        &[
            "referrer_prac",
            "referrer_code",
            "referrer_name",
            "referrer_location",
            "referrer_postcode",
            "consultant_code",
            "clinicianName",
            "consultant_specialty",
            "main_specialty_name",
        ],
    ),
];

impl Reversed {
    /// The fields as a `PromsEventRequest` document (`§3.2`).
    #[must_use]
    pub fn to_xml(&self) -> String {
        let mut xml =
            String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<PromsEventRequest>\n");
        for (title, tags) in SECTIONS {
            let mut titled = false;
            for tag in tags {
                let Some(value) = self.fields.get(tag) else {
                    continue;
                };
                // Writing to a String cannot fail.
                if !titled {
                    let _ = writeln!(xml, "  <!-- {title} -->");
                    titled = true;
                }
                let _ = writeln!(xml, "  <{tag}>{}</{tag}>", escape(value));
            }
        }
        xml.push_str("</PromsEventRequest>\n");
        xml
    }

    /// Set a field once. A Bundle that says two things about one field cannot
    /// have come from one message, so the first stands and the second is noted.
    fn set(&mut self, tag: &'static str, value: Option<String>) {
        let Some(value) = value else { return };
        if self.fields.get(tag).is_some_and(|held| *held != value) {
            self.note(format!("the Bundle has two different values for <{tag}>"));
        }
        self.fields.entry(tag).or_insert(value);
    }

    /// Add a note, once.
    fn note(&mut self, note: String) {
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }
}

/// Text for an XML element. A carriage return is written as a reference, because
/// a parser turns a bare one into a line feed.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;")
}

/// The value at a JSON pointer, trimmed; `None` when absent, empty or not a
/// string.
fn text(value: &Value, pointer: &str) -> Option<String> {
    let text = value.pointer(pointer)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The fields copied across unchanged: resource label, field, JSON pointer.
///
/// `basedOn` is the referral's own identifier, on every event after the referral
/// (`spec/16-proms-transformer.md` §6.4.1). Upstream's tool does not read it, so
/// it loses `<pathway>` (`§3.4`).
const COPIED: &[(&str, &str, &str)] = &[
    ("Patient", "patientTitle", "/name/0/prefix/0"),
    ("Patient", "patientSurname", "/name/0/family"),
    ("Patient", "dob", "/birthDate"),
    ("Patient", "postTown", "/address/0/city"),
    ("Patient", "postalCounty", "/address/0/district"),
    ("Patient", "postCode", "/address/0/postalCode"),
    (
        "Patient",
        "preferred_spoken_language_code",
        "/communication/0/language/coding/0/code",
    ),
    (
        "Patient",
        "spoken_language",
        "/communication/0/language/coding/0/display",
    ),
    ("ServiceRequest", "pathway", "/identifier/0/value"),
    ("ServiceRequest", "eventPathway", "/code/coding/0/code"),
    ("ServiceRequest", "eventDate", "/occurrenceDateTime"),
    ("Procedure", "activityNotekey", "/identifier/0/value"),
    ("Procedure", "pathway", "/basedOn/0/identifier/value"),
    ("Procedure", "eventPathway", "/code/coding/0/code"),
    ("Appointment", "activityNotekey", "/identifier/0/value"),
    ("Appointment", "pathway", "/basedOn/0/identifier/value"),
    (
        "Appointment",
        "main_specialty_name",
        "/serviceType/0/coding/0/display",
    ),
    ("Encounter", "activityNotekey", "/identifier/0/value"),
    ("Encounter", "pathway", "/basedOn/0/identifier/value"),
    ("PractitionerRole", "consultant_code", "/identifier/0/value"),
    (
        "PractitionerRole",
        "consultant_specialty",
        "/specialty/0/coding/0/code",
    ),
    (
        "PractitionerRole",
        "main_specialty_name",
        "/specialty/0/coding/0/display",
    ),
    (REFERRER, "referrer_code", "/identifier/0/value"),
    (REFERRER, "referrer_name", "/name/0/text"),
    ("Practitioner", "consultant_code", "/identifier/0/value"),
    ("Practitioner", "clinicianName", "/name/0/text"),
    ("Organization", "hbCode", "/identifier/0/value"),
    ("Location", "referrer_prac", "/identifier/0/value"),
    ("Location", "referrer_postcode", "/address/postalCode"),
];

/// Work out the WPAS fields a Bundle was made from (`§3`).
///
/// # Examples
///
/// ```
/// use promslens::{bundle, reverse::reverse};
///
/// let bundle = bundle::read(
///     r#"{"resourceType":"Bundle","entry":[{"resource":
///         {"resourceType":"Patient","name":[{"family":"TESTSURNAME"}]}}]}"#,
/// )
/// .unwrap();
/// let xml = reverse(&bundle).to_xml();
/// assert!(xml.contains("<patientSurname>TESTSURNAME</patientSurname>"));
/// ```
#[must_use]
pub fn reverse(bundle: &Value) -> Reversed {
    let entries = entries(bundle);
    let mut out = Reversed::default();
    if entries.is_empty() {
        out.note("the Bundle has no entries".to_string());
    }

    health_board(&entries, &mut out);
    event(&entries, &mut out);
    for entry in &entries {
        for (label, tag, pointer) in COPIED {
            if entry.label == *label {
                out.set(tag, text(entry.resource, pointer));
            }
        }
        match entry.label.as_str() {
            "Patient" => patient(entry.resource, &mut out),
            "Appointment" => appointment(entry.resource, &mut out),
            "Location" => location(entry.resource, &mut out),
            _ => {}
        }
        if entry.label.contains('#') {
            out.note(format!("{} is a second one, and was not read", entry.label));
        }
    }
    if out.fields.contains_key("hbCode") {
        out.note("<hbCode> is the board's ODS code; WPAS may have sent a placeholder".to_string());
    }
    out
}

/// `<system_id>` (`§3.3`): the sending health board.
///
/// From the source endpoint, which ends with it, unless the deployment replaces
/// that endpoint (`spec/16-proms-transformer.md` §5.2); then from the board's
/// name, or a system only that board uses.
fn health_board(entries: &[Entry<'_>], out: &mut Reversed) {
    let source = |pointer| {
        entries
            .iter()
            .filter(|e| e.label == "MessageHeader")
            .find_map(|e| text(e.resource, pointer))
    };
    let from_endpoint = source("/source/endpoint").and_then(|endpoint| {
        let id = endpoint.strip_prefix(fhir::WPAS_SOURCE_ENDPOINT_BASE)?;
        Some(id.strip_prefix('/')?.to_string())
    });
    if from_endpoint.as_deref() == Some(UNKNOWN_SYSTEM_ID) {
        return;
    }

    let name = source("/source/name");
    let systems: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            e.resource
                .get("identifier")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|identifier| text(identifier, "/system"))
        .collect();
    let known = || {
        SOURCE_SYSTEMS
            .iter()
            .find(|board| Some(board.name) == name.as_deref())
            .or_else(|| {
                SOURCE_SYSTEMS.iter().find(|board| {
                    systems.iter().any(|system| {
                        system == board.pas_identifier_system
                            || system == board.consultant_code_system
                            || system == board.referrer_code_system
                    })
                })
            })
            .map(|board| board.system_id.to_string())
    };
    let id = from_endpoint.or_else(known);
    if id.is_none() {
        out.note("nothing in the Bundle says which health board sent it".to_string());
    }
    out.set("system_id", id);
}

/// `<eventCode>` (`§3.3`).
///
/// A referral and the `PREOP` events carry WPAS's own code. The rest carry one
/// of the IG's, three events sharing `encounter`, so it is the one event whose
/// clinical resource the transformer would write this way. When none fits, the
/// field is left out: upstream writes the FHIR code in capitals, which is not a
/// WPAS event.
fn event(entries: &[Entry<'_>], out: &mut Reversed) {
    let Some(code) = entries
        .iter()
        .find_map(|e| text(e.resource, "/eventCoding/code"))
    else {
        out.note("the Bundle has no event code".to_string());
        return;
    };
    if resolve(Some(&code), "").is_ok() {
        out.set("eventCode", Some(code.to_ascii_uppercase()));
        return;
    }
    let mut found = MESSAGE_TYPES
        .iter()
        .filter(|kind| kind.event_code == code && fits(kind, entries));
    match (found.next(), found.next()) {
        (Some(kind), None) => out.set("eventCode", Some(kind.code.to_string())),
        _ => out.note("no one WPAS event makes this event code and clinical resource".to_string()),
    }
}

/// Whether the Bundle has the clinical resource the transformer writes for this
/// message type.
fn fits(kind: &MessageType, entries: &[Entry<'_>]) -> bool {
    let Some(clinical) = entries
        .iter()
        .find(|e| e.label == kind.clinical.resource_type())
        .map(|e| e.resource)
    else {
        return false;
    };
    let status = text(clinical, "/status");
    match kind.clinical {
        Clinical::ServiceRequest | Clinical::Procedure => true,
        Clinical::Appointment => status.as_deref() == kind.appointment_status,
        Clinical::Encounter => fhir::ENCOUNTER_CLASSES
            .iter()
            .filter(|(name, ..)| *name == kind.name)
            .any(|(_, class, _, wanted)| {
                text(clinical, "/class/code").as_deref() == Some(class)
                    && status.as_deref() == Some(wanted)
            }),
    }
}

/// The patient's fields that are not plain copies.
fn patient(patient: &Value, out: &mut Reversed) {
    for identifier in list(patient, "identifier") {
        let value = text(identifier, "/value");
        match text(identifier, "/system").as_deref() {
            Some(fhir::NHS_NUMBER_SYSTEM) => {
                out.set("nhsNumber", value);
                let status = extension(identifier, fhir::NHS_NUMBER_VERIFICATION_EXTENSION);
                out.set(
                    "NHS_CERTIFICATION",
                    status.and_then(|s| text(s, "/coding/0/code")),
                );
            }
            Some(system)
                if SOURCE_SYSTEMS
                    .iter()
                    .any(|board| board.pas_identifier_system == system) =>
            {
                out.set("crn", value);
            }
            _ => out.note("a patient identifier is under a system WPAS does not feed".to_string()),
        }
    }

    // The transformer joins the two with a space, so where the first name ends
    // is lost.
    if let Some(given) = text(patient, "/name/0/given/0") {
        if let Some((first, middle)) = given.split_once(' ') {
            out.set("patientFirstname", Some(first.to_string()));
            out.set("patientMiddlename", Some(middle.to_string()));
            out.note(
                "<patientFirstname> and <patientMiddlename> are split at the first space"
                    .to_string(),
            );
        } else {
            out.set("patientFirstname", Some(given));
        }
    }

    // WPAS sends either form; the one FHIR value does not say which.
    let gender = text(patient, "/gender");
    let code = match gender.as_deref() {
        Some("male") => Some("M"),
        Some("female") => Some("F"),
        Some("other") => Some("O"),
        Some("unknown") => Some("U"),
        Some(_) => {
            out.note("the gender is not a FHIR one".to_string());
            None
        }
        None => None,
    };
    out.set("gender", code.map(str::to_string));

    if let Some(died) = text(patient, "/deceasedDateTime") {
        out.set("DOD", died.split('T').next().map(str::to_string));
    } else if patient.get("deceasedBoolean") == Some(&Value::Bool(true)) {
        // §6.3.3 of spec/16: said to be dead, on a date that could not be read.
        out.set("DOD", Some("UNKNOWN".to_string()));
        out.note("<DOD> held something that is not a date; it is lost".to_string());
    }

    if let Some(line) = text(patient, "/address/0/line/0") {
        if let Some((building, street)) = line.split_once(", ") {
            out.set("buildingName", Some(building.to_string()));
            out.set("streetRoadName", Some(street.to_string()));
            out.note(
                "<buildingName> and <streetRoadName> are split at the first comma".to_string(),
            );
        } else {
            out.set("buildingName", Some(line));
            out.note("<buildingName> may have been <streetRoadName>".to_string());
        }
    }

    for contact in list(patient, "telecom") {
        let tag = match (
            text(contact, "/system").as_deref(),
            text(contact, "/use").as_deref(),
        ) {
            (Some("email"), _) => "email",
            (Some("phone"), Some("home")) => "home_phone",
            (Some("phone"), Some("work")) => "work_phone",
            (Some("phone"), Some("mobile")) => "mobile_phone",
            _ => {
                out.note("a contact point is of a kind WPAS does not feed".to_string());
                continue;
            }
        };
        out.set(tag, text(contact, "/value"));
    }

    if let Some(ethnicity) = extension(patient, fhir::ETHNIC_CATEGORY_EXTENSION) {
        out.set("ethnic_origin_code", text(ethnicity, "/coding/0/code"));
        out.set("ethnic_origin", text(ethnicity, "/coding/0/display"));
    }
}

/// The appointment's date and time, and the patient's answer to it.
fn appointment(appointment: &Value, out: &mut Reversed) {
    if let Some(start) = text(appointment, "/start") {
        let (date, time) = start.split_once('T').unwrap_or((&start, ""));
        out.set("appointmentDate", Some(date.to_string()));
        // The transformer writes `hh:mm:ssZ`, with WPAS's own clock reading.
        let time = time.strip_suffix('Z').unwrap_or(time);
        let time = time
            .strip_suffix(":00")
            .filter(|t| t.len() == 5)
            .unwrap_or(time);
        out.set(
            "appointmentTime",
            (!time.is_empty()).then(|| time.to_string()),
        );
    }

    // An IG bundle always says `accepted`, whatever the patient said.
    let is_ig =
        text(appointment, "/meta/profile/0").as_deref() == Some(fhir::WPAS_IG_APPOINTMENT_PROFILE);
    let answer = match text(appointment, "/participant/0/status").as_deref() {
        _ if is_ig => None,
        Some("accepted") => Some("Y"),
        Some("declined") => Some("N"),
        _ => None,
    };
    out.set("CONFIRM_APPT", answer.map(str::to_string));
}

/// The referring place: `address.text` is it and its postcode.
fn location(location: &Value, out: &mut Reversed) {
    let Some(place) = text(location, "/address/text") else {
        return;
    };
    let place = text(location, "/address/postalCode")
        .and_then(|postcode| place.strip_suffix(&postcode).map(|p| p.trim().to_string()))
        .unwrap_or(place);
    out.set("referrer_location", (!place.is_empty()).then_some(place));
}

/// The items of a list, or none.
fn list<'a>(value: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    value
        .get(name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The `valueCodeableConcept` of an extension.
fn extension<'a>(value: &'a Value, url: &str) -> Option<&'a Value> {
    list(value, "extension")
        .find(|e| e.get("url").and_then(Value::as_str) == Some(url))?
        .get("valueCodeableConcept")
}
