//! The environment.
//!
//! Implements `spec/10-senders.md` §7.6. Upstream: `db_sender/app_config.py`.

use std::net::SocketAddr;

use ihb_config::{ConfigErrors, Reader, Secret, yes_or_no};

/// What the service does with a message (`§7.6`, `§7.8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcedureType {
    /// `dbo.prQueueMessage(@Message, @IsPriority)`: the whole message goes
    /// to the procedure. The default.
    QueueMessage,
    /// `dbo.prQueueIdUpdate`: identifiers are read from an `A31` or `A40`
    /// and passed as six parameters (`§7.8`).
    QueueIdUpdate,
    /// `dbo.spUpdateIdentifier` (WCRS): the old identifier, its authority and
    /// the surviving identifier are read from an `A40` and passed as three
    /// strings (`§7.9`).
    UpdateIdentifier,
    /// `dbo.spProcessIdUpdate` (TRRR): the body is the JSON request
    /// `lims-trrr-mapper` published, and its fields choose the three or four
    /// parameters (`§7.10`).
    Trrr,
}

impl ProcedureType {
    /// The database this type writes to unless `DB_NAME` says otherwise.
    #[must_use]
    pub const fn default_database(self) -> &'static str {
        match self {
            Self::Trrr => "Clinical_Results",
            _ => "DRS",
        }
    }

    /// `(WORKFLOW_ID, MICROSERVICE_ID, PEER_SERVICE)` when `DB_PROCEDURE_TYPE`
    /// is `trrr`, as upstream's `db_sender_trrr`; the WRRS names otherwise.
    #[must_use]
    pub const fn identity_defaults(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Trrr => ("lims-to-trrr", "db_sender_trrr", "TRRR"),
            _ => ("risp-to-wrrs", "wrrs_stmsg_dbsender", "WRRS"),
        }
    }

    /// The default procedure for this type.
    #[must_use]
    pub const fn default_procedure(self) -> &'static str {
        match self {
            Self::QueueMessage => "dbo.prQueueMessage",
            Self::QueueIdUpdate => "dbo.prQueueIdUpdate",
            Self::UpdateIdentifier => "dbo.spUpdateIdentifier",
            Self::Trrr => "dbo.spProcessIdUpdate",
        }
    }

    /// The value of `DB_PROCEDURE_TYPE`, also used as a metric attribute.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueueMessage => "queue_message",
            Self::QueueIdUpdate => "queue_id_update",
            Self::UpdateIdentifier => "update_identifier",
            Self::Trrr => "trrr",
        }
    }
}

/// How the service authenticates to SQL Server (`§7.6`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbAuth {
    /// `DB_USERNAME` and `DB_PASSWORD`, or the `sa` / `MSSQL_SA_PASSWORD`
    /// pair the local SQL image uses.
    Password {
        /// The login.
        username: String,
        /// The password; never printed (`spec/12-message-store.md` §5.7).
        password: Secret,
    },
    /// Neither set: an AAD token. Not yet implemented, so
    /// [`AppConfig::from_pairs`] refuses it (`§7.6`).
    ManagedIdentity {
        /// `MANAGED_IDENTITY_CLIENT_ID`.
        client_id: Option<String>,
    },
}

/// The database half of the configuration.
#[derive(Debug, Clone)]
pub struct DbConfig {
    /// `DB_SERVER`, default `localhost`. A host name or IP, without the port.
    pub server: String,
    /// `DB_PORT`, default 1433. Separate from [`Self::server`] because the
    /// upstream `DB_*` contract is, and TDS takes them separately.
    pub port: u16,
    /// `DB_NAME`, default `DRS`.
    pub database: String,
    /// `DB_STORED_PROCEDURE`, default `dbo.prQueueMessage`, validated by
    /// [`validate_procedure`] because it is spliced into `EXEC` text.
    pub stored_procedure: String,
    /// The login.
    pub auth: DbAuth,
    /// `DB_ENCRYPT`, default `true`. `Yes` makes TLS mandatory: a server
    /// that will not encrypt is a connection failure, not a plaintext
    /// connection (`spec/10-senders.md` §7.6, `spec/12-message-store.md` §5.8).
    pub encrypt: bool,
    /// `DB_TRUST_SERVER_CERTIFICATE`, default `false`. Strictly `Yes`/`No`.
    pub trust_server_certificate: bool,
    /// `DB_CONNECTION_TIMEOUT`, in seconds, default 30. Bounds TCP connect
    /// plus login.
    pub connection_timeout_secs: u64,
    /// `DB_COMMAND_TIMEOUT`, in seconds, default 60. Bounds one procedure
    /// call; an expiry is classed transient (`spec/10-senders.md` §7.3).
    pub command_timeout_secs: u64,
}

