//! Where the codes come from, and what makes one flow differ from another.
//!
//! Implements `spec/09-transformers.md` §8.7 and §8.7a.
//!
//! Read separately from the transformer runtime's own configuration
//! (`spec/02-configuration.md` §5), which knows nothing about either source. Every
//! problem is reported at once (`spec/02-configuration.md` §1.4).

use std::path::PathBuf;
use std::time::Duration;

use ihb_config::{ConfigErrors, Reader};

use crate::{Codes, FIELDS, Lookup, SUPPORTED_TRIGGERS, Wrds};

/// `WRDS_LOOKUP_TABLE_NAME`'s default (§8.7): the WRDS table that holds the
/// source-to-MPI code translations.
pub const DEFAULT_LOOKUP_TABLE: &str = "FioranoCodeTranslation";

/// `CODE_TRANSLATION_SOURCE`: which service translates the codes (§8.7).
///
/// # Examples
///
/// ```
/// use hl7_core_reference_transformer::config::Source;
///
/// let source = Source::from_pairs([
///     ("CODE_TRANSLATION_SOURCE", "lookup"),
///     ("LOOKUP_SERVICE_URL", "http://lookup-service:8080"),
///     ("LOOKUP_TABLE_NAME", "wds_to_cdr_codes"),
/// ])
/// .expect("nothing of WRDS is asked for");
///
/// assert!(matches!(source, Source::Lookup(lookup) if lookup.table == "wds_to_cdr_codes"));
/// ```
#[derive(Debug, Clone)]
pub enum Source {
    /// `wrds`, the default.
    Wrds(WrdsConfig),
    /// `lookup`.
    Lookup(LookupConfig),
}

impl Source {
    /// Read from explicit pairs, for tests and examples.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, ConfigErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut reader = Reader::from_pairs(pairs);
        let source = Self::read_into(&mut reader);
        reader.finish()?;
        Ok(source)
    }

    /// Read the chosen source's variables, and only those, into `reader`
    /// without calling [`Reader::finish`].
    pub fn read_into(reader: &mut Reader) -> Self {
        let name = reader.string_or("CODE_TRANSLATION_SOURCE", "wrds");
        match name.to_ascii_lowercase().as_str() {
            "wrds" => Self::Wrds(WrdsConfig::read_into(reader)),
            "lookup" => Self::Lookup(LookupConfig::read_into(reader)),
            _ => {
                reader.invalid("CODE_TRANSLATION_SOURCE", "wrds or lookup", name);
                // Read from nothing: the source is what is wrong, not its settings.
                let nothing: [(&str, &str); 0] = [];
                Self::Wrds(WrdsConfig::read_into(&mut Reader::from_pairs(nothing)))
            }
        }
    }

    /// The client for this source.
    ///
    /// # Errors
    ///
    /// Why it cannot be built: a certificate or a CA bundle that cannot be used.
    pub fn connect(&self) -> Result<Box<dyn Codes>, String> {
        Ok(match self {
            Self::Wrds(config) => {
                Box::new(Wrds::from_config(config).map_err(|error| error.to_string())?)
            }
            Self::Lookup(config) => {
                Box::new(Lookup::from_config(config).map_err(|error| error.to_string())?)
            }
        })
    }
}

/// Everything the lookup source needs.
#[derive(Debug, Clone)]
pub struct LookupConfig {
    /// `LOOKUP_TABLE_NAME`. **Required.**
    pub table: String,
    /// The shared client's settings (`spec/20-lookup-service.md` §13.2), of
    /// which `LOOKUP_SERVICE_URL` is **required** here.
    pub client: ihb_lookup::Config,
}

impl LookupConfig {
    /// As [`WrdsConfig::read_into`].
    pub fn read_into(reader: &mut Reader) -> Self {
        // The client tolerates a missing URL; this service cannot do anything
        // without one.
        let _ = reader.required_string("LOOKUP_SERVICE_URL");
        Self {
            table: reader.required_string("LOOKUP_TABLE_NAME"),
            client: ihb_lookup::Config::read(reader, ihb_lookup::Names::Lookup),
        }
    }
}

