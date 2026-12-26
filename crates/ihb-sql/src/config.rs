//! How to reach the database.
//!
//! Implements `spec/12-message-store.md` §5.4 and §5.5, and
//! `spec/02-configuration.md` §7.1.

use ihb_config::{ConfigErrors, Reader, Secret, yes_or_no};

/// How the service authenticates.
///
/// `spec/12-message-store.md` §5.4 makes this a closed choice rather than
/// a pile of optional fields: a username without a password, or a password
/// without a username, is a **startup failure** rather than a silent
/// fallback to the other mode. A deployment that meant to use a password
/// and typoed the variable name would otherwise try managed identity, fail
/// obscurely against a server that has never heard of it, and look like a
/// network problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    /// `SQL_USERNAME` and `MSSQL_SA_PASSWORD`, both set.
    Password {
        /// `SQL_USERNAME`.
        username: String,
        /// `MSSQL_SA_PASSWORD`. Note the name: **not** `SQL_PASSWORD`.
        password: Secret,
    },
    /// Neither set: an AAD token from the ambient credential.
    ManagedIdentity {
        /// `MANAGED_IDENTITY_CLIENT_ID`, for a user-assigned identity.
        /// Absent uses the system-assigned one.
        client_id: Option<String>,
    },
}

impl Auth {
    /// Which mode this is, for a log line.
    ///
    /// Never the credential itself — `spec/12-message-store.md` §5.7.
    #[must_use]
    pub const fn describe(&self) -> &'static str {
        match self {
            Self::Password { .. } => "password",
            Self::ManagedIdentity { .. } => "managed identity",
        }
    }
}

/// Everything needed to open a connection.
///
/// # Examples
///
/// ```
/// use ihb_sql::config::{Auth, SqlConfig};
///
/// let config = SqlConfig::from_pairs([
///     ("SQL_SERVER", "sqlserver"),
///     ("SQL_DATABASE", "monitoring"),
///     ("SQL_USERNAME", "sa"),
///     ("MSSQL_SA_PASSWORD", "a-password"),
/// ])
/// .expect("both credentials are present");
///
/// assert_eq!(config.auth.describe(), "password");
/// assert!(config.encrypt, "encryption is on by default");
/// assert!(!config.trust_server_certificate, "and trust is not");
/// ```
///
/// One credential without the other is refused, naming the missing one:
///
/// ```
/// use ihb_sql::config::SqlConfig;
///
/// let errors = SqlConfig::from_pairs([
///     ("SQL_SERVER", "sqlserver"),
///     ("SQL_DATABASE", "monitoring"),
///     ("SQL_USERNAME", "sa"),
/// ])
/// .unwrap_err();
///
/// assert!(errors.to_string().contains("MSSQL_SA_PASSWORD"), "{errors}");
/// ```
#[derive(Debug, Clone)]
pub struct SqlConfig {
    /// `SQL_SERVER`.
    pub server: String,
    /// `SQL_PORT`, default 1433.
    pub port: u16,
    /// `SQL_DATABASE`.
    pub database: String,
    /// How to authenticate.
    pub auth: Auth,
    /// `SQL_ENCRYPT`.
    pub encrypt: bool,
    /// `SQL_TRUST_SERVER_CERTIFICATE`.
    pub trust_server_certificate: bool,
}

impl SqlConfig {
    /// Read from the process environment.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_env() -> Result<Self, ConfigErrors> {
        Self::finished(Reader::from_env())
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
        Self::finished(Reader::from_pairs(pairs))
    }

    /// [`SqlConfig::read`] with nothing left unreported. `from_env` once
    /// dropped its reader, and with it every problem but a credential.
    fn finished(mut reader: Reader) -> Result<Self, ConfigErrors> {
        let config = Self::read(&mut reader)?;
        reader.finish()?;
        Ok(config)
    }

    /// Read from a reader a caller is also using for its own variables.
    ///
    /// The services here read SQL settings alongside their own, and
    /// `spec/02-configuration.md` §1.4 wants **every** problem reported at
    /// once — so this shares the caller's reader rather than opening a
    /// second one whose errors would be reported separately.
    ///
    /// # Errors
    ///
    /// Only the credential mismatch of §5.4, which cannot be deferred to
    /// [`Reader::finish`] because it decides the shape of [`Auth`].
    pub fn read(reader: &mut Reader) -> Result<Self, ConfigErrors> {
        let server = reader.required_string("SQL_SERVER");
        let (server, port) = server_address(reader, ("SQL_SERVER", &server), "SQL_PORT", false);
        let database = reader.required_string("SQL_DATABASE");

        let username = reader.optional_string("SQL_USERNAME");
        let password = ihb_config::optional_secret(reader, "MSSQL_SA_PASSWORD");

        let auth = match (username, password) {
            (Some(username), Some(password)) => Auth::Password { username, password },
            (None, None) => Auth::ManagedIdentity {
                client_id: reader.optional_string("MANAGED_IDENTITY_CLIENT_ID"),
            },
            // §5.4's third row. Naming the *missing* one is the useful half:
            // whoever set the other knows which mode they meant.
            (Some(_), None) => {
                reader.conflict(
                    "SQL_USERNAME is set without MSSQL_SA_PASSWORD; \
                     password authentication needs both",
                );
                Auth::ManagedIdentity { client_id: None }
            }
            (None, Some(_)) => {
                reader.conflict(
                    "MSSQL_SA_PASSWORD is set without SQL_USERNAME; \
                     password authentication needs both",
                );
                Auth::ManagedIdentity { client_id: None }
            }
        };

        Ok(Self {
            server,
            port,
            database,
            auth,
            // §5.5 — `Yes`/`No`, case-insensitive. Encryption defaults on
            // and certificate trust defaults off, which are the safe ends
            // of both.
            encrypt: yes_or_no(reader, "SQL_ENCRYPT", true),
            trust_server_certificate: yes_or_no(reader, "SQL_TRUST_SERVER_CERTIFICATE", false),
        })
    }
}