/// Everything the service reads from the environment.
///
/// # Examples
///
/// ```
/// use db_sender::AppConfig;
///
/// let config = AppConfig::from_pairs([
///     ("INGRESS_TOPIC_NAME", "t"),
///     ("INGRESS_SUBSCRIPTION_NAME", "s"),
///     ("DB_USERNAME", "sa"),
///     ("DB_PASSWORD", "pw"),
///     ("DB_ENCRYPT", "No"),
/// ])?;
/// assert_eq!(config.db.database, "DRS");
/// assert_eq!(config.db.stored_procedure, "dbo.prQueueMessage");
/// assert_eq!(config.max_batch_size, 10);
/// # Ok::<(), ihb_config::ConfigErrors>(())
/// ```
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// `SERVICE_BUS_CONNECTION_STRING`.
    pub connection_string: Option<Secret>,
    /// `SERVICE_BUS_NAMESPACE`.
    pub namespace: Option<String>,
    /// `INGRESS_TOPIC_NAME`. Required.
    pub ingress_topic: String,
    /// `INGRESS_SUBSCRIPTION_NAME`. Required.
    pub ingress_subscription: String,
    /// `INGRESS_SESSION_ID`. `None` means a plain (non-session) subscription
    /// receiver, which needs no lock renewal.
    pub ingress_session_id: Option<String>,
    /// The database.
    pub db: DbConfig,
    /// `DB_PROCEDURE_TYPE`, default `queue_message`.
    pub procedure_type: ProcedureType,
    /// `SOURCE_SYSTEM`, default `328`: the assigning authority an `A31` is
    /// taken to come from when neither the message's `SourceSystem` property
    /// nor `MSH-3.1` says (`§7.8`).
    pub source_system: String,
    /// `WORKFLOW_ID`.
    pub workflow_id: String,
    /// `MICROSERVICE_ID`.
    pub microservice_id: String,
    /// `HEALTH_BOARD`.
    pub health_board: String,
    /// `PEER_SERVICE`.
    pub peer_service: String,
    /// Where the health check binds.
    pub health_check: SocketAddr,
    /// `DEFAULT_IS_PRIORITY` is non-zero. Passed as the procedure's
    /// `@IsPriority`; zero and unset both mean `false`.
    pub default_is_priority: bool,
    /// `MAX_BATCH_SIZE`, in messages, default 10: how many are received per
    /// round. A transient failure abandons the rest of the batch, so a larger
    /// batch means more redelivery after one.
    pub max_batch_size: u32,
    /// `HL7_LOG_REDACTION_ENABLED`, default `true`: whether audit events
    /// redact the MSH text (`spec/04-observability.md` §2).
    pub redaction_enabled: bool,
}

