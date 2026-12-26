//! Everything the dashboard reads from its environment.
//!
//! Implements `spec/02-configuration.md` §9.2 and `spec/15-dashboard.md`
//! §1.2.
//!
//! # Almost every field is optional, deliberately
//!
//! §9.2.1 and §15 §1.2: **the dashboard MUST start and serve every page
//! when no Azure configuration is present.** So there is exactly one
//! required setting here — none — and the presence of a value is what
//! selects a behaviour rather than what avoids a crash.
//!
//! The places that behaviour *is* refused are all cases where proceeding
//! would be worse than stopping:
//!
//! - A `HOST` that is not an address (§7.3a). Loopback instead is a
//!   dashboard nobody else can reach, whose log says it is listening.
//! - `COSMOS_DISABLE_SSL_VERIFY` with a non-local endpoint (§5.6.1). That
//!   combination disables certificate verification against a real service.
//! - A `DASHBOARD_FLOW_QUEUES` entry that cannot be right (§3.4.4). The flow
//!   would read Unknown with nothing to say why.
//! - A threshold that is not a number. A dashboard that read
//!   `QUEUE_CRITICAL_THRESHOLD=fifty` as its default of 50 would look
//!   right and be wrong.

use std::net::SocketAddr;

use ihb_config::{ConfigErrors, Reader, Secret};

use crate::azure::email::{AcsEndpoint, recipients};
use crate::flow_queues::FlowQueues;

/// `ALARM_BACKGROUND_EVAL_INTERVAL_SECONDS` (§5.9.2).
pub const DEFAULT_EVALUATION_SECONDS: u64 = 60;

/// The shortest interval accepted (§5.9.2), which is upstream's.
pub const MIN_EVALUATION_SECONDS: u64 = 30;

/// `QUEUE_WARNING_THRESHOLD` (§9.2).
pub const DEFAULT_QUEUE_WARNING: u64 = 10;

/// `QUEUE_CRITICAL_THRESHOLD` (§9.2).
pub const DEFAULT_QUEUE_CRITICAL: u64 = 50;

/// `DLQ_WARNING_THRESHOLD` (§9.2).
pub const DEFAULT_DLQ_WARNING: u64 = 1;

/// `COSMOS_DATABASE` (§9.2).
///
/// **`integration-hub`**, which is `dashboard/config.py`'s default and not
/// the `integration-hub-dashboard` an earlier draft of the specification
/// carried. The default decides which Cosmos database alarm configuration
/// is read from, so the wrong one would make every configured rule vanish
/// at cutover — silently, because an empty database is not an error. See
/// `spec/02-configuration.md` §9.2.2.
pub const DEFAULT_COSMOS_DATABASE: &str = "integration-hub";

/// `COSMOS_CONTAINER` (§9.2).
///
/// **`dashboard`** since upstream `78f2d23` (`spec/15-dashboard.md` §10.1.1):
/// the container holds everything the dashboard owns, not only alarms.
/// It was `alarms`.
pub const DEFAULT_COSMOS_CONTAINER: &str = "dashboard";

/// `CONTACT_RETENTION_DAYS` (`spec/15-dashboard.md` §10.3.4).
pub const DEFAULT_CONTACT_RETENTION_DAYS: u32 = 90;

/// How long `/api/status` is cached by default, in seconds (§2.2.1).
pub const DEFAULT_API_CACHE_TTL: u64 = 30;

/// How the dashboard authenticates to Azure (§4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AzureAuth {
    /// A service principal: all three of tenant, client and secret.
    ServicePrincipal {
        /// `AZURE_TENANT_ID`.
        tenant_id: String,
        /// `AZURE_CLIENT_ID`.
        client_id: String,
        /// `AZURE_CLIENT_SECRET`.
        client_secret: Secret,
    },
    /// The ambient credential — a managed identity in Azure, whatever the
    /// developer is signed in as locally.
    ///
    /// `AZURE_CLIENT_ID` MAY still be set, selecting a user-assigned
    /// identity.
    Ambient {
        /// `AZURE_CLIENT_ID`, when one was given.
        client_id: Option<String>,
    },
}

impl AzureAuth {
    /// Which mode this is, for a log line. Never the secret itself.
    #[must_use]
    pub const fn describe(&self) -> &'static str {
        match self {
            Self::ServicePrincipal { .. } => "service principal",
            Self::Ambient { .. } => "ambient credential",
        }
    }
}

/// How alarm configuration and state are persisted (§5.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CosmosMode {
    /// `COSMOS_ENDPOINT` is blank: reads return empty, writes are no-ops.
    ///
    /// The mode §1.2 is about. Alarm pages render; nothing is stored.
    Disabled,
    /// `COSMOS_KEY` is set: key authentication, and the database and
    /// container are created if absent.
    Key {
        /// `COSMOS_ENDPOINT`.
        endpoint: String,
        /// `COSMOS_KEY`.
        key: Secret,
    },
    /// `COSMOS_ENDPOINT` without a key: AAD RBAC. The database and
    /// container MUST already exist — the dashboard's identity is not
    /// expected to hold control-plane rights.
    Rbac {
        /// `COSMOS_ENDPOINT`.
        endpoint: String,
    },
}

