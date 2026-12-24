//! Running the transformer to explain a Bundle (`spec/promslens.md` `§4`, `§5`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use xml_fhir_proms_transformer::fhir;
use xml_fhir_proms_transformer::identity::RandomUuids;
use xml_fhir_proms_transformer::reference_data::StaticResolver;
use xml_fhir_proms_transformer::transform::{TransformError, transform};

use crate::bundle::flatten;
use crate::reverse::reverse;

/// The two addresses a deployment sets, and the message does not (`§5.2`;
/// `spec/16-proms-transformer.md` §5.2 and §10.3). `None` is the default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// `MessageHeader.source.endpoint`.
    pub source: Option<String>,
    /// `MessageHeader.destination[0].endpoint`.
    pub destination: Option<String>,
}

impl Settings {
    /// The addresses a Bundle was made with, so that they are not reported as
    /// differences.
    #[must_use]
    pub fn of(bundle: &Value) -> Self {
        let header = |pointer| {
            bundle
                .get("entry")?
                .as_array()?
                .iter()
                .filter_map(|entry| entry.get("resource"))
                .find(|r| r.get("resourceType").and_then(Value::as_str) == Some("MessageHeader"))?
                .pointer(pointer)?
                .as_str()
                .map(str::to_string)
        };
        Self {
            // The default ends with the message's own board, so it stays compared.
            source: header("/source/endpoint")
                .filter(|endpoint| !endpoint.starts_with(fhir::WPAS_SOURCE_ENDPOINT_BASE)),
            destination: header("/destination/0/endpoint"),
        }
    }
}

/// WPAS XML into a Bundle, by the real transformer (`§4.1`).
///
/// # Errors
///
/// The transformer's own, which quotes nothing from the message.
pub fn forward(xml: &str, settings: &Settings) -> Result<Value, TransformError> {
    transform(
        xml,
        &RandomUuids,
        &StaticResolver,
        &|_| settings.source.clone(),
        settings.destination.as_deref(),
    )
}

/// What an XML field does to the Bundle (`§4.2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// It changes these paths. None at all means the transformer does not use
    /// it in this message.
    Paths(BTreeSet<String>),
    /// There is no Bundle without it, nor with another value: the event code.
    Decides,
}

/// One XML field and what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    /// The element's name, as the message spells it.
    pub tag: String,
    /// Its text. Patient data.
    pub value: String,
    /// What it changes.
    pub reach: Reach,
}

/// Values for a field the message cannot do without, tried in turn (`§4.2`): a
/// date and a time, two of each in case the message holds the first.
const STAND_INS: [&str; 4] = ["2001-02-03", "04:05", "2002-03-04", "05:06"];

/// What each field of the XML does (`§4.2`), found by transforming the message
/// without it.
///
/// A field that must be there is given another value instead.
///
/// # Errors
///
/// The transformer's, when it refuses the message as it stands.
pub fn effects(xml: &str, settings: &Settings) -> Result<Vec<Effect>, TransformError> {
    let whole = flatten(&forward(xml, settings)?);
    // Parsed above, so this cannot fail; and if it did, no field would be found.
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return Ok(Vec::new());
    };

    let mut effects = Vec::new();
    for node in document.root_element().descendants() {
        // As the transformer reads it: leaves with text (`spec/16` §2.5.2).
        if !node.is_element() || node.children().any(|child| child.is_element()) {
            continue;
        }
        let Some(value) = node.text().map(str::trim).filter(|text| !text.is_empty()) else {
            continue;
        };
        let changed = |edited: Option<String>| {
            let bundle = forward(&edited?, settings).ok()?;
            Some(differing(&whole, &flatten(&bundle)))
        };
        let with = |text: &str| {
            let old = node.children().find(roxmltree::Node::is_text)?.range();
            changed(splice(xml, &old, text))
        };
        let reach = changed(splice(xml, &node.range(), ""))
            .or_else(|| with(&format!("{value}0")))
            .or_else(|| {
                STAND_INS
                    .iter()
                    .filter(|stand_in| **stand_in != value)
                    .find_map(|stand_in| with(stand_in))
            })
            .map_or(Reach::Decides, Reach::Paths);
        effects.push(Effect {
            tag: node.tag_name().name().to_string(),
            value: value.to_string(),
            reach,
        });
    }
    Ok(effects)
}

