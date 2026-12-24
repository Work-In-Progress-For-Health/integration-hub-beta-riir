//! The FHIR checks (`§11.4.3`): structure, references, the few fields the
//! Hub's Bundles need, dates and NHS numbers. Not a profile validator.

use std::collections::BTreeSet;

use super::Issues;
use super::dates::{is_fhir_date, is_fhir_datetime};
use super::tree::Element;
use crate::nhs_number::is_valid_nhs_number;

/// The namespace of FHIR XML.
pub(super) const NAMESPACE: &str = "http://hl7.org/fhir";

/// Bundle types that carry requests, where some entries have no resource.
const REQUESTS: [&str; 2] = ["transaction", "batch"];

/// Bundle types that carry responses, where no entry need have one.
const RESPONSES: [&str; 2] = ["transaction-response", "batch-response"];

/// The other Bundle types.
const OTHER_BUNDLES: [&str; 5] = ["document", "message", "history", "searchset", "collection"];

/// The fields a resource type must have, of the types the Hub sends.
const REQUIRED: [(&str, &[&str]); 4] = [
    ("ServiceRequest", &["status", "intent", "subject"]),
    ("Appointment", &["status", "participant"]),
    ("Encounter", &["status", "class"]),
    ("Procedure", &["status", "subject"]),
];

/// The concrete resource types of FHIR R4 (4.0.1) and R4B (4.3.0), sorted.
const RESOURCES: [&str; 159] = [
    "Account",
    "ActivityDefinition",
    "AdministrableProductDefinition",
    "AdverseEvent",
    "AllergyIntolerance",
    "Appointment",
    "AppointmentResponse",
    "AuditEvent",
    "Basic",
    "Binary",
    "BiologicallyDerivedProduct",
    "BodyStructure",
    "Bundle",
    "CapabilityStatement",
    "CarePlan",
    "CareTeam",
    "CatalogEntry",
    "ChargeItem",
    "ChargeItemDefinition",
    "Citation",
    "Claim",
    "ClaimResponse",
    "ClinicalImpression",
    "ClinicalUseDefinition",
    "CodeSystem",
    "Communication",
    "CommunicationRequest",
    "CompartmentDefinition",
    "Composition",
    "ConceptMap",
    "Condition",
    "Consent",
    "Contract",
    "Coverage",
    "CoverageEligibilityRequest",
    "CoverageEligibilityResponse",
    "DetectedIssue",
    "Device",
    "DeviceDefinition",
    "DeviceMetric",
    "DeviceRequest",
    "DeviceUseStatement",
    "DiagnosticReport",
    "DocumentManifest",
    "DocumentReference",
    "EffectEvidenceSynthesis",
    "Encounter",
    "Endpoint",
    "EnrollmentRequest",
    "EnrollmentResponse",
    "EpisodeOfCare",
    "EventDefinition",
    "Evidence",
    "EvidenceReport",
    "EvidenceVariable",
    "ExampleScenario",
    "ExplanationOfBenefit",
    "FamilyMemberHistory",
    "Flag",
    "Goal",
    "GraphDefinition",
    "Group",
    "GuidanceResponse",
    "HealthcareService",
    "ImagingStudy",
    "Immunization",
    "ImmunizationEvaluation",
    "ImmunizationRecommendation",
    "ImplementationGuide",
    "Ingredient",
    "InsurancePlan",
    "Invoice",
    "Library",
    "Linkage",
    "List",
    "Location",
    "ManufacturedItemDefinition",
    "Measure",
    "MeasureReport",
    "Media",
    "Medication",
    "MedicationAdministration",
    "MedicationDispense",
    "MedicationKnowledge",
    "MedicationRequest",
    "MedicationStatement",
    "MedicinalProduct",
    "MedicinalProductAuthorization",
    "MedicinalProductContraindication",
    "MedicinalProductDefinition",
    "MedicinalProductIndication",
    "MedicinalProductIngredient",
    "MedicinalProductInteraction",
    "MedicinalProductManufactured",
    "MedicinalProductPackaged",
    "MedicinalProductPharmaceutical",
    "MedicinalProductUndesirableEffect",
    "MessageDefinition",
    "MessageHeader",
    "MolecularSequence",
    "NamingSystem",
    "NutritionOrder",
    "NutritionProduct",
    "Observation",
    "ObservationDefinition",
    "OperationDefinition",
    "OperationOutcome",
    "Organization",
    "OrganizationAffiliation",
    "PackagedProductDefinition",
    "Parameters",
    "Patient",
    "PaymentNotice",
    "PaymentReconciliation",
    "Person",
    "PlanDefinition",
    "Practitioner",
    "PractitionerRole",
    "Procedure",
    "Provenance",
    "Questionnaire",
    "QuestionnaireResponse",
    "RegulatedAuthorization",
    "RelatedPerson",
    "RequestGroup",
    "ResearchDefinition",
    "ResearchElementDefinition",
    "ResearchStudy",
    "ResearchSubject",
    "RiskAssessment",
    "RiskEvidenceSynthesis",
    "Schedule",
    "SearchParameter",
    "ServiceRequest",
    "Slot",
    "Specimen",
    "SpecimenDefinition",
    "StructureDefinition",
    "StructureMap",
    "Subscription",
    "SubscriptionStatus",
    "SubscriptionTopic",
    "Substance",
    "SubstanceDefinition",
    "SubstanceNucleicAcid",
    "SubstancePolymer",
    "SubstanceProtein",
    "SubstanceReferenceInformation",
    "SubstanceSourceMaterial",
    "SubstanceSpecification",
    "SupplyDelivery",
    "SupplyRequest",
    "Task",
    "TerminologyCapabilities",
    "TestReport",
    "TestScript",
    "ValueSet",
    "VerificationResult",
    "VisionPrescription",
];

