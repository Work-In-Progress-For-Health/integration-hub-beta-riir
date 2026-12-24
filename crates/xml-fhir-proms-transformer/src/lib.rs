//! WPAS XML into a FHIR R4B message Bundle for Promptly.
//!
//! Implements `spec/16-proms-transformer.md`.
//!
//! Where it fits: the PROMs flow is WPAS (the Welsh patient administration
//! system) XML in, a FHIR `message` Bundle out to Promptly. The data path is
//! [`parse`] (XML to a flat, alias-tolerant view), [`message_type`] (which
//! bundle shape), [`bundle`] and [`identity`] (slots and their UUIDs),
//! [`resources`] (one builder per FHIR resource, using the constants in
//! [`fhir`] and the lookups in [`source_system`] and [`reference_data`]), and
//! [`transform`] (the orchestration that [`Proms`] calls). Every module cites
//! the section of `spec/16-proms-transformer.md` it implements.
//!
//! # Independent of the HL7 v2 pipeline
//!
//! §1.1 makes this a transformer in the runtime sense — same receive loop,
//! same configuration — but the payload is a bespoke XML schema, **not**
//! HL7 v2.xml, so none of the HL7 tooling applies. No other service depends on
//! it; the developer tools do, and `promslens` exists to explain it.

#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::assert_is_empty,
        clippy::unused_async_trait_impl,
        clippy::missing_docs_in_private_items,
        clippy::too_many_lines,
        clippy::needless_pass_by_value
    )
)]
// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): denied for the whole
// crate. Tests may use plain operators and indexing (RCA-EXC-5).
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::integer_division,
        clippy::unreachable,
        clippy::float_arithmetic,
        clippy::float_cmp,
        clippy::lossy_float_literal
    )
)]

pub mod bundle;
pub mod fhir;
pub mod identity;
pub mod mapping;
pub mod message_type;
pub mod parse;
pub mod reference_data;
pub mod resources;
pub mod source_system;
pub mod transform;

/// The transformer, on the shared runtime.
///
/// `spec/16-proms-transformer.md` §1.1: the same receive loop as the ER7
/// transformers, differing only in `transform`. It implements
/// [`ihb_transformer::PayloadTransformer`] rather than
/// [`ihb_transformer::Transformer`] because its payload is XML in and JSON
/// out, and that trait exists for exactly this.
#[derive(Debug, Default)]
pub struct Proms {
    /// Where §5.2's per-board endpoint overrides come from.
    ///
    /// Read once at construction rather than per message: the environment
    /// does not change while the process runs, and a `getenv` per bundle
    /// would be a syscall on the hot path.
    endpoints: std::collections::BTreeMap<String, String>,
    /// `PROMPTLY_DESTINATION_ENDPOINT` (§10.3), read once for the same
    /// reason. `None` when unset or blank, which selects the staging
    /// default.
    destination_endpoint: Option<String>,
}

impl Proms {
    /// Read the `WPAS_SOURCE_ENDPOINT_{id}` overrides of §5.2 and the
    /// `PROMPTLY_DESTINATION_ENDPOINT` override of §10.3.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Read overrides from explicit key/value pairs, for tests
    /// (`spec/16-proms-transformer.md` §5.2 and §10.3;
    /// `spec/02-configuration.md` §1.1 and §1.2).
    #[must_use]
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let map: std::collections::BTreeMap<String, String> = pairs
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Self::from_lookup(|name| map.get(name).cloned())
    }

    /// Shared body of [`Self::from_env`] and [`Self::from_pairs`].
    fn from_lookup<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let read = |name: &str| {
            get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let endpoints = source_system::SOURCE_SYSTEMS
            .iter()
            .filter_map(|board| {
                let value = read(&format!("WPAS_SOURCE_ENDPOINT_{}", board.system_id))?;
                Some((board.system_id.to_string(), value))
            })
            .collect();

        let destination_endpoint = read(fhir::PROMPTLY_DESTINATION_ENDPOINT_ENV_VAR);

        Self {
            endpoints,
            destination_endpoint,
        }
    }
}