/// `text` with one part replaced.
fn splice(text: &str, part: &std::ops::Range<usize>, with: &str) -> Option<String> {
    Some(format!(
        "{}{with}{}",
        text.get(..part.start)?,
        text.get(part.end..)?
    ))
}

/// The paths at which two flattened Bundles differ.
fn differing(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> BTreeSet<String> {
    a.keys()
        .chain(b.keys())
        .filter(|path| a.get(*path) != b.get(*path))
        .cloned()
        .collect()
}

/// One place where a Bundle is not what the XML gives (`§5.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    /// The FHIR path.
    pub path: String,
    /// What the Bundle has. Patient data.
    pub in_bundle: Option<String>,
    /// What the transformer makes of the XML. Patient data.
    pub from_xml: Option<String>,
    /// The XML fields that feed this path (`§5.3`).
    pub tags: Vec<String>,
}

/// A Bundle set beside an XML message (`§5`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    /// Where they disagree. Empty when the XML gives exactly this Bundle.
    pub differences: Vec<Difference>,
    /// XML fields the transformer does not use in this message.
    pub unused: Vec<String>,
}

/// Compare a Bundle with what the transformer makes of an XML message (`§5`).
///
/// # Errors
///
/// The transformer's, when it refuses the XML.
///
/// # Examples
///
/// ```
/// use promslens::compare::{Settings, compare, forward};
///
/// let xml = "<PromsEventRequest><eventCode>REFERRAL</eventCode>\
///            <patientSurname>TESTSURNAME</patientSurname></PromsEventRequest>";
/// let bundle = forward(xml, &Settings::default()).unwrap();
/// assert!(compare(&bundle, xml).unwrap().differences.is_empty());
///
/// let found = compare(&bundle, &xml.replace("TESTSURNAME", "OTHER")).unwrap();
/// for difference in &found.differences {
///     assert_eq!(difference.tags, ["patientSurname"], "{}", difference.path);
/// }
/// assert!(found.differences.iter().any(|d| d.path == "Patient.name[0].family"));
/// ```
pub fn compare(bundle: &Value, xml: &str) -> Result<Comparison, TransformError> {
    let settings = Settings::of(bundle);
    let held = flatten(bundle);
    let made = flatten(&forward(xml, &settings)?);
    let effects = effects(xml, &settings)?;

    let paths = differing(&held, &made);
    // For what the XML has no field for, the Bundle's own fields name it. A
    // Bundle that does not reverse to a message leaves those unnamed.
    let expected = if paths.is_empty() {
        Vec::new()
    } else {
        self::effects(&reverse(bundle).to_xml(), &settings).unwrap_or_else(|_| Vec::new())
    };

    Ok(Comparison {
        differences: paths
            .into_iter()
            .map(|path| Difference {
                in_bundle: held.get(&path).cloned(),
                from_xml: made.get(&path).cloned(),
                tags: Some(feeding(&effects, &path))
                    .filter(|tags| !tags.is_empty())
                    .unwrap_or_else(|| feeding(&expected, &path)),
                path,
            })
            .collect(),
        unused: effects
            .into_iter()
            .filter(|effect| effect.reach == Reach::Paths(BTreeSet::new()))
            .map(|effect| effect.tag)
            .collect(),
    })
}

/// The fields that feed a path (`§5.3`). Of several, those that change least:
/// the board changes nearly everything, and is seldom why one value is wrong.
fn feeding(effects: &[Effect], path: &str) -> Vec<String> {
    let feeding: Vec<(&str, usize)> = effects
        .iter()
        .filter_map(|effect| match &effect.reach {
            Reach::Paths(paths) if paths.contains(path) => Some((effect.tag.as_str(), paths.len())),
            _ => None,
        })
        .collect();
    let least = feeding.iter().map(|(_, count)| *count).min();
    feeding
        .into_iter()
        .filter(|(_, count)| Some(*count) == least)
        .map(|(tag, _)| tag.to_string())
        .collect()
}
