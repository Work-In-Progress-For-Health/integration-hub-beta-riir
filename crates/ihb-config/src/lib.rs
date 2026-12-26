//! Reading a service's configuration out of the environment.
//!
//! Implements `spec/02-configuration.md` §1 and §10.
//!
//! Every Integration Hub service is configured by environment variables and
//! nothing else — no files, no defaults baked into an image, no service
//! discovery. This crate is the one place that turns a variable into a
//! value, so the rules that turn out to matter are stated once.
//!
//! # This crate is a facade
//!
//! The implementation lives in [`env_reader`], which was extracted from
//! this workspace and published: none of the three rules below is specific
//! to the Integration Hub. What stays here is which clauses they implement,
//! and the one place where §1.5 asks for something the general crate does
//! not do by default.
//!
//! # Three rules worth knowing before reading anything else
//!
//! **Blank is absent.** A variable set to `""`, or to spaces, means the
//! same thing as an unset variable. Container definitions produce blank
//! values routinely — a templated value whose source was empty, an `.env`
//! line with nothing after the `=` — and treating those as "configured, to
//! the empty string" produces failures a long way from their cause. The
//! Python does this in most places; here it is uniform, including for
//! integers, where the Python would have called `int("")` and crashed.
//!
//! **Every problem is reported at once.** [`Reader`] accumulates errors
//! rather than returning the first, so a service with four missing
//! variables says so once instead of over four restarts.
//!
//! **A secret never prints.** [`Secret`] holds one and renders as
//! `<redacted>` through both [`Debug`] and [`std::fmt::Display`], because a
//! configuration struct ends up in a log line eventually and a connection
//! string with a shared access key in it must not be what is there.
//!
//! # The one divergence from the general crate
//!
//! `spec/02-configuration.md` §1.5 fixes booleans as the **union of what
//! the Python's two disagreeing readers accepted**: `false`, `0`, `no` and
//! `off` are false, and *any other non-blank value is true*. So
//! `HL7_LOG_REDACTION_ENABLED=disabled` is true, and a deployment carrying
//! that value depends on it.
//!
//! [`env_reader`] reads booleans strictly by default, for the good reason
//! that "not false-ish, therefore true" is a footgun in new code. This
//! workspace wants the lopsided rule, so every call site here uses
//! [`Reader::lenient_bool_or`] and [`parse_bool`] — named, rather
//! than aliased back to `bool_or`, so the lopsidedness is visible where it
//! is relied on.
//!
//! # Examples
//!
//! ```
//! use ihb_config::Reader;
//!
//! let mut reader = Reader::from_pairs([
//!     ("WORKFLOW_ID", "phw-to-mpi"),
//!     ("PORT", "2575"),
//!     ("HL7_VERSION", "   "), // blank: the same as absent
//! ]);
//!
//! let workflow: String = reader.required_string("WORKFLOW_ID");
//! let port: u16 = reader.integer_or("PORT", 2575);
//! let version: Option<String> = reader.optional_string("HL7_VERSION");
//!
//! reader.finish().expect("the configuration is complete");
//! assert_eq!(workflow, "phw-to-mpi");
//! assert_eq!(port, 2575);
//! assert_eq!(version, None);
//! ```

#![forbid(unsafe_code)]
// A test asserts; asserting is what `unwrap` and `panic` are for. The lints
// stay on for everything the container actually runs.
// See spec/17-testing-and-quality.md §2.3.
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

pub use env_reader::{
    Error as ConfigError, Errors as ConfigErrors, Reader, Secret, parse_bool_lenient as parse_bool,
    parse_csv, present,
};

/// What `MESSAGE_STORE_ENABLED` and `MESSAGE_STORE_QUEUE_NAME` add up to.
///
/// `spec/02-configuration.md` §2.1.2.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MessageStore {
    /// The queue to write to: set only when the store is switched on **and**
    /// a queue name is configured.
    pub queue: Option<String>,
    /// A queue name that is configured but ignored because the store is
    /// switched off. §2.1.2c: the changed default makes this easy to produce
    /// by accident, so a service warns about it at startup rather than
    /// quietly writing no audit trail.
    pub unused_queue: Option<String>,
}

