#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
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
//! Core reference data: RISP → MPI.
//!
//! Implements `spec/09-transformers.md` §8.
//!
//! Six coded `PID` fields arrive in the source system's code system and
//! leave in MPI's. The translation table lives in WRDS, fetched once per
//! message and translated client-side (`spec/09-transformers.md` §8.5), or in
//! `lookup-service`, asked once per field (§8.5a). Either way this changes
//! **only** those six fields and leaves every other byte of the message alone.
//!
//! Where it fits: one hop between the `hl7-server` ingress queue and the MPI
//! egress queue, run by [`ihb_transformer::main_loop::run`]. It makes a
//! network call for a message, which is why the lookup is behind the [`Codes`]
//! trait and why a failure must be an error rather than a pass-through.
//!
//! # Fail closed
//!
//! If the codes cannot be had the message is abandoned (§8.6), not forwarded
//! with untranslated codes. A wrong code reaching MPI looks like a valid one.

pub mod config;

use hl7_2::Message;
use ihb_transformer::{TransformError, Transformer};
use wrds_service::{Row, to_code};

use crate::config::{FlowConfig, LookupConfig, WrdsConfig};

/// Trigger events this transformer acts on (§8.1): `MSH-9.2`, trimmed, unless
/// `SUPPORTED_TRIGGER_EVENTS` names others (§8.7a).
///
/// Anything else is returned unchanged with no WRDS call. The ingress queue
/// is expected to carry nothing else, so this is defence in depth, not the
/// routing mechanism.
pub const SUPPORTED_TRIGGERS: [&str; 3] = ["A28", "A31", "A40"];

/// Each translated field as `(path, WRDS type string)` (§8.2).
///
/// The type string is matched against the `type` column of the WRDS rows and
/// is case- and spelling-sensitive (`Marital Status` has a space). Paths for
/// `PID-15.1` and below name the component, not the field, so a `CE.2` free
/// text description beside the code survives the translation.
pub const FIELDS: [(&str, &str); 6] = [
    ("PID-8", "Sex"),
    ("PID-5.5", "Title"),
    ("PID-15.1", "Language"),
    ("PID-16.1", "Marital Status"),
    ("PID-17.1", "Religion"),
    ("PID-22.1", "Ethnicity"),
];

/// Where the translation rows come from.
///
/// A trait so the mapping is tested without a network, and so a test can
/// count the calls §8.5 limits to one.
pub trait Rows: Send {
    /// The rows for a pair of systems (§8.5).
    ///
    /// # Errors
    ///
    /// The lookup's failure, which §8.6 turns into an abandoned message.
    fn fetch(
        &self,
        lookup_table: &str,
        from_system: &str,
        to_system: &str,
    ) -> Result<Vec<Row>, wrds_service::Error>;
}

/// The real source: one `GetResultSet` (§8.5).
///
/// `true` is `ExactMatch`. The call blocks the calling thread, so the binary
/// runs on a multi-thread runtime (see `main.rs`).
impl Rows for wrds_service::Client {
    fn fetch(
        &self,
        lookup_table: &str,
        from_system: &str,
        to_system: &str,
    ) -> Result<Vec<Row>, wrds_service::Error> {
        self.get_result_set_blocking(
            lookup_table,
            &[("FromSystem", from_system), ("ToSystem", to_system)],
            &["FromCode", "type", "ToCode"],
            true,
        )
    }
}

/// One coded value to translate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    /// The reference type, as [`FIELDS`] spells it.
    pub kind: &'static str,
    /// The source system's code; never empty (§8.4).
    pub code: String,
}

/// Where translations come from (`CODE_TRANSLATION_SOURCE`, §8.7).
pub trait Codes: Send {
    /// The target code of each of `wanted`, in the same order; `""` clears the
    /// field (§8.4).
    ///
    /// # Errors
    ///
    /// What failed, without a code in it: §8.6 abandons the message.
    fn translate(
        &self,
        wanted: &[Coded],
        from_system: &str,
        to_system: &str,
    ) -> Result<Vec<String>, String>;
}

impl Codes for Box<dyn Codes> {
    fn translate(
        &self,
        wanted: &[Coded],
        from_system: &str,
        to_system: &str,
    ) -> Result<Vec<String>, String> {
        self.as_ref().translate(wanted, from_system, to_system)
    }
}

