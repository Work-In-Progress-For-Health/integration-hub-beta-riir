//! The client: one delivery by either profile, and the retry policy.
//!
//! Implements `spec/10-senders.md` §8.2, §8.4 and §8.9. Upstream:
//! `rest_sender/rest_sender_client.py`.
//!
//! [`Profile::CdrHl7Base64`] is one `POST` and its answer ([`crate::cdr`]).
//! [`Profile::FhirAsync`] is the IG's asynchronous pattern: `POST` the message Bundle; `202 Accepted`
//! carries a status URL; poll that URL until it says how processing ended.
//! Promptly departs from the IG in two ways, and both forms are read
//! (`§8.1a`): the URL may be `statusUrl` in the body, not `Content-Location`,
//! and the answer may be a wrapper around the `OperationOutcome`.
//!
//! **After a `202` the Bundle is never sent again** (`§8.2a`): whatever then
//! goes wrong is [`DeliveryError::Unconfirmed`].
//!
//! Retry policy, for the `POST` and for every poll:
//!
//! | Response | Behaviour |
//! | --- | --- |
//! | `429` | wait `Retry-After` (capped), else the backoff, then retry |
//! | `5xx`, network error, timeout | exponential backoff, up to `max_attempts` |
//! | `401` | one retry with a fresh token if the credentials can refresh, else [`DeliveryError::Authorization`] |
//! | `403` | [`DeliveryError::Authorization`], never retried |
//! | any other `4xx` | [`DeliveryError::Permanent`], never retried |

use std::future::Future;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ihb_runtime::float;

use crate::auth::Auth;
use crate::cdr;
use crate::error::DeliveryError;
use crate::http::{Method, Request, Response, Transport};

/// The media type of every Promptly request and the one asked for in reply.
pub const FHIR_JSON: &str = "application/fhir+json";

/// The longest detail carried into a log line or a dead letter.
pub const MAX_DETAIL_LENGTH: usize = 500;

/// Which receiver this is, and so how a message is delivered to it
/// (`REST_SENDER_PROFILE`, `spec/10-senders.md` §8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// `fhir_async`: a message Bundle to Promptly's `$process-message`.
    #[default]
    FhirAsync,
    /// `cdr_hl7_b64`: an HL7 v2 message to the CDR (`§8.9`).
    CdrHl7Base64,
}

impl Profile {
    /// The profile called `name`, whatever its case.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::FhirAsync, Self::CdrHl7Base64]
            .into_iter()
            .find(|profile| name.trim().eq_ignore_ascii_case(profile.as_str()))
    }

    /// What the environment calls it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FhirAsync => "fhir_async",
            Self::CdrHl7Base64 => "cdr_hl7_b64",
        }
    }

    /// What an operator calls the receiver.
    #[must_use]
    pub const fn receiver(self) -> &'static str {
        match self {
            Self::FhirAsync => "Promptly",
            Self::CdrHl7Base64 => "CDR",
        }
    }

    /// The media type sent and asked for.
    const fn media_type(self) -> &'static str {
        match self {
            Self::FhirAsync => FHIR_JSON,
            Self::CdrHl7Base64 => cdr::JSON,
        }
    }

    /// A log-safe line about an error response (`§8.6`, `§8.9.3`).
    fn summarise(self, response: &Response) -> String {
        match self {
            Self::FhirAsync => summarise_outcome(response),
            Self::CdrHl7Base64 => cdr::summarise_error(response),
        }
    }
}

/// A monotonic clock that can wait, so the policy is tested without waiting.
pub trait Clock: Send + Sync {
    /// Seconds on a monotonic scale.
    fn now(&self) -> f64;

    /// Unix time in whole seconds, for a signed assertion's claims. `None`
    /// when the machine's clock is set before 1970.
    fn unix_seconds(&self) -> Option<u64>;

    /// Wait.
    fn sleep(&mut self, seconds: f64) -> impl Future<Output = ()> + Send;
}

/// The real clock.
#[derive(Debug, Clone)]
pub struct TokioClock {
    /// The zero of this clock's scale.
    start: Instant,
}

impl TokioClock {
    /// A clock that starts now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for TokioClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for TokioClock {
    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn unix_seconds(&self) -> Option<u64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|since| since.as_secs())
    }

    async fn sleep(&mut self, seconds: f64) {
        // A negative wait is no wait; one that is not a finite duration cannot
        // be slept and is not (it was bounded by `max_retry_after_seconds`).
        if let Ok(wait) = Duration::try_from_secs_f64(seconds.max(0.0)) {
            tokio::time::sleep(wait).await;
        }
    }
}

/// The tunables (`spec/10-senders.md` §8.7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// Which receiver, and so which delivery.
    pub profile: Profile,
    /// Per-request timeout, seconds.
    pub timeout_seconds: f64,
    /// Attempts per request for `429`, `5xx` and network errors.
    pub max_attempts: u32,
    /// The first backoff; it doubles each attempt.
    pub backoff_seconds: f64,
    /// The cap on a `Retry-After` wait.
    pub max_retry_after_seconds: f64,
    /// The shortest gap between polls. A `Retry-After` can only lengthen it:
    /// Promptly asks for no more than one poll in ten seconds.
    pub poll_interval_seconds: f64,
    /// The longest to wait for processing to finish.
    pub poll_timeout_seconds: f64,
    /// Whether plain `http` is allowed (local mocks only).
    pub allow_insecure_http: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profile: Profile::default(),
            timeout_seconds: 30.0,
            max_attempts: 3,
            backoff_seconds: 2.0,
            max_retry_after_seconds: 60.0,
            poll_interval_seconds: 10.0,
            poll_timeout_seconds: 120.0,
            allow_insecure_http: false,
        }
    }
}

/// A client for one endpoint.
#[derive(Debug)]
pub struct RestClient<T, C> {
    /// The URL messages are posted to.
    endpoint: String,
    /// The credentials.
    auth: Auth,
    /// The tunables.
    settings: Settings,
    /// How requests are sent.
    transport: T,
    /// How time passes.
    clock: C,
}

impl<T: Transport, C: Clock> RestClient<T, C> {
    /// A client for `endpoint`.
    ///
    /// # Errors
    ///
    /// A message when `max_attempts` is zero or the endpoint is not `https`
    /// (or `http` with `allow_insecure_http`).
    pub fn new(
        endpoint: &str,
        auth: Auth,
        settings: Settings,
        transport: T,
        clock: C,
    ) -> Result<Self, String> {
        if settings.max_attempts < 1 {
            return Err("max_attempts must be at least 1".to_string());
        }
        let lower = endpoint.to_ascii_lowercase();
        if !(lower.starts_with("https://")
            || (settings.allow_insecure_http && lower.starts_with("http://")))
        {
            return Err("REST endpoint must use HTTPS".to_string());
        }
        Ok(Self {
            endpoint: endpoint.to_string(),
            auth,
            settings,
            transport,
            clock,
        })
    }

    /// Which receiver this client delivers to.
    #[must_use]
    pub const fn profile(&self) -> Profile {
        self.settings.profile
    }

    /// Deliver `body` the way the profile says.
    ///
    /// # Errors
    ///
    /// As [`RestClient::send_bundle`] and [`RestClient::send_hl7`].
    pub async fn send(&mut self, body: &str) -> Result<(), DeliveryError> {
        match self.settings.profile {
            Profile::FhirAsync => self.send_bundle(body).await,
            Profile::CdrHl7Base64 => self.send_hl7(body).await,
        }
    }