/// The port of a SQL Server that is given none.
const DEFAULT_PORT: u16 = 1433;

/// The host and port of a server named as ODBC names one,
/// `[tcp:]host[\instance][,port]` (`spec/12-message-store.md` §5.11).
///
/// `server` is the variable and its value. The Python hands that value to the
/// driver as it is, and `tcp:name.database.windows.net,1433` is the form Azure's
/// own pages give, so a live container may well have it. Read as a host name it
/// would start the service and then fail every connection.
///
/// With `port_is_given`, the Python always adds a port of its own, and an
/// instance needs no other. Without, an instance and no port has to be looked up
/// with the SQL Browser service, which is not done here.
///
/// Anything unusable is recorded on `reader`, for `finish` to report.
pub fn server_address(
    reader: &mut Reader,
    server: (&str, &str),
    port_variable: &str,
    port_is_given: bool,
) -> (String, u16) {
    let (variable, text) = server;
    let separate: Option<u16> = reader.optional_positive_integer(port_variable);
    let or_default = separate.unwrap_or(DEFAULT_PORT);
    if text.is_empty() {
        // Already reported as missing.
        return (String::new(), or_default);
    }

    let rest = match text.split_once(':') {
        Some((protocol, rest)) if protocol.eq_ignore_ascii_case("tcp") => rest.trim_start(),
        _ => text,
    };
    let (name, inline) = match rest.split_once(',') {
        Some((name, port)) => (name.trim_end(), Some(port.trim())),
        None => (rest, None),
    };
    let (host, instance) = match name.split_once('\\') {
        Some((host, instance)) => (host, Some(instance)),
        None => (name, None),
    };

    // The value is not shown: a whole connection string pasted here has a
    // password in it.
    if !is_host(host) {
        reader.conflict(format!(
            "{variable} must be a host name or address, as host, host,port or tcp:host,port"
        ));
        return (host.to_string(), or_default);
    }
    let port = match inline.map(str::parse::<u16>) {
        None => None,
        Some(Ok(port)) if port > 0 => Some(port),
        Some(_) => {
            reader.conflict(format!(
                "the port after the comma in {variable} must be a number from 1 to 65535"
            ));
            return (host.to_string(), or_default);
        }
    };
    if port.is_some() && separate.is_some() && port != separate {
        reader.conflict(format!(
            "{variable} and {port_variable} name different ports; set one of them"
        ));
    }
    if instance.is_some() && !port_is_given && port.is_none() && separate.is_none() {
        reader.conflict(format!(
            "{variable} names an instance; give its port as well, as host,port"
        ));
    }
    (host.to_string(), port.unwrap_or(or_default))
}