/// Everything the WRDS client needs.
///
/// # Examples
///
/// ```
/// use hl7_core_reference_transformer::config::WrdsConfig;
///
/// let config = WrdsConfig::from_pairs([("WRDS_ENDPOINT_URL", "https://wrds.example/svc")])
///     .expect("the endpoint is all that is required");
///
/// assert_eq!(config.timeout.as_secs(), 30);
/// assert_eq!(config.lookup_table, "FioranoCodeTranslation");
/// ```
#[derive(Debug, Clone)]
pub struct WrdsConfig {
    /// `WRDS_ENDPOINT_URL`. **Required.**
    pub endpoint_url: String,
    /// `WRDS_TIMEOUT_SECONDS`: whole-request timeout; positive, default 30 s
    /// (§8.7). Zero is refused rather than meaning "no timeout".
    pub timeout: Duration,
    /// `WRDS_CLIENT_CERT_PATH`: one PEM holding the client chain and its
    /// private key, for mTLS (§8.7). Blank means unset.
    pub client_cert_path: Option<PathBuf>,
    /// `WRDS_LOOKUP_TABLE_NAME`; defaults to [`DEFAULT_LOOKUP_TABLE`].
    pub lookup_table: String,
    /// `WRDS_LOCAL_FIXTURE_PATH`: when set, the client reads this file
    /// instead of calling WRDS (`spec/09-transformers.md` §9.6). Local
    /// testing only; leave unset in a deployed environment.
    pub local_fixture_path: Option<PathBuf>,
}

impl WrdsConfig {
    /// Read from the process environment.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_env() -> Result<Self, ConfigErrors> {
        Self::read(Reader::from_env())
    }

    /// Read from explicit pairs, for tests and examples.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, ConfigErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self::read(Reader::from_pairs(pairs))
    }

    /// Read every WRDS variable into `reader` without calling [`Reader::finish`],
    /// so binaries can validate runtime and WRDS settings together
    /// (`spec/02-configuration.md` §1.4).
    pub fn read_into(reader: &mut Reader) -> Self {
        let endpoint_url = reader.required_string("WRDS_ENDPOINT_URL");
        if !endpoint_url.is_empty() && !valid_http_url(&endpoint_url) {
            ihb_config::invalid_url(
                reader,
                "WRDS_ENDPOINT_URL",
                "an http:// or https:// URL without embedded credentials",
                &endpoint_url,
            );
        }

        Self {
            endpoint_url,
            timeout: Duration::from_secs(
                reader
                    .optional_positive_integer::<u64>("WRDS_TIMEOUT_SECONDS")
                    .unwrap_or(30),
            ),
            client_cert_path: reader
                .optional_string("WRDS_CLIENT_CERT_PATH")
                .map(PathBuf::from),
            lookup_table: reader.string_or("WRDS_LOOKUP_TABLE_NAME", DEFAULT_LOOKUP_TABLE),
            local_fixture_path: reader
                .optional_string("WRDS_LOCAL_FIXTURE_PATH")
                .map(PathBuf::from),
        }
    }

    /// The shared body of the two constructors.
    ///
    /// `reader.finish()` runs after every value is read so all problems are
    /// reported together (`spec/02-configuration.md` §1.4), not just the
    /// first.
    fn read(mut reader: Reader) -> Result<Self, ConfigErrors> {
        let config = Self::read_into(&mut reader);
        reader.finish()?;
        Ok(config)
    }
}

/// What one flow changes about the mapping (`spec/09-transformers.md` §8.7a).
///
/// The default is RISP → MPI: every reference type, the message's own systems,
/// and no readdressing. WDS → CDR sets all of it.
///
/// # Examples
///
/// ```
/// use hl7_core_reference_transformer::config::FlowConfig;
///
/// let flow = FlowConfig::from_pairs([
///     ("SUPPORTED_REFERENCE_TYPES", "sex, Title"),
///     ("TARGET_RECEIVING_APP", "370"),
/// ])
/// .expect("both are valid");
///
/// assert!(flow.translates("Sex"));
/// assert!(!flow.translates("Religion"));
/// assert_eq!(flow.receiving_app.as_deref(), Some("370"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowConfig {
    /// `SUPPORTED_TRIGGER_EVENTS`; defaults to [`SUPPORTED_TRIGGERS`].
    pub triggers: Vec<String>,
    /// `SUPPORTED_REFERENCE_TYPES`; `None` is all of [`FIELDS`].
    pub reference_types: Option<Vec<&'static str>>,
    /// `WRDS_FROM_SYSTEM`, instead of `MSH-3.1`.
    pub from_system: Option<String>,
    /// `WRDS_TO_SYSTEM`, instead of `MSH-5.1`.
    pub to_system: Option<String>,
    /// `TARGET_RECEIVING_APP`: what `MSH-5.1` becomes.
    pub receiving_app: Option<String>,
    /// `TARGET_RECEIVING_FACILITY`: what `MSH-6.1` becomes.
    pub receiving_facility: Option<String>,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            triggers: SUPPORTED_TRIGGERS.map(str::to_string).to_vec(),
            reference_types: None,
            from_system: None,
            to_system: None,
            receiving_app: None,
            receiving_facility: None,
        }
    }
}