    /// Store an ER7 message in the CDR (`§8.9`).
    ///
    /// # Errors
    ///
    /// [`DeliveryError::Permanent`]: refused, do not retry.
    /// [`DeliveryError::Authorization`]: the credentials were rejected.
    /// [`DeliveryError::Transient`]: not known to be stored; send it again.
    pub async fn send_hl7(&mut self, message: &str) -> Result<(), DeliveryError> {
        let endpoint = self.endpoint.clone();
        let body = cdr::envelope(message);
        let response = self
            .request(Method::Post, &endpoint, Some(&body), None)
            .await?;
        if !matches!(response.status, 200 | 201) {
            return Err(self.refused(&response));
        }
        let stored = cdr::accepted(&response)?;
        tracing::info!(
            request_id = stored.request_id,
            name = stored.name,
            message_type = stored.message_type,
            create_time = stored.create_time,
            "the CDR stored the message"
        );
        Ok(())
    }

    /// The failure class for a status that is not a success.
    fn refused(&self, response: &Response) -> DeliveryError {
        let status = response.status;
        let detail = self.settings.profile.summarise(response);
        if matches!(status, 401 | 403) {
            DeliveryError::Authorization { status, detail }
        } else {
            DeliveryError::Permanent { status, detail }
        }
    }

    /// Submit a message Bundle and wait for Promptly to finish processing it.
    ///
    /// # Errors
    ///
    /// [`DeliveryError::Permanent`]: rejected, do not retry.
    /// [`DeliveryError::Authorization`]: the credentials were rejected.
    /// [`DeliveryError::Transient`]: not accepted, so it is safe to resend.
    /// [`DeliveryError::Unconfirmed`]: accepted, outcome unknown; never resend.
    pub async fn send_bundle(&mut self, bundle_json: &str) -> Result<(), DeliveryError> {
        let endpoint = self.endpoint.clone();
        let response = self
            .request(Method::Post, &endpoint, Some(bundle_json.as_bytes()), None)
            .await?;

        match response.status {
            202 => self.confirm(&response).await,
            200 => match check_outcome(&response)? {
                Processing::Done => Ok(()),
                Processing::Pending => Err(DeliveryError::Transient(
                    "200 response reported processing still in progress".to_string(),
                )),
            },
            _ => Err(self.refused(&response)),
        }
    }

    /// Follow an accepted message to its outcome (`§8.2a`).
    ///
    /// Only Promptly saying the message was refused is a refusal. Everything
    /// else that goes wrong from here is `Unconfirmed`, because abandoning the
    /// message would send it a second time.
    async fn confirm(&mut self, accepted: &Response) -> Result<(), DeliveryError> {
        let trace_id = trace_id(accepted.json().as_ref());
        tracing::info!(trace_id, "Promptly accepted the message");

        let (status_url, outcome) = match self.resolve_status_url(accepted) {
            Ok(url) => {
                let outcome = self.poll(&url).await;
                (without_query(&url).to_string(), outcome)
            }
            Err(error) => ("n/a".to_string(), Err(error)),
        };
        outcome.map_err(|error| match error {
            DeliveryError::Transient(detail) => DeliveryError::Unconfirmed {
                trace_id,
                status_url,
                detail,
            },
            DeliveryError::Authorization { .. } => DeliveryError::Unconfirmed {
                trace_id,
                status_url,
                detail: error.to_string(),
            },
            other => other,
        })
    }

    /// The status URL from a `202`, refused unless it is the endpoint's origin.
    fn resolve_status_url(&self, response: &Response) -> Result<String, DeliveryError> {
        let body = response.json();
        let location = response
            .header("content-location")
            .filter(|location| !location.is_empty())
            .or_else(|| body.as_ref()?.get("statusUrl")?.as_str())
            .filter(|location| !location.is_empty())
            .ok_or_else(|| {
                DeliveryError::Transient(
                    "202 Accepted without a status URL (Content-Location or statusUrl)".to_string(),
                )
            })?;
        let status_url = join_url(&self.endpoint, location);
        // Credentials are sent to the status URL, so it must be the
        // configured endpoint's origin (`spec/10-senders.md` §8.4).
        if origin(&status_url) != origin(&self.endpoint) {
            return Err(DeliveryError::Transient(
                "Status URL origin differs from the configured endpoint".to_string(),
            ));
        }
        Ok(status_url)
    }

    /// Poll the status URL until `200`, an error, or the deadline.
    async fn poll(&mut self, status_url: &str) -> Result<(), DeliveryError> {
        let deadline = float::add(self.clock.now(), self.settings.poll_timeout_seconds)
            .ok_or_else(|| {
                DeliveryError::Transient("The polling deadline cannot be computed".to_string())
            })?;
        loop {
            let response = self
                .request(Method::Get, status_url, None, Some(deadline))
                .await?;
            match response.status {
                200 => {
                    if check_outcome(&response)? == Processing::Done {
                        return Ok(());
                    }
                }
                202 => {}
                // A missing status record, or one that has moved, says nothing
                // about whether the message was refused (§8.2a).
                300..=399 | 404 => {
                    return Err(DeliveryError::Transient(format!(
                        "Status URL returned HTTP {}: outcome unknown",
                        response.status
                    )));
                }
                _ => return Err(self.refused(&response)),
            }

            let interval = self.settings.poll_interval_seconds;
            let delay = retry_after_seconds(&response)
                .unwrap_or(interval)
                .max(interval)
                .min(self.settings.max_retry_after_seconds.max(interval));
            // A moment that cannot be computed is past the deadline (RCA-FLT-2).
            if float::add(self.clock.now(), delay).is_none_or(|at| at > deadline) {
                // §8.6 — not the `X-Progress` header: it is free text from
                // the receiver, and this reaches a log and an event.
                return Err(DeliveryError::Transient(format!(
                    "Processing not complete after {:.0}s",
                    self.settings.poll_timeout_seconds
                )));
            }
            tracing::debug!(
                delay_seconds = delay,
                "message still processing; polling again"
            );
            self.clock.sleep(delay).await;
        }
    }

