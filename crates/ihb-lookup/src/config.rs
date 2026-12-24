//! The settings (`spec/20-lookup-service.md` §13.2).

use std::time::Duration;

use ihb_config::{ConfigErrors, Reader, Secret};

use crate::http::parse_base_url;

/// Which names a service reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    /// The `LOOKUP_` ones.
    Lookup,
    /// The `LOOKUP_` ones, or the `REFERENCE_DATA_API_` ones that the PIMS
    /// transformer had before `#518`, with its longer default timeout and its
    /// API key.
    OrReferenceData,
}

/// Everything the client needs.
///
/// # Examples
///
/// ```
/// use ihb_lookup::{Config, Names};
///
/// let config = Config::from_pairs(
///     Names::OrReferenceData,
///     [("REFERENCE_DATA_API_BASE_URL", "http://lookup-service:8080/")],
/// )?;
/// assert_eq!(config.base_url.as_deref(), Some("http://lookup-service:8080"));
/// assert_eq!(config.timeout.as_secs(), 5);
/// # Ok::<(), ihb_config::ConfigErrors>(())
/// ```
#[derive(Debug, Clone)]
pub struct Config {
    /// `LOOKUP_SERVICE_URL`, without a trailing `/`. `None` fails the first
    /// lookup, not the start.
    pub base_url: Option<String>,
    /// `LOOKUP_SERVICE_AUDIENCE`: the Entra App ID URI to get a token for.
    /// `None` sends no token.
    pub audience: Option<String>,
    /// `AZURE_CLIENT_ID`: a user-assigned identity to get it with, instead of
    /// the container's own.
    pub identity_client_id: Option<String>,
    /// `LOOKUP_SERVICE_TIMEOUT_SECONDS`: the connect timeout, each socket
    /// read's and write's, and (as a deadline checked between reads) the bound
    /// on one whole attempt. Retries each get a fresh one.
    pub timeout: Duration,
    /// `LOOKUP_SERVICE_MAX_RETRIES`: retries *after* the first attempt.
    pub max_retries: u32,
    /// `LOOKUP_SERVICE_RETRY_BACKOFF_SECONDS`: the base of
    /// [`crate::backoff_before`]; seconds, may be fractional.
    pub backoff_seconds: f64,
    /// `LOOKUP_CLIENT_CACHE_TTL_SECONDS`; zero is no cache.
    pub cache_ttl: Duration,
    /// `LOOKUP_CLIENT_CACHE_MAX_ENTRIES`.
    pub cache_max_entries: usize,
    /// `REFERENCE_DATA_API_KEY`, sent as `X-API-Key`.
    pub api_key: Option<Secret>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: None,
            audience: None,
            identity_client_id: None,
            timeout: Duration::from_secs(2),
            max_retries: 3,
            backoff_seconds: 0.5,
            cache_ttl: Duration::ZERO,
            cache_max_entries: 1000,
            api_key: None,
        }
    }
}

impl Config {
    /// Read from the process environment.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_env(names: Names) -> Result<Self, ConfigErrors> {
        let mut reader = Reader::from_env();
        let config = Self::read(&mut reader, names);
        reader.finish()?;
        Ok(config)
    }

    /// Read from explicit pairs, for tests and examples.
    ///
    /// # Errors
    ///
    /// Every problem found, together.
    pub fn from_pairs<I, K, V>(names: Names, pairs: I) -> Result<Self, ConfigErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut reader = Reader::from_pairs(pairs);
        let config = Self::read(&mut reader, names);
        reader.finish()?;
        Ok(config)
    }

    /// Read from a reader the caller owns; problems accumulate in it.
    pub fn read(reader: &mut Reader, names: Names) -> Self {
        let mut defaults = Self::default();
        if names == Names::OrReferenceData {
            defaults.timeout = Duration::from_secs(5);
        }
        // The name to read: a problem is reported under the one that was set.
        let either = |reader: &Reader, name: &'static str, legacy: &'static str| {
            let old = names == Names::OrReferenceData
                && reader.raw(legacy).is_some()
                && reader.raw(name).is_none();
            if old { legacy } else { name }
        };

        let audience = reader.optional_string("LOOKUP_SERVICE_AUDIENCE");
        let url_name = either(reader, "LOOKUP_SERVICE_URL", "REFERENCE_DATA_API_BASE_URL");
        let base_url = read_base_url(reader, url_name, audience.is_some());

        let name = either(
            reader,
            "LOOKUP_SERVICE_TIMEOUT_SECONDS",
            "REFERENCE_DATA_API_TIMEOUT_SECONDS",
        );
        let timeout = seconds(reader, name, "a positive number", defaults.timeout);
        let timeout = if timeout.is_zero() {
            // A zero deadline would fail every lookup at once.
            reader.invalid(name, "a positive number", "0".to_owned());
            defaults.timeout
        } else {
            timeout
        };

        let name = either(
            reader,
            "LOOKUP_SERVICE_MAX_RETRIES",
            "REFERENCE_DATA_API_MAX_RETRIES",
        );
        let max_retries = reader.integer_or(name, defaults.max_retries);

        let name = either(
            reader,
            "LOOKUP_SERVICE_RETRY_BACKOFF_SECONDS",
            "REFERENCE_DATA_API_RETRY_BACKOFF_SECONDS",
        );
        let backoff_seconds: f64 = reader.parse_or(name, "a number >= 0", defaults.backoff_seconds);
        let backoff_seconds = if backoff_seconds.is_finite() && backoff_seconds >= 0.0 {
            backoff_seconds
        } else {
            reader.invalid(name, "a number >= 0", backoff_seconds.to_string());
            defaults.backoff_seconds
        };

        let cache_ttl = seconds(
            reader,
            "LOOKUP_CLIENT_CACHE_TTL_SECONDS",
            "a number >= 0",
            defaults.cache_ttl,
        );
        let cache_max_entries = reader
            .optional_positive_integer("LOOKUP_CLIENT_CACHE_MAX_ENTRIES")
            .unwrap_or(defaults.cache_max_entries);

        Self {
            base_url,
            audience,
            identity_client_id: reader.optional_string("AZURE_CLIENT_ID"),
            timeout,
            max_retries,
            backoff_seconds,
            cache_ttl,
            cache_max_entries,
            api_key: if names == Names::OrReferenceData {
                reader.optional_secret("REFERENCE_DATA_API_KEY")
            } else {
                None
            },
        }
    }
}

