//! Authentication.
//!
//! Implements `spec/10-senders.md` §8.3 and §8.3a. Upstream:
//! `rest_sender/auth.py`.
//!
//! The IG allows exactly one mechanism per environment: an API key in
//! `X-API-Key` (active today), or an `OAuth2` client-credentials bearer token
//! (the target), which replaces the key.

use std::fmt::Write as _;
use std::time::Duration;

use ihb_config::Secret;
use ihb_runtime::float;

use crate::assertion::{ASSERTION_TYPE, Signer};
use crate::client::Clock;
use crate::error::DeliveryError;
use crate::http::{Method, Request, Transport};

/// How long a token is assumed to live when the endpoint does not say.
pub const DEFAULT_TOKEN_LIFETIME_SECONDS: f64 = 3600.0;

/// A token is refreshed this long before it expires.
pub const TOKEN_REFRESH_MARGIN_SECONDS: f64 = 60.0;

/// `REST_TOKEN_DEFAULT_TTL_SECONDS`: as above, for the signed assertion mode.
pub const DEFAULT_ASSERTED_TOKEN_LIFETIME_SECONDS: u32 = 1800;

/// `REST_TOKEN_REFRESH_MARGIN_SECONDS`: as above, for the signed assertion mode.
pub const ASSERTED_TOKEN_REFRESH_MARGIN_SECONDS: u32 = 120;

/// The credentials in use.
#[derive(Debug)]
pub enum Auth {
    /// `X-API-Key`.
    ApiKey(Secret),
    /// A bearer token fetched from a token endpoint.
    OAuth2(OAuth2),
}

/// Where tokens come from, and how long one is trusted.
#[derive(Debug, Clone)]
pub struct TokenEndpoint {
    /// `REST_OAUTH_TOKEN_URL`.
    pub url: String,
    /// Bounds the token request.
    pub timeout: Duration,
    /// Whether plain `http` is allowed (local mocks only).
    pub allow_insecure_http: bool,
    /// How long a token lives when the endpoint does not say.
    pub default_lifetime_seconds: f64,
    /// How long before it expires a token is replaced.
    pub refresh_margin_seconds: f64,
}

/// How this client proves who it is to the token endpoint.
#[derive(Debug)]
pub enum Grant {
    /// `oauth2`: a shared secret.
    ClientSecret {
        /// `REST_OAUTH_CLIENT_ID`.
        client_id: String,
        /// `REST_OAUTH_CLIENT_SECRET`; never printed.
        client_secret: Secret,
        /// `REST_OAUTH_SCOPE`.
        scope: String,
    },
    /// `oauth2_jwt_bearer`: an assertion it signs (`§8.3a`).
    SignedAssertion {
        /// `REST_OAUTH_CONSUMER_KEY`.
        consumer_key: String,
        /// `REST_OAUTH_PRIVATE_KEY`; never printed.
        signer: Signer,
    },
}

/// A bearer token source with a cached token.
#[derive(Debug)]
pub struct OAuth2 {
    /// Where tokens come from.
    endpoint: TokenEndpoint,
    /// What is presented there.
    grant: Grant,
    /// The cached token, discarded on a `401`.
    token: Option<Secret>,
    /// When the cached token expires, on the [`Clock`]'s scale.
    expires_at: f64,
}

impl Auth {
    /// An API key.
    ///
    /// # Errors
    ///
    /// A message when the key is blank.
    pub fn api_key(key: Secret) -> Result<Self, String> {
        if key.expose().trim().is_empty() {
            return Err("API key must not be empty".to_string());
        }
        Ok(Self::ApiKey(key))
    }

    /// A bearer token source.
    ///
    /// # Errors
    ///
    /// A message when the endpoint is not `https` (or `http` where that is
    /// allowed): the credentials are sent to it.
    pub fn oauth2(endpoint: TokenEndpoint, grant: Grant) -> Result<Self, String> {
        let url = endpoint.url.to_ascii_lowercase();
        if !(url.starts_with("https://")
            || (endpoint.allow_insecure_http && url.starts_with("http://")))
        {
            return Err("OAuth2 token endpoint must use HTTPS".to_string());
        }
        Ok(Self::OAuth2(OAuth2 {
            endpoint,
            grant,
            token: None,
            expires_at: 0.0,
        }))
    }

