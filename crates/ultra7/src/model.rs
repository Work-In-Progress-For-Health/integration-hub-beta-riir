//! The project data model and its JSON file format.
//!
//! Implements `spec/ultra7-test-message-sender.md` `§3.1` and `§3.2`. The
//! field names and defaults are the Python's, so one project file opens in
//! both tools.

use serde::{Deserialize, Serialize};

/// The default `timestamp_format` of an iteration spec (`§3.2`).
pub const DEFAULT_TIMESTAMP_FORMAT: &str = "%Y%m%d%H%M%S";

/// What a message body is (`§5.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageFormat {
    /// HL7 v2.x ER7.
    Hl7,
    /// XML.
    Xml,
    /// JSON.
    Json,
}

/// The protocol of an endpoint (`§7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointKind {
    /// Plain TCP with MLLP framing.
    #[default]
    Mllp,
    /// HTTP POST of the raw body.
    Rest,
    /// HTTP POST of a SOAP 1.1 envelope.
    Soap,
}

/// How an iteration field changes per send (`§4.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IterationMode {
    /// Integer plus `step * index`.
    #[default]
    Increment,
    /// Cycle through `values`.
    List,
    /// The current time.
    Timestamp,
    /// A fresh valid synthetic NHS number (`§4.4`).
    #[serde(rename = "nhs_number")]
    NhsNumber,
}

/// How an MLLP endpoint carries a run's messages (`§7.2a`).
///
/// An unknown value in a project file reads as [`MllpMode::PerMessage`], as
/// the Python's loader does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MllpMode {
    /// One TCP connection per message.
    #[default]
    PerMessage,
    /// One persistent connection; each message waits for its ACK.
    Stream,
    /// One persistent connection; every frame is written, then every ACK read.
    Pipelined,
    /// Anything else in a file.
    #[serde(other)]
    Unknown,
}

impl MllpMode {
    /// The mode in force: [`MllpMode::Unknown`] is per-message.
    #[must_use]
    pub const fn effective(self) -> Self {
        match self {
            Self::Unknown => Self::PerMessage,
            other => other,
        }
    }
}

/// Serde default: `step` 1 (`§3.2`).
const fn one() -> i64 {
    1
}
/// Serde default: `%Y%m%d%H%M%S` (`§3.2`).
fn default_timestamp_format() -> String {
    DEFAULT_TIMESTAMP_FORMAT.to_owned()
}
/// Serde default: `enabled` true (`§3.2`).
const fn yes() -> bool {
    true
}
/// Serde default: 5 s timeout (`§3.2`).
const fn five() -> f64 {
    5.0
}
/// Serde default: repeat count 1.
const fn one_u32() -> u32 {
    1
}
/// Eight hex characters of a v4 UUID (`§3.2`). Short on purpose, to match
/// the Python's ids; it only needs to be unique within one project.
fn new_id() -> String {
    let mut id = uuid::Uuid::new_v4().simple().to_string();
    id.truncate(8);
    id
}

/// A character range of a message that changes on each repeat send (`§4.1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IterationSpec {
    /// First character offset, inclusive.
    pub start: usize,
    /// Last character offset, exclusive.
    pub end: usize,
    /// What to do to the range.
    #[serde(default)]
    pub mode: IterationMode,
    /// Increment mode: added per send.
    #[serde(default = "one")]
    pub step: i64,
    /// Increment mode: zero-pad to this width; 0 keeps the original width.
    #[serde(default)]
    pub pad_width: usize,
    /// List mode: values cycled in order.
    #[serde(default)]
    pub values: Vec<String>,
    /// Timestamp mode: `strftime` subset of `§4.3`.
    #[serde(default = "default_timestamp_format")]
    pub timestamp_format: String,
}

impl IterationSpec {
    /// A spec over `start..end` with every other field at its default.
    #[must_use]
    pub fn new(start: usize, end: usize, mode: IterationMode) -> Self {
        Self {
            start,
            end,
            mode,
            step: 1,
            pad_width: 0,
            values: Vec::new(),
            timestamp_format: default_timestamp_format(),
        }
    }
}

/// One test message (`§3.1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Eight hex characters; generated when absent.
    #[serde(default = "new_id")]
    pub id: String,
    /// Display name; also the export file stem (`§6.2`).
    pub name: String,
    /// Body format.
    pub format: MessageFormat,
    /// The body. Synthetic data only (`§1.2`).
    pub content: String,
    /// The primary changing field, if any; the first of `iterations`
    /// (`§3.1`, kept for files the older tool reads).
    #[serde(default)]
    pub iteration: Option<IterationSpec>,
    /// Every changing field (`§4.5`). Empty in an older file, in which case
    /// `iteration` alone applies; see [`Message::all_iterations`].
    #[serde(default)]
    pub iterations: Vec<IterationSpec>,
    /// Whether a batch send includes it.
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl Message {
    /// A new enabled message with a fresh id and no iteration field.
    #[must_use]
    pub fn new(name: &str, format: MessageFormat, content: &str) -> Self {
        Self {
            id: new_id(),
            name: name.to_owned(),
            format,
            content: content.to_owned(),
            iteration: None,
            iterations: Vec::new(),
            enabled: true,
        }
    }

    /// Every iteration spec: `iterations` when set, else the lone
    /// `iteration` (`§4.5`).
    #[must_use]
    pub fn all_iterations(&self) -> Vec<IterationSpec> {
        if self.iterations.is_empty() {
            self.iteration.iter().cloned().collect()
        } else {
            self.iterations.clone()
        }
    }

    /// Replace the specs, ordered by start, and keep `iteration` equal to the
    /// first (`§4.5`).
    pub fn set_iterations(&mut self, mut specs: Vec<IterationSpec>) {
        specs.sort_by_key(|s| s.start);
        self.iteration = specs.first().cloned();
        self.iterations = specs;
    }
}