/// Codes from WRDS: one fetch for the whole message (§8.5).
///
/// The rows are fetched afresh each time, so a change to the WRDS table is seen
/// on the next message and no cache can serve a stale code.
#[derive(Debug)]
pub struct Wrds<R = wrds_service::Client> {
    /// Where rows come from; a real client, or a fake in tests.
    source: R,
    /// `WRDS_LOOKUP_TABLE_NAME`: the WRDS table the `GetResultSet` runs against.
    lookup_table: String,
}

impl Wrds {
    /// Codes from a real WRDS.
    ///
    /// # Errors
    ///
    /// The client's [`wrds_service::Error::Tls`], for a certificate that
    /// cannot be loaded.
    pub fn from_config(config: &WrdsConfig) -> Result<Self, wrds_service::Error> {
        Ok(Self {
            source: wrds_service::Client::new(
                config.endpoint_url.clone(),
                config.timeout,
                config.client_cert_path.as_deref(),
                config.local_fixture_path.clone(),
            )?,
            lookup_table: config.lookup_table.clone(),
        })
    }
}

impl<R> Wrds<R> {
    /// Codes from any source of rows, for tests and the tester's demo.
    pub const fn new(source: R, lookup_table: String) -> Self {
        Self {
            source,
            lookup_table,
        }
    }
}

impl<R: Rows> Codes for Wrds<R> {
    fn translate(
        &self,
        wanted: &[Coded],
        from_system: &str,
        to_system: &str,
    ) -> Result<Vec<String>, String> {
        tracing::info!(
            from_system,
            to_system,
            lookup_table = %self.lookup_table,
            fields = wanted.len(),
            "requesting WRDS mappings"
        );
        let rows = self
            .source
            .fetch(&self.lookup_table, from_system, to_system)
            .map_err(|error| error.to_string())?;
        // §8.4 — no match, or an empty `ToCode`, clears the field.
        Ok(wanted
            .iter()
            .map(|coded| to_code(&rows, &coded.code, coded.kind))
            .collect())
    }
}

/// Codes from `lookup-service`: one request for each field, with the key
/// `(reference type, code)` (§8.5a). The table is already for one pair of
/// systems, so the systems are not asked about.
#[derive(Debug)]
pub struct Lookup {
    /// The shared client.
    client: ihb_lookup::Client,
    /// `LOOKUP_TABLE_NAME`.
    table: String,
}

impl Lookup {
    /// Codes from a real lookup service.
    ///
    /// # Errors
    ///
    /// As [`ihb_lookup::Client::new`].
    pub fn from_config(config: &LookupConfig) -> Result<Self, ihb_tls::TrustError> {
        Ok(Self {
            client: ihb_lookup::Client::new(config.client.clone())?,
            table: config.table.clone(),
        })
    }
}

impl Codes for Lookup {
    fn translate(&self, wanted: &[Coded], _: &str, _: &str) -> Result<Vec<String>, String> {
        wanted
            .iter()
            .map(|coded| {
                let key = [coded.kind, coded.code.as_str()];
                match self
                    .client
                    .get(&self.table, ihb_lookup::Key::Positional(&key))
                {
                    // Clears the field, as a WRDS table with no such row does.
                    Err(ihb_lookup::Error::KeyNotFound) => Ok(String::new()),
                    // A table that is not there would clear every field of
                    // every message, so it is a failure like any other (§8.6).
                    answer => answer.map_err(|error| {
                        format!("{error} (table '{}', {})", self.table, coded.kind)
                    }),
                }
            })
            .collect()
    }
}

/// The core reference mapping (§8).
///
/// Stateless between messages.
#[derive(Debug)]
pub struct CoreReference<C> {
    /// Where translations come from.
    codes: C,
    /// What this flow changes (§8.7a).
    flow: FlowConfig,
}

impl<C: Codes> CoreReference<C> {
    /// A transformer over any source of codes, for RISP → MPI until
    /// [`CoreReference::with_flow`] says otherwise.
    pub fn new(codes: C) -> Self {
        Self {
            codes,
            flow: FlowConfig::default(),
        }
    }

    /// The same transformer for another flow (§8.7a).
    #[must_use]
    pub fn with_flow(mut self, flow: FlowConfig) -> Self {
        self.flow = flow;
        self
    }