impl CosmosMode {
    /// The endpoint, when there is one.
    #[must_use]
    pub fn endpoint(&self) -> Option<&str> {
        match self {
            Self::Disabled => None,
            Self::Key { endpoint, .. } | Self::Rbac { endpoint } => Some(endpoint),
        }
    }

    /// Whether anything is persisted at all.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    /// Which mode this is, for a log line.
    #[must_use]
    pub const fn describe(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Key { .. } => "key",
            Self::Rbac { .. } => "AAD RBAC",
        }
    }
}

/// The flow-health thresholds of §3.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    /// `QUEUE_WARNING_THRESHOLD`.
    pub queue_warning: u64,
    /// `QUEUE_CRITICAL_THRESHOLD`.
    pub queue_critical: u64,
    /// `DLQ_WARNING_THRESHOLD`.
    pub dlq_warning: u64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            queue_warning: DEFAULT_QUEUE_WARNING,
            queue_critical: DEFAULT_QUEUE_CRITICAL,
            dlq_warning: DEFAULT_DLQ_WARNING,
        }
    }
}

/// Where the Azure data comes from (§4).
///
/// Every field is optional. An absent one disables its panel, which renders
/// as unavailable rather than as zero (§2.2.2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AzureTargets {
    /// `AZURE_SUBSCRIPTION_ID`.
    pub subscription_id: Option<String>,
    /// `AZURE_RESOURCE_GROUP`.
    pub resource_group: Option<String>,
    /// `AZURE_CONTAINER_APPS_RESOURCE_GROUP`, or [`Self::resource_group`]: the
    /// container apps need not be beside the Service Bus.
    pub container_apps_resource_group: Option<String>,
    /// `AZURE_SERVICE_BUS_NAMESPACE`.
    pub service_bus_namespace: Option<String>,
    /// `AZURE_LOG_ANALYTICS_WORKSPACE_ID`.
    pub log_analytics_workspace_id: Option<String>,
    /// `AZURE_APP_INSIGHTS_RESOURCE_ID`, which narrows every query that
    /// honours it to one resource (§4.3.3).
    pub app_insights_resource_id: Option<String>,
}

impl AzureTargets {
    /// Whether Log Analytics can be queried at all.
    ///
    /// The gate §4.2 and §4.5 turn into empty results rather than errors.
    #[must_use]
    pub const fn has_log_analytics(&self) -> bool {
        self.log_analytics_workspace_id.is_some()
    }

    /// Whether the Service Bus management API can be reached.
    #[must_use]
    pub const fn has_service_bus(&self) -> bool {
        self.subscription_id.is_some()
            && self.resource_group.is_some()
            && self.service_bus_namespace.is_some()
    }
}

/// Whether an alarm can send e-mail (§5.8.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertEmail {
    /// `ALERT_EMAIL_ENABLED` is false.
    Off,
    /// It is true, and these are missing or unusable.
    Incomplete(Vec<&'static str>),
    /// Everything needed is here.
    On(MailSettings),
}

impl AlertEmail {
    /// Which of the three this is, for a log line and the page.
    #[must_use]
    pub const fn describe(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Incomplete(_) => "incomplete",
            Self::On(_) => "on",
        }
    }

    /// The variables to set, when it is incomplete.
    #[must_use]
    pub fn missing(&self) -> &[&'static str] {
        match self {
            Self::Incomplete(names) => names,
            Self::Off | Self::On(_) => &[],
        }
    }

    /// Read the `ALERT_EMAIL_*` and `ACS_*` variables.
    fn read(reader: &mut Reader) -> Self {
        let enabled = reader.bool_or("ALERT_EMAIL_ENABLED", false);
        let max_retries = reader.integer_or("ALERT_EMAIL_MAX_RETRIES", 3);
        let seconds = reader.parse_or(
            "ALERT_EMAIL_RETRY_BACKOFF_SECONDS",
            "a number of seconds",
            2.0,
        );
        let backoff = std::time::Duration::try_from_secs_f64(seconds).unwrap_or_else(|_| {
            reader.invalid(
                "ALERT_EMAIL_RETRY_BACKOFF_SECONDS",
                "a number of seconds from 0",
                seconds.to_string(),
            );
            std::time::Duration::ZERO
        });
        let key_vault = reader
            .optional_string("AZURE_KEY_VAULT_URL")
            .map(|url| KeyVault {
                url: url.trim_end_matches('/').to_string(),
                secret_name: reader
                    .string_or("ACS_EMAIL_SECRET_NAME", "acs-email-connection-string"),
                keep: std::time::Duration::from_secs(
                    reader.integer_or("ACS_SECRET_CACHE_TTL", 3600),
                ),
            });
        let connection_string = ihb_config::optional_secret(reader, "ACS_CONNECTION_STRING");
        let to = reader.string_or("ALERT_EMAIL_TO", "");
        let from = reader.string_or("ALERT_EMAIL_FROM", "");

        if !enabled {
            return Self::Off;
        }

        let mut missing = Vec::new();
        if recipients(&to).is_empty() {
            missing.push("ALERT_EMAIL_TO");
        }
        if from.trim().is_empty() {
            missing.push("ALERT_EMAIL_FROM");
        }
        // The vault's is not known until it is read. This one is.
        let usable = connection_string
            .as_ref()
            .is_some_and(|text| AcsEndpoint::parse(text.expose()).is_ok());
        if key_vault.is_none() && !usable {
            missing.push("AZURE_KEY_VAULT_URL or a usable ACS_CONNECTION_STRING");
        }
        if !missing.is_empty() {
            return Self::Incomplete(missing);
        }

        Self::On(MailSettings {
            to,
            from,
            max_retries,
            backoff,
            key_vault,
            connection_string,
        })
    }
}