    /// Send with retries. A deadline (monotonic seconds) bounds timeouts and
    /// waits so polling cannot overrun it.
    #[expect(
        clippy::too_many_lines,
        reason = "one retry loop; the deadline checks must sit beside each wait they bound"
    )]
    async fn request(
        &mut self,
        method: Method,
        url: &str,
        data: Option<&[u8]>,
        deadline: Option<f64>,
    ) -> Result<Response, DeliveryError> {
        let name = method.as_str();
        let shown = without_query(url);
        let media_type = self.settings.profile.media_type();
        let max = self.settings.max_attempts;
        let mut last_error = "no attempts made".to_string();
        let mut token_refreshed = false;
        let mut attempt = 1_u32;

        while attempt <= max {
            let mut headers = vec![("Accept".to_string(), media_type.to_string())];
            headers.extend(
                self.auth
                    .headers(&mut self.transport, &self.clock, deadline)
                    .await?,
            );
            if data.is_some() {
                headers.push(("Content-Type".to_string(), media_type.to_string()));
            }

            let mut timeout = self.settings.timeout_seconds;
            if let Some(deadline) = deadline {
                // Recompute after `auth.headers(...)` in case OAuth2 token refresh consumed time.
                let remaining = float::sub(deadline, self.clock.now()).unwrap_or(0.0);
                if remaining <= 0.0 {
                    return Err(DeliveryError::Transient(format!(
                        "Polling deadline reached before {name} could complete: {last_error}"
                    )));
                }
                timeout = timeout.min(remaining);
            }

            let sent = self
                .transport
                .send(Request {
                    method,
                    url: url.to_string(),
                    headers,
                    body: data.map(<[u8]>::to_vec),
                    timeout: Duration::try_from_secs_f64(timeout.max(0.001)).map_err(|_| {
                        DeliveryError::Transient(
                            "the request timeout is not a valid duration".to_string(),
                        )
                    })?,
                })
                .await;

            let response = match sent {
                Ok(response) => response,
                Err(error) => {
                    last_error = format!("{error}");
                    tracing::warn!(url = shown, attempt, max, error = %last_error, "{name} failed");
                    self.backoff(attempt, deadline).await?;
                    // Running out of attempt numbers is running out of attempts.
                    let Some(next) = attempt.checked_add(1) else {
                        break;
                    };
                    attempt = next;
                    continue;
                }
            };

            let status = response.status;
            if status == 401 && !token_refreshed && self.auth.invalidate() {
                token_refreshed = true;
                if deadline.is_some() {
                    self.wait(0.0, deadline).await?;
                }
                tracing::warn!("received 401; retrying once with fresh credentials");
                continue;
            }
            if status == 429 {
                last_error = "HTTP 429 Too Many Requests".to_string();
                let Some(delay) =
                    retry_after_seconds(&response).or_else(|| self.backoff_delay(attempt))
                else {
                    return Err(DeliveryError::Transient(
                        "The retry wait cannot be computed".to_string(),
                    ));
                };
                tracing::warn!(attempt, max, delay_seconds = delay, "rate limited");
                if attempt < max {
                    self.wait(delay.min(self.settings.max_retry_after_seconds), deadline)
                        .await?;
                }
                // Running out of attempt numbers is running out of attempts.
                let Some(next) = attempt.checked_add(1) else {
                    break;
                };
                attempt = next;
                continue;
            }
            if status >= 500 {
                last_error = format!(
                    "HTTP {status}: {}",
                    self.settings.profile.summarise(&response)
                );
                tracing::warn!(
                    url = shown,
                    status,
                    attempt,
                    max,
                    "{name} returned a server error"
                );
                self.backoff(attempt, deadline).await?;
                // Running out of attempt numbers is running out of attempts.
                let Some(next) = attempt.checked_add(1) else {
                    break;
                };
                attempt = next;
                continue;
            }
            return Ok(response);
        }

        Err(DeliveryError::Transient(format!(
            "{name} failed after {max} attempt(s): {last_error}"
        )))
    }

    /// The wait before attempt `attempt + 1`: doubles each time.
    ///
    /// `None` when it cannot be computed (it overflowed, or the base is not
    /// a finite number): the caller stops retrying rather than wait `inf`.
    fn backoff_delay(&self, attempt: u32) -> Option<f64> {
        // 2^(attempt - 1) as 2^attempt / 2: exact for a power of two, and
        // with no `attempt - 1` to underflow (`attempt` starts at 1).
        let power = float::finite(2_f64.powi(i32::try_from(attempt).ok()?))?;
        float::div(float::mul(self.settings.backoff_seconds, power)?, 2.0)
    }

    /// Wait the backoff, unless this was the last attempt.
    async fn backoff(&mut self, attempt: u32, deadline: Option<f64>) -> Result<(), DeliveryError> {
        if attempt < self.settings.max_attempts {
            let Some(delay) = self.backoff_delay(attempt) else {
                return Err(DeliveryError::Transient(
                    "The retry wait cannot be computed".to_string(),
                ));
            };
            self.wait(delay, deadline).await?;
        }
        Ok(())
    }

    /// Wait, refusing to pass the polling deadline.
    async fn wait(&mut self, delay: f64, deadline: Option<f64>) -> Result<(), DeliveryError> {
        // Every retry of a status GET is still a poll (§8.2b).
        let delay = if deadline.is_some() {
            delay.max(self.settings.poll_interval_seconds)
        } else {
            delay
        };
        if let Some(deadline) = deadline
            // A moment that cannot be computed is past the deadline (RCA-FLT-2).
            && float::add(self.clock.now(), delay).is_none_or(|at| at >= deadline)
        {
            return Err(DeliveryError::Transient(
                "Polling deadline would be exceeded while waiting to retry".to_string(),
            ));
        }
        self.clock.sleep(delay).await;
        Ok(())
    }
}

/// `Retry-After` in seconds. The HTTP-date form is not used by Promptly per
/// the IG, so it is ignored.
fn retry_after_seconds(response: &Response) -> Option<f64> {
    let seconds: f64 = response.header("retry-after")?.trim().parse().ok()?;
    float::finite(seconds).filter(|s| *s > 0.0)
}

/// How far Promptly has got with a message it accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Processing {
    /// Delivered.
    Done,
    /// Still being processed: poll again.
    Pending,
}

/// Require positive evidence of a non-error outcome (§8.1). An unreadable
/// issue list could conceal a rejection. Never include receiver text.
fn validate_outcome(outcome: &serde_json::Value) -> Result<(), DeliveryError> {
    let valid = is_outcome(outcome)
        && outcome
            .get("issue")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|issues| {
                !issues.is_empty()
                    && issues.iter().all(|issue| {
                        matches!(
                            issue.get("severity").and_then(serde_json::Value::as_str),
                            Some("information" | "warning" | "error" | "fatal")
                        ) && issue
                            .get("code")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|code| !code.trim().is_empty())
                    })
            });
    if !valid {
        return Err(DeliveryError::Transient(
            "200 response did not contain a valid OperationOutcome".to_string(),
        ));
    }
    Ok(())
}

/// Whether an `OperationOutcome` has an `error` or `fatal` issue.
fn has_error_issue(outcome: &serde_json::Value) -> bool {
    outcome
        .get("issue")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|issues| {
            issues.iter().any(|issue| {
                matches!(
                    issue.get("severity").and_then(serde_json::Value::as_str),
                    Some("error" | "fatal")
                )
            })
        })
}

/// Whether `value` is an `OperationOutcome`.
fn is_outcome(value: &serde_json::Value) -> bool {
    value
        .get("resourceType")
        .and_then(serde_json::Value::as_str)
        == Some("OperationOutcome")
}

/// `text` when it is short and made of `allowed` characters, else `other`.
///
/// The receiver's text reaches a log and a dead letter only in a shape that
/// cannot be a sentence about a patient (`spec/10-senders.md` §8.6).
pub(crate) fn token(text: Option<&str>, allowed: fn(char) -> bool, other: &str) -> String {
    text.filter(|text| (1..=64).contains(&text.len()) && text.chars().all(allowed))
        .unwrap_or(other)
        .to_string()
}

/// Promptly's `traceId`, for the operator who has to ask them about it.
fn trace_id(body: Option<&serde_json::Value>) -> String {
    token(
        body.and_then(|body| body.get("traceId")?.as_str()),
        |c| c.is_ascii_alphanumeric() || c == '-' || c == '_',
        "n/a",
    )
}