    /// Translate one message, then readdress it (§8.7a).
    ///
    /// The address is written last because the lookup reads `MSH-5.1`, and on
    /// every path past the trigger check, whether or not there was anything to
    /// translate.
    ///
    /// # Errors
    ///
    /// As [`CoreReference::translate`].
    fn map(&self, message: &Message) -> Result<Message, TransformError> {
        let Some(mut out) = self.translate(message)? else {
            return Ok(message.clone()); // §8.1 — not ours; untouched.
        };
        if let Some(app) = &self.flow.receiving_app {
            out.set("MSH-5.1", app)?;
        }
        if let Some(facility) = &self.flow.receiving_facility {
            out.set("MSH-6.1", facility)?;
        }
        Ok(out)
    }

    /// Translate the coded fields of one message (§8.2–§8.5); `None` when its
    /// trigger is out of scope (§8.1).
    ///
    /// What comes back is the *re-parsed flat* message, not a clone of the
    /// input, which an out-of-scope message has to be.
    ///
    /// # Errors
    ///
    /// [`TransformError::Parse`] if the message cannot be re-parsed flat;
    /// [`TransformError::Rejected`] for an in-scope message about more than one
    /// patient (§2.2.4), and when the lookup fails (§8.6). The
    /// text names the failure class, never a field value.
    fn translate(&self, message: &Message) -> Result<Option<Message>, TransformError> {
        // §8.3 — flat, so `PID` is found whatever structure carried it. The
        // Python's `.pid` shortcut returned an empty proxy for the nested
        // `PATIENT` group of an A40 (`ADT_A39`), so every field read empty.
        let mut flat = ihb_validation::parse(&message.to_er7())
            .map_err(|error| TransformError::Parse(error.to_string()))?;

        let trigger = ihb_fields::read(&flat, "MSH-9.2");
        tracing::info!(trigger = trigger.trim(), "processing a message");
        if !self.flow.triggers.iter().any(|ours| ours == trigger.trim()) {
            return Ok(None);
        }

        // §2.2.4 — `set` below reaches the first `PID` only, so a second
        // patient would be forwarded with codes meant to be translated (§8.6).
        if ihb_fields::has_multiple_patient_groups(&flat) {
            return Err(TransformError::Rejected(
                ihb_fields::MULTIPLE_PATIENT_GROUPS.to_string(),
            ));
        }

        if !flat.segments().any(|segment| segment.name == "PID") {
            tracing::warn!("PID segment not found, skipping mapping");
            return Ok(Some(flat));
        }

        // §8.4 — an empty field, or the explicit null, takes no part.
        let (paths, wanted): (Vec<&str>, Vec<Coded>) = FIELDS
            .iter()
            .filter(|(_, kind)| self.flow.translates(kind))
            .filter(|(path, _)| !ihb_fields::is_explicit_null(&flat, path))
            .map(|(path, kind)| {
                let code = ihb_fields::read(&flat, path);
                (*path, Coded { kind, code })
            })
            .filter(|(_, coded)| !coded.code.is_empty())
            .unzip();
        if wanted.is_empty() {
            return Ok(Some(flat)); // §8.5 — no call at all.
        }

        let system = |configured: &Option<String>, path: &str| {
            configured
                .clone()
                .unwrap_or_else(|| ihb_fields::read(&flat, path))
        };
        let from_system = system(&self.flow.from_system, "MSH-3.1");
        let to_system = system(&self.flow.to_system, "MSH-5.1");

        let translated = self
            .codes
            .translate(&wanted, &from_system, &to_system)
            // `Rejected`, not a silent pass-through: forwarding untranslated
            // codes would look valid to MPI (§8.6).
            .map_err(|error| {
                TransformError::Rejected(format!("Core reference lookup failed: {error}"))
            })?;

        for (path, code) in paths.into_iter().zip(translated) {
            flat.set(path, &code)?;
        }
        Ok(Some(flat))
    }
}