/// Whether that is a resource type of R4 or R4B.
pub(super) fn is_resource(name: &str) -> bool {
    RESOURCES.binary_search(&name).is_ok()
}

/// Check a resource, and return what it is.
pub(super) fn check(root: &Element, issues: &mut Issues) -> String {
    let kind = root.kind.as_deref().unwrap_or_default();
    if !is_resource(kind) {
        unknown_type(root, issues);
        return "FHIR".to_owned();
    }
    if kind == "Bundle" {
        check_bundle(root, issues);
    } else {
        check_resource(root, issues);
    }
    root.walk(&mut |element| check_nhs_number(element, issues));
    format!("FHIR {kind}")
}

/// A missing or unknown resource type.
fn unknown_type(at: &Element, issues: &mut Issues) {
    issues.error(
        "FHIR-RESOURCE-TYPE",
        &at.path,
        Some(at.line),
        "this is not a FHIR R4 or R4B resource",
    );
}

/// A Bundle: its type, its entries, and that they refer to each other.
fn check_bundle(root: &Element, issues: &mut Issues) {
    let bundle = root.text_of("type");
    if !(REQUESTS.contains(&bundle)
        || RESPONSES.contains(&bundle)
        || OTHER_BUNDLES.contains(&bundle))
    {
        issues.error(
            "FHIR-BUNDLE-TYPE",
            "$.type",
            Some(root.child("type").map_or(root.line, |found| found.line)),
            "Bundle.type is missing or is not a FHIR Bundle type",
        );
    }
    let is_message = bundle == "message";
    let entries: Vec<&Element> = root.children.iter().filter(|c| c.name == "entry").collect();
    if entries.is_empty() {
        let text = "the Bundle has no entries";
        if is_message {
            issues.error("FHIR-BUNDLE-EMPTY", "$.entry", Some(root.line), text);
        } else {
            issues.warning("FHIR-BUNDLE-EMPTY", "$.entry", Some(root.line), text);
        }
    }
    let mut known = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let full_url = entry.text_of("fullUrl");
        if !full_url.is_empty() {
            known.insert(full_url);
        } else if is_message {
            issues.warning(
                "FHIR-FULLURL-MISSING",
                format!("{}.fullUrl", entry.path),
                Some(entry.line),
                "without a fullUrl nothing can refer to this entry",
            );
        }
        check_entry(entry, bundle, is_message && index == 0, issues);
    }
    root.walk(&mut |element| {
        if element.name != "reference" {
            return;
        }
        let Some(target) = element.text.as_deref().map(str::trim) else {
            return;
        };
        if target.starts_with("urn:uuid:") && !known.contains(target) {
            issues.error(
                "FHIR-REF-UNRESOLVED",
                &element.path,
                Some(element.line),
                "no entry of the Bundle has this fullUrl",
            );
        }
    });
}

