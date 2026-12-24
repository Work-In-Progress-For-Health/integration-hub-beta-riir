//! The WPAS event request checks (`§11.4.4`).

use std::collections::BTreeMap;

use roxmltree::Document;

use super::Issues;
use super::dates::is_wpas;
use super::tree::line_of;
use crate::nhs_number::is_valid_nhs_number;

/// The event codes `xml-fhir-proms-transformer` knows. A test compares them.
pub(super) const EVENT_CODES: [&str; 10] = [
    "REFERRAL",
    "SURGERY",
    "PREOP-AS",
    "INPATIENT",
    "CANCELLED",
    "TOCOMEIN",
    "PREOP-VIS",
    "DISCHARGE",
    "PREOP-AR",
    "PREOP",
];

/// A field's tag, value and line.
type Field = (String, String, usize);

/// A name as the transformer compares them: letters and digits, lower case,
/// so `UNIT_NUMBER` and `unitNumber` are one field.
fn normalise(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Check a request, and return what it is.
pub(super) fn check(document: &Document<'_>, issues: &mut Issues) -> String {
    let root = document.root_element();
    let mut fields: BTreeMap<String, Field> = BTreeMap::new();
    for node in root.descendants().filter(roxmltree::Node::is_element) {
        let text = node.text().unwrap_or_default().trim();
        if text.is_empty() || node.children().any(|child| child.is_element()) {
            continue;
        }
        let tag = node.tag_name().name();
        fields
            .entry(normalise(tag))
            .or_insert_with(|| (tag.to_owned(), text.to_owned(), line_of(node)));
    }
    let find = |names: &[&str]| names.iter().find_map(|name| fields.get(*name));
    let top = Some(line_of(root));

    let event = find(&["eventcode"]);
    let mut kind = "WPAS".to_owned();
    match event {
        None => issues.warning(
            "PROMS-EVENT-MISSING",
            "eventCode",
            top,
            "there is no event code",
        ),
        Some((tag, code, line)) => {
            let code = code.to_uppercase();
            if EVENT_CODES.contains(&code.as_str()) {
                kind = format!("WPAS {code}");
            } else {
                issues.warning(
                    "PROMS-EVENT-UNKNOWN",
                    tag,
                    Some(*line),
                    format!("the event code is not one of {}", EVENT_CODES.join(", ")),
                );
            }
        }
    }

    let nhs = find(&["nhsnumber"]);
    if nhs.is_none() && find(&["crn", "unitnumber", "patientid"]).is_none() {
        issues.error(
            "PROMS-ID-MISSING",
            "nhsNumber",
            top,
            "there must be an nhsNumber, a crn or a unitNumber",
        );
    }
    if let Some((tag, number, line)) = nhs
        && !is_valid_nhs_number(number)
    {
        super::hl7::bad_nhs_number(tag.clone(), *line, issues);
    }

    if find(&["patientsurname", "surname"]).is_none()
        || find(&["patientfirstname", "forename"]).is_none()
    {
        issues.warning(
            "PROMS-NAME-MISSING",
            "patientSurname",
            top,
            "the surname or the forename is missing",
        );
    }

    for names in [
        &["dateofbirth", "dob", "birthdate"][..],
        &["dod", "deathdate"],
        &["eventdate", "referraldate"],
    ] {
        if let Some((tag, date, line)) = find(names)
            && !is_wpas(date)
        {
            issues.error(
                "PROMS-DATE-FORMAT",
                tag,
                Some(*line),
                "this is not a date; it must be YYYY-MM-DD, DD/MM/YYYY or YYYYMMDD",
            );
        }
    }
    kind
}