/// The target being tested (`§3.2`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    /// Protocol.
    #[serde(default)]
    pub kind: EndpointKind,
    /// MLLP host.
    #[serde(default)]
    pub host: String,
    /// MLLP port.
    #[serde(default)]
    pub port: Option<u16>,
    /// REST or SOAP URL.
    #[serde(default)]
    pub url: String,
    /// Extra request headers (REST, SOAP).
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// `SOAPAction` header value.
    #[serde(default)]
    pub soap_action: String,
    /// Connect, read and write timeout in seconds. Zero, negative or
    /// non-finite values are replaced by 5 s at send time rather than
    /// rejected on load.
    #[serde(default = "five")]
    pub timeout_seconds: f64,
    /// MLLP delivery mode (`§7.2a`).
    #[serde(default)]
    pub mllp_mode: MllpMode,
}

impl Default for Endpoint {
    fn default() -> Self {
        Self {
            kind: EndpointKind::Mllp,
            host: String::new(),
            port: None,
            url: String::new(),
            headers: std::collections::BTreeMap::new(),
            soap_action: String::new(),
            timeout_seconds: 5.0,
            mllp_mode: MllpMode::PerMessage,
        }
    }
}

impl Endpoint {
    /// Whether the endpoint has the least a send needs (`§7.6`).
    ///
    /// MLLP: a non-blank host and a port of 1 or more. REST and SOAP: a URL
    /// whose scheme is `http` or `https` (any case) followed by something.
    /// The URL is not altered, so its case is kept.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        if self.kind == EndpointKind::Mllp {
            return !self.host.trim().is_empty() && self.port.is_some_and(|p| p >= 1);
        }
        self.url
            .trim()
            .split_once("://")
            .is_some_and(|(scheme, rest)| {
                (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                    && !rest.trim().is_empty()
            })
    }

    /// One line describing the target, for a header or a listing (`§7.6`).
    #[must_use]
    pub fn summary(&self) -> String {
        if !self.is_configured() {
            return "No endpoint configured".to_owned();
        }
        match self.kind {
            EndpointKind::Mllp => {
                let tag = match self.mllp_mode.effective() {
                    MllpMode::Stream => " (Stream)",
                    MllpMode::Pipelined => " (Pipelined)",
                    _ => "",
                };
                let port = self.port.map_or_else(String::new, |p| p.to_string());
                let host = if self.host.contains(':') && !self.host.starts_with('[') {
                    format!("[{}]", self.host)
                } else {
                    self.host.clone()
                };
                format!("MLLP{tag} · {host}:{port}")
            }
            EndpointKind::Rest => format!("REST · {}", self.url),
            EndpointKind::Soap => format!("SOAP · {}", self.url),
        }
    }
}

/// The local-stack presets (`§7.6`): label and endpoint. The two mock
/// receiver presets of the Python are not here, because the mock receivers
/// are not ported (`§2.2`).
#[must_use]
pub fn integration_hub_presets() -> Vec<(&'static str, Endpoint)> {
    let mllp = |port| Endpoint {
        host: "127.0.0.1".to_owned(),
        port: Some(port),
        ..Endpoint::default()
    };
    let rest = |url: &str| Endpoint {
        kind: EndpointKind::Rest,
        url: url.to_owned(),
        ..Endpoint::default()
    };
    vec![
        ("PHW → MPI (MLLP :2575)", mllp(2575)),
        ("CAV Paris → MPI (MLLP :2577)", mllp(2577)),
        ("ChemoCare → MPI (MLLP :2578)", mllp(2578)),
        ("PIMS → MPI (MLLP :2579)", mllp(2579)),
        ("Mosaiq → MPI (MLLP :2583)", mllp(2583)),
        (
            "RISP → WRRS (REST :8085)",
            rest("http://127.0.0.1:8085/hl7MessageReceiver"),
        ),
        (
            "WPAS → PROMS (REST :8084)",
            rest("http://127.0.0.1:8084/ingest"),
        ),
    ]
}

/// A named set of messages and an endpoint (`§3.1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    /// Project name; the file stem after `§3.3`.
    pub name: String,
    /// Where to send.
    #[serde(default)]
    pub endpoint: Endpoint,
    /// Messages, in send order.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// Batch repeat count (clamped to at least 1, `§8.1`).
    #[serde(default = "one_u32")]
    pub repeat_count: u32,
    /// Pause after each send (`§8.4`).
    #[serde(default)]
    pub delay_ms: u64,
}

impl Project {
    /// An empty project with defaults.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            endpoint: Endpoint::default(),
            messages: Vec::new(),
            repeat_count: 1,
            delay_ms: 0,
        }
    }
}