/// A URL without its query or fragment.
fn without_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// A `200` only means the status call succeeded; the body says whether
/// processing did, and whether it has finished.
fn check_outcome(response: &Response) -> Result<Processing, DeliveryError> {
    let body = response.json().ok_or_else(|| {
        DeliveryError::Transient(
            "200 response did not contain a valid OperationOutcome".to_string(),
        )
    })?;
    if is_outcome(&body) {
        return if has_error_issue(&body) {
            Err(DeliveryError::Permanent {
                status: response.status,
                detail: summarise_outcome(response),
            })
        } else {
            validate_outcome(&body)?;
            Ok(Processing::Done)
        };
    }
    check_wrapper(response.status, &body)
}

/// Promptly's own status body (`spec/10-senders.md` §8.1a): `status`,
/// `traceId`, `details.currentStage` and `details.operationOutcome`.
fn check_wrapper(http_status: u16, body: &serde_json::Value) -> Result<Processing, DeliveryError> {
    let Some((details, stage)) = body
        .get("details")
        .and_then(|details| Some((details, details.get("currentStage")?)))
    else {
        return Err(DeliveryError::Transient(
            "200 response did not contain an OperationOutcome".to_string(),
        ));
    };
    let given = body.get("status").and_then(serde_json::Value::as_str);
    let said = given.unwrap_or("").to_ascii_uppercase();
    let status = token(
        given,
        |c| c.is_ascii_alphabetic() || c == '_',
        "unknown status",
    );
    let outcome = details.get("operationOutcome").filter(|o| !o.is_null());

    let refused = outcome.is_some_and(has_error_issue);
    if refused || said.contains("FAIL") {
        let issues = outcome
            .filter(|_| refused)
            .map_or_else(|| "no error issue given".to_string(), summarise_issues);
        return Err(DeliveryError::Permanent {
            status: http_status,
            detail: format!("{status} (traceId {}): {issues}", trace_id(Some(body)))
                .chars()
                .take(MAX_DETAIL_LENGTH)
                .collect(),
        });
    }
    if let Some(outcome) = outcome {
        validate_outcome(outcome)?;
    }
    // Promptly's onward integration can stay at the `INTEGRATION` stage for
    // good, so passing validation is the point at which it is delivered.
    if said == "VALIDATED" {
        return Ok(Processing::Done);
    }
    if stage.as_str() != Some("COMPLETE") {
        return Ok(Processing::Pending);
    }
    if outcome.is_none() {
        return Err(DeliveryError::Transient(format!(
            "Processing completed with status {status} but no OperationOutcome"
        )));
    }
    Ok(Processing::Done)
}

/// Condense an `OperationOutcome` strictly to allow-listed FHIR `severity`
/// and `code` tokens (`spec/10-senders.md` §8.6, `spec/index.md` §0.8).
///
/// Never reads `details.text`, `diagnostics`, non-`OperationOutcome` JSON, or
/// raw response text so echoed patient payloads can never reach logs or DLQs.
fn summarise_outcome(response: &Response) -> String {
    let canonical = || {
        hyper::StatusCode::from_u16(response.status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .map_or_else(|| format!("HTTP {}", response.status), str::to_string)
    };

    let Some(body) = response.json().filter(is_outcome) else {
        return canonical();
    };
    let issues = summarise_issues(&body);
    if issues.is_empty() {
        format!("OperationOutcome (HTTP {})", response.status)
    } else {
        issues.chars().take(MAX_DETAIL_LENGTH).collect()
    }
}

/// `severity/code` of each issue, from the allow-lists, joined by `; `.
fn summarise_issues(outcome: &serde_json::Value) -> String {
    const SEVERITY_ALLOWLIST: [&str; 4] = ["fatal", "error", "warning", "information"];
    const CODE_ALLOWLIST: [&str; 31] = [
        "invalid",
        "structure",
        "required",
        "value",
        "invariant",
        "security",
        "login",
        "unknown",
        "expired",
        "forbidden",
        "suppressed",
        "processing",
        "not-supported",
        "duplicate",
        "multiple-matches",
        "not-found",
        "deleted",
        "too-long",
        "code-invalid",
        "extension",
        "too-costly",
        "business-rule",
        "conflict",
        "transient",
        "lock-error",
        "no-store",
        "exception",
        "timeout",
        "incomplete",
        "throttled",
        "informational",
    ];

    let parts: Vec<String> = outcome
        .get("issue")
        .and_then(serde_json::Value::as_array)
        .map_or_default(|issues| {
            issues
                .iter()
                .filter(|issue| issue.is_object())
                .map(|issue| {
                    let severity = issue
                        .get("severity")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| SEVERITY_ALLOWLIST.contains(s))
                        .unwrap_or("unknown");
                    let code = issue
                        .get("code")
                        .and_then(serde_json::Value::as_str)
                        .filter(|c| CODE_ALLOWLIST.contains(c))
                        .unwrap_or("unknown");
                    format!("{severity}/{code}")
                })
                .collect()
        });

    parts.join("; ")
}

/// `scheme://authority`, lower-cased and without the scheme's default port,
/// so two spellings of one origin compare equal (`spec/10-senders.md`
/// §8.4(c)). Empty when the URL has neither.
fn origin(url: &str) -> String {
    url.split_once("://")
        .map_or_else(String::new, |(scheme, rest)| {
            let scheme = scheme.to_ascii_lowercase();
            let authority = rest
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            // A suffix match is safe for IPv6: a literal ends in `]`.
            let default_port = match scheme.as_str() {
                "https" => ":443",
                "http" => ":80",
                _ => "",
            };
            let host = authority.strip_suffix(default_port).unwrap_or(&authority);
            format!("{scheme}://{host}")
        })
}

/// Resolve `location` against `base`, as `urljoin` does for the shapes a
/// `Content-Location` takes: absolute, scheme-relative, absolute-path or
/// relative-path.
fn join_url(base: &str, location: &str) -> String {
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return location.to_string();
    }
    let base_origin = origin(base);
    if let Some(rest) = location.strip_prefix("//") {
        let scheme = base_origin.split("://").next().unwrap_or("https");
        return format!("{scheme}://{rest}");
    }
    if location.starts_with('/') {
        return format!("{base_origin}{location}");
    }
    // What follows the authority (`origin` lowercases it, so it is not matched
    // as a prefix); with no scheme there is no origin and the whole is the path.
    let after_origin = match base.split_once("://") {
        Some((_, rest)) => rest
            .find(['/', '?', '#'])
            .and_then(|at| rest.get(at..))
            .unwrap_or(""),
        None => base,
    };
    let path = after_origin.split(['?', '#']).next().unwrap_or("");
    let directory = path
        .rsplit_once('/')
        .map_or_else(|| "/".to_string(), |(directory, _)| format!("{directory}/"));
    format!("{base_origin}{directory}{location}")
}

/// Scripted doubles for this crate's tests.
#[cfg(test)]
#[allow(missing_docs, reason = "test doubles")]
#[allow(
    clippy::unnecessary_wraps,
    clippy::must_use_candidate,
    clippy::missing_panics_doc,
    clippy::unused_async_trait_impl,
    reason = "scripted test doubles: the trait's shape, and a panic is a failed test"
)]
pub mod test_support {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::{Clock, Request, Response, Transport};
    use crate::http::TransportError;

    /// Answers from a script and records what it was sent.
    pub struct FakeTransport {
        script: VecDeque<Result<Response, TransportError>>,
        pub sent: Vec<Request>,
    }