impl FlowConfig {
    /// Read from explicit pairs, for tests and examples.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, ConfigErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut reader = Reader::from_pairs(pairs);
        let config = Self::read_into(&mut reader);
        reader.finish()?;
        Ok(config)
    }

    /// Read every flow variable into `reader` without calling
    /// [`Reader::finish`], as [`WrdsConfig::read_into`] does.
    pub fn read_into(reader: &mut Reader) -> Self {
        let mut config = Self::default();
        let triggers = reader.list("SUPPORTED_TRIGGER_EVENTS");
        if !triggers.is_empty() {
            config.triggers = triggers;
        }
        config.reference_types = read_reference_types(reader);
        config.from_system = reader.optional_string("WRDS_FROM_SYSTEM");
        config.to_system = reader.optional_string("WRDS_TO_SYSTEM");
        config.receiving_app = reader.optional_string("TARGET_RECEIVING_APP");
        config.receiving_facility = reader.optional_string("TARGET_RECEIVING_FACILITY");
        config
    }

    /// Whether the field of this WRDS type is translated.
    #[must_use]
    pub fn translates(&self, kind: &str) -> bool {
        self.reference_types
            .as_ref()
            .is_none_or(|kinds| kinds.contains(&kind))
    }
}

/// `SUPPORTED_REFERENCE_TYPES`, in any case, as the names [`FIELDS`] uses.
///
/// A name that is not one of them stops the service: it would otherwise leave
/// a field untranslated without saying so.
fn read_reference_types(reader: &mut Reader) -> Option<Vec<&'static str>> {
    let names = reader.list("SUPPORTED_REFERENCE_TYPES");
    if names.is_empty() {
        return None;
    }
    let mut kinds = Vec::with_capacity(names.len());
    for name in names {
        match FIELDS
            .iter()
            .find(|(_, kind)| kind.eq_ignore_ascii_case(&name))
        {
            Some((_, kind)) => kinds.push(*kind),
            None => reader.invalid(
                "SUPPORTED_REFERENCE_TYPES",
                "Sex, Title, Language, Marital Status, Religion or Ethnicity",
                name,
            ),
        }
    }
    Some(kinds)
}