/// The base URL. With a token to send it has to be `https` (§13.3).
fn read_base_url(reader: &mut Reader, name: &'static str, with_token: bool) -> Option<String> {
    let url = reader
        .optional_string(name)
        .map(|url| url.trim_end_matches('/').to_owned())?;
    let wanted = match parse_base_url(&url, "") {
        Err(_) => "an http:// or https:// URL with a host",
        Ok((false, ..)) if with_token => {
            "an https:// URL, because LOOKUP_SERVICE_AUDIENCE is set and a token is sent"
        }
        Ok(_) => return Some(url),
    };
    // What comes before an `@` can be a password.
    let shown = if url.contains('@') {
        "(not shown)".to_owned()
    } else {
        url
    };
    reader.invalid(name, wanted, shown);
    None
}

/// A number of seconds, which may be fractional.
fn seconds(reader: &mut Reader, name: &str, wanted: &'static str, default: Duration) -> Duration {
    let value: f64 = reader.parse_or(name, wanted, default.as_secs_f64());
    Duration::try_from_secs_f64(value).unwrap_or_else(|_| {
        reader.invalid(name, wanted, value.to_string());
        default
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_documented_ones() {
        // spec/20-lookup-service.md §13.2.
        let none: [(&str, &str); 0] = [];
        let config = Config::from_pairs(Names::Lookup, none).unwrap();
        assert!(config.base_url.is_none() && config.audience.is_none());
        assert_eq!(config.timeout, Duration::from_secs(2));
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.backoff_seconds.to_string(), "0.5");
        assert_eq!(config.cache_ttl, Duration::ZERO);
        assert_eq!(config.cache_max_entries, 1000);
    }

    #[test]
    fn the_old_names_are_read_only_where_they_were_used_and_only_when_needed() {
        let pairs = [
            ("REFERENCE_DATA_API_BASE_URL", "http://old"),
            ("REFERENCE_DATA_API_KEY", "k3y"),
            ("REFERENCE_DATA_API_MAX_RETRIES", "1"),
            ("LOOKUP_SERVICE_MAX_RETRIES", "7"),
        ];
        let pims = Config::from_pairs(Names::OrReferenceData, pairs).unwrap();
        assert_eq!(pims.base_url.as_deref(), Some("http://old"));
        assert_eq!(pims.max_retries, 7, "the current name wins");
        assert!(pims.api_key.is_some());
        assert!(!format!("{pims:?}").contains("k3y"), "never printed");

        let other = Config::from_pairs(Names::Lookup, pairs).unwrap();
        assert!(other.base_url.is_none() && other.api_key.is_none());
    }

    #[test]
    fn every_problem_is_reported_under_the_name_that_was_set() {
        let errors = Config::from_pairs(
            Names::OrReferenceData,
            [
                ("LOOKUP_SERVICE_URL", "lookup-service:8080"),
                ("REFERENCE_DATA_API_TIMEOUT_SECONDS", "0"),
                ("REFERENCE_DATA_API_MAX_RETRIES", "x"),
                ("LOOKUP_SERVICE_RETRY_BACKOFF_SECONDS", "-1"),
                ("LOOKUP_CLIENT_CACHE_TTL_SECONDS", "NaN"),
                ("LOOKUP_CLIENT_CACHE_MAX_ENTRIES", "0"),
            ],
        )
        .unwrap_err();
        assert_eq!(errors.len(), 6, "{errors}");
        assert!(
            errors
                .to_string()
                .contains("REFERENCE_DATA_API_TIMEOUT_SECONDS"),
            "{errors}"
        );
    }

    #[test]
    fn a_token_is_never_sent_in_the_clear() {
        // spec/20-lookup-service.md §13.3.
        let with = |url| {
            Config::from_pairs(
                Names::Lookup,
                [
                    ("LOOKUP_SERVICE_URL", url),
                    ("LOOKUP_SERVICE_AUDIENCE", "api://abc"),
                ],
            )
        };
        assert!(with("https://lookup.example").is_ok());
        let error = with("http://lookup.example").unwrap_err().to_string();
        assert!(error.contains("https://"), "{error}");
        let error = with("https://user:hunter2@lookup.example").unwrap_err();
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }
}
