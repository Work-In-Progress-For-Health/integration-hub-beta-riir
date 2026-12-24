//! Checking a message before it is sent.
//!
//! Implements `spec/ultra7-test-message-sender.md` `§11`. The flow profiles
//! run the validation the Hub's own servers run (`ihb-validation`), so an
//! error here is one the server would give; the other checks are the ones
//! upstream's Validation Inspector makes.
//!
//! No message text is quoted in a finding: it says which line and field, and
//! what is wrong with it (`§11.5`).

mod dates;
mod fhir;
mod hl7;
mod proms;
mod tree;

use ihb_validation::Flow;

use crate::model::{Endpoint, EndpointKind, Message, MessageFormat};
use crate::sender::url_host_port;

/// The WPAS event codes the `proms` profile knows (`§11.4.4`).
pub const WPAS_EVENT_CODES: [&str; 10] = proms::EVENT_CODES;

/// How much a finding matters (`§11.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Wrong enough that the message should not be sent as it is.
    Error,
    /// Unusual, or incomplete, and it may still be accepted.
    Warning,
}

/// What to check a message as (`§11.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Whatever the endpoint and the content say.
    Auto,
    /// The HL7 release that `MSH-12` declares.
    Standard,
    /// One Integration Hub flow's schema.
    Flow(Flow),
    /// RISP's own rules, and its result schemas.
    Risp,
    /// FHIR R4 or R4B, as JSON or XML.
    Fhir,
    /// The WPAS event request that becomes a PROMs Bundle.
    Proms,
}

impl Profile {
    /// Every profile, in the order the usage text lists them.
    pub const ALL: [Self; 11] = [
        Self::Auto,
        Self::Standard,
        Self::Flow(Flow::Phw),
        Self::Flow(Flow::Paris),
        Self::Flow(Flow::Chemo),
        Self::Flow(Flow::Pims),
        Self::Flow(Flow::Mosaiq),
        Self::Flow(Flow::Wds),
        Self::Risp,
        Self::Fhir,
        Self::Proms,
    ];

    /// The name used on the command line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Standard => "standard",
            Self::Flow(flow) => flow.as_str(),
            Self::Risp => "risp",
            Self::Fhir => "fhir",
            Self::Proms => "proms",
        }
    }

    /// The profile of that name.
    ///
    /// # Examples
    /// ```
    /// use ultra7::validate::Profile;
    /// assert_eq!(Profile::from_name("fhir"), Some(Profile::Fhir));
    /// assert_eq!(Profile::from_name("PHW"), None);
    /// ```
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|profile| profile.name() == name)
    }

    /// Whether a message of this format can be checked as this. JSON and XML
    /// may both carry an HL7 message, so only what is certain is refused.
    const fn suits(self, format: MessageFormat) -> bool {
        match self {
            Self::Auto | Self::Standard | Self::Flow(_) => true,
            Self::Risp => !matches!(format, MessageFormat::Xml),
            Self::Fhir => !matches!(format, MessageFormat::Hl7),
            Self::Proms => matches!(format, MessageFormat::Xml),
        }
    }
}

/// One thing found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// How much it matters.
    pub severity: Severity,
    /// A stable name for the check, such as `NHS-MOD11`.
    pub code: &'static str,
    /// Which field or element.
    pub path: String,
    /// What is wrong with it.
    pub message: String,
    /// The line of the message it is on, from 1, when it is on one.
    pub line: Option<usize>,
}

/// The findings, while they are being collected.
#[derive(Debug, Default)]
struct Issues(Vec<Issue>);

impl Issues {
    /// Record an error.
    fn error(
        &mut self,
        code: &'static str,
        path: impl Into<String>,
        line: Option<usize>,
        message: impl Into<String>,
    ) {
        self.push(Severity::Error, code, path, line, message);
    }

    /// Record a warning.
    fn warning(
        &mut self,
        code: &'static str,
        path: impl Into<String>,
        line: Option<usize>,
        message: impl Into<String>,
    ) {
        self.push(Severity::Warning, code, path, line, message);
    }

    /// Record either.
    fn push(
        &mut self,
        severity: Severity,
        code: &'static str,
        path: impl Into<String>,
        line: Option<usize>,
        message: impl Into<String>,
    ) {
        self.0.push(Issue {
            severity,
            code,
            path: path.into(),
            message: message.into(),
            line,
        });
    }
}