/// Whether `url` uses `http://` or `https://` and includes a valid host
/// without embedded credentials.
fn valid_http_url(url: &str) -> bool {
    wrds_service::validate_endpoint_url(url).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_required_and_optional_values() {
        // The Python's `test_reads_required_and_optional_values`.
        let config = WrdsConfig::from_pairs([
            ("WRDS_ENDPOINT_URL", "https://example.test/wrdssoapservice"),
            ("WRDS_TIMEOUT_SECONDS", "45"),
            ("WRDS_CLIENT_CERT_PATH", "certs/client.pem"),
            ("WRDS_LOOKUP_TABLE_NAME", "SomeOtherTable"),
            ("WRDS_LOCAL_FIXTURE_PATH", "wrds_local_fixture.xml"),
        ])
        .unwrap();

        assert_eq!(config.endpoint_url, "https://example.test/wrdssoapservice");
        assert_eq!(config.timeout, Duration::from_secs(45));
        assert_eq!(config.client_cert_path, Some("certs/client.pem".into()));
        assert_eq!(config.lookup_table, "SomeOtherTable");
        assert_eq!(
            config.local_fixture_path,
            Some("wrds_local_fixture.xml".into())
        );
    }

    #[test]
    fn the_defaults_apply_when_the_optional_values_are_missing() {
        // spec/09-transformers.md §8.7.
        let config =
            WrdsConfig::from_pairs([("WRDS_ENDPOINT_URL", "https://example.test/x")]).unwrap();

        assert_eq!(config.timeout, Duration::from_secs(30));
        assert!(config.client_cert_path.is_none());
        assert_eq!(config.lookup_table, DEFAULT_LOOKUP_TABLE);
        assert!(config.local_fixture_path.is_none());
    }

    #[test]
    fn only_the_chosen_source_is_asked_for() {
        // spec/09-transformers.md §8.7.
        let problems = |pairs: &[(&str, &str)]| {
            Source::from_pairs(pairs.iter().copied())
                .unwrap_err()
                .to_string()
        };
        let text = problems(&[("CODE_TRANSLATION_SOURCE", " ")]);
        assert!(text.contains("WRDS_ENDPOINT_URL"), "{text}");

        let text = problems(&[("CODE_TRANSLATION_SOURCE", "Lookup")]);
        assert!(text.contains("LOOKUP_SERVICE_URL"), "{text}");
        assert!(text.contains("LOOKUP_TABLE_NAME"), "{text}");
        assert!(!text.contains("WRDS_"), "{text}");

        let text = problems(&[("CODE_TRANSLATION_SOURCE", "wrsd")]);
        assert!(text.contains("wrds or lookup"), "{text}");
        assert!(!text.contains("WRDS_ENDPOINT_URL"), "{text}");
    }

    #[test]
    fn a_flow_with_nothing_set_is_risp_to_mpi() {
        // spec/09-transformers.md §8.7a — a list of nothing is nothing set.
        let blank = FlowConfig::from_pairs([
            ("SUPPORTED_TRIGGER_EVENTS", " , "),
            ("SUPPORTED_REFERENCE_TYPES", ","),
            ("TARGET_RECEIVING_APP", " "),
        ])
        .unwrap();
        assert_eq!(blank, FlowConfig::default());
        assert_eq!(blank.triggers, SUPPORTED_TRIGGERS);
        assert!(FIELDS.iter().all(|(_, kind)| blank.translates(kind)));
    }

    #[test]
    fn an_unknown_reference_type_is_refused() {
        // spec/09-transformers.md §8.7a.
        let errors =
            FlowConfig::from_pairs([("SUPPORTED_REFERENCE_TYPES", "Sex,Titel")]).unwrap_err();
        let text = errors.to_string();
        assert!(text.contains("SUPPORTED_REFERENCE_TYPES"), "{text}");
        assert!(text.contains("Titel"), "{text}");

        let flow =
            FlowConfig::from_pairs([("SUPPORTED_REFERENCE_TYPES", "MARITAL STATUS")]).unwrap();
        assert_eq!(flow.reference_types, Some(vec!["Marital Status"]));
    }

    #[test]
    fn a_missing_endpoint_is_an_error_naming_it() {
        // §8.7.
        let errors = WrdsConfig::from_pairs([] as [(&str, &str); 0]).unwrap_err();
        assert!(errors.to_string().contains("WRDS_ENDPOINT_URL"), "{errors}");
    }

    #[test]
    fn blank_is_absent() {
        // spec/02-configuration.md §1.1 — the Python's `or None` / `or default`.
        let config = WrdsConfig::from_pairs([
            ("WRDS_ENDPOINT_URL", "https://example.test/x"),
            ("WRDS_CLIENT_CERT_PATH", " "),
            ("WRDS_LOOKUP_TABLE_NAME", ""),
            ("WRDS_TIMEOUT_SECONDS", ""),
        ])
        .unwrap();

        assert!(config.client_cert_path.is_none());
        assert_eq!(config.lookup_table, DEFAULT_LOOKUP_TABLE);
        assert_eq!(config.timeout, Duration::from_secs(30));
    }

    #[test]
    fn a_zero_timeout_is_refused() {
        // §8.7 — positive.
        let errors = WrdsConfig::from_pairs([
            ("WRDS_ENDPOINT_URL", "https://example.test/x"),
            ("WRDS_TIMEOUT_SECONDS", "0"),
        ])
        .unwrap_err();
        assert!(
            errors.to_string().contains("WRDS_TIMEOUT_SECONDS"),
            "{errors}"
        );
    }

    #[test]
    fn non_http_url_is_rejected_and_errors_accumulate_with_runtime_config() {
        // spec/09-transformers.md §8.7 and spec/02-configuration.md §1.4.
        for bad in [
            "wrds.internal/svc",
            "ftp://wrds.example/svc",
            "https://",
            "https://user:pass@wrds.example/svc",
            "http://[::1/svc",
        ] {
            let err = WrdsConfig::from_pairs([("WRDS_ENDPOINT_URL", bad)]).unwrap_err();
            assert!(err.to_string().contains("WRDS_ENDPOINT_URL"), "{err}");
            assert!(!err.to_string().contains("user:pass"), "{err}");
        }
        assert!(
            WrdsConfig::from_pairs([("WRDS_ENDPOINT_URL", "HTTPS://wrds.example/svc")]).is_ok()
        );

        let mut reader = Reader::from_pairs([("WRDS_ENDPOINT_URL", "bad")]);
        let _ = WrdsConfig::read_into(&mut reader);
        let _ = ihb_transformer::config::Config::read_into(
            &mut reader,
            ihb_transformer::config::IDENTITY,
        );
        let combined = reader.finish().unwrap_err().to_string();
        assert!(combined.contains("WRDS_ENDPOINT_URL"), "{combined}");
        assert!(combined.contains("WORKFLOW_ID"), "{combined}");
    }
}
