//! The environment.
//!
//! Implements `spec/10-senders.md` §8.7. Upstream: `rest_sender/app_config.py`.
//!
//! The names are `REST_*`. Each that existed when this service only spoke to
//! Promptly is also read as `FHIR_*`, so a deployment can change its settings
//! after its image.

use std::net::SocketAddr;
use std::time::Duration;

use ihb_config::{ConfigErrors, Reader, Secret};
use ihb_sender::config::Ingress;

use crate::assertion::Signer;
use crate::auth::{
    ASSERTED_TOKEN_REFRESH_MARGIN_SECONDS, Auth, DEFAULT_ASSERTED_TOKEN_LIFETIME_SECONDS,
    DEFAULT_TOKEN_LIFETIME_SECONDS, Grant, TOKEN_REFRESH_MARGIN_SECONDS, TokenEndpoint,
};
use crate::client::{Profile, Settings};

/// Which credentials are configured (`spec/10-senders.md` §8.3).
#[derive(Debug, Clone)]
pub enum AuthConfig {
    /// `REST_AUTH_MODE=api_key`, with `REST_API_KEY`.
    ApiKey(Secret),
    /// `REST_AUTH_MODE=oauth2`.
    OAuth2 {
        /// `REST_OAUTH_TOKEN_URL`.
        token_url: String,
        /// `REST_OAUTH_CLIENT_ID`.
        client_id: String,
        /// `REST_OAUTH_CLIENT_SECRET`.
        client_secret: Secret,
        /// `REST_OAUTH_SCOPE`.
        scope: String,
    },
    /// `REST_AUTH_MODE=oauth2_jwt_bearer` (`§8.3a`).
    JwtBearer {
        /// `REST_OAUTH_TOKEN_URL`.
        token_url: String,
        /// `REST_OAUTH_CONSUMER_KEY`.
        consumer_key: String,
        /// `REST_OAUTH_PRIVATE_KEY`, a PEM.
        private_key: Secret,
        /// `REST_TOKEN_DEFAULT_TTL_SECONDS`.
        default_lifetime_seconds: u32,
        /// `REST_TOKEN_REFRESH_MARGIN_SECONDS`.
        refresh_margin_seconds: u32,
    },
}

impl AuthConfig {
    /// What `REST_AUTH_MODE` calls it.
    #[must_use]
    pub const fn mode(&self) -> &'static str {
        match self {
            Self::ApiKey(_) => "api_key",
            Self::OAuth2 { .. } => "oauth2",
            Self::JwtBearer { .. } => "oauth2_jwt_bearer",
        }
    }

    /// Where the credentials are sent for a token, when they are.
    fn token_url(&self) -> Option<&str> {
        match self {
            Self::ApiKey(_) => None,
            Self::OAuth2 { token_url, .. } | Self::JwtBearer { token_url, .. } => Some(token_url),
        }
    }
}

/// Everything the service reads from the environment.
///
/// # Examples
///
/// ```
/// use rest_sender::AppConfig;
///
/// let config = AppConfig::from_pairs([
///     ("REST_ENDPOINT_URL", "https://promptly.example/fhir/r4/$process-message"),
///     ("REST_API_KEY", "k"),
///     ("INGRESS_QUEUE_NAME", "q"),
///     ("INGRESS_SESSION_ID", "s"),
///     ("WORKFLOW_ID", "w"),
///     ("MICROSERVICE_ID", "m"),
///     ("HEALTH_BOARD", "h"),
///     ("PEER_SERVICE", "p"),
/// ])?;
/// assert_eq!(config.max_batch_size, 1);
/// assert_eq!(config.settings.profile.as_str(), "fhir_async");
/// # Ok::<(), ihb_config::ConfigErrors>(())
/// ```
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// `SERVICE_BUS_CONNECTION_STRING`.
    pub connection_string: Option<Secret>,
    /// `SERVICE_BUS_NAMESPACE`.
    pub namespace: Option<String>,
    /// `INGRESS_QUEUE_NAME`, or `INGRESS_TOPIC_NAME` with
    /// `INGRESS_SUBSCRIPTION_NAME`; and `INGRESS_SESSION_ID`, which is
    /// required: the shared receiver renews locks only for sessions, and a
    /// status poll can outlast the lock duration.
    pub ingress: Ingress,
    /// `MAX_BATCH_SIZE`, default 1. Each message may poll for up to the poll
    /// timeout, and a renewed lock is capped at five minutes.
    pub max_batch_size: u32,
    /// `REST_ENDPOINT_URL`. Required.
    pub endpoint_url: String,
    /// The credentials.
    pub auth: AuthConfig,
    /// The client's tunables.
    pub settings: Settings,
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
}