/// One entry. `is_header` when it must hold the `MessageHeader`.
fn check_entry(entry: &Element, bundle: &str, is_header: bool, issues: &mut Issues) {
    let resource = entry
        .child("resource")
        .filter(|r| !r.children.is_empty() || r.kind.is_some());
    if let Some(resource) = resource {
        if is_header && resource.kind.as_deref() != Some("MessageHeader") {
            issues.error(
                "FHIR-MESSAGE-FIRST",
                &resource.path,
                Some(resource.line),
                "the first entry of a message Bundle must be a MessageHeader",
            );
        }
        check_resource(resource, issues);
        return;
    }
    let method = entry
        .child("request")
        .map_or("", |request| request.text_of("method"));
    let may_be_absent = RESPONSES.contains(&bundle)
        || (REQUESTS.contains(&bundle) && ["DELETE", "GET", "HEAD"].contains(&method));
    if !may_be_absent {
        issues.error(
            "FHIR-ENTRY-RESOURCE",
            format!("{}.resource", entry.path),
            Some(entry.line),
            "the entry has no resource",
        );
    }
    if is_header {
        issues.error(
            "FHIR-MESSAGE-FIRST",
            format!("{}.resource", entry.path),
            Some(entry.line),
            "the first entry of a message Bundle must be a MessageHeader",
        );
    }
}

/// One resource's own fields.
fn check_resource(resource: &Element, issues: &mut Issues) {
    let kind = resource.kind.as_deref().unwrap_or_default();
    if !is_resource(kind) {
        unknown_type(resource, issues);
        return;
    }
    for field in REQUIRED
        .iter()
        .filter(|(name, _)| *name == kind)
        .flat_map(|(_, fields)| *fields)
    {
        if !resource.has(field) {
            required(resource, field, kind, issues);
        }
    }
    match kind {
        "MessageHeader" => {
            if !resource.has("eventCoding") && !resource.has("eventUri") {
                required(resource, "eventCoding", kind, issues);
            }
            if !resource
                .child("source")
                .is_some_and(|source| source.has("endpoint"))
            {
                required(resource, "source.endpoint", kind, issues);
            }
        }
        "Patient" => check_patient(resource, issues),
        "OperationOutcome" => {
            let refused = resource.children.iter().any(|child| {
                child.name == "issue" && ["error", "fatal"].contains(&child.text_of("severity"))
            });
            if refused {
                issues.warning(
                    "FHIR-OUTCOME-ERROR",
                    &resource.path,
                    Some(resource.line),
                    "this OperationOutcome reports an error",
                );
            }
        }
        _ => {}
    }
}

/// A field the resource must have and does not.
fn required(resource: &Element, field: &str, kind: &str, issues: &mut Issues) {
    issues.error(
        "FHIR-REQUIRED",
        format!("{}.{field}", resource.path),
        Some(resource.line),
        format!("{kind}.{field} is required"),
    );
}

/// A Patient: someone to identify, and dates that are dates.
fn check_patient(patient: &Element, issues: &mut Issues) {
    if !patient.has("identifier") && !patient.has("name") {
        issues.warning(
            "FHIR-PATIENT-ID",
            &patient.path,
            Some(patient.line),
            "the Patient has neither an identifier nor a name",
        );
    }
    let born = patient.text_of("birthDate");
    if !born.is_empty() && !is_fhir_date(born) {
        date_error(patient, "birthDate", "YYYY, YYYY-MM or YYYY-MM-DD", issues);
    }
    let died = patient.text_of("deceasedDateTime");
    if !died.is_empty() && !is_fhir_datetime(died) {
        date_error(patient, "deceasedDateTime", "a FHIR dateTime", issues);
    }
}

/// A date that is not one.
fn date_error(patient: &Element, field: &str, wanted: &str, issues: &mut Issues) {
    let at = patient.child(field).unwrap_or(patient);
    issues.error(
        "FHIR-DATE-FORMAT",
        &at.path,
        Some(at.line),
        format!("this is not a date; it must be {wanted}"),
    );
}

/// An identifier in the NHS number system must be an NHS number.
fn check_nhs_number(element: &Element, issues: &mut Issues) {
    let number = element.text_of("value");
    if element
        .text_of("system")
        .to_lowercase()
        .contains("nhs-number")
        && !number.is_empty()
        && !is_valid_nhs_number(number)
    {
        let at = element.child("value").unwrap_or(element);
        super::hl7::bad_nhs_number(at.path.clone(), at.line, issues);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `is_resource` searches the list, so it must be in order.
    #[test]
    fn the_resource_types_are_sorted() {
        assert!(RESOURCES.is_sorted());
        assert!(is_resource("Account") && is_resource("VisionPrescription"));
        assert!(!is_resource("patient") && !is_resource(""));
    }
}
