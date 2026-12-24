//! Reading a Bundle, and giving every value in it a name that lasts
//! (`spec/promslens.md` `§2`).

use std::collections::BTreeMap;

use serde_json::Value;
use uuid::Uuid;
use xml_fhir_proms_transformer::fhir;
use xml_fhir_proms_transformer::source_system::SOURCE_SYSTEMS;

/// Why the input is not a Bundle (`§2.1`). Says where, never what was there.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    /// Not JSON, not even as escaped text from a log.
    #[error("this is not JSON: line {line}, column {column}")]
    NotJson {
        /// The line `serde_json` stopped at.
        line: usize,
        /// The column it stopped at.
        column: usize,
    },
    /// JSON, but not a FHIR Bundle.
    #[error("this JSON is not a FHIR Bundle (its resourceType must be Bundle)")]
    NotABundle,
}

impl From<serde_json::Error> for BundleError {
    fn from(error: serde_json::Error) -> Self {
        Self::NotJson {
            line: error.line(),
            column: error.column(),
        }
    }
}

/// Read a Bundle (`§2.1`): plain JSON, a JSON string holding it, or the
/// escaped text a log viewer gives (`{\"resourceType\":...}`).
///
/// # Errors
///
/// [`BundleError`] when it is none of those, or is not a Bundle.
///
/// # Examples
///
/// ```
/// use promslens::bundle::read;
///
/// let plain = read(r#"{"resourceType":"Bundle"}"#).unwrap();
/// assert_eq!(read(r#"{\"resourceType\":\"Bundle\"}"#).unwrap(), plain);
/// assert!(read(r#"{"resourceType":"Patient"}"#).is_err());
/// ```
pub fn read(text: &str) -> Result<Value, BundleError> {
    let text = text.trim();
    let value = match serde_json::from_str::<Value>(text) {
        Ok(Value::String(inner)) => serde_json::from_str(&inner)?,
        Ok(value) => value,
        // Escaped text is the inside of a JSON string, so put its quotes back.
        // The first error is the one about what the user gave.
        Err(error) => match serde_json::from_str::<String>(&format!("\"{text}\"")) {
            Ok(inner) => serde_json::from_str(&inner)?,
            Err(_) => return Err(error.into()),
        },
    };
    if value.get("resourceType").and_then(Value::as_str) == Some("Bundle") {
        Ok(value)
    } else {
        Err(BundleError::NotABundle)
    }
}

/// One entry of a Bundle, and what it is called here (`§2.2`).
#[derive(Debug, Clone)]
pub struct Entry<'a> {
    /// `Patient`, `Practitioner(referrer)`; a second one of the same name is
    /// `Patient#2`.
    pub label: String,
    /// The whole entry.
    pub entry: &'a Value,
    /// Its resource.
    pub resource: &'a Value,
}

/// The label of the referring GP's `Practitioner` (`§2.2`).
pub const REFERRER: &str = "Practitioner(referrer)";

/// The entries, labelled (`§2.2`).
///
/// By type and not by position, so one missing entry does not make every later
/// one look different.
#[must_use]
pub fn entries(bundle: &Value) -> Vec<Entry<'_>> {
    let all: Vec<&Value> = bundle
        .get("entry")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let requester = all
        .iter()
        .find_map(|entry| entry.pointer("/resource/requester/reference")?.as_str());

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    all.into_iter()
        .map(|entry| {
            let resource = entry.get("resource").unwrap_or(&Value::Null);
            let kind = resource
                .get("resourceType")
                .and_then(Value::as_str)
                .unwrap_or("Unknown");
            let name = if kind == "Practitioner" && is_referrer(entry, resource, requester) {
                REFERRER
            } else {
                kind
            };
            Entry {
                label: numbered(&mut seen, name),
                entry,
                resource,
            }
        })
        .collect()
}

/// Whether a `Practitioner` is the referring GP: the referral asks for them, or
/// their code is under a system only referrers' codes use.
fn is_referrer(entry: &Value, resource: &Value, requester: Option<&str>) -> bool {
    if requester.is_some() {
        return entry.get("fullUrl").and_then(Value::as_str) == requester;
    }
    resource
        .pointer("/identifier/0/system")
        .and_then(Value::as_str)
        .is_some_and(|system| {
            system == fhir::GMP_NUMBER_SYSTEM
                || SOURCE_SYSTEMS.iter().any(|board| {
                    // Betsi Cadwaladr files both under one system, which says nothing.
                    board.referrer_code_system == system && board.consultant_code_system != system
                })
        })
}