    impl FakeTransport {
        pub fn new(script: Vec<Result<Response, TransportError>>) -> Self {
            Self {
                script: script.into(),
                sent: vec![],
            }
        }
    }

    impl Transport for FakeTransport {
        async fn send(&mut self, request: Request) -> Result<Response, TransportError> {
            self.sent.push(request);
            self.script
                .pop_front()
                .expect("the test scripted fewer responses than requests")
        }
    }

    /// A clock where sleeping just moves time forward.
    #[derive(Clone, Default)]
    pub struct FakeClock {
        now: Arc<Mutex<f64>>,
        pub sleeps: Arc<Mutex<Vec<f64>>>,
    }

    impl FakeClock {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn advance(&self, seconds: f64) {
            let mut now = self.now.lock().unwrap();
            *now = ihb_runtime::float::add(*now, seconds).unwrap();
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> f64 {
            *self.now.lock().unwrap()
        }

        fn unix_seconds(&self) -> Option<u64> {
            Some(1_700_000_000)
        }

        async fn sleep(&mut self, seconds: f64) {
            self.sleeps.lock().unwrap().push(seconds);
            self.advance(seconds);
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unnecessary_wraps,
    clippy::must_use_candidate,
    clippy::missing_panics_doc,
    clippy::unused_async_trait_impl,
    reason = "scripted test doubles: the trait's shape, and a panic is a failed test"
)]
mod tests {
    use super::test_support::{FakeClock, FakeTransport};
    use super::*;
    use crate::http::TransportError;
    use ihb_config::Secret;

    const ENDPOINT: &str = "https://promptly.example/fhir/r4/$process-message";