impl<C: Codes> Transformer for CoreReference<C> {
    /// `CoreReference` (§8.8); appears in audit text and span names.
    fn name(&self) -> &'static str {
        "CoreReference"
    }

    fn transform(&mut self, message: &Message) -> Result<Message, TransformError> {
        self.map(message)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// The Python's `_build_message`.
    fn message(msh_9: &str, pid: &[(usize, &str)]) -> String {
        let last = pid.iter().map(|(n, _)| *n).max().unwrap_or(0);
        let fields: Vec<&str> = (1..=last)
            .map(|n| pid.iter().find(|(i, _)| *i == n).map_or("", |(_, v)| *v))
            .collect();
        format!(
            "MSH|^~\\&|349|349|100|100|20250624162400||{msh_9}|123456789|P|2.5|||NE|NE\rPID|{}\r",
            fields.join("|")
        )
    }

    fn all_populated() -> String {
        message(
            "ADT^A28",
            &[
                (1, "1"),
                (2, "1000000001^^^^NH"),
                (3, "1000000001^^^^NH"),
                (5, "TEST^TEST^^^Mr."),
                (7, "20000101000000"),
                (8, "1"),
                (15, "EN^English"),
                (16, "11^Single"),
                (17, "22^SomeReligion"),
                (22, "33^SomeEthnicity"),
            ],
        )
    }

    fn rows() -> Vec<Row> {
        [
            ("1", "Sex", "M"),
            ("Mr.", "Title", "Mr"),
            ("EN", "Language", "eng"),
            ("11", "Marital Status", "S"),
            ("22", "Religion", "REL22"),
            ("33", "Ethnicity", "ETH33"),
        ]
        .iter()
        .map(|(from, kind, to)| {
            Row::from([
                ("FromCode".to_string(), (*from).to_string()),
                ("Type".to_string(), (*kind).to_string()),
                ("ToCode".to_string(), (*to).to_string()),
            ])
        })
        .collect()
    }

    /// A source that records every call.
    struct Fake {
        rows: Result<Vec<Row>, String>,
        calls: Mutex<Vec<(String, String, String)>>,
    }

    impl Fake {
        fn with(rows: Vec<Row>) -> Self {
            Self {
                rows: Ok(rows),
                calls: Mutex::default(),
            }
        }
        fn failing() -> Self {
            Self {
                rows: Err("boom".to_string()),
                calls: Mutex::default(),
            }
        }
    }

    impl Rows for &Fake {
        fn fetch(
            &self,
            table: &str,
            from: &str,
            to: &str,
        ) -> Result<Vec<Row>, wrds_service::Error> {
            self.calls
                .lock()
                .unwrap()
                .push((table.to_string(), from.to_string(), to.to_string()));
            self.rows.clone().map_err(wrds_service::Error::Connection)
        }
    }

    fn run(fake: &Fake, input: &str) -> Result<Message, TransformError> {
        let parsed = ihb_validation::parse(input).unwrap();
        CoreReference::new(Wrds::new(fake, "FioranoCodeTranslation".to_string())).transform(&parsed)
    }

    fn read(message: &Message, path: &str) -> String {
        ihb_fields::read(message, path)
    }

    #[test]
    fn all_six_fields_are_translated() {
        // §8.2.
        let fake = Fake::with(rows());
        let out = run(&fake, &all_populated()).unwrap();

        assert_eq!(read(&out, "PID-8"), "M");
        assert_eq!(read(&out, "PID-5.5"), "Mr");
        assert_eq!(read(&out, "PID-15.1"), "eng");
        assert_eq!(read(&out, "PID-16.1"), "S");
        assert_eq!(read(&out, "PID-17.1"), "REL22");
        assert_eq!(read(&out, "PID-22.1"), "ETH33");
    }

    #[test]
    fn only_the_component_is_replaced_not_the_whole_field() {
        // §8.2 — `CE.2`'s free text survives.
        let fake = Fake::with(rows());
        let out = run(&fake, &all_populated()).unwrap();

        assert_eq!(read(&out, "PID-15.2"), "English");
        assert_eq!(read(&out, "PID-16.2"), "Single");
        assert_eq!(read(&out, "PID-5.1"), "TEST");
    }

    #[test]
    fn unrelated_fields_are_untouched() {
        // §8.2 — compare the whole message, with only the six edits undone.
        let fake = Fake::with(rows());
        let out = run(&fake, &all_populated()).unwrap();

        assert_eq!(read(&out, "PID-3"), "1000000001^^^^NH");
        assert_eq!(read(&out, "PID-7"), "20000101000000");
        assert_eq!(read(&out, "MSH-10"), "123456789");
        assert_eq!(read(&out, "PID-5.4"), "");
    }

    #[test]
    fn one_lookup_with_the_systems_from_msh() {
        // §8.5.
        let fake = Fake::with(rows());
        run(&fake, &all_populated()).unwrap();

        let calls = fake.calls.lock().unwrap();
        assert_eq!(
            *calls,
            [(
                "FioranoCodeTranslation".to_string(),
                "349".to_string(),
                "100".to_string()
            )]
        );
    }

    /// WDS → CDR, as upstream's `wds-cdr-coreref-transformer.env` sets it.
    fn wds_to_cdr() -> FlowConfig {
        FlowConfig::from_pairs([
            ("WRDS_FROM_SYSTEM", "129"),
            ("WRDS_TO_SYSTEM", "100"),
            ("TARGET_RECEIVING_APP", "370"),
            ("TARGET_RECEIVING_FACILITY", "370"),
            ("SUPPORTED_TRIGGER_EVENTS", "A28,A31"),
            ("SUPPORTED_REFERENCE_TYPES", "Sex,Title"),
        ])
        .unwrap()
    }

    fn run_wds(fake: &Fake, input: &str) -> Message {
        let parsed = ihb_validation::parse(input).unwrap();
        CoreReference::new(Wrds::new(fake, "T".to_string()))
            .with_flow(wds_to_cdr())
            .transform(&parsed)
            .unwrap()
    }

    #[test]
    fn a_flow_translates_only_its_types_with_its_systems_and_readdresses() {
        // §8.7a.
        let fake = Fake::with(rows());
        let out = run_wds(&fake, &all_populated());

        assert_eq!(read(&out, "PID-8"), "M");
        assert_eq!(read(&out, "PID-5.5"), "Mr");
        for (path, original) in [
            ("PID-15.1", "EN"),
            ("PID-16.1", "11"),
            ("PID-17.1", "22"),
            ("PID-22.1", "33"),
        ] {
            assert_eq!(read(&out, path), original, "{path}");
        }
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [("T".to_string(), "129".to_string(), "100".to_string())]
        );
        assert_eq!(read(&out, "MSH-5.1"), "370");
        assert_eq!(read(&out, "MSH-6.1"), "370");
        assert_eq!(read(&out, "MSH-3.1"), "349");
    }

    #[test]
    fn a_flow_readdresses_even_with_nothing_to_translate_but_not_out_of_scope() {
        // §8.7a. Only a language, which this flow does not translate.
        let fake = Fake::failing();
        let only_language = message("ADT^A28", &[(1, "1"), (15, "EN^English")]);
        let no_pid = "MSH|^~\\&|349|349|100|100|2025||ADT^A28|1|P|2.5\rEVN|A28";
        for input in [only_language.as_str(), no_pid] {
            let out = run_wds(&fake, input);
            assert_eq!(read(&out, "MSH-5.1"), "370", "{input}");
        }

        let merge = message("ADT^A40", &[(1, "1"), (8, "1")]);
        let out = run_wds(&fake, &merge);
        assert_eq!(read(&out, "MSH-5.1"), "100");
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn more_than_one_patient_is_refused_before_any_lookup() {
        // §2.2.4 — the second `PID` used to go out untranslated.
        let fake = Fake::with(rows());
        let two = |trigger: &str| {
            format!(
                "{}MRG|OLDA\rPID|2||222^^^^NH|||||1\rMRG|OLDB\r",
                message(trigger, &[(1, "1"), (3, "111^^^^NH"), (8, "1")])
            )
        };

        assert_eq!(
            run(&fake, &two("ADT^A40^ADT_A39")).unwrap_err(),
            TransformError::Rejected("Multiple patient groups are not supported".to_string())
        );
        assert!(fake.calls.lock().unwrap().is_empty());

        // §8.1 — a trigger that is not ours still passes through untouched.
        let other = two("ADT^A01");
        assert_eq!(
            run(&fake, &other).unwrap().to_er7(),
            ihb_validation::parse(&other).unwrap().to_er7()
        );
    }

    #[test]
    fn all_fields_empty_skips_the_call() {
        // §8.5.
        let fake = Fake::failing();
        let input = message(
            "ADT^A31",
            &[
                (1, "1"),
                (3, "1000000001^^^^NH"),
                (5, "TEST^TEST"),
                (7, "20000101000000"),
            ],
        );
        let out = run(&fake, &input).unwrap();

        assert!(fake.calls.lock().unwrap().is_empty());
        assert_eq!(
            out.to_er7(),
            ihb_validation::parse(&input).unwrap().to_er7()
        );
    }

    #[test]
    fn an_explicit_null_is_left_alone_and_makes_no_call() {
        // §8.4.
        let fake = Fake::failing();
        let input = message(
            "ADT^A40",
            &[
                (1, "1"),
                (3, "1000000001^^^^NH"),
                (5, "TEST^TEST"),
                (8, "\"\""),
            ],
        );
        let out = run(&fake, &input).unwrap();

        assert!(fake.calls.lock().unwrap().is_empty());
        assert!(ihb_fields::is_explicit_null(&out, "PID-8"));
    }

    #[test]
    fn no_matching_row_clears_the_field() {
        // §8.4.
        let fake = Fake::with(vec![]);
        let out = run(&fake, &all_populated()).unwrap();

        assert_eq!(read(&out, "PID-8"), "");
        assert_eq!(read(&out, "PID-5.5"), "");
    }

    #[test]
    fn an_empty_to_code_clears_the_field() {
        // §8.4.
        let mut table = rows();
        table[0].insert("ToCode".to_string(), String::new());
        let fake = Fake::with(table);
        let out = run(&fake, &all_populated()).unwrap();

        assert_eq!(read(&out, "PID-8"), "");
        assert_eq!(
            read(&out, "PID-16.1"),
            "S",
            "the others are still translated"
        );
    }

    #[test]
    fn an_out_of_scope_trigger_passes_through_without_a_call() {
        // §8.1.
        let fake = Fake::failing();
        let input = message(
            "ADT^A04",
            &[
                (1, "1"),
                (3, "1000000001^^^^NH"),
                (5, "TEST^TEST"),
                (8, "1"),
            ],
        );
        let out = run(&fake, &input).unwrap();

        assert!(fake.calls.lock().unwrap().is_empty());
        assert_eq!(read(&out, "PID-8"), "1");
    }

    #[test]
    fn a_message_without_pid_is_returned_unchanged() {
        // §8.3.
        let fake = Fake::failing();
        let input = "MSH|^~\\&|349|349|100|100|20250624162400||ADT^A28|123456789|P|2.5|||NE|NE\r";
        let out = run(&fake, input).unwrap();

        assert!(fake.calls.lock().unwrap().is_empty());
        assert_eq!(out.to_er7(), ihb_validation::parse(input).unwrap().to_er7());
    }

    #[test]
    fn a_merge_trigger_with_a_nested_pid_is_translated() {
        // §8.3 — the case the Python's `.pid` shortcut got silently wrong.
        let fake = Fake::with(rows());
        let input = "MSH|^~\\&|349|349|100|100|20250624162400||ADT^A40^ADT_A39|123456789|P|2.5|||NE|NE\r\
                     PID|1||1000000001^^^^NH||TEST^TEST||20000101|1\r\
                     MRG|1000000002^^^^NH\r";
        let out = run(&fake, input).unwrap();

        assert_eq!(read(&out, "PID-8"), "M");
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_lookup_failure_abandons_the_message() {
        // §8.6 — never forward untranslated codes.
        let fake = Fake::failing();
        let error = run(&fake, &all_populated()).unwrap_err();

        assert!(matches!(error, TransformError::Rejected(_)));
        assert!(
            error.to_string().contains("Core reference lookup failed"),
            "{error}"
        );
    }

    #[test]
    fn the_error_does_not_carry_a_field_value() {
        // spec/index.md §0.8 — a failure names a class, never a value.
        let fake = Fake::failing();
        let error = run(&fake, &all_populated()).unwrap_err().to_string();
        assert!(!error.contains("1000000001"), "{error}");
        assert!(!error.contains("SomeReligion"), "{error}");
    }

    #[test]
    fn the_name_is_core_reference() {
        // §8.8.
        let fake = Fake::with(vec![]);
        let transformer = CoreReference::new(Wrds::new(&fake, String::new()));
        assert_eq!(Transformer::name(&transformer), "CoreReference");
    }
}