/// `name` the first time, then `name#2`, `name#3`.
fn numbered(seen: &mut BTreeMap<String, usize>, name: &str) -> String {
    let count = seen.entry(name.to_string()).or_default();
    // A Bundle with usize::MAX entries does not fit in memory.
    *count = count.checked_add(1).unwrap_or(*count);
    if *count == 1 {
        name.to_string()
    } else {
        format!("{name}#{count}")
    }
}

/// Every value in a Bundle, by a path that does not depend on where its entry
/// or identifier happens to stand (`§2.2`, `§2.3`).
///
/// `Patient.identifier[nhs-number].value`, `Patient.telecom[phone/home].value`.
/// A UUID the transformer made up is replaced by the label of the entry it
/// names, since it is different every time.
#[must_use]
pub fn flatten(bundle: &Value) -> BTreeMap<String, String> {
    let entries = entries(bundle);
    let mut ids: BTreeMap<Uuid, &str> = BTreeMap::new();
    for entry in &entries {
        for id in [entry.entry.get("fullUrl"), entry.resource.get("id")] {
            if let Some((_, id)) = id.and_then(Value::as_str).and_then(as_uuid) {
                ids.entry(id).or_insert(&entry.label);
            }
        }
    }

    let mut leaves = Leaves {
        ids: &ids,
        out: BTreeMap::new(),
    };
    for (name, value) in bundle.as_object().into_iter().flatten() {
        if name != "entry" {
            leaves.add(&format!("Bundle.{name}"), value);
        }
    }
    let order: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
    leaves
        .out
        .insert("Bundle.entry".to_string(), order.join(", "));
    for entry in &entries {
        leaves.add(&entry.label, entry.resource);
        for (name, value) in entry.entry.as_object().into_iter().flatten() {
            if name != "resource" {
                leaves.add(&format!("{}.{name}", entry.label), value);
            }
        }
    }
    leaves.out
}

/// A string that is a UUID, or a `urn:uuid:` one, and which of the two.
fn as_uuid(text: &str) -> Option<(&'static str, Uuid)> {
    let (prefix, id) = text
        .strip_prefix("urn:uuid:")
        .map_or(("", text), |id| ("urn:uuid:", id));
    // The hyphenated form only: 32 hex digits could be somebody's identifier.
    (id.len() == 36)
        .then(|| Uuid::parse_str(id).ok())
        .flatten()
        .map(|id| (prefix, id))
}

/// The walk behind [`flatten`].
struct Leaves<'a> {
    /// The label of the entry each UUID belongs to.
    ids: &'a BTreeMap<Uuid, &'a str>,
    /// Path to value.
    out: BTreeMap<String, String>,
}

impl Leaves<'_> {
    /// Add `value` and all under it. `serde_json` refuses JSON nested deeply
    /// enough to exhaust the stack.
    fn add(&mut self, path: &str, value: &Value) {
        let leaf = match value {
            Value::Object(fields) if !fields.is_empty() => {
                for (name, value) in fields {
                    self.add(&format!("{path}.{name}"), value);
                }
                return;
            }
            Value::Array(items) if !items.is_empty() => {
                let mut seen = BTreeMap::new();
                for (index, item) in items.iter().enumerate() {
                    let key = self.item_name(item).unwrap_or_else(|| index.to_string());
                    let key = numbered(&mut seen, &key);
                    self.add(&format!("{path}[{key}]"), item);
                }
                return;
            }
            Value::String(text) => match as_uuid(text) {
                Some((prefix, id)) => {
                    let label = self.ids.get(&id).copied().unwrap_or("no such entry");
                    format!("{prefix}<{label}>")
                }
                None => text.clone(),
            },
            other => other.to_string(),
        };
        self.out.insert(path.to_string(), leaf);
    }

    /// What to call an item of a list (`§2.2`): the entry it refers to; or the
    /// end of its `system`, with its `use`; or the end of its `url`. Otherwise
    /// its position is all there is.
    fn item_name(&self, item: &Value) -> Option<String> {
        let text = |name| item.get(name).and_then(Value::as_str);
        if let Some((_, id)) = text("reference").and_then(as_uuid) {
            return self.ids.get(&id).map(ToString::to_string);
        }
        let uri = text("system").or_else(|| text("url"))?;
        let name = uri.rsplit('/').find(|part| !part.is_empty())?;
        Some(text("use").map_or_else(|| name.to_string(), |usage| format!("{name}/{usage}")))
    }
}