/// Read the message-store settings.
///
/// `MESSAGE_STORE_ENABLED` defaults to **false** (upstream `387b20a`). Both
/// variables are always read, so a blank or malformed one is reported
/// alongside every other configuration problem rather than only when the
/// store happens to be on.
///
/// # Examples
///
/// ```
/// use ihb_config::{Reader, message_store};
///
/// let reader = Reader::from_pairs([("MESSAGE_STORE_QUEUE_NAME", "store")]);
/// let store = message_store(&reader);
/// assert_eq!(store.queue, None, "off by default");
/// assert_eq!(store.unused_queue.as_deref(), Some("store"), "and worth a warning");
///
/// let reader = Reader::from_pairs([
///     ("MESSAGE_STORE_QUEUE_NAME", "store"),
///     ("MESSAGE_STORE_ENABLED", "true"),
/// ]);
/// assert_eq!(message_store(&reader).queue.as_deref(), Some("store"));
/// ```
#[must_use]
pub fn message_store(reader: &Reader) -> MessageStore {
    let enabled = reader.lenient_bool_or("MESSAGE_STORE_ENABLED", false);
    let queue = reader.optional_string("MESSAGE_STORE_QUEUE_NAME");
    if enabled {
        MessageStore {
            queue,
            unused_queue: None,
        }
    } else {
        MessageStore {
            queue: None,
            unused_queue: queue,
        }
    }
}

/// Read a strict `Yes`/`No` boolean variable (`spec/12-message-store.md` §5.5,
/// `spec/10-senders.md` §7.6).
///
/// Unlike [`Reader::lenient_bool_or`] (which follows
/// `spec/02-configuration.md` §1.5: "any non-blank value other than
/// `false`/`0`/`no`/`off` is true"), TLS and certificate-trust settings use a
/// strict `Yes`/`No` grammar (`yes`, `true`, `1` for `true`; `no`, `false`,
/// `0` for `false`, case-insensitive). Any other non-blank value records an
/// error on `reader` and returns `default`, so a typo such as `Ues` fails
/// startup instead of silently enabling certificate trust.
///
/// # Examples
///
/// ```
/// use ihb_config::{Reader, yes_or_no};
///
/// let mut ok = Reader::from_pairs([("SQL_ENCRYPT", "Yes"), ("SQL_TRUST_SERVER_CERTIFICATE", "0")]);
/// assert!(yes_or_no(&mut ok, "SQL_ENCRYPT", true));
/// assert!(!yes_or_no(&mut ok, "SQL_TRUST_SERVER_CERTIFICATE", true));
/// assert!(ok.finish().is_ok());
///
/// let mut bad = Reader::from_pairs([("SQL_TRUST_SERVER_CERTIFICATE", "Ues")]);
/// assert!(!yes_or_no(&mut bad, "SQL_TRUST_SERVER_CERTIFICATE", false));
/// assert!(bad.finish().is_err());
/// ```
#[must_use]
pub fn yes_or_no(reader: &mut Reader, name: &str, default: bool) -> bool {
    let Some(value) = reader.raw(name).map(str::to_string) else {
        return default;
    };
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" | "1" => true,
        "no" | "false" | "0" => false,
        _ => {
            reader.invalid(name, "Yes or No", value);
            default
        }
    }
}

/// Read an optional secret from `name` or from the file named by `<name>_FILE`.
///
/// Implements the secret-mount requirement of
/// `spec/containerization-with-podman/index.md` ("Limit privileges") and
/// `spec/02-configuration.md` §1.12.
///
/// When both `name` and `<name>_FILE` are non-blank, a validation error is
/// recorded on `reader` and `None` is returned rather than guessing which
/// credential should win. When `<name>_FILE` is set, trailing `\r` and `\n`
/// characters are stripped; a blank file or I/O failure records an error
/// naming the variable, the path, and the [`std::io::ErrorKind`] — never any
/// secret value.
///
/// # Examples
///
/// ```
/// use ihb_config::{Reader, optional_secret};
///
/// let mut reader = Reader::from_pairs([("API_KEY", "inline-value")]);
/// assert_eq!(
///     optional_secret(&mut reader, "API_KEY").as_ref().map(ihb_config::Secret::expose),
///     Some("inline-value")
/// );
/// assert!(reader.finish().is_ok());
/// ```
pub fn optional_secret(reader: &mut Reader, name: &str) -> Option<Secret> {
    let inline = reader.optional_secret(name);
    let file_var = format!("{name}_FILE");
    let file_path = reader.optional_string(&file_var);

    match (inline, file_path) {
        (Some(_), Some(_)) => {
            reader.invalid(
                &file_var,
                "unset when the inline variable is also set",
                "(both set)",
            );
            None
        }
        (Some(secret), None) => Some(secret),
        (None, Some(path)) => read_secret_file(reader, &file_var, &path),
        (None, None) => None,
    }
}