/// Whether `name` may be spliced into `EXEC` (`§7.6`).
///
/// One to three `.`-separated parts of `[A-Za-z0-9_@#$]`. The name comes
/// from the environment, not from a message, but it is concatenated into SQL
/// (a procedure name cannot be a parameter), so a stray `;` is refused at
/// startup rather than trusted. Bracket-quoted names are unsupported: the
/// Python's ODBC `{CALL ..}` escape accepted them, and nothing deployed uses one.
///
/// # Errors
///
/// A message naming the problem, never echoing more than the name.
///
/// # Examples
///
/// ```
/// use db_sender::config::validate_procedure;
///
/// assert!(validate_procedure("dbo.prQueueMessage").is_ok());
/// assert!(validate_procedure("prQueueMessage").is_ok());
/// assert!(validate_procedure("dbo.p; DROP TABLE x").is_err());
/// assert!(validate_procedure("a.b.c.d").is_err());
/// assert!(validate_procedure("").is_err());
/// ```
pub fn validate_procedure(name: &str) -> Result<(), String> {
    let parts: Vec<&str> = name.split('.').collect();
    let part_ok = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '#' | '$'))
    };
    if (1..=3).contains(&parts.len()) && parts.iter().all(|p| part_ok(p)) {
        Ok(())
    } else {
        Err(format!(
            "DB_STORED_PROCEDURE '{name}' must be one to three dot-separated identifiers \
             of letters, digits and _@#$"
        ))
    }
}

impl AppConfig {
    /// Read from the process environment. `default` is the procedure when
    /// `DB_PROCEDURE_TYPE` is absent, which differs by binary (`§7.10.0`).
    ///
    /// # Errors
    ///
    /// Every problem found, together (`spec/02-configuration.md` §1.4).
    pub fn from_env(default: ProcedureType) -> Result<Self, ConfigErrors> {
        Self::read(Reader::from_env(), default)
    }

    /// Read from explicit pairs, for tests and examples, as the `db-sender`
    /// binary would.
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
        Self::read(Reader::from_pairs(pairs), ProcedureType::QueueMessage)
    }

    /// The shared body of the constructors.
    fn read(mut reader: Reader, default: ProcedureType) -> Result<Self, ConfigErrors> {
        let ingress_topic = reader.required_string("INGRESS_TOPIC_NAME");
        let ingress_subscription = reader.required_string("INGRESS_SUBSCRIPTION_NAME");

        let procedure_type = read_procedure_type(&mut reader, default);
        let stored_procedure =
            reader.string_or("DB_STORED_PROCEDURE", procedure_type.default_procedure());
        if let Err(reason) = validate_procedure(&stored_procedure) {
            reader.conflict(reason);
        }

        // The Python falls back to MSSQL_SA_PASSWORD, with user `sa`, so the
        // local SQL image's own variable works unchanged.
        let sa_password = ihb_config::optional_secret(&mut reader, "MSSQL_SA_PASSWORD");
        let username = reader
            .optional_string("DB_USERNAME")
            .or_else(|| sa_password.as_ref().map(|_| "sa".to_string()));
        let password = ihb_config::optional_secret(&mut reader, "DB_PASSWORD").or(sa_password);
        let auth = match (username, password) {
            (Some(username), Some(password)) => DbAuth::Password { username, password },
            (None, None) => {
                // Upstream used `Authentication=ActiveDirectoryMsi`; this is
                // the same thing through the identity endpoint
                // (`spec/12-message-store.md` §5.4.1).
                DbAuth::ManagedIdentity {
                    client_id: reader.optional_string("MANAGED_IDENTITY_CLIENT_ID"),
                }
            }
            // Upstream silently fell back to managed identity here, which
            // looks like a network failure when a variable name is typed
            // wrongly; `ihb-sql` makes it a startup failure and so does this.
            _ => {
                reader.conflict("DB_USERNAME and DB_PASSWORD must be set together");
                DbAuth::ManagedIdentity { client_id: None }
            }
        };

        let encrypt = yes_or_no(&mut reader, "DB_ENCRYPT", true);
        // The Python adds `DB_PORT`, or 1433, to whatever this is.
        let server = reader.string_or("DB_SERVER", "localhost");
        let (server, port) =
            ihb_sql::config::server_address(&mut reader, ("DB_SERVER", &server), "DB_PORT", true);
        let db = DbConfig {
            server,
            port,
            database: reader.string_or("DB_NAME", procedure_type.default_database()),
            stored_procedure,
            auth,
            encrypt,
            trust_server_certificate: yes_or_no(&mut reader, "DB_TRUST_SERVER_CERTIFICATE", false),
            connection_timeout_secs: reader
                .optional_positive_integer("DB_CONNECTION_TIMEOUT")
                .unwrap_or(30),
            command_timeout_secs: reader
                .optional_positive_integer("DB_COMMAND_TIMEOUT")
                .unwrap_or(60),
        };

        let identity = procedure_type.identity_defaults();
        let health_port: Option<u16> = reader.optional_positive_integer("HEALTH_CHECK_PORT");
        let health_check = ihb_config::socket_address(
            &mut reader,
            "HEALTH_CHECK_HOST",
            ihb_health::DEFAULT_HOST,
            health_port.unwrap_or(ihb_health::DEFAULT_PORT),
        );
        // `or 0` upstream: zero and unset both mean the default.
        let priority: u32 = reader.integer_or("DEFAULT_IS_PRIORITY", 0);

        let config = Self {
            connection_string: ihb_config::optional_secret(
                &mut reader,
                "SERVICE_BUS_CONNECTION_STRING",
            ),
            namespace: reader.optional_string("SERVICE_BUS_NAMESPACE"),
            ingress_topic,
            ingress_subscription,
            ingress_session_id: reader.optional_string("INGRESS_SESSION_ID"),
            db,
            procedure_type,
            source_system: reader.string_or("SOURCE_SYSTEM", "328"),
            workflow_id: reader.string_or("WORKFLOW_ID", identity.0),
            microservice_id: reader.string_or("MICROSERVICE_ID", identity.1),
            health_board: reader.string_or("HEALTH_BOARD", "SHARED"),
            peer_service: reader.string_or("PEER_SERVICE", identity.2),
            health_check,
            default_is_priority: priority != 0,
            // Fails at startup on garbage rather than falling back, as
            // `spec/02-configuration.md` §5.1 does for the transformers.
            // Zero counts as garbage (`spec/10-senders.md` §2.3.1).
            max_batch_size: reader
                .optional_positive_integer("MAX_BATCH_SIZE")
                .unwrap_or(10),
            redaction_enabled: reader.lenient_bool_or("HL7_LOG_REDACTION_ENABLED", true),
        };

        reader.finish_with(config)
    }
}