/// What sending an alarm e-mail needs (§5.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailSettings {
    /// `ALERT_EMAIL_TO`, as written.
    pub to: String,
    /// `ALERT_EMAIL_FROM`.
    pub from: String,
    /// `ALERT_EMAIL_MAX_RETRIES`.
    pub max_retries: u32,
    /// `ALERT_EMAIL_RETRY_BACKOFF_SECONDS`.
    pub backoff: std::time::Duration,
    /// Where the connection string is kept, when it is in a vault (§5.8.7).
    pub key_vault: Option<KeyVault>,
    /// `ACS_CONNECTION_STRING`.
    pub connection_string: Option<Secret>,
}

/// The vault holding the ACS connection string (§5.8.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyVault {
    /// `AZURE_KEY_VAULT_URL`, with no trailing slash.
    pub url: String,
    /// `ACS_EMAIL_SECRET_NAME`.
    pub secret_name: String,
    /// `ACS_SECRET_CACHE_TTL`.
    pub keep: std::time::Duration,
}

/// Everything the dashboard was configured with.
///
/// # Examples
///
/// The empty environment, which §1.2 makes the important one:
///
/// ```
/// use dashboard::config::{Config, CosmosMode};
///
/// let config = Config::from_pairs::<[(&str, &str); 0], _, _>([])
///     .expect("no Azure configuration is a valid configuration");
///
/// assert_eq!(config.cosmos, CosmosMode::Disabled);
/// assert!(!config.azure.has_log_analytics());
/// assert_eq!(config.thresholds.queue_critical, 50);
/// ```
///
/// A service principal is all three parts or none:
///
/// ```
/// use dashboard::config::{AzureAuth, Config};
///
/// let config = Config::from_pairs([
///     ("AZURE_TENANT_ID", "t"),
///     ("AZURE_CLIENT_ID", "c"),
///     ("AZURE_CLIENT_SECRET", "s"),
/// ])
/// .unwrap();
/// assert_eq!(config.auth.describe(), "service principal");
///
/// // Two of the three falls back to the ambient credential, carrying the
/// // client id -- which is what a user-assigned managed identity looks
/// // like, so it is not an error.
/// let partial = Config::from_pairs([("AZURE_CLIENT_ID", "c")]).unwrap();
/// assert_eq!(partial.auth.describe(), "ambient credential");
/// ```
#[derive(Debug, Clone)]
pub struct Config {
    /// Where the HTTP listener binds.
    pub listen: SocketAddr,
    /// How to authenticate to Azure (§4.1).
    pub auth: AzureAuth,
    /// What to query (§4).
    pub azure: AzureTargets,
    /// How alarms are persisted (§5.6).
    pub cosmos: CosmosMode,
    /// `COSMOS_DATABASE`.
    pub cosmos_database: String,
    /// `COSMOS_CONTAINER`.
    pub cosmos_container: String,
    /// `COSMOS_DISABLE_SSL_VERIFY` (§5.6.1).
    pub cosmos_disable_ssl_verify: bool,
    /// §3.2's thresholds.
    pub thresholds: Thresholds,
    /// `DASHBOARD_FLOWS`, `DASHBOARD_FLOW_QUEUES` and
    /// `DASHBOARD_FLOW_CONTAINERS` — which flows are shown, and which queues,
    /// subscriptions and containers are whose (§3.4 to §3.6).
    pub flow_queues: FlowQueues,
    /// Whether an alarm can send e-mail (§5.8.5).
    pub alert_email: AlertEmail,
    /// How often the alarms are evaluated in the background, or `None` when
    /// `ALARM_BACKGROUND_EVAL_ENABLED` is false (§5.9.2).
    pub evaluation_interval: Option<std::time::Duration>,
    /// `API_CACHE_TTL` — how long `/api/status` is cached (§2.2.1).
    pub api_cache_ttl: std::time::Duration,
    /// `DEFAULT_LANGUAGE` (§6).
    pub default_language: String,
    /// `CONTACT_RETENTION_DAYS` — how long a soft-deleted contact is kept
    /// before it is purged (§10.3.4).
    pub contact_retention_days: u32,
    /// `FLASK_SECRET_KEY`, kept under its Python name so a deployment's
    /// existing secret keeps working (§9.2).
    ///
    /// **Nothing is signed with it yet** (`spec/15-dashboard.md` §7.3): this
    /// port has no session. When it has one, `None` must mean "generate
    /// one", never a default. The Python's default is the literal
    /// `dev-secret-key-change-in-production`, which is in a public
    /// repository.
    pub session_key: Option<Secret>,
    /// Whether message content is redacted before display (§1.3).
    ///
    /// On by default. The Python has no such option because it does no
    /// redaction at all.
    pub redact: bool,
}