    /// The headers for the next request, fetching a token first when the
    /// cached one is missing or about to expire.
    ///
    /// # Errors
    ///
    /// [`DeliveryError::Authorization`] when the token endpoint rejects the
    /// client; [`DeliveryError::Transient`] when it cannot be reached or
    /// answers unreadably.
    pub async fn headers<T: Transport, C: Clock>(
        &mut self,
        transport: &mut T,
        clock: &C,
        deadline: Option<f64>,
    ) -> Result<Vec<(String, String)>, DeliveryError> {
        match self {
            Self::ApiKey(key) => Ok(vec![("X-API-Key".to_string(), key.expose().to_string())]),
            Self::OAuth2(oauth) => {
                if oauth.token.is_none()
                    // An expiry that cannot be computed is an expired token.
                    || float::sub(oauth.expires_at, oauth.endpoint.refresh_margin_seconds)
                        .is_none_or(|refresh_at| clock.now() >= refresh_at)
                {
                    oauth.fetch(transport, clock, deadline).await?;
                }
                let token = oauth.token.as_ref().map_or("", Secret::expose);
                Ok(vec![(
                    "Authorization".to_string(),
                    format!("Bearer {token}"),
                )])
            }
        }
    }

    /// Discard cached credentials after a `401`. `true` when a retry with
    /// fresh credentials is worthwhile (only a token can be refreshed).
    pub fn invalidate(&mut self) -> bool {
        match self {
            Self::ApiKey(_) => false,
            Self::OAuth2(oauth) => {
                oauth.token = None;
                true
            }
        }
    }
}

impl OAuth2 {
    /// The token request's body.
    fn form<C: Clock>(&self, clock: &C) -> Result<String, DeliveryError> {
        let fields = match &self.grant {
            Grant::ClientSecret {
                client_id,
                client_secret,
                scope,
            } => vec![
                ("client_id", client_id.clone()),
                ("client_secret", client_secret.expose().to_string()),
                ("scope", scope.clone()),
            ],
            Grant::SignedAssertion {
                consumer_key,
                signer,
            } => {
                // Signed afresh for each request: an assertion lasts minutes,
                // and the gateway may refuse one it has seen.
                let assertion = clock
                    .unix_seconds()
                    .ok_or_else(|| "the system clock is set before 1970".to_string())
                    .and_then(|now| signer.assertion(consumer_key, &self.endpoint.url, now))
                    .map_err(DeliveryError::Transient)?;
                vec![
                    ("client_assertion_type", ASSERTION_TYPE.to_string()),
                    ("client_assertion", assertion),
                ]
            }
        };
        Ok(
            std::iter::once(("grant_type", "client_credentials".to_string()))
                .chain(fields)
                .map(|(key, value)| format!("{key}={}", form_encode(&value)))
                .collect::<Vec<_>>()
                .join("&"),
        )
    }

    /// Request a token and cache it with its expiry, respecting any polling deadline.
    async fn fetch<T: Transport, C: Clock>(
        &mut self,
        transport: &mut T,
        clock: &C,
        deadline: Option<f64>,
    ) -> Result<(), DeliveryError> {
        let mut timeout_secs = self.endpoint.timeout.as_secs_f64();
        if let Some(deadline) = deadline {
            let remaining = float::sub(deadline, clock.now()).unwrap_or(0.0);
            if remaining <= 0.0 {
                return Err(DeliveryError::Transient(
                    "Polling deadline reached before token refresh could start".to_string(),
                ));
            }
            timeout_secs = timeout_secs.min(remaining);
        }
        let timeout = Duration::try_from_secs_f64(timeout_secs.max(0.001)).map_err(|_| {
            DeliveryError::Transient("the token timeout is not a valid duration".to_string())
        })?;

        let form = self.form(clock)?;
        let response = transport
            .send(Request {
                method: Method::Post,
                url: self.endpoint.url.clone(),
                headers: vec![(
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                )],
                body: Some(form.into_bytes()),
                timeout,
            })
            .await
            .map_err(|error| DeliveryError::Transient(format!("Token request failed: {error}")))?;

        if matches!(response.status, 400 | 401 | 403) {
            return Err(DeliveryError::Authorization {
                status: response.status,
                detail: "Token endpoint rejected the client credentials".to_string(),
            });
        }
        if response.status != 200 {
            return Err(DeliveryError::Transient(format!(
                "Token endpoint returned HTTP {}",
                response.status
            )));
        }

        let unreadable = || {
            DeliveryError::Transient("Token endpoint returned an unreadable response".to_string())
        };
        let payload = response.json().ok_or_else(unreadable)?;
        let token = payload
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(unreadable)?;
        let lifetime = match payload.get("expires_in") {
            None => self.endpoint.default_lifetime_seconds,
            Some(serde_json::Value::Number(number)) => number.as_f64().ok_or_else(unreadable)?,
            Some(serde_json::Value::String(text)) => {
                text.trim().parse::<f64>().map_err(|_| unreadable())?
            }
            Some(_) => return Err(unreadable()),
        };

        // A lifetime that makes the expiry not a number is an unreadable answer.
        let expires_at = float::add(clock.now(), lifetime).ok_or_else(unreadable)?;
        self.token = Some(Secret::new(token));
        self.expires_at = expires_at;
        tracing::info!(
            lifetime_seconds = lifetime,
            "obtained an OAuth2 access token"
        );
        Ok(())
    }
}