/// Read a required secret from `name` or from the file named by `<name>_FILE`.
///
/// Implements the secret-mount requirement of
/// `spec/containerization-with-podman/index.md` ("Limit privileges") and
/// `spec/02-configuration.md` §1.12.
///
/// When neither `name` nor `<name>_FILE` is set, this delegates to
/// [`Reader::required_secret`] so existing missing-variable diagnostics stay
/// unchanged. When `<name>_FILE` is set, the file is read without ever
/// echoing its contents into an error message.
///
/// # Examples
///
/// ```
/// use ihb_config::{Reader, required_secret};
///
/// let mut missing = Reader::from_pairs([] as [(&str, &str); 0]);
/// let _ = required_secret(&mut missing, "API_KEY");
/// assert!(missing.finish().is_err());
/// ```
pub fn required_secret(reader: &mut Reader, name: &str) -> Secret {
    let file_var = format!("{name}_FILE");
    if reader.optional_string(&file_var).is_none() {
        return reader.required_secret(name);
    }
    optional_secret(reader, name).unwrap_or_else(|| Secret::new(""))
}

/// Read a secret from a mounted file path, recording only structural errors.
fn read_secret_file(reader: &mut Reader, file_var: &str, path: &str) -> Option<Secret> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) => {
            reader.invalid(
                file_var,
                format!("a readable secret file ({})", error.kind()),
                path,
            );
            return None;
        }
    };
    let trimmed = contents.trim_end_matches(['\r', '\n']);
    if present(Some(trimmed)).is_none() {
        reader.invalid(file_var, "a file containing a non-blank secret", path);
        return None;
    }
    Some(Secret::new(trimmed))
}

/// Record that the URL in the variable `name` is not `wanted`.
///
/// The URL is shown only when nothing in it can be a secret. `https://user:password@host`
/// is the commonest reason to refuse one, and a whole connection string pasted
/// by mistake has `;AccountKey=` in it (`spec/02-configuration.md` §1.11).
pub fn invalid_url(reader: &mut Reader, name: &str, wanted: &str, url: &str) {
    let shown = if url.contains(['@', ';', '?']) {
        "(not shown)"
    } else {
        url
    };
    reader.invalid(name, wanted, shown.to_owned());
}

/// Whether `url` has a user name or a password before its host.
#[must_use]
pub fn has_credentials(url: &str) -> bool {
    url.split_once("://").is_some_and(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| authority.contains('@'))
    })
}