impl Config {
    /// How often to evaluate the alarms in the background, or `None` when
    /// there is no reason to: it is off, there is nowhere for rules to be, or
    /// there is nothing to measure them with (§5.9.2).
    #[must_use]
    pub fn background_evaluation(&self) -> Option<std::time::Duration> {
        self.evaluation_interval
            .filter(|_| self.cosmos.is_enabled() && self.azure.has_log_analytics())
    }

    /// Read from the process environment.
    ///
    /// # Errors
    ///
    /// Every problem found, together — but see this module's documentation:
    /// missing Azure configuration is not a problem.
    pub fn from_env() -> Result<Self, ConfigErrors> {
        let mut reader = Reader::from_env();
        let config = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(config)
    }

    /// Read from explicit pairs, for tests and examples.
    ///
    /// # Errors
    ///
    /// As [`Config::from_env`].
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, ConfigErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut reader = Reader::from_pairs(pairs);
        let config = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(config)
    }

    /// Read from a reader the caller owns.
    ///
    /// # Errors
    ///
    /// The two refusals this module's documentation names.
    pub fn read(reader: &mut Reader) -> Result<Self, ConfigErrors> {
        // The port of the Python's image (`spec/18-deployment.md` §2.8.1).
        let port = reader.integer_or("PORT", 8080_u16);
        let listen = ihb_config::socket_address(reader, "HOST", "127.0.0.1", port);

        let tenant_id = reader.optional_string("AZURE_TENANT_ID");
        let client_id = reader.optional_string("AZURE_CLIENT_ID");
        let client_secret = ihb_config::optional_secret(reader, "AZURE_CLIENT_SECRET");

        // §4.1 — "a service principal when configured, otherwise the
        // ambient credential". All three, or fall back: two of the three is
        // not an error, because `AZURE_CLIENT_ID` alone is exactly what a
        // user-assigned managed identity looks like.
        let auth = match (tenant_id, client_id, client_secret) {
            (Some(tenant_id), Some(client_id), Some(client_secret)) => {
                AzureAuth::ServicePrincipal {
                    tenant_id,
                    client_id,
                    client_secret,
                }
            }
            (_, client_id, _) => AzureAuth::Ambient { client_id },
        };

        let endpoint = reader.optional_string("COSMOS_ENDPOINT");
        let key = ihb_config::optional_secret(reader, "COSMOS_KEY");

        // §5.6's three rows, in order.
        let cosmos = match (endpoint, key) {
            (None, _) => CosmosMode::Disabled,
            (Some(endpoint), Some(key)) => CosmosMode::Key { endpoint, key },
            (Some(endpoint), None) => CosmosMode::Rbac { endpoint },
        };

        let cosmos_disable_ssl_verify = reader.lenient_bool_or("COSMOS_DISABLE_SSL_VERIFY", false);

        // §5.6.1 — "MAY be true **only** for the local emulator's
        // self-signed certificate". Anywhere else it silently accepts any
        // certificate for a service holding alarm configuration.
        if cosmos_disable_ssl_verify {
            match cosmos.endpoint() {
                // The endpoint is not shown: a connection string pasted here
                // has the account key in it (`spec/02-configuration.md` §1.11).
                Some(endpoint) if !is_local(endpoint) => {
                    reader.conflict(
                        "COSMOS_DISABLE_SSL_VERIFY is set with a non-local COSMOS_ENDPOINT; \
                         certificate verification may only be disabled for the local \
                         emulator (spec/15-dashboard.md §5.6.1)",
                    );
                }
                // No endpoint at all: nothing is reached, so nothing is
                // exposed. Not worth refusing a start over.
                _ => {}
            }
        }

        let flow_queues = flow_queues(reader);

        let evaluation_seconds = reader.integer_or(
            "ALARM_BACKGROUND_EVAL_INTERVAL_SECONDS",
            DEFAULT_EVALUATION_SECONDS,
        );
        if evaluation_seconds < MIN_EVALUATION_SECONDS {
            reader.invalid(
                "ALARM_BACKGROUND_EVAL_INTERVAL_SECONDS",
                format!("a whole number from {MIN_EVALUATION_SECONDS}"),
                evaluation_seconds.to_string(),
            );
        }
        let evaluation_interval = reader
            .bool_or("ALARM_BACKGROUND_EVAL_ENABLED", true)
            .then(|| std::time::Duration::from_secs(evaluation_seconds));

        let resource_group = reader.optional_string("AZURE_RESOURCE_GROUP");

        let config = Self {
            listen,
            auth,
            azure: AzureTargets {
                subscription_id: reader.optional_string("AZURE_SUBSCRIPTION_ID"),
                container_apps_resource_group: reader
                    .optional_string("AZURE_CONTAINER_APPS_RESOURCE_GROUP")
                    .or_else(|| resource_group.clone()),
                resource_group,
                service_bus_namespace: reader.optional_string("AZURE_SERVICE_BUS_NAMESPACE"),
                log_analytics_workspace_id: reader
                    .optional_string("AZURE_LOG_ANALYTICS_WORKSPACE_ID"),
                app_insights_resource_id: reader.optional_string("AZURE_APP_INSIGHTS_RESOURCE_ID"),
            },
            cosmos,
            cosmos_database: reader.string_or("COSMOS_DATABASE", DEFAULT_COSMOS_DATABASE),
            cosmos_container: reader.string_or("COSMOS_CONTAINER", DEFAULT_COSMOS_CONTAINER),
            cosmos_disable_ssl_verify,
            thresholds: Thresholds {
                queue_warning: reader.integer_or("QUEUE_WARNING_THRESHOLD", DEFAULT_QUEUE_WARNING),
                queue_critical: reader
                    .integer_or("QUEUE_CRITICAL_THRESHOLD", DEFAULT_QUEUE_CRITICAL),
                dlq_warning: reader.integer_or("DLQ_WARNING_THRESHOLD", DEFAULT_DLQ_WARNING),
            },
            flow_queues,
            alert_email: AlertEmail::read(reader),
            evaluation_interval,
            api_cache_ttl: std::time::Duration::from_secs(
                reader.integer_or("API_CACHE_TTL", DEFAULT_API_CACHE_TTL),
            ),
            default_language: reader.string_or("DEFAULT_LANGUAGE", "en"),
            contact_retention_days: reader
                .integer_or("CONTACT_RETENTION_DAYS", DEFAULT_CONTACT_RETENTION_DAYS),
            session_key: ihb_config::optional_secret(reader, "FLASK_SECRET_KEY"),
            // §1.3 — on by default, and the deviation from the Python is
            // that the Python has no setting because it never redacts.
            redact: reader.lenient_bool_or("DASHBOARD_REDACT_MESSAGES", true),
        };

        Ok(config)
    }
}