/// The outcome for one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// What it was checked as, after `auto` was resolved.
    pub profile: Profile,
    /// What it looks like: `HL7 ADT^A31`, `FHIR Bundle`, `JSON`.
    pub kind: String,
    /// What was found, in message order within each check.
    pub issues: Vec<Issue>,
}

impl Report {
    /// How many findings are errors.
    #[must_use]
    pub fn errors(&self) -> usize {
        self.count(Severity::Error)
    }

    /// How many findings are warnings.
    #[must_use]
    pub fn warnings(&self) -> usize {
        self.count(Severity::Warning)
    }

    /// Whether there are no errors. A message with only warnings is valid.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.errors() == 0
    }

    /// Findings of one severity.
    fn count(&self, severity: Severity) -> usize {
        self.issues
            .iter()
            .filter(|issue| issue.severity == severity)
            .count()
    }

    /// The report as printed (`§11.5`): a heading, then a line each.
    #[must_use]
    pub fn render(&self, name: &str) -> String {
        let verdict = match (self.errors(), self.warnings()) {
            (0, 0) => "valid".to_owned(),
            (0, warnings) => format!("valid, {warnings} warning(s)"),
            (errors, warnings) => format!("INVALID, {errors} error(s), {warnings} warning(s)"),
        };
        let mut lines = vec![format!(
            "{name}: {verdict} ({}, checked as {})",
            self.kind,
            self.profile.name()
        )];
        for issue in &self.issues {
            let severity = match issue.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            };
            let line = issue
                .line
                .map_or_else(String::new, |line| format!("line {line}, "));
            lines.push(format!(
                "  {severity} {} {line}{}: {}",
                issue.code, issue.path, issue.message
            ));
        }
        lines.join("\n")
    }
}

/// The profile an endpoint suggests (`§11.2.1`), from the ports and paths of
/// `local/docker-compose.yml`. `Auto` when it suggests none.
#[must_use]
pub fn profile_for(endpoint: &Endpoint) -> Profile {
    if endpoint.kind == EndpointKind::Mllp {
        return match endpoint.port {
            // The CAV PMS server validates with the PHW schemas.
            Some(2575 | 2585) => Profile::Flow(Flow::Phw),
            Some(2577) => Profile::Flow(Flow::Paris),
            Some(2578) => Profile::Flow(Flow::Chemo),
            Some(2579) => Profile::Flow(Flow::Pims),
            Some(2582) => Profile::Flow(Flow::Wds),
            Some(2583) => Profile::Flow(Flow::Mosaiq),
            _ => Profile::Auto,
        };
    }
    let url = endpoint.url.to_lowercase();
    let port = url_host_port(&url).1;
    if port == Some(8084) || url.contains("/proms") {
        Profile::Proms
    } else if port == Some(8085) || url.contains("/risp") {
        Profile::Risp
    } else if port == Some(8086) || url.contains("/fhir") || url.contains("$process-message") {
        Profile::Fhir
    } else {
        Profile::Auto
    }
}

/// The format a file is *meant* to be in, by its first character (`§11.1`).
///
/// Not [`detect_format`](crate::format::detect_format), which calls JSON that
/// does not parse HL7 so that it can still be sent. Here the parse failure is
/// the thing to report.
#[must_use]
pub fn intended_format(content: &str) -> MessageFormat {
    match content.trim_start().chars().next() {
        Some('{' | '[') => MessageFormat::Json,
        Some('<') => MessageFormat::Xml,
        _ => MessageFormat::Hl7,
    }
}