impl AppConfig {
    /// Read from the process environment.
    ///
    /// # Errors
    ///
    /// Every problem found, together (`spec/02-configuration.md` §1.4).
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

    /// The credentials as a live [`Auth`].
    ///
    /// # Errors
    ///
    /// A message when the key is blank, the private key cannot be used or the
    /// token URL is not `https`; [`AppConfig::from_pairs`] has already refused
    /// all three.
    pub fn build_auth(&self) -> Result<Auth, String> {
        let endpoint = |url: &str, lifetime: f64, margin: f64| -> Result<TokenEndpoint, String> {
            Ok(TokenEndpoint {
                url: url.to_string(),
                timeout: Duration::try_from_secs_f64(self.settings.timeout_seconds)
                    .map_err(|_| "the timeout is not a valid duration".to_string())?,
                allow_insecure_http: self.settings.allow_insecure_http,
                default_lifetime_seconds: lifetime,
                refresh_margin_seconds: margin,
            })
        };
        match &self.auth {
            AuthConfig::ApiKey(key) => Auth::api_key(key.clone()),
            AuthConfig::OAuth2 {
                token_url,
                client_id,
                client_secret,
                scope,
            } => Auth::oauth2(
                endpoint(
                    token_url,
                    DEFAULT_TOKEN_LIFETIME_SECONDS,
                    TOKEN_REFRESH_MARGIN_SECONDS,
                )?,
                Grant::ClientSecret {
                    client_id: client_id.clone(),
                    client_secret: client_secret.clone(),
                    scope: scope.clone(),
                },
            ),
            AuthConfig::JwtBearer {
                token_url,
                consumer_key,
                private_key,
                default_lifetime_seconds,
                refresh_margin_seconds,
            } => Auth::oauth2(
                endpoint(
                    token_url,
                    f64::from(*default_lifetime_seconds),
                    f64::from(*refresh_margin_seconds),
                )?,
                Grant::SignedAssertion {
                    consumer_key: consumer_key.clone(),
                    signer: Signer::from_pem(private_key)?,
                },
            ),
        }
    }

    /// The shared body of the constructors.
    fn read(mut reader: Reader) -> Result<Self, ConfigErrors> {
        let settings = read_settings(&mut reader);
        let auth = read_auth(&mut reader);
        let allowed = |url: &str| {
            let url = url.to_ascii_lowercase();
            url.starts_with("https://")
                || (settings.allow_insecure_http && url.starts_with("http://"))
        };
        if auth
            .token_url()
            .is_some_and(|url| !url.is_empty() && !allowed(url))
        {
            reader.conflict(
                "REST_OAUTH_TOKEN_URL must use HTTPS (plain HTTP only with REST_ALLOW_INSECURE_HTTP=true)",
            );
        }
        let endpoint_url =
            reader.required_string(either(&reader, "REST_ENDPOINT_URL", "FHIR_ENDPOINT_URL"));
        // The client has never sent them, and the start-up line showed them.
        for (name, url) in [
            ("REST_ENDPOINT_URL", endpoint_url.as_str()),
            ("REST_OAUTH_TOKEN_URL", auth.token_url().unwrap_or_default()),
        ] {
            if ihb_config::has_credentials(url) {
                reader.conflict(format!(
                    "{name} must not have a user name or password in it"
                ));
            }
        }
        if !endpoint_url.is_empty() && !allowed(&endpoint_url) {
            reader.conflict(
                "REST_ENDPOINT_URL must use HTTPS (plain HTTP only with REST_ALLOW_INSECURE_HTTP=true)",
            );
        }

        let ingress = Ingress::from_reader(&mut reader);
        // Optional to the shared ingress, required here (§8.7).
        let _ = reader.required_string("INGRESS_SESSION_ID");

        let health_port: Option<u16> = reader.optional_positive_integer("HEALTH_CHECK_PORT");
        let health_check = ihb_config::socket_address(
            &mut reader,
            "HEALTH_CHECK_HOST",
            ihb_health::DEFAULT_HOST,
            health_port.unwrap_or(ihb_health::DEFAULT_PORT),
        );

        let config = Self {
            connection_string: ihb_config::optional_secret(
                &mut reader,
                "SERVICE_BUS_CONNECTION_STRING",
            ),
            namespace: reader.optional_string("SERVICE_BUS_NAMESPACE"),
            ingress,
            max_batch_size: reader
                .optional_positive_integer("MAX_BATCH_SIZE")
                .unwrap_or(1),
            endpoint_url,
            auth,
            settings,
            workflow_id: reader.required_string("WORKFLOW_ID"),
            microservice_id: reader.required_string("MICROSERVICE_ID"),
            health_board: reader.required_string("HEALTH_BOARD"),
            peer_service: reader.required_string("PEER_SERVICE"),
            health_check,
        };

        reader.finish_with(config)
    }
}