/// The address to listen on: the host in the variable `name`, and `port`.
///
/// The host is an IP address or `localhost`. Anything else is recorded as a
/// problem, so `finish` refuses to start the service (`spec/02-configuration.md`
/// §2.2). Falling back to the loopback, as most services did, turned a
/// mistyped `0.0.0.0` into a service that ran and could be reached by nobody.
///
/// An address is returned for a bad host too, so the rest of the configuration
/// is still read and its problems reported with this one.
///
/// # Examples
///
/// ```
/// use ihb_config::{Reader, socket_address};
///
/// let mut reader = Reader::from_pairs([("HOST", "0.0.0.0")]);
/// let listen = socket_address(&mut reader, "HOST", "127.0.0.1", 8080);
/// assert_eq!(listen.to_string(), "0.0.0.0:8080");
/// assert!(reader.finish().is_ok());
///
/// let mut reader = Reader::from_pairs([("HOST", "0.0.0.0.")]);
/// socket_address(&mut reader, "HOST", "127.0.0.1", 8080);
/// assert!(reader.finish().is_err());
/// ```
pub fn socket_address(
    reader: &mut Reader,
    name: &str,
    default_host: &str,
    port: u16,
) -> std::net::SocketAddr {
    let loopback = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let host = reader.string_or(name, default_host);
    let ip = if host == "localhost" {
        loopback
    } else {
        host.parse().unwrap_or_else(|_| {
            reader.invalid(name, "an IP address or localhost", host.as_str());
            loopback
        })
    };
    std::net::SocketAddr::new(ip, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_is_off_unless_enabled() {
        // spec/02-configuration.md §2.1.2 — the default flipped upstream.
        let queue = ("MESSAGE_STORE_QUEUE_NAME", "store");
        for (enabled, on) in [
            (None, false),
            (Some("false"), false),
            (Some("0"), false),
            (Some("true"), true),
            (Some("TRUE"), true),
            (Some("1"), true),
        ] {
            let mut pairs = vec![queue];
            if let Some(value) = enabled {
                pairs.push(("MESSAGE_STORE_ENABLED", value));
            }
            let store = message_store(&Reader::from_pairs(pairs));
            assert_eq!(store.queue.is_some(), on, "{enabled:?}");
            // §2.1.2c — exactly one of the two carries the name.
            assert_eq!(store.unused_queue.is_some(), !on, "{enabled:?}");
        }
    }

    #[test]
    fn enabled_without_a_queue_is_no_store_and_no_warning() {
        let store = message_store(&Reader::from_pairs([("MESSAGE_STORE_ENABLED", "true")]));
        assert_eq!(store, MessageStore::default());
    }

    #[test]
    fn blank_is_absent() {
        // spec/02-configuration.md §1.1 — the rule every reader goes
        // through, asserted here because it is this workspace's clause.
        assert_eq!(present(Some("")), None);
        assert_eq!(present(Some(" \t\n")), None);
        assert_eq!(present(None), None);
    }

    #[test]
    fn a_blank_integer_is_absent_rather_than_a_parse_failure() {
        // spec/02-configuration.md §1.1 — the difference from the Python,
        // which would have called `int("")`.
        let mut reader = Reader::from_pairs([("A", "  ")]);
        assert_eq!(reader.optional_integer::<u32>("A"), None);
        assert!(reader.finish().is_ok());
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        // spec/02-configuration.md §1.4
        let mut reader = Reader::from_pairs([("PORT", "two")]);
        let _ = reader.required_string("WORKFLOW_ID");
        let _ = reader.required_string("MICROSERVICE_ID");
        let _: u16 = reader.integer_or("PORT", 2575);

        let errors = reader.finish().unwrap_err();
        assert_eq!(errors.len(), 3);
        assert_eq!(errors.to_string().lines().count(), 3);
    }

    #[test]
    fn booleans_keep_the_lopsided_python_rule() {
        // spec/02-configuration.md §1.5 — THE reason this facade renames
        // rather than re-exports. A deployment carrying
        // `HL7_LOG_REDACTION_ENABLED=disabled` depends on this being true,
        // and `env-reader`'s strict `bool_or` would answer differently.
        for text in ["false", "FALSE", "0", "no", "off"] {
            assert_eq!(parse_bool(Some(text)), Some(false), "{text}");
        }
        for text in ["true", "1", "yes", "on", "disabled", "nope"] {
            assert_eq!(parse_bool(Some(text)), Some(true), "{text}");
        }

        let reader = Reader::from_pairs([("FLAG", "disabled")]);
        assert!(
            reader.lenient_bool_or("FLAG", false),
            "§1.5: anything not false-ish is true"
        );
    }

    #[test]
    fn a_secret_never_prints() {
        // spec/02-configuration.md §10.4
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Config {
            namespace: String,
            connection_string: Secret,
        }

        let printed = format!(
            "{:?}",
            Config {
                namespace: "local-inthub".into(),
                connection_string: Secret::new("Endpoint=sb://x;SharedAccessKey=hunter2"),
            }
        );

        assert!(printed.contains("local-inthub"));
        assert!(!printed.contains("hunter2"));
    }

    #[test]
    fn a_refused_url_is_shown_only_when_it_can_have_no_secret() {
        // `spec/02-configuration.md` §1.11.
        for (url, shown) in [
            ("ftp://h/x", true),
            ("https://bob:hunter2@h/x", false),
            ("AccountEndpoint=https://h/;AccountKey=hunter2", false),
            ("h/x?code=hunter2", false),
        ] {
            let mut reader = Reader::from_pairs([("U", url)]);
            invalid_url(&mut reader, "U", "a URL", url);
            let error = reader.finish().unwrap_err().to_string();
            assert!(error.contains('U') && !error.contains("hunter2"), "{error}");
            assert_eq!(error.contains(url), shown, "{error}");
        }
        assert!(has_credentials("https://bob:hunter2@h/x"));
        assert!(!has_credentials("https://h/a@b"));
    }

    #[test]
    fn a_list_drops_empty_elements() {
        // spec/02-configuration.md §1.7
        assert_eq!(
            parse_csv(Some("245,212, 192 ,224")),
            ["245", "212", "192", "224"]
        );
        assert_eq!(parse_csv(Some(" , , ")), [] as [std::string::String; 0]);
    }

    #[test]
    fn yes_or_no_accepts_strict_spellings_and_rejects_typos() {
        // spec/12-message-store.md §5.5, spec/10-senders.md §7.6
        let mut absent = Reader::from_pairs([("SQL_ENCRYPT", "   ")]);
        assert!(yes_or_no(&mut absent, "SQL_ENCRYPT", true));
        assert!(!yes_or_no(
            &mut absent,
            "SQL_TRUST_SERVER_CERTIFICATE",
            false
        ));
        assert!(absent.finish().is_ok());

        for value in ["yes", "YES", "true", "TRUE", "1"] {
            let mut reader = Reader::from_pairs([("SQL_ENCRYPT", value)]);
            assert!(yes_or_no(&mut reader, "SQL_ENCRYPT", false), "{value}");
            assert!(reader.finish().is_ok(), "{value}");
        }

        for value in ["no", "NO", "false", "FALSE", "0"] {
            let mut reader = Reader::from_pairs([("SQL_ENCRYPT", value)]);
            assert!(!yes_or_no(&mut reader, "SQL_ENCRYPT", true), "{value}");
            assert!(reader.finish().is_ok(), "{value}");
        }

        for value in ["Ues", "off", "enabled"] {
            let mut reader = Reader::from_pairs([("SQL_TRUST_SERVER_CERTIFICATE", value)]);
            assert!(!yes_or_no(
                &mut reader,
                "SQL_TRUST_SERVER_CERTIFICATE",
                false
            ));
            let error = reader.finish().unwrap_err().to_string();
            assert!(
                error.contains("SQL_TRUST_SERVER_CERTIFICATE") && error.contains("Yes or No"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_listen_address_is_an_address_or_a_startup_failure() {
        // spec/02-configuration.md §2.2.
        for (host, expected) in [
            ("0.0.0.0", "0.0.0.0:80"),
            ("localhost", "127.0.0.1:80"),
            ("::", "[::]:80"),
            ("  ", "127.0.0.9:80"),
        ] {
            let mut reader = Reader::from_pairs([("HOST", host)]);
            let address = socket_address(&mut reader, "HOST", "127.0.0.9", 80);
            assert_eq!(address.to_string(), expected, "{host}");
            assert!(reader.finish().is_ok(), "{host}");
        }
        for host in ["0.0.0.0.", "0.0.0", "hub.example", "0.0.0.0:80"] {
            let mut reader = Reader::from_pairs([("HOST", host)]);
            socket_address(&mut reader, "HOST", "127.0.0.1", 80);
            let error = reader.finish().unwrap_err().to_string();
            assert!(error.contains("HOST"), "{host}: {error}");
        }
    }

    #[test]
    fn a_secret_is_read_from_a_mounted_file_without_exposing_it() {
        // spec/containerization-with-podman/index.md ("Limit privileges"),
        // spec/02-configuration.md §1.12.
        let dir = std::env::temp_dir().join(format!("ihb-secret-file-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let secret_path = dir.join("api-key");
        let needle = "MOUNTED_SECRET_NEEDLE_9876";
        std::fs::write(&secret_path, format!("{needle}\r\n")).unwrap();

        let mut ok = Reader::from_pairs([("API_KEY_FILE", secret_path.to_str().unwrap())]);
        let secret = optional_secret(&mut ok, "API_KEY").unwrap();
        assert_eq!(secret.expose(), needle);
        assert!(!format!("{secret:?}").contains(needle));
        assert!(!format!("{secret}").contains(needle));
        assert!(ok.finish().is_ok());

        let mut req = Reader::from_pairs([("API_KEY_FILE", secret_path.to_str().unwrap())]);
        assert_eq!(required_secret(&mut req, "API_KEY").expose(), needle);
        assert!(req.finish().is_ok());

        let mut both = Reader::from_pairs([
            ("API_KEY", needle),
            ("API_KEY_FILE", secret_path.to_str().unwrap()),
        ]);
        assert!(optional_secret(&mut both, "API_KEY").is_none());
        let both_err = both.finish().unwrap_err().to_string();
        assert!(both_err.contains("API_KEY_FILE"), "{both_err}");
        assert!(!both_err.contains(needle), "{both_err}");

        let blank_path = dir.join("blank");
        std::fs::write(&blank_path, "   \n").unwrap();
        let mut blank = Reader::from_pairs([("API_KEY_FILE", blank_path.to_str().unwrap())]);
        assert!(optional_secret(&mut blank, "API_KEY").is_none());
        let blank_err = blank.finish().unwrap_err().to_string();
        assert!(blank_err.contains("API_KEY_FILE"), "{blank_err}");
        assert!(
            blank_err.contains(blank_path.to_str().unwrap()),
            "{blank_err}"
        );

        let missing_path = dir.join("missing");
        let mut missing = Reader::from_pairs([("API_KEY_FILE", missing_path.to_str().unwrap())]);
        assert!(optional_secret(&mut missing, "API_KEY").is_none());
        let missing_err = missing.finish().unwrap_err().to_string();
        assert!(missing_err.contains("API_KEY_FILE"), "{missing_err}");
        assert!(
            missing_err.contains(missing_path.to_str().unwrap()),
            "{missing_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