/// `DB_PROCEDURE_TYPE`, case-insensitive; absent or blank is `default`.
///
/// Upstream treats **anything** that is not a known type as
/// `queue_message`, so a typo silently runs the wrong procedure with the
/// wrong parameters and fails at the first message. Here it is a startup
/// failure (`spec/10-senders.md` §7.8).
fn read_procedure_type(reader: &mut Reader, default: ProcedureType) -> ProcedureType {
    let Some(raw) = reader.raw("DB_PROCEDURE_TYPE").map(str::to_string) else {
        return default;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => default,
        "queue_message" => ProcedureType::QueueMessage,
        "queue_id_update" => ProcedureType::QueueIdUpdate,
        "update_identifier" => ProcedureType::UpdateIdentifier,
        "trrr" => ProcedureType::Trrr,
        _ => {
            reader.invalid(
                "DB_PROCEDURE_TYPE",
                "queue_message, queue_id_update, update_identifier or trrr",
                raw,
            );
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> Vec<(&'static str, &'static str)> {
        vec![
            ("INGRESS_TOPIC_NAME", "test-topic"),
            ("INGRESS_SUBSCRIPTION_NAME", "test-sub"),
            ("SERVICE_BUS_CONNECTION_STRING", "Endpoint=sb://localhost;"),
            ("DB_SERVER", "sqledge"),
            ("DB_PORT", "1433"),
            ("DB_NAME", "DRS"),
            ("DB_STORED_PROCEDURE", "dbo.prQueueMessage"),
            ("DB_USERNAME", "sa"),
            ("DB_PASSWORD", "Password123!"),
            ("DB_ENCRYPT", "No"),
        ]
    }

    fn with(extra: &[(&'static str, &'static str)]) -> Result<AppConfig, ConfigErrors> {
        let mut pairs = valid();
        pairs.extend_from_slice(extra);
        AppConfig::from_pairs(pairs)
    }

    #[test]
    fn the_broker_batch_limit_must_fit_u32() {
        // spec/02 §5.1, spec/17 §2.4a.
        let size = |value| with(&[("MAX_BATCH_SIZE", value)]);
        assert_eq!(size("4294967295").unwrap().max_batch_size, u32::MAX);
        assert!(
            size("4294967296")
                .unwrap_err()
                .to_string()
                .contains("MAX_BATCH_SIZE")
        );
    }

    #[test]
    fn a_batch_size_of_zero_is_refused_at_startup() {
        // `spec/10-senders.md` §2.3.1.
        for bad in ["0", "-1", "ten"] {
            let error = with(&[("MAX_BATCH_SIZE", bad)]).unwrap_err();
            assert!(error.to_string().contains("MAX_BATCH_SIZE"), "{error}");
        }

        assert_eq!(with(&[]).unwrap().max_batch_size, 10);
        assert_eq!(with(&[("MAX_BATCH_SIZE", " ")]).unwrap().max_batch_size, 10);
        assert_eq!(with(&[("MAX_BATCH_SIZE", "7")]).unwrap().max_batch_size, 7);
    }

    #[test]
    fn the_procedure_type_picks_the_default_procedure() {
        // spec/10-senders.md §7.8 (upstream test_app_config).
        let message = with(&[]).unwrap();
        assert_eq!(message.procedure_type, ProcedureType::QueueMessage);
        assert_eq!(message.db.stored_procedure, "dbo.prQueueMessage");
        assert_eq!(message.source_system, "328");

        // `valid()` names a procedure explicitly, which would win; leave it out.
        let mut pairs: Vec<_> = valid()
            .into_iter()
            .filter(|(name, _)| *name != "DB_STORED_PROCEDURE")
            .collect();
        pairs.extend([
            ("DB_PROCEDURE_TYPE", " Queue_Id_Update "),
            ("SOURCE_SYSTEM", "349"),
        ]);
        let update = AppConfig::from_pairs(pairs).unwrap();
        assert_eq!(update.procedure_type, ProcedureType::QueueIdUpdate);
        assert_eq!(update.db.stored_procedure, "dbo.prQueueIdUpdate");
        assert_eq!(update.source_system, "349");

        // An explicit procedure still wins.
        let named = with(&[
            ("DB_PROCEDURE_TYPE", "queue_id_update"),
            ("DB_STORED_PROCEDURE", "dbo.other"),
        ])
        .unwrap();
        assert_eq!(named.db.stored_procedure, "dbo.other");
    }

    #[test]
    fn update_identifier_defaults_to_the_wcrs_procedure() {
        let mut pairs: Vec<_> = valid()
            .into_iter()
            .filter(|(name, _)| *name != "DB_STORED_PROCEDURE")
            .collect();
        pairs.push(("DB_PROCEDURE_TYPE", " Update_Identifier "));
        let config = AppConfig::from_pairs(pairs).unwrap();
        assert_eq!(config.procedure_type, ProcedureType::UpdateIdentifier);
        assert_eq!(config.db.stored_procedure, "dbo.spUpdateIdentifier");
    }

    #[test]
    fn the_trrr_binary_needs_no_setting_the_python_does_not_have() {
        // `spec/10-senders.md` §7.10.0: the variables a deployed
        // `db_sender_trrr` must have, and no `DB_PROCEDURE_TYPE`.
        let read = |extra: &[(&str, &str)]| {
            let mut pairs = vec![
                ("SERVICE_BUS_NAMESPACE", "example"),
                ("INGRESS_TOPIC_NAME", "mapped"),
                ("INGRESS_SUBSCRIPTION_NAME", "abmu"),
                ("DB_SERVER", "sql"),
            ];
            pairs.extend_from_slice(extra);
            AppConfig::read(Reader::from_pairs(pairs), ProcedureType::Trrr)
        };
        for config in [read(&[]), read(&[("DB_PROCEDURE_TYPE", " ")])] {
            let config = config.unwrap();
            assert_eq!(config.procedure_type, ProcedureType::Trrr);
            assert_eq!(config.db.stored_procedure, "dbo.spProcessIdUpdate");
            assert_eq!(config.db.database, "Clinical_Results");
            assert_eq!(config.microservice_id, "db_sender_trrr");
        }
        // What is set still decides.
        let set = read(&[("DB_PROCEDURE_TYPE", "queue_message")]).unwrap();
        assert_eq!(set.procedure_type, ProcedureType::QueueMessage);
    }

    #[test]
    fn trrr_takes_its_own_defaults_and_needs_no_mapping_type() {
        let base = |extra: &[(&'static str, &'static str)]| {
            let mut pairs: Vec<_> = valid()
                .into_iter()
                .filter(|(name, _)| !matches!(*name, "DB_STORED_PROCEDURE" | "DB_NAME"))
                .collect();
            pairs.push(("DB_PROCEDURE_TYPE", "trrr"));
            pairs.extend_from_slice(extra);
            AppConfig::from_pairs(pairs)
        };

        // `#467`: one procedure for both request types, and the request type
        // comes from the body, so a leftover `TRRR_MAPPING_TYPE` is ignored.
        for extra in [&[][..], &[("TRRR_MAPPING_TYPE", "MERGE")][..]] {
            let config = base(extra).unwrap();
            assert_eq!(config.procedure_type, ProcedureType::Trrr);
            assert_eq!(config.db.stored_procedure, "dbo.spProcessIdUpdate");
            assert_eq!(config.db.database, "Clinical_Results");
            assert_eq!(config.workflow_id, "lims-to-trrr");
            assert_eq!(config.microservice_id, "db_sender_trrr");
            assert_eq!(config.peer_service, "TRRR");
        }

        let named = base(&[("MICROSERVICE_ID", "mine"), ("DB_NAME", "Other")]).unwrap();
        assert_eq!(
            (named.microservice_id.as_str(), named.db.database.as_str()),
            ("mine", "Other")
        );
    }

    #[test]
    fn an_unknown_procedure_type_is_a_startup_failure_not_the_default() {
        let error = with(&[("DB_PROCEDURE_TYPE", "queue_id_updat")]).unwrap_err();
        assert!(error.to_string().contains("DB_PROCEDURE_TYPE"), "{error}");
        assert_eq!(
            with(&[("DB_PROCEDURE_TYPE", "  ")]).unwrap().procedure_type,
            ProcedureType::QueueMessage
        );
    }

    #[test]
    fn the_server_is_named_as_odbc_names_one() {
        // `spec/12-message-store.md` §5.11. An instance is allowed, because
        // the Python always names a port with it.
        for (server, host) in [
            ("tcp:x.example,1433", "x.example"),
            ("TES06\\TRRR", "TES06"),
        ] {
            let config = with(&[("DB_SERVER", server)]).unwrap();
            assert_eq!((config.db.server.as_str(), config.db.port), (host, 1433));
        }
        let error = with(&[("DB_SERVER", "x,1434")]).unwrap_err().to_string();
        assert!(error.contains("different ports"), "{error}");
    }

    #[test]
    fn a_complete_environment_reads() {
        // §7.7 (upstream test_read_env_config_success).
        let config = with(&[]).unwrap();
        assert_eq!(config.ingress_topic, "test-topic");
        assert_eq!(config.db.server, "sqledge");
        assert_eq!(config.db.port, 1433);
        assert_eq!(config.db.stored_procedure, "dbo.prQueueMessage");
        assert!(!config.default_is_priority);
        assert_eq!(config.max_batch_size, 10);
        assert_eq!(config.workflow_id, "risp-to-wrrs");
        assert_eq!(config.microservice_id, "wrrs_stmsg_dbsender");
    }

    #[test]
    fn defaults() {
        // §7.6 (test_read_env_config_defaults), with the password and
        // encryption the Rust build additionally needs.
        let config = AppConfig::from_pairs([
            ("INGRESS_TOPIC_NAME", "t"),
            ("INGRESS_SUBSCRIPTION_NAME", "s"),
            ("DB_USERNAME", "u"),
            ("DB_PASSWORD", "p"),
            ("DB_ENCRYPT", "No"),
        ])
        .unwrap();
        assert_eq!(config.db.server, "localhost");
        assert_eq!(config.db.port, 1433);
        assert_eq!(config.db.database, "DRS");
        assert!(!config.db.trust_server_certificate);
        assert_eq!(config.db.connection_timeout_secs, 30);
        assert_eq!(config.db.command_timeout_secs, 60);
        assert_eq!(config.health_board, "SHARED");
        assert_eq!(config.peer_service, "WRRS");
    }

    #[test]
    fn mssql_sa_password_is_the_fallback() {
        // §7.6 (test_read_env_config_mssql_sa_password_fallback).
        let config = AppConfig::from_pairs([
            ("INGRESS_TOPIC_NAME", "t"),
            ("INGRESS_SUBSCRIPTION_NAME", "s"),
            ("DB_ENCRYPT", "No"),
            ("MSSQL_SA_PASSWORD", "SaPassword123!"),
        ])
        .unwrap();
        assert_eq!(
            config.db.auth,
            DbAuth::Password {
                username: "sa".into(),
                password: Secret::new("SaPassword123!")
            }
        );
    }

    #[test]
    fn missing_required_names_the_variable() {
        // test_read_env_config_missing_required.
        let errors = AppConfig::from_pairs(Vec::<(String, String)>::new()).unwrap_err();
        assert!(
            errors.to_string().contains("INGRESS_TOPIC_NAME"),
            "{errors}"
        );
        assert!(
            errors.to_string().contains("INGRESS_SUBSCRIPTION_NAME"),
            "{errors}"
        );
    }

    #[test]
    fn an_invalid_integer_names_the_variable() {
        // test_read_env_config_invalid_int.
        let errors = with(&[("DB_PORT", "invalid-port")]).unwrap_err();
        assert!(errors.to_string().contains("DB_PORT"), "{errors}");
    }

    #[test]
    fn encryption_defaults_on_and_trust_defaults_off() {
        // §7.6 and `spec/12` §5.8: TLS is the default and is honoured.
        let mut pairs = valid();
        pairs.retain(|(k, _)| *k != "DB_ENCRYPT");
        let config = AppConfig::from_pairs(pairs).unwrap();
        assert!(config.db.encrypt);
        assert!(!config.db.trust_server_certificate);
    }

    #[test]
    fn no_credentials_selects_managed_identity() {
        let config = AppConfig::from_pairs([
            ("INGRESS_TOPIC_NAME", "t"),
            ("INGRESS_SUBSCRIPTION_NAME", "s"),
            ("MANAGED_IDENTITY_CLIENT_ID", "abc-123"),
        ])
        .unwrap();
        assert!(
            matches!(config.db.auth, DbAuth::ManagedIdentity { client_id: Some(ref id) } if id == "abc-123"),
            "{:?}",
            config.db.auth
        );
    }

    #[test]
    fn one_credential_without_the_other_is_refused() {
        let errors = with(&[("DB_PASSWORD", "")]).unwrap_err();
        assert!(errors.to_string().contains("together"), "{errors}");
    }

    #[test]
    fn a_hostile_procedure_name_is_refused() {
        // §7.6: spliced into EXEC.
        let errors = with(&[("DB_STORED_PROCEDURE", "dbo.p; DROP TABLE x")]).unwrap_err();
        assert!(
            errors.to_string().contains("DB_STORED_PROCEDURE"),
            "{errors}"
        );
    }

    #[test]
    fn priority_is_any_non_zero() {
        assert!(
            with(&[("DEFAULT_IS_PRIORITY", "1")])
                .unwrap()
                .default_is_priority
        );
        assert!(
            !with(&[("DEFAULT_IS_PRIORITY", "0")])
                .unwrap()
                .default_is_priority
        );
    }

    #[test]
    fn the_password_never_renders() {
        // spec/12-message-store.md §5.7.
        let rendered = format!("{:?}", with(&[]).unwrap());
        assert!(!rendered.contains("Password123!"), "{rendered}");
    }
}