/// The name to read: `name`, unless only `legacy` has a value.
///
/// A problem is then reported under the name the operator set, and a missing
/// setting under the current one.
fn either(reader: &Reader, name: &'static str, legacy: &'static str) -> &'static str {
    // `raw` reads a blank value as unset.
    if reader.raw(legacy).is_some() && reader.raw(name).is_none() {
        legacy
    } else {
        name
    }
}

/// The credentials, one mechanism per environment (`§8.3`).
fn read_auth(reader: &mut Reader) -> AuthConfig {
    let mode_name = either(reader, "REST_AUTH_MODE", "FHIR_AUTH_MODE");
    let mode = reader.string_or(mode_name, "api_key").to_ascii_lowercase();
    let token_url = either(reader, "REST_OAUTH_TOKEN_URL", "FHIR_OAUTH_TOKEN_URL");
    match mode.as_str() {
        "api_key" => {
            let name = either(reader, "REST_API_KEY", "FHIR_API_KEY");
            AuthConfig::ApiKey(ihb_config::required_secret(reader, name))
        }
        "oauth2" => {
            let id = either(reader, "REST_OAUTH_CLIENT_ID", "FHIR_OAUTH_CLIENT_ID");
            let secret = either(
                reader,
                "REST_OAUTH_CLIENT_SECRET",
                "FHIR_OAUTH_CLIENT_SECRET",
            );
            let scope = either(reader, "REST_OAUTH_SCOPE", "FHIR_OAUTH_SCOPE");
            AuthConfig::OAuth2 {
                token_url: reader.required_string(token_url),
                client_id: reader.required_string(id),
                client_secret: ihb_config::required_secret(reader, secret),
                scope: reader.required_string(scope),
            }
        }
        "oauth2_jwt_bearer" => {
            let private_key = ihb_config::required_secret(reader, "REST_OAUTH_PRIVATE_KEY");
            // Found now rather than at the first message.
            if !private_key.expose().is_empty()
                && let Err(wanted) = Signer::from_pem(&private_key)
            {
                reader.conflict(format!("REST_OAUTH_PRIVATE_KEY must be {wanted}"));
            }
            AuthConfig::JwtBearer {
                token_url: reader.required_string(token_url),
                consumer_key: reader.required_string("REST_OAUTH_CONSUMER_KEY"),
                private_key,
                default_lifetime_seconds: reader
                    .optional_positive_integer("REST_TOKEN_DEFAULT_TTL_SECONDS")
                    .unwrap_or(DEFAULT_ASSERTED_TOKEN_LIFETIME_SECONDS),
                refresh_margin_seconds: reader
                    .optional_positive_integer("REST_TOKEN_REFRESH_MARGIN_SECONDS")
                    .unwrap_or(ASSERTED_TOKEN_REFRESH_MARGIN_SECONDS),
            }
        }
        other => {
            reader.invalid(
                mode_name,
                "api_key, oauth2 or oauth2_jwt_bearer",
                other.to_string(),
            );
            AuthConfig::ApiKey(Secret::new(""))
        }
    }
}