/// Whether `host` can be a host name or an address. Not `.` or `(local)`,
/// which mean this machine to ODBC and in a container are a mistake.
fn is_host(host: &str) -> bool {
    host.parse::<std::net::Ipv6Addr>().is_ok()
        || (host.contains(|c: char| c.is_ascii_alphanumeric())
            && host
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Vec<(&'static str, &'static str)> {
        vec![("SQL_SERVER", "sqlserver"), ("SQL_DATABASE", "monitoring")]
    }

    fn with(extra: &[(&str, &str)]) -> Result<SqlConfig, ConfigErrors> {
        let mut pairs: Vec<(String, String)> = base()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        for (key, value) in extra {
            pairs.push(((*key).to_string(), (*value).to_string()));
        }
        SqlConfig::from_pairs(pairs)
    }

    #[test]
    fn every_row_of_the_authentication_table() {
        // spec/12-message-store.md §5.4 and §6.4.

        // Both set: password.
        let password = with(&[("SQL_USERNAME", "sa"), ("MSSQL_SA_PASSWORD", "p")]).unwrap();
        assert_eq!(
            password.auth,
            Auth::Password {
                username: "sa".to_string(),
                password: Secret::new("p"),
            }
        );

        // Neither: managed identity.
        let managed = with(&[]).unwrap();
        assert_eq!(managed.auth, Auth::ManagedIdentity { client_id: None });

        // Exactly one: a startup failure, naming the missing one.
        let no_password = with(&[("SQL_USERNAME", "sa")]).unwrap_err();
        assert!(
            no_password.to_string().contains("MSSQL_SA_PASSWORD"),
            "{no_password}"
        );

        let no_username = with(&[("MSSQL_SA_PASSWORD", "p")]).unwrap_err();
        assert!(
            no_username.to_string().contains("SQL_USERNAME"),
            "{no_username}"
        );
    }

    #[test]
    fn a_user_assigned_identity_is_carried() {
        let config = with(&[("MANAGED_IDENTITY_CLIENT_ID", "abc-123")]).unwrap();

        assert_eq!(
            config.auth,
            Auth::ManagedIdentity {
                client_id: Some("abc-123".to_string()),
            }
        );
    }

    #[test]
    fn the_password_variable_is_not_called_sql_password() {
        // `spec/02-configuration.md` §7.1 flags this: the variable is
        // `MSSQL_SA_PASSWORD`, inherited from the SQL Server image. Reading
        // `SQL_PASSWORD` instead would silently select managed identity.
        let wrong_name = with(&[("SQL_USERNAME", "sa"), ("SQL_PASSWORD", "p")]).unwrap_err();

        assert!(
            wrong_name.to_string().contains("MSSQL_SA_PASSWORD"),
            "the real variable is named in the error: {wrong_name}"
        );
    }

    #[test]
    fn encryption_defaults_on_and_trust_defaults_off() {
        // §5.5 — the safe end of both.
        let config = with(&[]).unwrap();
        assert!(config.encrypt);
        assert!(!config.trust_server_certificate);
    }

    #[test]
    fn yes_and_no_are_read_case_insensitively() {
        for value in ["Yes", "yes", "YES", "true", "1"] {
            assert!(
                with(&[("SQL_TRUST_SERVER_CERTIFICATE", value)])
                    .unwrap()
                    .trust_server_certificate,
                "{value}"
            );
        }
        for value in ["No", "no", "NO", "false", "0"] {
            assert!(!with(&[("SQL_ENCRYPT", value)]).unwrap().encrypt, "{value}");
        }
    }

    #[test]
    fn a_typo_is_a_startup_failure_rather_than_a_silent_default() {
        // The reason this is not `bool_or`: under §1.5's rule, `Ues` is a
        // non-blank value that is not `false`, so it would read as **true**
        // and silently trust any certificate the server presented.
        let errors = with(&[("SQL_TRUST_SERVER_CERTIFICATE", "Ues")]).unwrap_err();

        assert!(
            errors.to_string().contains("SQL_TRUST_SERVER_CERTIFICATE"),
            "{errors}"
        );
    }

    #[test]
    fn a_password_never_renders() {
        // §5.7 — not in any log line or error, at any level.
        let config = with(&[("SQL_USERNAME", "sa"), ("MSSQL_SA_PASSWORD", "hunter2")]).unwrap();

        let rendered = format!("{config:?}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert!(rendered.contains("sa"), "the username is not a secret");
    }

    #[test]
    fn a_server_is_named_as_odbc_names_one() {
        // `spec/12-message-store.md` §5.11.
        for (server, port, host, wanted) in [
            ("x.database.windows.net", "", "x.database.windows.net", 1433),
            (
                "tcp:x.database.windows.net,1433",
                "",
                "x.database.windows.net",
                1433,
            ),
            ("TCP: x , 1444", "", "x", 1444),
            ("x,1444", "1444", "x", 1444),
            ("tcp:x", "1444", "x", 1444),
            ("X\\INST,1444", "", "X", 1444),
            ("X\\INST", "1444", "X", 1444),
            ("10.0.0.4,1444", "", "10.0.0.4", 1444),
            ("::1", "", "::1", 1433),
            ("mock_db", "", "mock_db", 1433),
        ] {
            let config = with(&[("SQL_SERVER", server), ("SQL_PORT", port)]).unwrap();
            assert_eq!(
                (config.server.as_str(), config.port),
                (host, wanted),
                "{server}"
            );
        }
    }

    #[test]
    fn a_server_that_cannot_be_reached_as_named_is_refused_and_not_shown() {
        // `spec/12-message-store.md` §5.11.
        for (server, port) in [
            ("np:\\\\.\\pipe\\sql", ""),
            ("x,0", ""),
            ("x,70000", ""),
            ("x,", ""),
            ("x,1,2", ""),
            ("x:1433", ""),
            (",1433", ""),
            (".", ""),
            ("(local)", ""),
            ("X\\INST", ""),
            ("x,1444", "1445"),
            ("x;PWD=hunter2", ""),
        ] {
            let error = with(&[("SQL_SERVER", server), ("SQL_PORT", port)])
                .unwrap_err()
                .to_string();
            assert!(error.contains("SQL_SERVER"), "{server}: {error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn port_defaults_to_1433_and_rejects_zero_or_garbage() {
        // spec/02-configuration.md §7.1.
        assert_eq!(with(&[]).unwrap().port, 1433);
        assert_eq!(with(&[("SQL_PORT", "1435")]).unwrap().port, 1435);
        for bad in ["0", "abc"] {
            let errors = with(&[("SQL_PORT", bad)]).unwrap_err();
            assert!(errors.to_string().contains("SQL_PORT"), "{bad}: {errors}");
        }
    }
}