impl ihb_transformer::PayloadTransformer for Proms {
    fn name(&self) -> &'static str {
        "PROMs"
    }

    fn transform_payload(&mut self, body: &str) -> Result<String, ihb_transformer::TransformError> {
        let bundle = transform::transform(
            body,
            &identity::RandomUuids,
            &reference_data::StaticResolver,
            &|system_id| self.endpoints.get(system_id).cloned(),
            self.destination_endpoint.as_deref(),
        )
        // §2.3 and §2.5.6 are both §1.6's **first** row: an ordinary
        // transform failure, logged and abandoned. Not `Unexpected` —
        // that is for a payload an ingress server already accepted, and
        // WPAS XML reaches this service without one.
        .map_err(|error| ihb_transformer::TransformError::Parse(error.to_string()))?;

        serde_json::to_string(&bundle).map_err(|error| {
            ihb_transformer::TransformError::Parse(format!(
                "the bundle could not be serialised: {error}"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use ihb_transformer::{PayloadTransformer, TransformError};

    use super::*;

    const REFERRAL_XML: &str = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<PromsEventRequest>"#,
        r#"<system_id>149</system_id>"#,
        r#"<hbCode>X98</hbCode>"#,
        r#"<eventCode>REFERRAL</eventCode>"#,
        r#"<eventDate>2024-06-15</eventDate>"#,
        r#"<pathway>7A1000001</pathway>"#,
        r#"<nhsNumber>9434765919</nhsNumber>"#,
        r#"</PromsEventRequest>"#,
    );

    #[test]
    fn from_pairs_applies_trimmed_overrides_and_ignores_blanks() {
        // spec/16-proms-transformer.md §5.2, §10.3 and spec/02-configuration.md §1.1, §1.2.
        let mut transformer = Proms::from_pairs([
            (
                "WPAS_SOURCE_ENDPOINT_149",
                " https://source.example.nhs.wales/wpas ",
            ),
            (
                "PROMPTLY_DESTINATION_ENDPOINT",
                " https://promptly.example.nhs.wales/fhir/ ",
            ),
        ]);

        let (body, _, audit_text) = transformer
            .transform_for_runtime(REFERRAL_XML, &std::collections::BTreeMap::new())
            .unwrap();
        assert_eq!(audit_text, "Message processed for PROMs transformation");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let header = &parsed["entry"][0]["resource"];
        assert_eq!(
            header["source"]["endpoint"],
            "https://source.example.nhs.wales/wpas"
        );
        assert_eq!(
            header["destination"][0]["endpoint"],
            "https://promptly.example.nhs.wales/fhir/"
        );

        let mut blank_overrides = Proms::from_pairs([
            ("WPAS_SOURCE_ENDPOINT_149", "   "),
            ("PROMPTLY_DESTINATION_ENDPOINT", "\t"),
        ]);
        let default_json = blank_overrides.transform_payload(REFERRAL_XML).unwrap();
        let default_parsed: serde_json::Value = serde_json::from_str(&default_json).unwrap();
        let default_header = &default_parsed["entry"][0]["resource"];
        assert_ne!(
            default_header["destination"][0]["endpoint"],
            "https://promptly.example.nhs.wales/fhir/"
        );
    }

    #[test]
    fn malformed_or_unroutable_xml_maps_to_parse_error() {
        let mut proms = Proms::default();
        assert_eq!(proms.name(), "PROMs");
        assert!(matches!(
            proms.transform_payload("<PromsEventRequest>"),
            Err(TransformError::Parse(_))
        ));
        assert!(matches!(
            proms.transform_payload(
                "<PromsEventRequest><eventCode>UNKNOWN</eventCode></PromsEventRequest>"
            ),
            Err(TransformError::Parse(_))
        ));
    }
}