/// The client's tunables.
fn read_settings(reader: &mut Reader) -> Settings {
    let defaults = Settings::default();
    let name = reader.string_or("REST_SENDER_PROFILE", defaults.profile.as_str());
    let profile = Profile::parse(&name).unwrap_or_else(|| {
        reader.invalid("REST_SENDER_PROFILE", "fhir_async or cdr_hl7_b64", name);
        defaults.profile
    });
    let insecure = either(
        reader,
        "REST_ALLOW_INSECURE_HTTP",
        "FHIR_ALLOW_INSECURE_HTTP",
    );
    let attempts = either(reader, "REST_MAX_ATTEMPTS", "FHIR_MAX_ATTEMPTS");
    let mut seconds = |name, legacy, default| {
        let name = either(reader, name, legacy);
        positive(reader, name, default)
    };
    let timeout_seconds = seconds(
        "REST_TIMEOUT_SECONDS",
        "FHIR_TIMEOUT_SECONDS",
        defaults.timeout_seconds,
    );
    let backoff_seconds = seconds(
        "REST_BACKOFF_SECONDS",
        "FHIR_BACKOFF_SECONDS",
        defaults.backoff_seconds,
    );
    let max_retry_after_seconds = seconds(
        "REST_MAX_RETRY_AFTER_SECONDS",
        "FHIR_MAX_RETRY_AFTER_SECONDS",
        defaults.max_retry_after_seconds,
    );
    let poll_interval_seconds = seconds(
        "REST_POLL_INTERVAL_SECONDS",
        "FHIR_POLL_INTERVAL_SECONDS",
        defaults.poll_interval_seconds,
    );
    let poll_timeout_seconds = seconds(
        "REST_POLL_TIMEOUT_SECONDS",
        "FHIR_POLL_TIMEOUT_SECONDS",
        defaults.poll_timeout_seconds,
    );
    Settings {
        profile,
        timeout_seconds,
        max_attempts: reader
            .optional_positive_integer(attempts)
            .unwrap_or(defaults.max_attempts),
        backoff_seconds,
        max_retry_after_seconds,
        poll_interval_seconds,
        poll_timeout_seconds,
        // Only the literal `true`, as upstream.
        allow_insecure_http: reader
            .raw(insecure)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true")),
    }
}