/// `application/x-www-form-urlencoded` for one key or value.
fn form_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// Building one mode by itself.
#[cfg(test)]
pub mod test_support {
    use super::{Auth, Duration, Grant, Secret, TokenEndpoint};
    use super::{DEFAULT_TOKEN_LIFETIME_SECONDS, TOKEN_REFRESH_MARGIN_SECONDS};

    /// The `oauth2` mode, as [`crate::AppConfig::build_auth`] makes it.
    ///
    /// # Errors
    ///
    /// As [`Auth::oauth2`].
    pub fn by_secret(
        url: &str,
        client_id: &str,
        client_secret: Secret,
        scope: &str,
        timeout: Duration,
    ) -> Result<Auth, String> {
        Auth::oauth2(
            TokenEndpoint {
                url: url.to_string(),
                timeout,
                allow_insecure_http: false,
                default_lifetime_seconds: DEFAULT_TOKEN_LIFETIME_SECONDS,
                refresh_margin_seconds: TOKEN_REFRESH_MARGIN_SECONDS,
            },
            Grant::ClientSecret {
                client_id: client_id.to_string(),
                client_secret,
                scope: scope.to_string(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::by_secret;
    use super::*;
    use crate::assertion::test_support::{key, pem};
    use crate::client::test_support::{FakeClock, FakeTransport};
    use crate::http::Response;
    use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA512, UnparsedPublicKey};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn token(body: &str) -> Response {
        Response {
            status: 200,
            headers: vec![],
            body: body.as_bytes().to_vec(),
        }
    }

    fn oauth() -> Auth {
        by_secret(
            "https://auth.example/token",
            "id",
            Secret::new("s3cret/+"),
            "target-entity:7",
            Duration::from_secs(5),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn an_api_key_goes_in_x_api_key_and_cannot_be_refreshed() {
        // spec/10-senders.md §8.3.
        let mut auth = Auth::api_key(Secret::new("k")).unwrap();
        let headers = auth
            .headers(&mut FakeTransport::new(vec![]), &FakeClock::new(), None)
            .await
            .unwrap();
        assert_eq!(headers, [("X-API-Key".to_string(), "k".to_string())]);
        assert!(!auth.invalidate());
        assert!(Auth::api_key(Secret::new("  ")).is_err());
    }

    #[tokio::test]
    async fn a_token_is_fetched_once_and_reused_until_near_expiry() {
        let mut transport = FakeTransport::new(vec![
            Ok(token(r#"{"access_token":"t1","expires_in":300}"#)),
            Ok(token(r#"{"access_token":"t2","expires_in":300}"#)),
        ]);
        let clock = FakeClock::new();
        let mut auth = oauth();

        let first = auth.headers(&mut transport, &clock, None).await.unwrap();
        assert_eq!(first[0].1, "Bearer t1");
        let again = auth.headers(&mut transport, &clock, None).await.unwrap();
        assert_eq!(again[0].1, "Bearer t1");
        assert_eq!(transport.sent.len(), 1, "reused");

        // Inside the 60 s refresh margin of a 300 s token.
        clock.advance(250.0);
        let refreshed = auth.headers(&mut transport, &clock, None).await.unwrap();
        assert_eq!(refreshed[0].1, "Bearer t2");
        assert_eq!(transport.sent.len(), 2);
    }

    #[tokio::test]
    async fn the_token_request_is_a_form_with_the_secret_encoded() {
        let mut transport = FakeTransport::new(vec![Ok(token(r#"{"access_token":"t"}"#))]);
        oauth()
            .headers(&mut transport, &FakeClock::new(), None)
            .await
            .unwrap();
        let body = String::from_utf8(transport.sent[0].body.clone().unwrap()).unwrap();
        assert_eq!(
            body,
            "grant_type=client_credentials&client_id=id&client_secret=s3cret%2F%2B&scope=target-entity%3A7"
        );
    }

    #[tokio::test]
    async fn a_rejected_client_is_an_authorization_failure_and_a_server_error_is_transient() {
        for status in [400, 401, 403] {
            let mut transport = FakeTransport::new(vec![Ok(Response {
                status,
                headers: vec![],
                body: vec![],
            })]);
            let error = oauth()
                .headers(&mut transport, &FakeClock::new(), None)
                .await
                .unwrap_err();
            assert!(
                matches!(error, DeliveryError::Authorization { .. }),
                "{status}"
            );
        }
        let mut transport = FakeTransport::new(vec![Ok(Response {
            status: 503,
            headers: vec![],
            body: vec![],
        })]);
        let error = oauth()
            .headers(&mut transport, &FakeClock::new(), None)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            DeliveryError::Transient("Token endpoint returned HTTP 503".to_string())
        );
    }

    #[tokio::test]
    async fn an_unreadable_token_response_is_transient_and_never_echoes_it() {
        for body in [
            "not json",
            r#"{"no_token":1}"#,
            r#"{"access_token":" "}"#,
            r#"{"access_token":"t","expires_in":[]}"#,
            r#"{"access_token":"t","expires_in":"soon"}"#,
        ] {
            let mut transport = FakeTransport::new(vec![Ok(token(body))]);
            let error = oauth()
                .headers(&mut transport, &FakeClock::new(), None)
                .await
                .unwrap_err();
            assert_eq!(
                error,
                DeliveryError::Transient(
                    "Token endpoint returned an unreadable response".to_string()
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn the_token_endpoint_must_be_https_and_invalidate_forces_a_refresh() {
        assert!(
            by_secret(
                "http://auth/t",
                "i",
                Secret::new("s"),
                "x",
                Duration::from_secs(1)
            )
            .is_err()
        );
        assert!(oauth().invalidate());
    }

    /// The `oauth2_jwt_bearer` mode, and the public half of its key.
    fn by_assertion(url: &str, allow_insecure_http: bool) -> (Result<Auth, String>, Vec<u8>) {
        let (private, public) = key();
        let auth = Auth::oauth2(
            TokenEndpoint {
                url: url.to_string(),
                timeout: Duration::from_secs(5),
                allow_insecure_http,
                default_lifetime_seconds: 1800.0,
                refresh_margin_seconds: 120.0,
            },
            Grant::SignedAssertion {
                consumer_key: "consumer".to_string(),
                signer: Signer::from_pem(&Secret::new(pem("PRIVATE KEY", &private))).unwrap(),
            },
        );
        (auth, public)
    }

    #[tokio::test]
    async fn a_signed_assertion_asks_for_a_token() {
        // spec/10-senders.md §8.3a.
        let (auth, public) = by_assertion("https://gateway.example/token", false);
        let mut transport = FakeTransport::new(vec![Ok(token(
            r#"{"access_token":"gateway","expires_in":"3599"}"#,
        ))]);
        let headers = auth
            .unwrap()
            .headers(&mut transport, &FakeClock::new(), None)
            .await
            .unwrap();
        assert_eq!(headers[0].1, "Bearer gateway");

        let sent = &transport.sent[0];
        assert_eq!(sent.url, "https://gateway.example/token");
        let body = String::from_utf8(sent.body.clone().unwrap()).unwrap();
        let assertion = body
            .strip_prefix(
                "grant_type=client_credentials\
                 &client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3A\
                 client-assertion-type%3Ajwt-bearer&client_assertion=",
            )
            .expect("the form Apigee takes");
        let (signed, signature) = assertion.rsplit_once('.').unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA512, &public)
            .verify(
                signed.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .expect("signed with the private key");
    }

    #[tokio::test]
    async fn the_gateway_token_is_replaced_two_minutes_early_and_lives_half_an_hour_unless_told() {
        // Upstream `test_caches_token_using_string_expires_in_...` and
        // `test_falls_back_to_default_ttl_...`.
        for (answer, still_good, too_late) in [
            (
                r#"{"access_token":"t","expires_in":"3599"}"#,
                3400.0,
                3480.0,
            ),
            (r#"{"access_token":"t"}"#, 1600.0, 1681.0),
        ] {
            let mut auth = by_assertion("https://gateway.example/token", false)
                .0
                .unwrap();
            let clock = FakeClock::new();
            let mut transport = FakeTransport::new(vec![Ok(token(answer)), Ok(token(answer))]);
            auth.headers(&mut transport, &clock, None).await.unwrap();
            clock.advance(still_good);
            auth.headers(&mut transport, &clock, None).await.unwrap();
            assert_eq!(transport.sent.len(), 1, "{answer}");
            clock.advance(too_late - still_good);
            auth.headers(&mut transport, &clock, None).await.unwrap();
            assert_eq!(transport.sent.len(), 2, "{answer}");
            assert_ne!(
                transport.sent[0].body, transport.sent[1].body,
                "a fresh assertion each time"
            );
        }
    }

    #[test]
    fn a_plain_http_token_endpoint_is_for_local_mocks_only() {
        assert!(by_assertion("http://mock/token", false).0.is_err());
        assert!(by_assertion("http://mock/token", true).0.is_ok());
        assert!(by_assertion("ftp://mock/token", true).0.is_err());
    }

    #[test]
    fn debug_output_does_not_contain_the_secrets() {
        let text = format!(
            "{:?} {:?}",
            oauth(),
            Auth::api_key(Secret::new("k-9")).unwrap()
        );
        assert!(!text.contains("s3cret"), "{text}");
        assert!(!text.contains("k-9"), "{text}");
    }
}