/// Check one message (`§11`).
///
/// `endpoint` matters only for `Auto`, and only when what it suggests suits
/// the message's format.
///
/// # Examples
/// ```
/// use ultra7::model::MessageFormat;
/// use ultra7::validate::{Profile, validate};
///
/// let report = validate("PID|1", MessageFormat::Hl7, Profile::Auto, None);
/// assert!(!report.is_valid());
/// assert_eq!(report.issues[0].code, "HL7-MSH-MISSING");
/// ```
#[must_use]
pub fn validate(
    content: &str,
    format: MessageFormat,
    profile: Profile,
    endpoint: Option<&Endpoint>,
) -> Report {
    let profile = match (profile, endpoint.map(profile_for)) {
        (Profile::Auto, Some(suggested)) if suggested.suits(format) => suggested,
        _ => profile,
    };
    let mut issues = Issues::default();
    let format_name = match format {
        MessageFormat::Hl7 => "HL7",
        MessageFormat::Json => "JSON",
        MessageFormat::Xml => "XML",
    };
    if content.trim().is_empty() {
        issues.error("EMPTY", "message", None, "there is nothing in the message");
        return report(profile, format_name, issues);
    }
    if !profile.suits(format) {
        issues.error(
            "PROFILE-FORMAT",
            "message",
            None,
            format!(
                "a {format_name} message cannot be checked as {}",
                profile.name()
            ),
        );
        return report(profile, format_name, issues);
    }
    let kind = match format {
        MessageFormat::Hl7 => hl7::check(content, profile, "", &mut issues),
        MessageFormat::Json => json(content, profile, &mut issues),
        MessageFormat::Xml => xml(content, profile, &mut issues),
    };
    report(profile, kind, issues)
}

/// Check some of a project's messages against its endpoint (`§11.1`).
#[must_use]
pub fn validate_messages<'a>(
    messages: &[&'a Message],
    profile: Profile,
    endpoint: &Endpoint,
) -> Vec<(&'a str, Report)> {
    messages
        .iter()
        .map(|message| {
            let report = validate(&message.content, message.format, profile, Some(endpoint));
            (message.name.as_str(), report)
        })
        .collect()
}

/// A finished report.
fn report(profile: Profile, kind: impl Into<String>, issues: Issues) -> Report {
    Report {
        profile,
        kind: kind.into(),
        issues: issues.0,
    }
}

/// Check an HL7 message carried inside a document, putting its findings on
/// the line that carries it.
fn inner_hl7(er7: &str, profile: Profile, path: &str, line: usize, issues: &mut Issues) -> String {
    let mut inner = Issues::default();
    let kind = hl7::check(er7, profile, path, &mut inner);
    for mut issue in inner.0 {
        issue.line = Some(line);
        issues.0.push(issue);
    }
    kind
}

/// JSON: RISP's envelope, FHIR, or anything (`§11.4`).
fn json(content: &str, profile: Profile, issues: &mut Issues) -> String {
    if let Err(error) = serde_json::from_str::<serde_json::Value>(content) {
        issues.error(
            "JSON-SYNTAX",
            format!("column {}", error.column()),
            Some(error.line()),
            "this is not valid JSON",
        );
        return "JSON".to_owned();
    }
    let Some(root) = tree::from_json(content) else {
        issues.error("JSON-SYNTAX", "$", None, "this JSON could not be read");
        return "JSON".to_owned();
    };
    let envelope = root
        .child("messageContent")
        .and_then(|found| Some((found.text.as_deref()?, found.line)))
        .filter(|(text, _)| !text.trim().is_empty());
    if profile != Profile::Fhir
        && let Some((er7, line)) = envelope
    {
        let inner = if profile == Profile::Auto {
            Profile::Risp
        } else {
            profile
        };
        let kind = inner_hl7(er7, inner, "$.messageContent ", line, issues);
        return format!("JSON with {kind}");
    }
    match profile {
        Profile::Risp | Profile::Standard | Profile::Flow(_) => {
            issues.error(
                "RISP-ENVELOPE",
                "$.messageContent",
                Some(root.line),
                "there must be a messageContent string holding the HL7 message",
            );
            "JSON".to_owned()
        }
        Profile::Fhir => fhir::check(&root, issues),
        _ if root.kind.as_deref().is_some_and(fhir::is_resource) => fhir::check(&root, issues),
        _ => "JSON".to_owned(),
    }
}