/// A positive finite number, defaulting when absent.
///
/// Unparseable or non-positive is a startup failure, as upstream's
/// `_read_positive_number`.
fn positive(reader: &mut Reader, name: &str, default: f64) -> f64 {
    let Some(raw) = reader.raw(name).map(str::to_string) else {
        return default;
    };
    match raw.trim().parse::<f64>() {
        Ok(number) if number.is_finite() && number > 0.0 => number,
        _ => {
            reader.invalid(name, "a positive number", raw);
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "REST_ENDPOINT_URL",
                "https://p.example/fhir/r4/$process-message",
            ),
            ("REST_API_KEY", "key-1"),
            ("INGRESS_QUEUE_NAME", "q"),
            ("INGRESS_SESSION_ID", "wpas-to-proms"),
            ("WORKFLOW_ID", "wpas-to-proms"),
            ("MICROSERVICE_ID", "rest-sender"),
            ("HEALTH_BOARD", "PROMS"),
            ("PEER_SERVICE", "PROMPTLY"),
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
    fn the_defaults_are_the_upstream_ones() {
        // spec/10-senders.md §8.7.
        let config = with(&[]).unwrap();
        assert_eq!(config.max_batch_size, 1);
        assert_eq!(config.settings, Settings::default());
        assert!((config.settings.timeout_seconds - 30.0).abs() < f64::EPSILON);
        assert_eq!(config.settings.max_attempts, 3);
        assert!(matches!(config.auth, AuthConfig::ApiKey(_)));
    }

    #[test]
    fn every_problem_is_reported_together() {
        let errors = AppConfig::from_pairs([("REST_AUTH_MODE", "basic")]).unwrap_err();
        let text = errors.to_string();
        for name in [
            "REST_AUTH_MODE",
            "REST_ENDPOINT_URL",
            "INGRESS_QUEUE_NAME",
            "INGRESS_SESSION_ID",
            "WORKFLOW_ID",
        ] {
            assert!(text.contains(name), "{name} in {text}");
        }
    }

    #[test]
    fn api_key_mode_needs_the_key_and_oauth_mode_needs_its_four() {
        let pairs: Vec<_> = valid()
            .into_iter()
            .filter(|(name, _)| *name != "REST_API_KEY")
            .collect();
        assert!(
            AppConfig::from_pairs(pairs.clone())
                .unwrap_err()
                .to_string()
                .contains("REST_API_KEY")
        );

        let mut oauth = pairs;
        oauth.push(("REST_AUTH_MODE", "OAuth2"));
        let text = AppConfig::from_pairs(oauth.clone())
            .unwrap_err()
            .to_string();
        for name in [
            "REST_OAUTH_TOKEN_URL",
            "REST_OAUTH_CLIENT_ID",
            "REST_OAUTH_CLIENT_SECRET",
            "REST_OAUTH_SCOPE",
        ] {
            assert!(text.contains(name), "{name}");
        }

        oauth.extend([
            ("REST_OAUTH_TOKEN_URL", "https://auth.example/t"),
            ("REST_OAUTH_CLIENT_ID", "i"),
            ("REST_OAUTH_CLIENT_SECRET", "s"),
            ("REST_OAUTH_SCOPE", "target-entity:1"),
        ]);
        let config = AppConfig::from_pairs(oauth).unwrap();
        assert!(config.build_auth().is_ok());
    }

    #[test]
    fn a_url_with_a_password_in_it_is_refused_and_not_shown() {
        // `spec/10-senders.md` §8.4 (a).
        let error = with(&[("REST_ENDPOINT_URL", "https://bob:hunter2@h/x")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("REST_ENDPOINT_URL"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn plain_http_is_refused_unless_explicitly_allowed() {
        // spec/10-senders.md §8.4.
        let local = [("REST_ENDPOINT_URL", "http://mock:8080/x")];
        assert!(with(&local).is_err());
        let mut allowed = local.to_vec();
        allowed.push(("REST_ALLOW_INSECURE_HTTP", "true"));
        // The later pair wins for a duplicate name, as in the environment.
        assert!(with(&allowed).is_ok());
        let mut yes = local.to_vec();
        yes.push(("REST_ALLOW_INSECURE_HTTP", "yes"));
        assert!(with(&yes).is_err(), "only the literal true");
    }

    #[test]
    fn a_plain_http_token_endpoint_is_refused() {
        let mut pairs: Vec<_> = valid()
            .into_iter()
            .filter(|(name, _)| *name != "REST_API_KEY")
            .collect();
        pairs.extend([
            ("REST_AUTH_MODE", "oauth2"),
            ("REST_OAUTH_TOKEN_URL", "http://auth/t"),
            ("REST_OAUTH_CLIENT_ID", "i"),
            ("REST_OAUTH_CLIENT_SECRET", "s"),
            ("REST_OAUTH_SCOPE", "x"),
        ]);
        assert!(
            AppConfig::from_pairs(pairs)
                .unwrap_err()
                .to_string()
                .contains("HTTPS")
        );
    }

    #[test]
    fn numbers_must_be_positive_and_parse() {
        for (name, bad) in [
            ("REST_TIMEOUT_SECONDS", "0"),
            ("REST_BACKOFF_SECONDS", "-1"),
            ("REST_POLL_INTERVAL_SECONDS", "soon"),
            ("REST_POLL_TIMEOUT_SECONDS", "inf"),
        ] {
            assert!(with(&[(name, bad)]).is_err(), "{name}={bad}");
        }
        let config = with(&[
            ("REST_POLL_INTERVAL_SECONDS", "1"),
            ("REST_MAX_ATTEMPTS", "5"),
            ("MAX_BATCH_SIZE", "2"),
        ])
        .unwrap();
        assert!((config.settings.poll_interval_seconds - 1.0).abs() < f64::EPSILON);
        assert_eq!(config.settings.max_attempts, 5);
        assert_eq!(config.max_batch_size, 2);
    }

    #[test]
    fn a_setting_is_read_by_its_old_name_only_when_the_new_one_is_not_set() {
        // spec/10-senders.md §8.7, upstream `_read_env_any`.
        let old: Vec<_> = valid()
            .into_iter()
            .map(|(name, value)| (name.replace("REST_", "FHIR_"), value))
            .chain([("FHIR_POLL_INTERVAL_SECONDS".to_string(), "7")])
            .collect();
        let config = AppConfig::from_pairs(old.clone()).unwrap();
        assert!((config.settings.poll_interval_seconds - 7.0).abs() < f64::EPSILON);
        assert!(config.endpoint_url.starts_with("https://p.example/"));

        let both = |new: &'static str| {
            let mut pairs = old.clone();
            pairs.push(("REST_POLL_INTERVAL_SECONDS".to_string(), new));
            AppConfig::from_pairs(pairs)
        };
        let interval = |new| both(new).unwrap().settings.poll_interval_seconds;
        assert!((interval("9") - 9.0).abs() < f64::EPSILON);
        assert!(
            (interval("  ") - 7.0).abs() < f64::EPSILON,
            "blank is unset"
        );

        // Reported under the name that was set.
        let error = with(&[("FHIR_MAX_ATTEMPTS", "0")]).unwrap_err().to_string();
        assert!(error.contains("FHIR_MAX_ATTEMPTS"), "{error}");
    }

    #[test]
    fn the_cdr_profile_takes_a_topic_and_a_signed_assertion() {
        // spec/10-senders.md §8.3a and §8.9; upstream `wds-cdr-sender.env`.
        let (key, _) = crate::assertion::test_support::key();
        let pem = crate::assertion::test_support::pem("PRIVATE KEY", &key);
        let cdr = |private_key: &str, extra: &[(&str, &str)]| {
            let mut pairs: Vec<(String, String)> = [
                ("REST_SENDER_PROFILE", "CDR_HL7_B64"),
                ("REST_ENDPOINT_URL", "https://gateway.example/cdr/hl7v2/v0"),
                ("REST_AUTH_MODE", "oauth2_jwt_bearer"),
                ("REST_OAUTH_TOKEN_URL", "https://gateway.example/token"),
                ("REST_OAUTH_CONSUMER_KEY", "consumer"),
                ("REST_OAUTH_PRIVATE_KEY", private_key),
                ("INGRESS_TOPIC_NAME", "t"),
                ("INGRESS_SUBSCRIPTION_NAME", "s"),
                ("INGRESS_SESSION_ID", "wds-to-cdr"),
                ("WORKFLOW_ID", "wds-to-cdr"),
                ("MICROSERVICE_ID", "wds-cdr-sender"),
                ("HEALTH_BOARD", "WDS"),
                ("PEER_SERVICE", "CDR"),
            ]
            .iter()
            .chain(extra)
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
            pairs.retain(|(_, value)| value != "-");
            AppConfig::from_pairs(pairs)
        };

        let config = cdr(&pem, &[]).unwrap();
        assert_eq!(config.settings.profile, Profile::CdrHl7Base64);
        assert_eq!(config.ingress.entity(), "t/s");
        assert_eq!(config.ingress.session_id(), Some("wds-to-cdr"));
        assert_eq!(config.auth.mode(), "oauth2_jwt_bearer");
        config.build_auth().unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains(pem.lines().nth(1).unwrap()));

        let error = cdr("not-a-key", &[]).unwrap_err().to_string();
        assert!(error.contains("REST_OAUTH_PRIVATE_KEY must be"), "{error}");
        assert!(!error.contains("not-a-key"), "{error}");
        for (name, bad) in [
            ("REST_TOKEN_DEFAULT_TTL_SECONDS", "0"),
            ("REST_TOKEN_REFRESH_MARGIN_SECONDS", "soon"),
            ("REST_SENDER_PROFILE", "soap"),
            ("INGRESS_QUEUE_NAME", "q"),
        ] {
            assert!(cdr(&pem, &[(name, bad)]).is_err(), "{name}={bad}");
        }
    }

    #[test]
    fn secrets_do_not_appear_in_debug_output() {
        let text = format!("{:?}", with(&[]).unwrap());
        assert!(!text.contains("key-1"), "{text}");
    }
}