/// Whether an endpoint is the local Cosmos emulator (§5.6.1).
///
/// Host-based rather than a substring search: `https://cosmos.localhost.
/// example.com` contains "localhost" and is not local.
fn is_local(endpoint: &str) -> bool {
    let without_scheme = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);

    if authority.contains('@') {
        return false;
    }

    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, rest)) = after_open.split_once(']') else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with(':') {
            return false;
        }
        ipv6
    } else {
        match authority.split_once(':') {
            None => authority,
            Some((_, rest)) if rest.contains(':') => authority,
            Some((host, _)) => host,
        }
    };

    matches!(
        host,
        "localhost" | "127.0.0.1" | "::1" | "cosmos" | "cosmos-emulator"
    )
}

/// Which flows are shown, and which queues, subscriptions and containers are
/// whose (§3.4 to §3.6).
///
/// An entry that cannot be right is reported, as `HOST` is, and `finish`
/// refuses to start (§3.4.4, §3.5.3, §3.6.2).
fn flow_queues(reader: &mut Reader) -> FlowQueues {
    let queues = FlowQueues::parse(reader.list("DASHBOARD_FLOW_QUEUES")).unwrap_or_else(|error| {
        reader.invalid(
            "DASHBOARD_FLOW_QUEUES",
            "a list of WORKFLOW_ID.pre=QUEUE, WORKFLOW_ID.post=QUEUE and \
             WORKFLOW_ID.sub=TOPIC/SUBSCRIPTION",
            error,
        );
        FlowQueues::default()
    });
    queues
        .with_containers(reader.list("DASHBOARD_FLOW_CONTAINERS"))
        .unwrap_or_else(|error| {
            reader.invalid(
                "DASHBOARD_FLOW_CONTAINERS",
                "a list of WORKFLOW_ID=CONTAINER_APP",
                error,
            );
            FlowQueues::default()
        })
        .showing(reader.list("DASHBOARD_FLOWS"))
        .unwrap_or_else(|error| {
            reader.invalid(
                "DASHBOARD_FLOWS",
                "a list of the WORKFLOW_ID of each flow this environment runs",
                error,
            );
            FlowQueues::default()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&str, &str)]) -> Result<Config, ConfigErrors> {
        Config::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        )
    }

    #[test]
    fn the_empty_environment_is_a_valid_configuration() {
        // spec/15-dashboard.md §1.2 and spec/02-configuration.md §9.2.1 —
        // the first test written and the last one allowed to fail. A
        // dashboard that will not start without Azure cannot be developed
        // on a laptop or tested in CI.
        let config = with(&[]).expect("no configuration is a configuration");

        assert_eq!(config.cosmos, CosmosMode::Disabled);
        assert_eq!(config.auth, AzureAuth::Ambient { client_id: None });
        assert!(!config.azure.has_log_analytics());
        assert!(!config.azure.has_service_bus());
        assert_eq!(config.thresholds, Thresholds::default());
        assert!(config.redact, "redaction is on unless turned off");
    }

    #[test]
    fn a_service_principal_needs_all_three_parts() {
        // §4.1.
        let full = with(&[
            ("AZURE_TENANT_ID", "t"),
            ("AZURE_CLIENT_ID", "c"),
            ("AZURE_CLIENT_SECRET", "s"),
        ])
        .unwrap();
        assert!(matches!(full.auth, AzureAuth::ServicePrincipal { .. }));
    }

    #[test]
    fn a_client_id_alone_is_a_user_assigned_identity_not_an_error() {
        // Two of three is NOT a startup failure here, unlike
        // `spec/12-message-store.md` §5.4's SQL credentials. The difference
        // is real: `AZURE_CLIENT_ID` on its own is exactly how a
        // user-assigned managed identity is selected, so refusing it would
        // refuse a correct deployment.
        let config = with(&[("AZURE_CLIENT_ID", "abc-123")]).unwrap();

        assert_eq!(
            config.auth,
            AzureAuth::Ambient {
                client_id: Some("abc-123".to_string()),
            }
        );
    }

    #[test]
    fn every_row_of_the_cosmos_table() {
        // §5.6.
        assert_eq!(with(&[]).unwrap().cosmos, CosmosMode::Disabled);

        let key = with(&[
            ("COSMOS_ENDPOINT", "https://x.documents.azure.com"),
            ("COSMOS_KEY", "abc"),
        ])
        .unwrap();
        assert!(matches!(key.cosmos, CosmosMode::Key { .. }));
        assert_eq!(key.cosmos.describe(), "key");

        let rbac = with(&[("COSMOS_ENDPOINT", "https://x.documents.azure.com")]).unwrap();
        assert!(matches!(rbac.cosmos, CosmosMode::Rbac { .. }));
        assert_eq!(rbac.cosmos.describe(), "AAD RBAC");
    }

    #[test]
    fn the_cosmos_database_default_is_the_pythons() {
        // spec/02-configuration.md §9.2.2. An earlier draft of the table
        // said `integration-hub-dashboard`; `dashboard/config.py` says
        // `integration-hub`. Reading the wrong database would find no
        // alarm rules and report no error, because an empty database is
        // not a failure — every configured rule would simply be gone.
        let config = with(&[]).unwrap();

        assert_eq!(config.cosmos_database, "integration-hub");
        // §10.1.1 — renamed from `alarms` upstream (78f2d23). Reading the
        // old name against a renamed container is a 404 on every request.
        assert_eq!(config.cosmos_container, "dashboard");
    }

    #[test]
    fn a_flow_queue_entry_that_cannot_be_right_is_refused() {
        // `spec/15-dashboard.md` §3.4.4.
        let error = Config::from_pairs([("DASHBOARD_FLOW_QUEUES", "phw.pre=q")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("DASHBOARD_FLOW_QUEUES"), "{error}");
        assert!(error.contains("phw.pre=q"), "{error}");

        let config = Config::from_pairs([(
            "DASHBOARD_FLOW_QUEUES",
            "phw-to-mpi.pre=hub-phw, phw-to-mpi.post=hub-mpi",
        )])
        .unwrap();
        assert_eq!(config.flow_queues.names(), ["hub-mpi", "hub-phw"]);
    }

    #[test]
    fn the_container_apps_may_be_in_a_resource_group_of_their_own() {
        // `spec/15-dashboard.md` §3.5.4.
        let group = |pairs: &[(&str, &str)]| {
            Config::from_pairs(pairs.iter().copied())
                .unwrap()
                .azure
                .container_apps_resource_group
        };
        let main = ("AZURE_RESOURCE_GROUP", "rg");
        let apps = "AZURE_CONTAINER_APPS_RESOURCE_GROUP";
        assert_eq!(
            group(&[main, (apps, "rg-apps")]).as_deref(),
            Some("rg-apps")
        );
        assert_eq!(group(&[main, (apps, " ")]).as_deref(), Some("rg"));
        assert_eq!(group(&[main]).as_deref(), Some("rg"));
    }

    #[test]
    fn a_flow_container_entry_that_cannot_be_right_is_refused() {
        // `spec/15-dashboard.md` §3.5.3.
        let error = Config::from_pairs([("DASHBOARD_FLOW_CONTAINERS", "phw=an-app")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("DASHBOARD_FLOW_CONTAINERS"), "{error}");
        assert!(error.contains("phw=an-app"), "{error}");

        let config = Config::from_pairs([
            ("DASHBOARD_FLOW_QUEUES", "phw-to-mpi.pre=hub-phw"),
            (
                "DASHBOARD_FLOW_CONTAINERS",
                "phw-to-mpi=an-app, pims-to-mpi=another",
            ),
        ])
        .unwrap();
        assert_eq!(
            config.flow_queues.names(),
            ["hub-phw"],
            "and keeps the queues"
        );
        assert_eq!(config.flow_queues.containers_of("pims-to-mpi"), ["another"]);
    }

    #[test]
    fn alarm_e_mail_is_off_complete_or_says_what_is_missing() {
        // `spec/15-dashboard.md` §5.8.5.
        const ACS: &str = "endpoint=https://x.example.invalid;accesskey=c2VjcmV0";
        let read = |pairs: &[(&str, &str)]| {
            Config::from_pairs(pairs.iter().copied())
                .unwrap()
                .alert_email
        };
        let to = ("ALERT_EMAIL_TO", "to@example.invalid");
        let from = ("ALERT_EMAIL_FROM", "from@example.invalid");
        let on = ("ALERT_EMAIL_ENABLED", "true");

        assert_eq!(read(&[to, from]), AlertEmail::Off);
        assert_eq!(read(&[on]).missing().len(), 3);
        assert_eq!(
            read(&[on, from, ("ACS_CONNECTION_STRING", ACS)]).missing(),
            ["ALERT_EMAIL_TO"]
        );
        assert_eq!(
            read(&[on, to, from, ("ACS_CONNECTION_STRING", "nonsense")])
                .missing()
                .len(),
            1
        );
        for connection in [
            ("ACS_CONNECTION_STRING", ACS),
            ("AZURE_KEY_VAULT_URL", "https://v.example.invalid/"),
        ] {
            let complete = read(&[on, to, from, connection]);
            assert_eq!(complete.describe(), "on", "{complete:?}");
            assert!(!format!("{complete:?}").contains("c2VjcmV0"));
        }
    }

    #[test]
    fn the_background_evaluation_runs_only_with_rules_and_something_to_measure() {
        // `spec/15-dashboard.md` §5.9.2.
        let rules = ("COSMOS_ENDPOINT", "https://c.example.invalid");
        let logs = ("AZURE_LOG_ANALYTICS_WORKSPACE_ID", "w");
        let every = |pairs: &[(&str, &str)]| {
            Config::from_pairs(pairs.iter().copied())
                .unwrap()
                .background_evaluation()
                .map(|interval| interval.as_secs())
        };

        assert_eq!(every(&[rules, logs]), Some(60));
        assert_eq!(every(&[rules]), None);
        assert_eq!(every(&[logs]), None);
        assert_eq!(
            every(&[rules, logs, ("ALARM_BACKGROUND_EVAL_ENABLED", "false")]),
            None
        );

        for bad in [
            ("ALARM_BACKGROUND_EVAL_INTERVAL_SECONDS", "29"),
            ("ALARM_BACKGROUND_EVAL_ENABLED", "maybe"),
            ("ALERT_EMAIL_RETRY_BACKOFF_SECONDS", "-1"),
            ("ALERT_EMAIL_MAX_RETRIES", "many"),
        ] {
            let error = Config::from_pairs([bad]).unwrap_err().to_string();
            assert!(error.contains(bad.0), "{error}");
        }
    }

    #[test]
    fn a_host_that_is_not_an_address_is_refused() {
        // spec/15-dashboard.md §7.3a.
        let errors = with(&[("HOST", "0.0.0.O")]).unwrap_err();
        assert!(errors.to_string().contains("HOST"), "{errors}");

        for (host, listen) in [
            ("0.0.0.0", "0.0.0.0:8080"),
            ("localhost", "127.0.0.1:8080"),
            ("  ", "127.0.0.1:8080"),
        ] {
            assert_eq!(
                with(&[("HOST", host)]).unwrap().listen.to_string(),
                listen,
                "{host:?}"
            );
        }
    }

    #[test]
    fn an_absent_session_key_is_absent_rather_than_a_default() {
        // §9.2.3 — the Python's default is a literal in a public
        // repository. `None` must never come to mean "use a known string".
        let config = with(&[]).unwrap();

        assert!(config.session_key.is_none());
    }

    #[test]
    fn the_cache_ttl_is_configurable_and_defaults_to_thirty_seconds() {
        // §2.2.1 and §9.2's `API_CACHE_TTL`.
        assert_eq!(with(&[]).unwrap().api_cache_ttl.as_secs(), 30);

        // §10.3.4 -- the retention of a soft-deleted contact.
        assert_eq!(with(&[]).unwrap().contact_retention_days, 90);
        assert_eq!(
            with(&[("CONTACT_RETENTION_DAYS", "7")])
                .unwrap()
                .contact_retention_days,
            7
        );
        assert_eq!(
            with(&[("API_CACHE_TTL", "5")])
                .unwrap()
                .api_cache_ttl
                .as_secs(),
            5
        );
    }

    #[test]
    fn a_key_without_an_endpoint_is_still_disabled() {
        // §5.6's first row is keyed on the endpoint alone. A stray
        // `COSMOS_KEY` in an environment file does not switch persistence
        // on against nothing.
        let config = with(&[("COSMOS_KEY", "abc")]).unwrap();

        assert_eq!(config.cosmos, CosmosMode::Disabled);
    }

    #[test]
    fn disabling_certificate_verification_against_a_real_endpoint_is_refused() {
        // §5.6.1 — THE refusal in this file. It is the one setting that can
        // silently make a real connection insecure.
        let errors = with(&[
            ("COSMOS_ENDPOINT", "https://prod.documents.azure.com"),
            ("COSMOS_DISABLE_SSL_VERIFY", "true"),
        ])
        .unwrap_err();

        assert!(
            errors.to_string().contains("COSMOS_DISABLE_SSL_VERIFY"),
            "{errors}"
        );
        assert!(errors.to_string().contains("§5.6.1"), "{errors}");
    }

    #[test]
    fn disabling_it_against_the_local_emulator_is_allowed() {
        // §5.6.1's actual purpose.
        for endpoint in [
            "https://localhost:8081",
            "https://127.0.0.1:8081/",
            "https://[::1]:8081/",
            "https://[::1]/",
            "https://cosmos:8081",
            "https://cosmos-emulator:8081",
        ] {
            let config = with(&[
                ("COSMOS_ENDPOINT", endpoint),
                ("COSMOS_DISABLE_SSL_VERIFY", "true"),
            ])
            .unwrap_or_else(|error| panic!("{endpoint}: {error}"));

            assert!(config.cosmos_disable_ssl_verify);
        }
    }

    #[test]
    fn a_hostname_that_merely_contains_localhost_is_not_local() {
        // The reason `is_local` looks at the host rather than doing a
        // substring search. `cosmos.localhost.example.com` resolves on the
        // public internet, and userinfo (`localhost:secret@...`) targets the
        // host after `@`.
        for endpoint in [
            "https://cosmos.localhost.example.com",
            "https://localhost.attacker.example",
            "https://not-localhost",
            "https://localhost:secret@evil.example.com/",
            "https://localhost@evil.example.com/",
        ] {
            let errors = with(&[
                ("COSMOS_ENDPOINT", endpoint),
                ("COSMOS_DISABLE_SSL_VERIFY", "true"),
            ])
            .unwrap_err();

            assert!(
                errors.to_string().contains("COSMOS_DISABLE_SSL_VERIFY"),
                "{endpoint} was treated as local: {errors}"
            );
        }
    }

    #[test]
    fn disabling_it_with_no_endpoint_at_all_is_allowed() {
        // Nothing is reached, so nothing is exposed. Refusing a start here
        // would break §1.2 for a variable that does nothing.
        let config = with(&[("COSMOS_DISABLE_SSL_VERIFY", "true")]).unwrap();

        assert_eq!(config.cosmos, CosmosMode::Disabled);
    }

    #[test]
    fn the_thresholds_are_read_and_defaulted() {
        // §3.2 and §9.2.
        let config = with(&[
            ("QUEUE_WARNING_THRESHOLD", "5"),
            ("QUEUE_CRITICAL_THRESHOLD", "25"),
            ("DLQ_WARNING_THRESHOLD", "3"),
        ])
        .unwrap();

        assert_eq!(
            config.thresholds,
            Thresholds {
                queue_warning: 5,
                queue_critical: 25,
                dlq_warning: 3,
            }
        );
    }

    #[test]
    fn a_threshold_that_is_not_a_number_is_a_startup_failure() {
        // Not a silent default. A dashboard reading `fifty` as 50 would
        // look right and be wrong, and the number decides whether an
        // operator is paged.
        let errors = with(&[("QUEUE_CRITICAL_THRESHOLD", "fifty")]).unwrap_err();

        assert!(
            errors.to_string().contains("QUEUE_CRITICAL_THRESHOLD"),
            "{errors}"
        );
    }

    #[test]
    fn no_secret_ever_renders() {
        // `spec/04-observability.md` §2 and §9.2. Two secrets here, and
        // neither may reach a log line.
        let config = with(&[
            ("AZURE_TENANT_ID", "t"),
            ("AZURE_CLIENT_ID", "c"),
            ("AZURE_CLIENT_SECRET", "principal-secret-9f3c"),
            ("COSMOS_ENDPOINT", "https://x.documents.azure.com"),
            ("COSMOS_KEY", "cosmos-key-8b2a"),
            ("FLASK_SECRET_KEY", "session-key-77"),
        ])
        .unwrap();

        let rendered = format!("{config:?}");
        for secret in ["principal-secret-9f3c", "cosmos-key-8b2a", "session-key-77"] {
            assert!(!rendered.contains(secret), "{secret} leaked: {rendered}");
        }
        assert!(
            rendered.contains("documents.azure.com"),
            "an endpoint is not a secret"
        );
    }

    #[test]
    fn redaction_can_be_turned_off_deliberately() {
        // §1.3 — "unless the deployment explicitly disables redaction".
        let config = with(&[("DASHBOARD_REDACT_MESSAGES", "false")]).unwrap();

        assert!(!config.redact);
    }

    #[test]
    fn log_analytics_needs_only_its_workspace() {
        // §4 — each integration is gated on its own settings, so a
        // dashboard with a workspace and no subscription still shows
        // exceptions.
        let config = with(&[("AZURE_LOG_ANALYTICS_WORKSPACE_ID", "w")]).unwrap();

        assert!(config.azure.has_log_analytics());
        assert!(!config.azure.has_service_bus());
    }

    #[test]
    fn service_bus_needs_all_three_of_its_settings() {
        // Two of the three cannot form an ARM resource id, so the panel is
        // unavailable rather than half-configured.
        let partial = with(&[
            ("AZURE_SUBSCRIPTION_ID", "s"),
            ("AZURE_RESOURCE_GROUP", "g"),
        ])
        .unwrap();
        assert!(!partial.azure.has_service_bus());

        let full = with(&[
            ("AZURE_SUBSCRIPTION_ID", "s"),
            ("AZURE_RESOURCE_GROUP", "g"),
            ("AZURE_SERVICE_BUS_NAMESPACE", "n"),
        ])
        .unwrap();
        assert!(full.azure.has_service_bus());
    }
}