/// XML: FHIR, the WPAS event request, HL7 v2.xml, SOAP, or anything
/// (`§11.4`).
fn xml(content: &str, profile: Profile, issues: &mut Issues) -> String {
    let document = match roxmltree::Document::parse(content) {
        Ok(document) => document,
        Err(roxmltree::Error::DtdDetected) => {
            issues.error(
                "XML-UNSAFE",
                "document",
                None,
                "a document type declaration is refused, here and by the Hub",
            );
            return "XML".to_owned();
        }
        Err(error) => {
            let line = usize::try_from(error.pos().row).ok();
            issues.error(
                "XML-SYNTAX",
                "document",
                line,
                "this is not well-formed XML",
            );
            return "XML".to_owned();
        }
    };
    let root = document.root_element();
    let name = root.tag_name().name();
    let is_fhir = root.tag_name().namespace() == Some(fhir::NAMESPACE)
        || (fhir::is_resource(name)
            && root.tag_name().namespace().is_none()
            && root.children().any(|child| child.has_attribute("value")));
    match profile {
        Profile::Fhir => return fhir_xml(root, issues),
        Profile::Proms => return proms::check(&document, issues),
        _ => {}
    }
    if name == "Envelope" {
        return soap(&document, profile, issues);
    }
    if root.tag_name().namespace() == Some(hl7::XML_NAMESPACE) {
        return hl7_xml(&document, root, profile, issues);
    }
    if matches!(profile, Profile::Standard | Profile::Flow(_)) {
        no_hl7(issues);
        return format!("XML {name}");
    }
    if is_fhir {
        return fhir_xml(root, issues);
    }
    if name == "PromsEventRequest" {
        return proms::check(&document, issues);
    }
    format!("XML {name}")
}

/// A FHIR resource written as XML.
fn fhir_xml(root: roxmltree::Node<'_, '_>, issues: &mut Issues) -> String {
    let Some(tree) = tree::from_xml(root) else {
        issues.error(
            "XML-DEPTH",
            "document",
            None,
            "this XML is nested too deeply",
        );
        return "XML".to_owned();
    };
    if root.tag_name().namespace() != Some(fhir::NAMESPACE) {
        issues.warning(
            "FHIR-XML-NS",
            root.tag_name().name(),
            Some(tree.line),
            format!("the root should declare xmlns=\"{}\"", fhir::NAMESPACE),
        );
    }
    fhir::check(&tree, issues)
}

/// A SOAP envelope: there must be a `Body`, and an HL7 message in it is
/// checked, whether it is ER7 text or v2.xml.
fn soap(document: &roxmltree::Document<'_>, profile: Profile, issues: &mut Issues) -> String {
    let Some(body) = document
        .root_element()
        .children()
        .find(|child| child.is_element() && child.tag_name().name() == "Body")
    else {
        issues.error(
            "SOAP-BODY-MISSING",
            "Envelope/Body",
            Some(1),
            "the envelope has no Body",
        );
        return "SOAP".to_owned();
    };
    for node in body.descendants().filter(roxmltree::Node::is_element) {
        if node.tag_name().namespace() == Some(hl7::XML_NAMESPACE) {
            let kind = hl7_xml(document, node, profile, issues);
            return format!("SOAP with {kind}");
        }
        let text = node.text().unwrap_or_default().trim();
        if text.starts_with("MSH") {
            let path = format!("{} ", node.tag_name().name());
            let kind = inner_hl7(text, profile, &path, tree::line_of(node), issues);
            return format!("SOAP with {kind}");
        }
    }
    if matches!(profile, Profile::Standard | Profile::Flow(_)) {
        no_hl7(issues);
    }
    "SOAP".to_owned()
}

/// An HL7 message as v2.xml, which the LIMS server takes: converted as that
/// server converts it, then checked as ER7.
fn hl7_xml(
    document: &roxmltree::Document<'_>,
    node: roxmltree::Node<'_, '_>,
    profile: Profile,
    issues: &mut Issues,
) -> String {
    let line = tree::line_of(node);
    let text = document.input_text().get(node.range()).unwrap_or_default();
    match ihb_validation::xml_to_er7(text) {
        Ok(er7) => inner_hl7(&er7, profile, "", line, issues),
        Err(error) => {
            issues.error(
                "HL7-XML",
                node.tag_name().name(),
                Some(line),
                error.to_string(),
            );
            "HL7 v2.xml".to_owned()
        }
    }
}

/// An HL7 profile was asked for and the XML carries no HL7 message.
fn no_hl7(issues: &mut Issues) {
    issues.error(
        "HL7-NOT-FOUND",
        "document",
        None,
        "there is no HL7 message in this XML",
    );
}