    fn reply(
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<Response, TransportError> {
        Ok(Response {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        })
    }

    fn outcome(severity: &str) -> String {
        format!(
            r#"{{"resourceType":"OperationOutcome","issue":[{{"severity":"{severity}","code":"processing","details":{{"text":"detail"}}}}]}}"#
        )
    }

    fn client(
        script: Vec<Result<Response, TransportError>>,
        auth: Auth,
    ) -> (RestClient<FakeTransport, FakeClock>, FakeClock) {
        let clock = FakeClock::new();
        let client = RestClient::new(
            ENDPOINT,
            auth,
            Settings::default(),
            FakeTransport::new(script),
            clock.clone(),
        )
        .unwrap();
        (client, clock)
    }

    fn key() -> Auth {
        Auth::api_key(Secret::new("k")).unwrap()
    }

    #[tokio::test]
    async fn a_200_with_a_clean_outcome_completes() {
        // spec/10-senders.md §8.2.
        let (mut c, _) = client(vec![reply(200, &[], &outcome("information"))], key());
        c.send_bundle("{}").await.unwrap();

        let sent = &c.transport.sent[0];
        assert_eq!(sent.method, Method::Post);
        assert!(sent.headers.contains(&("X-API-Key".into(), "k".into())));
        assert!(
            sent.headers
                .contains(&("Content-Type".into(), FHIR_JSON.into()))
        );
        assert!(sent.headers.contains(&("Accept".into(), FHIR_JSON.into())));
    }

    /// A client for the CDR (`§8.9`).
    fn cdr_client(
        script: Vec<Result<Response, TransportError>>,
    ) -> (RestClient<FakeTransport, FakeClock>, FakeClock) {
        let (mut client, clock) = client(script, key());
        client.settings.profile = Profile::CdrHl7Base64;
        (client, clock)
    }

    const ER7: &str = "MSH|^~\\&|WDS|WDS|CDR|CDR|20261224||ADT^A28|1|P|2.5\rPID|1||SECRET\r";
    const STORED: &str = r#"{"name":"projects/p/messages/1","messageType":"ADT","data":"SECRET"}"#;

    #[tokio::test]
    async fn the_cdr_is_sent_base64_in_json_and_its_answer_completes_the_message() {
        // spec/10-senders.md §8.9.1 and §8.9.2.
        for status in [200, 201] {
            let (mut c, _) = cdr_client(vec![reply(status, &[], STORED)]);
            c.send(ER7).await.unwrap();
            let sent = &c.transport.sent[0];
            assert_eq!(sent.body.as_deref(), Some(&*cdr::envelope(ER7)));
            for name in ["Accept", "Content-Type"] {
                assert!(
                    sent.headers
                        .contains(&(name.into(), "application/json".into()))
                );
            }
        }
    }

    #[tokio::test]
    async fn the_cdr_outcomes_are_classed_as_promptly_ones_are() {
        // spec/10-senders.md §8.9.2.
        for status in [202, 204, 302, 400, 404, 409, 422] {
            let (mut c, _) = cdr_client(vec![reply(status, &[], "SECRET")]);
            let error = c.send(ER7).await.unwrap_err();
            assert!(
                matches!(error, DeliveryError::Permanent { status: s, .. } if s == status),
                "{status}: {error:?}"
            );
            assert!(!error.to_string().contains("SECRET"), "{error}");
        }
        let (mut c, _) = cdr_client(vec![reply(403, &[], "")]);
        assert!(matches!(
            c.send(ER7).await,
            Err(DeliveryError::Authorization { status: 403, .. })
        ));
        // Not known to be stored, so it is sent again.
        let (mut c, _) = cdr_client(vec![reply(200, &[], "{}")]);
        assert!(matches!(
            c.send(ER7).await,
            Err(DeliveryError::Transient(_))
        ));
    }

    #[tokio::test]
    async fn the_cdr_is_retried_by_the_shared_policy() {
        let (mut c, clock) = cdr_client(vec![
            reply(429, &[("Retry-After", "7")], ""),
            reply(503, &[], r#"{"error":{"status":"UNAVAILABLE"}}"#),
            reply(200, &[], STORED),
        ]);
        c.send(ER7).await.unwrap();
        assert_eq!(*clock.sleeps.lock().unwrap(), [7.0, 4.0]);

        let down = || reply(503, &[], r#"{"error":{"status":"UNAVAILABLE"}}"#);
        let (mut c, _) = cdr_client(vec![down(), down(), down()]);
        let error = c.send(ER7).await.unwrap_err().to_string();
        assert!(error.contains("HTTP 503: UNAVAILABLE"), "{error}");
    }

    #[test]
    fn a_profile_is_named_as_upstream_names_it() {
        for profile in [Profile::FhirAsync, Profile::CdrHl7Base64] {
            assert_eq!(Profile::parse(profile.as_str()), Some(profile));
        }
        assert_eq!(Profile::parse(" CDR_HL7_B64 "), Some(Profile::CdrHl7Base64));
        assert_eq!(Profile::parse("soap"), None);
    }

    #[tokio::test]
    async fn a_202_is_polled_until_a_200_honouring_retry_after() {
        let (mut c, clock) = client(
            vec![
                reply(202, &[("Content-Location", "/fhir/r4/status/9")], ""),
                reply(202, &[("Retry-After", "3")], ""),
                reply(202, &[("Retry-After", "25")], ""),
                reply(202, &[], ""),
                reply(200, &[], &outcome("information")),
            ],
            key(),
        );
        c.send_bundle("{}").await.unwrap();

        assert_eq!(
            c.transport.sent[1].url,
            "https://promptly.example/fhir/r4/status/9"
        );
        assert_eq!(c.transport.sent[1].method, Method::Get);
        assert!(c.transport.sent[1].body.is_none());
        // §8.2b: a Retry-After below the interval does not shorten it.
        assert_eq!(*clock.sleeps.lock().unwrap(), [10.0, 25.0, 10.0]);
    }

    #[tokio::test]
    async fn an_error_outcome_is_permanent_even_on_a_200() {
        for severity in ["error", "fatal"] {
            let (mut c, _) = client(vec![reply(200, &[], &outcome(severity))], key());
            let error = c.send_bundle("{}").await.unwrap_err();
            assert_eq!(
                error,
                DeliveryError::Permanent {
                    status: 200,
                    detail: format!("{severity}/processing")
                }
            );
        }
        let (mut c, _) = client(vec![reply(200, &[], &outcome("warning"))], key());
        assert!(
            c.send_bundle("{}").await.is_ok(),
            "a warning is not a failure"
        );
    }

    #[tokio::test]
    async fn a_200_that_is_not_an_operation_outcome_is_transient() {
        for body in ["nope", r#"{"resourceType":"Bundle"}"#] {
            let (mut c, _) = client(vec![reply(200, &[], body)], key());
            assert!(matches!(
                c.send_bundle("{}").await.unwrap_err(),
                DeliveryError::Transient(_)
            ));
        }
    }

    #[tokio::test]
    async fn client_errors_are_permanent_and_never_retried() {
        for status in [400_u16, 404, 409, 422] {
            let (mut c, _) = client(vec![reply(status, &[], &outcome("error"))], key());
            let error = c.send_bundle("{}").await.unwrap_err();
            assert!(
                matches!(error, DeliveryError::Permanent { status: s, .. } if s == status),
                "{status}"
            );
            assert_eq!(c.transport.sent.len(), 1, "{status}");
        }
    }

    #[tokio::test]
    async fn a_403_and_an_unrefreshable_401_are_authorization_failures() {
        for status in [401_u16, 403] {
            let (mut c, _) = client(vec![reply(status, &[], "")], key());
            assert!(matches!(
                c.send_bundle("{}").await.unwrap_err(),
                DeliveryError::Authorization { .. }
            ));
            assert_eq!(c.transport.sent.len(), 1);
        }
    }

    #[tokio::test]
    async fn every_retry_of_a_status_get_observes_the_poll_interval() {
        // spec/10 §8.2b. The first GET is immediate. No retry may
        // shorten the interval or spend the remaining polling budget.
        for retry in [
            reply(429, &[("Retry-After", "1")], ""),
            reply(503, &[], ""),
            Err(TransportError("disconnected".into())),
        ] {
            let (mut c, clock) = client(
                vec![accepted(), retry, reply(200, &[], &outcome("information"))],
                key(),
            );
            c.send_bundle("{}").await.unwrap();
            assert_eq!(*clock.sleeps.lock().unwrap(), [10.0]);
            assert_eq!(
                c.transport
                    .sent
                    .iter()
                    .filter(|request| request.method == Method::Get)
                    .count(),
                2
            );
        }
        let (mut c, _) = client(vec![accepted(), reply(503, &[], "")], key());
        c.settings.poll_timeout_seconds = 9.0;
        assert!(matches!(
            c.send_bundle("{}").await,
            Err(DeliveryError::Unconfirmed { .. })
        ));
        assert_eq!(c.transport.sent.len(), 2);
    }

    #[tokio::test]
    async fn a_poll_after_refresh_is_also_rate_limited() {
        // spec/10 §8.2b, §8.3
        let auth = crate::auth::test_support::by_secret(
            "https://auth.example/t",
            "i",
            Secret::new("s"),
            "x",
            Duration::from_secs(5),
        )
        .unwrap();
        let (mut c, clock) = client(
            vec![
                reply(200, &[], r#"{"access_token":"old"}"#),
                accepted(),
                reply(401, &[], ""),
                reply(200, &[], r#"{"access_token":"new"}"#),
                reply(200, &[], &outcome("information")),
            ],
            auth,
        );
        c.send_bundle("{}").await.unwrap();
        assert_eq!(*clock.sleeps.lock().unwrap(), [10.0]);
        assert_eq!(c.transport.sent.len(), 5);
    }

    #[tokio::test]
    async fn a_401_with_oauth_refreshes_the_token_once_then_succeeds() {
        let auth = crate::auth::test_support::by_secret(
            "https://auth.example/t",
            "i",
            Secret::new("s"),
            "x",
            Duration::from_secs(5),
        )
        .unwrap();
        let (mut c, _) = client(
            vec![
                reply(200, &[], r#"{"access_token":"old"}"#),
                reply(401, &[], ""),
                reply(200, &[], r#"{"access_token":"new"}"#),
                reply(200, &[], &outcome("information")),
            ],
            auth,
        );
        c.send_bundle("{}").await.unwrap();

        let bearers: Vec<_> = c
            .transport
            .sent
            .iter()
            .filter_map(|r| r.headers.iter().find(|(k, _)| k == "Authorization"))
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(bearers, ["Bearer old", "Bearer new"]);
    }

    #[tokio::test]
    async fn a_second_401_after_the_refresh_is_an_authorization_failure() {
        let auth = crate::auth::test_support::by_secret(
            "https://a/t",
            "i",
            Secret::new("s"),
            "x",
            Duration::from_secs(5),
        )
        .unwrap();
        let (mut c, _) = client(
            vec![
                reply(200, &[], r#"{"access_token":"a"}"#),
                reply(401, &[], ""),
                reply(200, &[], r#"{"access_token":"b"}"#),
                reply(401, &[], ""),
            ],
            auth,
        );
        assert!(matches!(
            c.send_bundle("{}").await.unwrap_err(),
            DeliveryError::Authorization { status: 401, .. }
        ));
    }

    #[tokio::test]
    async fn a_5xx_backs_off_exponentially_then_gives_up_transient() {
        let (mut c, clock) = client(
            vec![
                reply(503, &[], ""),
                reply(500, &[], ""),
                reply(502, &[], ""),
            ],
            key(),
        );
        let error = c.send_bundle("{}").await.unwrap_err();

        let DeliveryError::Transient(text) = error else {
            panic!("expected transient");
        };
        assert!(
            text.starts_with("POST failed after 3 attempt(s): HTTP 502"),
            "{text}"
        );
        // 2 s then 4 s; no wait after the last attempt.
        assert_eq!(*clock.sleeps.lock().unwrap(), [2.0, 4.0]);
    }

    #[tokio::test]
    async fn a_network_error_is_retried_and_can_recover() {
        let (mut c, _) = client(
            vec![
                Err(TransportError("connection refused".into())),
                reply(200, &[], &outcome("information")),
            ],
            key(),
        );
        c.send_bundle("{}").await.unwrap();
        assert_eq!(c.transport.sent.len(), 2);
    }

    #[tokio::test]
    async fn a_429_waits_for_retry_after_capped_at_the_maximum() {
        let (mut c, clock) = client(
            vec![
                reply(429, &[("Retry-After", "500")], ""),
                reply(429, &[], ""),
                reply(200, &[], &outcome("information")),
            ],
            key(),
        );
        c.send_bundle("{}").await.unwrap();
        // The cap (60), then the backoff for attempt 2 (4).
        assert_eq!(*clock.sleeps.lock().unwrap(), [60.0, 4.0]);
    }

    #[tokio::test]
    async fn polling_past_the_timeout_is_unconfirmed() {
        // Retry-After 50 against a 120 s timeout: waits at 0 and 50, and at
        // 100 the next wait would pass the deadline. The error is compared
        // whole, so the header's text is shown not to be in it (§8.6).
        let mut script = vec![reply(202, &[("Content-Location", "/s")], "")];
        for _ in 0..4 {
            script.push(reply(
                202,
                &[
                    ("X-Progress", "bundle for NEEDLE9999"),
                    ("Retry-After", "50"),
                ],
                "",
            ));
        }
        let (mut c, _) = client(script, key());
        let error = c.send_bundle("{}").await.unwrap_err();
        assert_eq!(
            error,
            unconfirmed(
                "n/a",
                "https://promptly.example/s",
                "Processing not complete after 120s"
            )
        );
    }

    #[tokio::test]
    async fn a_poll_that_lands_on_the_deadline_is_unconfirmed_too() {
        // 10 s steps reach exactly 120 s, so the next request finds no time left.
        let mut script = vec![reply(202, &[("Content-Location", "/s")], "")];
        for _ in 0..40 {
            script.push(reply(202, &[], ""));
        }
        let (mut c, _) = client(script, key());
        let DeliveryError::Unconfirmed { detail: text, .. } =
            c.send_bundle("{}").await.unwrap_err()
        else {
            panic!("expected unconfirmed");
        };
        assert!(
            text.starts_with("Polling deadline reached before GET"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_202_without_a_status_url_is_unconfirmed() {
        for body in ["", "{}", r#"{"statusUrl":""}"#, r#"{"statusUrl":7}"#] {
            let (mut c, _) = client(vec![reply(202, &[], body)], key());
            assert_eq!(
                c.send_bundle("{}").await.unwrap_err(),
                unconfirmed(
                    "n/a",
                    "n/a",
                    "202 Accepted without a status URL (Content-Location or statusUrl)"
                ),
                "{body}"
            );
        }
    }

    fn unconfirmed(trace_id: &str, status_url: &str, detail: &str) -> DeliveryError {
        DeliveryError::Unconfirmed {
            trace_id: trace_id.into(),
            status_url: status_url.into(),
            detail: detail.into(),
        }
    }

    /// Promptly's status body (§8.1a).
    fn wrapper(status: &str, stage: &str, outcome: &str) -> String {
        format!(
            r#"{{"traceId":"12345","status":"{status}","message":"NEEDLE","details":{{"currentStage":"{stage}","operationOutcome":{outcome}}}}}"#
        )
    }

    /// A `202` in Promptly's form: no header, the URL in the body.
    fn accepted() -> Result<Response, TransportError> {
        reply(
            202,
            &[],
            r#"{"status":"Accepted","traceId":"abc-123","statusUrl":"/s/1?key=k"}"#,
        )
    }

    #[tokio::test]
    async fn after_a_202_nothing_that_goes_wrong_sends_the_bundle_again() {
        // spec/10-senders.md §8.2a — abandoned, it would be redelivered and
        // posted again, and Promptly takes every POST for a new referral.
        let down = || reply(503, &[], "");
        let cases = [
            (vec![reply(404, &[], &outcome("error"))], "HTTP 404"),
            (vec![reply(302, &[("Location", "/x")], "")], "HTTP 302"),
            (vec![down(), down(), down()], "3 attempt(s): HTTP 503"),
            (vec![reply(401, &[], "")], "HTTP 401"),
            (vec![reply(403, &[], "")], "HTTP 403"),
            (vec![reply(200, &[], "not json")], "valid OperationOutcome"),
            (vec![reply(200, &[], "{}")], "OperationOutcome"),
            (
                vec![reply(200, &[], &wrapper("DONE", "COMPLETE", "null"))],
                "no OperationOutcome",
            ),
        ];
        for (polls, why) in cases {
            let mut script = vec![accepted()];
            script.extend(polls);
            let (mut c, _) = client(script, key());
            let error = c.send_bundle("{}").await.unwrap_err();
            let DeliveryError::Unconfirmed {
                trace_id,
                status_url,
                detail,
            } = &error
            else {
                panic!("{why}: {error:?}");
            };
            assert_eq!(trace_id, "abc-123");
            assert_eq!(status_url, "https://promptly.example/s/1", "no query");
            assert!(detail.contains(why), "{detail}");
            let posts = c.transport.sent.iter().filter(|r| r.method == Method::Post);
            assert_eq!(posts.count(), 1, "{why}");
        }
    }

    #[tokio::test]
    async fn promptlys_wrapper_is_polled_until_validated_or_complete() {
        // spec/10-senders.md §8.1a. `VALIDATED` is delivered at any stage:
        // the `INTEGRATION` stage may never end.
        for (status, stage, outcome) in [
            ("VALIDATED", "INTEGRATION", "null".to_string()),
            ("validated", "VALIDATING", "null".to_string()),
            ("COMPLETED", "COMPLETE", outcome("information")),
        ] {
            let (mut c, _) = client(
                vec![
                    accepted(),
                    reply(200, &[], &wrapper("PROCESSING", "VALIDATING", "null")),
                    reply(200, &[], &wrapper(status, stage, &outcome)),
                ],
                key(),
            );
            c.send_bundle("{}").await.unwrap();
            assert_eq!(
                c.transport.sent[1].url,
                "https://promptly.example/s/1?key=k"
            );
            assert_eq!(c.transport.sent.len(), 3, "{status}");
        }
    }

    #[tokio::test]
    async fn a_refusal_in_promptlys_wrapper_is_permanent_and_carries_no_free_text() {
        // spec/10-senders.md §8.1a, §8.6.
        for (body, detail) in [
            (
                wrapper("VALIDATION_FAILED", "COMPLETE", &outcome("error")),
                "VALIDATION_FAILED (traceId 12345): error/processing",
            ),
            (
                wrapper("PROCESSING_FAILED", "INTEGRATION", "null"),
                "PROCESSING_FAILED (traceId 12345): no error issue given",
            ),
            (
                wrapper("failed for NEEDLE", "COMPLETE", "null"),
                "unknown status (traceId 12345): no error issue given",
            ),
            // An error issue outranks a status that sounds like success.
            (
                wrapper("VALIDATED", "INTEGRATION", &outcome("fatal")),
                "VALIDATED (traceId 12345): fatal/processing",
            ),
        ] {
            let (mut c, _) = client(vec![accepted(), reply(200, &[], &body)], key());
            assert_eq!(
                c.send_bundle("{}").await.unwrap_err(),
                DeliveryError::Permanent {
                    status: 200,
                    detail: detail.into()
                }
            );
        }
    }

    #[tokio::test]
    async fn a_poll_refused_with_another_4xx_is_a_rejection() {
        // spec/10-senders.md §8.2: as upstream, only a 404 leaves it unknown.
        let (mut c, _) = client(vec![accepted(), reply(400, &[], &outcome("error"))], key());
        assert!(matches!(
            c.send_bundle("{}").await.unwrap_err(),
            DeliveryError::Permanent { status: 400, .. }
        ));
    }

    #[test]
    fn a_trace_id_that_is_not_shaped_like_one_is_not_repeated() {
        // spec/10-senders.md §8.6.
        let read = |id: &str| trace_id(Some(&serde_json::json!({ "traceId": id })));
        assert_eq!(read("389fe482-A6_1"), "389fe482-A6_1");
        for text in ["", "NEEDLE SURNAME", "a/b", &"x".repeat(65)] {
            assert_eq!(read(text), "n/a", "{text}");
        }
        assert_eq!(trace_id(None), "n/a");
    }

    #[tokio::test]
    async fn a_status_url_on_another_origin_is_refused_before_credentials_are_sent() {
        // spec/10-senders.md §8.4.
        for location in [
            "https://evil.example/status",
            "http://promptly.example/status",
            "//evil.example/status",
        ] {
            let (mut c, _) = client(
                vec![reply(202, &[("Content-Location", location)], "")],
                key(),
            );
            let error = c.send_bundle("{}").await.unwrap_err();
            assert_eq!(
                error,
                unconfirmed(
                    "n/a",
                    "n/a",
                    "Status URL origin differs from the configured endpoint"
                ),
                "{location}"
            );
            assert_eq!(c.transport.sent.len(), 1, "no second request: {location}");
        }
    }

    #[test]
    fn the_endpoint_must_be_https_unless_insecure_is_allowed() {
        let make = |url: &str, insecure: bool| {
            RestClient::new(
                url,
                key(),
                Settings {
                    allow_insecure_http: insecure,
                    ..Settings::default()
                },
                FakeTransport::new(vec![]),
                FakeClock::new(),
            )
            .map(|_| ())
        };
        assert!(make("https://p/x", false).is_ok());
        assert!(make("http://localhost/x", false).is_err());
        assert!(make("http://localhost/x", true).is_ok());
        assert!(make("ftp://p/x", true).is_err());
    }

    #[test]
    fn urls_are_joined_the_way_a_content_location_needs() {
        let base = "https://h.example:8443/fhir/r4/$process-message?x=1";
        assert_eq!(join_url(base, "/s/1"), "https://h.example:8443/s/1");
        assert_eq!(join_url(base, "s/1"), "https://h.example:8443/fhir/r4/s/1");
        assert_eq!(join_url(base, "https://o/s"), "https://o/s");
        assert_eq!(join_url(base, "//o/s"), "https://o/s");
        assert_eq!(origin("HTTPS://Host.Example/a"), "https://host.example");

        // §8.4(c) — the default port is the same origin, spelled out.
        for (one, other) in [
            ("https://h.example/a", "https://h.example:443/b"),
            ("http://h.example/a", "http://h.example:80/b"),
            ("https://[::1]/a", "https://[::1]:443/b"),
        ] {
            assert_eq!(origin(one), origin(other), "{one}");
        }
        // The other scheme's default is not a default.
        for (one, other) in [
            ("https://h.example/a", "https://h.example:80/b"),
            ("https://h.example/a", "https://h.example:8443/b"),
            ("https://h.example/a", "http://h.example/b"),
            ("https://h.example/a", "http://h.example:443/b"),
            ("https://[::1]/a", "https://[::1:443]/b"),
        ] {
            assert_ne!(origin(one), origin(other), "{one}");
        }
    }

    #[test]
    fn summarise_outcome_is_bounded_and_never_echoes_raw_body_or_details() {
        // spec/10-senders.md §8.6, spec/index.md §0.8.
        let outcome = br#"{"resourceType":"OperationOutcome","issue":[{"severity":"error","code":"invalid","details":{"text":"NEEDLE_DETAIL"},"diagnostics":"NEEDLE_DIAG"},{"severity":"NEEDLE_SEV","code":"NEEDLE_CODE"}]}"#;
        let summary = summarise_outcome(&Response {
            status: 400,
            headers: vec![],
            body: outcome.to_vec(),
        });
        assert_eq!(summary, "error/invalid; unknown/unknown");
        assert!(!summary.contains("NEEDLE"));

        let many_issues = serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": (0..100).map(|_| serde_json::json!({"severity": "error", "code": "processing"})).collect::<Vec<_>>()
        });
        let bounded = summarise_outcome(&Response {
            status: 400,
            headers: vec![],
            body: many_issues.to_string().into_bytes(),
        });
        assert_eq!(bounded.chars().count(), MAX_DETAIL_LENGTH);

        let plain = summarise_outcome(&Response {
            status: 400,
            headers: vec![],
            body: b"gateway echoed NEEDLE_PLAIN".to_vec(),
        });
        assert_eq!(plain, "Bad Request");

        let empty = summarise_outcome(&Response {
            status: 404,
            headers: vec![],
            body: vec![],
        });
        assert_eq!(empty, "Not Found");

        let wrong_json = summarise_outcome(&Response {
            status: 400,
            headers: vec![],
            body: br#"{"resourceType":"Bundle","needle":"NEEDLE_JSON"}"#.to_vec(),
        });
        assert_eq!(wrong_json, "Bad Request");

        let empty_issues = summarise_outcome(&Response {
            status: 422,
            headers: vec![],
            body: br#"{"resourceType":"OperationOutcome","issue":[]}"#.to_vec(),
        });
        assert_eq!(empty_issues, "OperationOutcome (HTTP 422)");
    }

    #[tokio::test]
    async fn oauth_refresh_and_poll_share_one_monotonic_deadline() {
        // spec/10-senders.md §8.2 — time spent fetching an OAuth token is counted
        // against the polling deadline, and GET receives the recomputed remainder.
        struct SlowAuthTransport {
            clock: FakeClock,
            token_calls: usize,
            sent: Vec<Request>,
            script: std::collections::VecDeque<Result<Response, TransportError>>,
        }
        impl Transport for SlowAuthTransport {
            async fn send(&mut self, request: Request) -> Result<Response, TransportError> {
                if request.url.contains("/token") {
                    self.token_calls += 1;
                    // Simulate OAuth refresh taking 119 s on call #2!
                    let advance = if self.token_calls == 1 { 0.0 } else { 119.0 };
                    self.clock.advance(advance);
                    return Ok(Response {
                        status: 200,
                        headers: vec![],
                        body: br#"{"access_token":"tok","expires_in":61}"#.to_vec(),
                    });
                }
                self.sent.push(request);
                self.script.pop_front().unwrap()
            }
        }

        let clock = FakeClock::new();
        let auth = crate::auth::test_support::by_secret(
            "https://auth.example/token",
            "id",
            Secret::new("sec"),
            "scope",
            Duration::from_secs(30),
        )
        .unwrap();
        let transport = SlowAuthTransport {
            clock: clock.clone(),
            token_calls: 0,
            sent: Vec::new(),
            script: std::collections::VecDeque::from([
                reply(202, &[("Content-Location", "/s")], ""),
                // A token for 61 s is refreshed 60 s early, so the wait before
                // the next GET is enough to need a new one.
                reply(202, &[], ""),
                reply(200, &[], &outcome("information")),
            ]),
        };
        let mut c = RestClient::new(ENDPOINT, auth, Settings::default(), transport, clock).unwrap();
        let err = c.send_bundle("{}").await.unwrap_err();
        assert!(
            matches!(&err, DeliveryError::Unconfirmed { detail, .. } if detail.contains("Polling deadline reached")),
            "{err:?}"
        );
    }
}

#[cfg(test)]
impl<C: Clock> RestClient<test_support::FakeTransport, C> {
    /// How many requests the fake transport has seen.
    pub fn transport_requests(&self) -> usize {
        self.transport.sent.len()
    }
}
