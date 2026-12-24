//! Telling somebody that an alarm has fired.
//!
//! Implements `spec/15-dashboard.md` §5.8 and §5.9.3.
//!
//! [`crate::azure::email`] knows how to send one message. This decides what
//! the message says, where the credential comes from, and whether the send
//! counts as done, which is what starts a rule's cooldown.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use askama::Template;
use ihb_config::Secret;
use ihb_runtime::shutdown::Watcher;
use time::OffsetDateTime;

use crate::alarm::rules::Row;
use crate::alarm::store::Partition;
use crate::alarm::{format_duration, lease};
use crate::azure::email::{MAX_RETRY_WAIT, Mailer, Unsent};
use crate::azure::http::{HttpError, HttpsClient, REQUEST_TIMEOUT};
use crate::azure::token::TokenSource;
use crate::config::{AlertEmail, AzureAuth, KeyVault, MailSettings};
use crate::period::period_at;

/// The Key Vault API version (§5.8.7), pinned as the ARM ones are (§4.6).
pub const VAULT_API_VERSION: &str = "7.4";

/// Whether an escalation is finished with (§5.9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// It was sent, or nobody asked for it to be. The cooldown starts.
    Settled,
    /// It should have been sent and was not. The cooldown does not start.
    Failed,
}

/// Something that can tell somebody about a rule.
pub trait Notifier: Send + Sync {
    /// Tell somebody that `row`'s rule escalated at `now`.
    ///
    /// Not a `Result`: §5.8.3 makes a failure a log line and a retry, never a
    /// reason to stop.
    fn notify(
        &self,
        partition: Partition,
        row: &Row,
        now: OffsetDateTime,
    ) -> impl Future<Output = Delivery> + Send;

    /// Whether a send could go now. When none could, no replica is asked to
    /// stand back for it (§5.9.5).
    fn is_ready(&self) -> bool {
        true
    }

    /// The longest that [`Notifier::notify`] can take, which is how long the
    /// other replicas stand back (§5.9.5).
    fn longest_send(&self) -> Duration {
        Duration::from_secs(120)
    }
}

/// The alarm e-mail as it is configured (§5.8.5).
#[derive(Debug)]
pub enum AlarmMail {
    /// Not wanted, so nothing is owed.
    Off,
    /// Wanted, and something it needs is missing. Every send fails, so that no
    /// cooldown says "already sent".
    Incomplete,
    /// Ready.
    On(Box<AlarmMailer>),
}

impl AlarmMail {
    /// The mail a configuration asks for.
    #[must_use]
    pub fn new(
        settings: &AlertEmail,
        auth: &AzureAuth,
        client: HttpsClient,
        watcher: Watcher,
    ) -> Self {
        match settings {
            AlertEmail::Off => Self::Off,
            AlertEmail::Incomplete(_) => Self::Incomplete,
            AlertEmail::On(settings) => Self::On(Box::new(AlarmMailer {
                settings: settings.clone(),
                tokens: TokenSource::new(auth.clone(), client.clone()),
                vault_scope: vault_scope(auth),
                client,
                watcher,
                fetched: tokio::sync::Mutex::new(None),
                quiet_until: Mutex::new(None),
            })),
        }
    }
}

impl Notifier for AlarmMail {
    async fn notify(&self, partition: Partition, row: &Row, now: OffsetDateTime) -> Delivery {
        match self {
            Self::Off => Delivery::Settled,
            Self::Incomplete => Delivery::Failed,
            Self::On(mailer) => mailer.notify(partition, row, now).await,
        }
    }

    fn is_ready(&self) -> bool {
        match self {
            Self::Off => true,
            Self::Incomplete => false,
            Self::On(mailer) => !mailer.watcher.is_stopping() && !mailer.is_quiet(Instant::now()),
        }
    }

    fn longest_send(&self) -> Duration {
        match self {
            Self::Off | Self::Incomplete => Duration::ZERO,
            Self::On(mailer) => longest_send(mailer.settings.max_retries),
        }
    }
}

/// The longest one e-mail can take: a token and a secret from the vault, then
/// every try of the send at its longest, with the longest wait after each.
///
/// More than a lease can last is as good as [`lease::LONGEST`].
fn longest_send(max_retries: u32) -> Duration {
    let one = REQUEST_TIMEOUT.checked_add(MAX_RETRY_WAIT);
    let vault = REQUEST_TIMEOUT.checked_mul(2);

    one.and_then(|one| one.checked_mul(max_retries.checked_add(1)?))
        .and_then(|tries| tries.checked_add(vault?))
        .map_or(lease::LONGEST, |all| all.min(lease::LONGEST))
}

/// What to ask a token for, to read a secret (§5.8.7).
///
/// Key Vault compares the audience exactly, without a trailing slash. The
/// identity endpoint returns the audience it was asked for, and turning
/// `…/.default` into a resource leaves the slash on, so it is asked for the
/// resource itself. AAD's own endpoint needs the `.default` form.
const fn vault_scope(auth: &AzureAuth) -> &'static str {
    match auth {
        AzureAuth::ServicePrincipal { .. } => "https://vault.azure.net/.default",
        AzureAuth::Ambient { .. } => "https://vault.azure.net",
    }
}

/// Sends the alarm e-mails.
#[derive(Debug)]
pub struct AlarmMailer {
    /// Who, from whom, and how hard to try.
    settings: MailSettings,
    /// Tokens for the vault.
    tokens: TokenSource,
    /// What to ask them for.
    vault_scope: &'static str,
    /// The HTTPS client.
    client: HttpsClient,
    /// Says when to stop trying (§5.9.4).
    watcher: Watcher,
    /// The connection string last read from the vault, and until when it is
    /// used without asking again.
    fetched: tokio::sync::Mutex<Option<(Instant, Secret)>>,
    /// Until when ACS asked to be left alone (§5.8.4).
    quiet_until: Mutex<Option<Instant>>,
}

impl AlarmMailer {
    /// Send one alarm e-mail.
    async fn notify(&self, partition: Partition, row: &Row, now: OffsetDateTime) -> Delivery {
        if self.watcher.is_stopping() {
            return Delivery::Failed;
        }
        if self.is_quiet(Instant::now()) {
            tracing::warn!("ACS asked for no alert e-mail yet; not sending");
            return Delivery::Failed;
        }
        let Some((subject, html)) = message(partition, row, now) else {
            tracing::error!("the alert e-mail could not be written");
            return Delivery::Failed;
        };
        let Some(connection) = self.connection().await else {
            return Delivery::Failed;
        };
        let Some(mailer) = Mailer::new(
            Some(&connection),
            Some(&self.settings.from),
            Some(&self.settings.to),
            self.settings.max_retries,
            self.settings.backoff,
            self.client.clone(),
        ) else {
            tracing::error!("the ACS connection string in the vault is not usable");
            return Delivery::Failed;
        };

        match mailer.send(&subject, &html, &self.watcher).await {
            Ok(()) => {
                tracing::info!(alarm = partition.as_str(), rule = %row.rule.id, "alert e-mail sent");
                Delivery::Settled
            }
            Err(unsent) => {
                self.leave_alone(unsent, Instant::now());
                Delivery::Failed
            }
        }
    }

    /// Whether ACS asked for nothing to be sent yet.
    fn is_quiet(&self, now: Instant) -> bool {
        self.quiet_until
            .lock()
            .ok()
            .and_then(|until| *until)
            .is_some_and(|until| now < until)
    }

    /// Note how long ACS asked to be left alone. An end that cannot be
    /// represented is no pause: the next send asks ACS again.
    fn leave_alone(&self, unsent: Unsent, now: Instant) {
        if let Some(wait) = unsent.retry_after
            && let Ok(mut until) = self.quiet_until.lock()
        {
            *until = now.checked_add(wait);
        }
    }

    /// The ACS connection string (§5.8.7).
    // The guard is held across the read on purpose, so that two sends read the
    // vault once.
    #[allow(clippy::significant_drop_tightening)]
    async fn connection(&self) -> Option<Secret> {
        let Some(vault) = &self.settings.key_vault else {
            return self.settings.connection_string.clone();
        };

        let mut fetched = self.fetched.lock().await;
        if let Some((until, secret)) = fetched.as_ref()
            && Instant::now() < *until
        {
            return Some(secret.clone());
        }

        match self.read_vault(vault).await {
            Ok(secret) => {
                // An end that cannot be represented is not kept.
                *fetched = Instant::now()
                    .checked_add(vault.keep)
                    .map(|until| (until, secret.clone()));
                Some(secret)
            }
            Err(error) => {
                tracing::error!(%error, "the ACS connection string could not be read from the vault");
                fetched
                    .as_ref()
                    .map(|(_, secret)| secret.clone())
                    .or_else(|| self.settings.connection_string.clone())
            }
        }
    }

    /// Read the secret from the vault.
    async fn read_vault(&self, vault: &KeyVault) -> Result<Secret, HttpError> {
        let token = self.tokens.token(self.vault_scope).await?;
        let url = format!(
            "{}/secrets/{}?api-version={VAULT_API_VERSION}",
            vault.url, vault.secret_name
        );
        let document = self.client.get_json(&url, Some(&token)).await?;

        secret_value(&document)
    }
}

/// The value in a vault's answer. The answer is not shown when it has none.
fn secret_value(document: &serde_json::Value) -> Result<Secret, HttpError> {
    document
        .get("value")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(Secret::new)
        .ok_or_else(|| HttpError::Body("the vault's answer has no value".to_string()))
}

/// The body of an alarm e-mail (§5.8.2).
#[derive(Template)]
#[template(path = "alarm-email.html")]
struct AlarmEmail<'a> {
    /// Which alarm, in words.
    alarm: &'a str,
    /// The rule's name.
    rule: &'a str,
    /// The flow it watches.
    workflow_id: &'a str,
    /// What was exceeded.
    limit: String,
    /// When, in UTC.
    at: String,
    /// How long until the next e-mail.
    gap: String,
}

/// The subject and body for one rule, or `None` if the body cannot be
/// rendered.
fn message(partition: Partition, row: &Row, now: OffsetDateTime) -> Option<(String, String)> {
    let rule = &row.rule;
    let alarm = match partition {
        Partition::Alarm1 => "Alarm 1: no incoming messages",
        Partition::Alarm2 => "Alarm 2: no outgoing messages",
        Partition::Alarm3 => "Alarm 3: message processing failures",
    };
    let limit = match partition {
        Partition::Alarm1 | Partition::Alarm2 => rule.inactivity.map(|thresholds| {
            let period = period_at(now);
            format!(
                "more than {} without a message; {}",
                format_duration(f64::from(thresholds.for_period(period))),
                period.label()
            )
        }),
        Partition::Alarm3 => rule.failures.map(|settings| {
            format!(
                "{} or more failed in {}",
                settings.threshold,
                format_duration(f64::from(settings.window_minutes))
            )
        }),
    }
    // A rule with no usable limit is unknown, and does not get here.
    .unwrap_or_default();

    // A line break in a subject would start another header.
    let name: String = rule
        .display_name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let (date, time) = (now.date(), now.time());
    let html = AlarmEmail {
        alarm,
        rule: &rule.display_name,
        workflow_id: &rule.workflow_id,
        limit,
        at: format!("{date} {:02}:{:02}", time.hour(), time.minute()),
        gap: format_duration(f64::from(rule.alerting_gap_minutes)),
    }
    .render()
    .ok()?;

    Some((format!("[Integration Hub] {alarm} - {}", name.trim()), html))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ihb_runtime::shutdown::Shutdown;
    use time::macros::datetime;

    use super::*;
    use crate::alarm::rules::FailureThreshold;
    use crate::alarm::{RuleConfig, RuleState, Trip, evaluate};

    /// A Wednesday at 10:00 UTC — the Day window.
    const NOW: OffsetDateTime = datetime!(2026-08-19 10:00 UTC);

    #[test]
    fn a_lease_lasts_as_long_as_the_longest_send() {
        // `spec/15-dashboard.md` §5.9.5 — at the default of 3 retries: two
        // vault requests, and four tries of 15 s with a wait of 60 s after each.
        assert_eq!(longest_send(3), Duration::from_secs(2 * 15 + 4 * 75));
        assert_eq!(longest_send(u32::MAX), lease::LONGEST);
    }

    fn row(rule: RuleConfig) -> Row {
        Row {
            outcome: evaluate(&rule, &RuleState::default(), Trip::Tripped, NOW),
            rule,
            pause: None,
            scheduled: None,
        }
    }

    fn mailer(shutdown: &Shutdown) -> AlarmMailer {
        let settings = AlertEmail::On(MailSettings {
            to: "to@example.invalid".to_string(),
            from: "from@example.invalid".to_string(),
            max_retries: 0,
            backoff: Duration::ZERO,
            key_vault: None,
            // Nothing listens on port 1, so a send fails at once.
            connection_string: Some(Secret::new(
                "endpoint=https://127.0.0.1:1;accesskey=c2VjcmV0",
            )),
        });
        let AlarmMail::On(mailer) = AlarmMail::new(
            &settings,
            &AzureAuth::Ambient { client_id: None },
            HttpsClient::new().unwrap(),
            shutdown.watcher(),
        ) else {
            panic!("the settings are complete");
        };
        *mailer
    }

    #[test]
    fn an_e_mail_says_which_rule_and_which_limit() {
        // `spec/15-dashboard.md` §5.8.2.
        let rule = RuleConfig {
            display_name: "PHW to MPI".to_string(),
            failures: Some(FailureThreshold {
                window_minutes: 30,
                threshold: 5,
            }),
            ..RuleConfig::for_test("phw-to-mpi")
        };

        let (subject, html) = message(Partition::Alarm3, &row(rule.clone()), NOW).unwrap();
        assert_eq!(
            subject,
            "[Integration Hub] Alarm 3: message processing failures - PHW to MPI"
        );
        for part in [
            "phw-to-mpi",
            "5 or more failed in 30 minutes",
            "2026-08-19 10:00",
        ] {
            assert!(html.contains(part), "{part}: {html}");
        }

        let (_, html) = message(Partition::Alarm1, &row(rule), NOW).unwrap();
        assert!(html.contains("more than 1.0 hour without"), "{html}");
    }

    #[test]
    fn a_rule_name_cannot_add_markup_or_a_header() {
        // §5.8.2 — a name comes from a form.
        let rule = RuleConfig {
            display_name: "a<script>\r\nBcc: x@example.invalid".to_string(),
            ..RuleConfig::for_test("phw-to-mpi")
        };
        let (subject, html) = message(Partition::Alarm1, &row(rule), NOW).unwrap();

        assert!(!subject.contains(['\r', '\n']), "{subject:?}");
        assert!(!html.contains("<script>"), "{html}");
    }

    #[tokio::test]
    async fn e_mail_that_is_off_owes_nothing_and_incomplete_e_mail_does() {
        // §5.8.5 and §5.9.3.
        let row = row(RuleConfig::for_test("phw-to-mpi"));

        for (mail, expected) in [
            (AlarmMail::Off, Delivery::Settled),
            (AlarmMail::Incomplete, Delivery::Failed),
        ] {
            assert_eq!(mail.notify(Partition::Alarm1, &row, NOW).await, expected);
        }
    }

    #[tokio::test]
    async fn a_send_that_cannot_connect_is_a_failed_delivery() {
        let shutdown = Shutdown::new();
        let row = row(RuleConfig::for_test("phw-to-mpi"));

        assert_eq!(
            mailer(&shutdown).notify(Partition::Alarm1, &row, NOW).await,
            Delivery::Failed
        );
    }

    #[test]
    fn nothing_is_sent_until_acs_said_it_may_be() {
        // §5.8.4.
        let mailer = mailer(&Shutdown::new());
        let now = Instant::now();
        assert!(!mailer.is_quiet(now));

        mailer.leave_alone(
            Unsent {
                retry_after: Some(Duration::from_secs(600)),
            },
            now,
        );
        assert!(mailer.is_quiet(now + Duration::from_secs(599)));
        assert!(!mailer.is_quiet(now + Duration::from_secs(600)));
    }

    #[test]
    fn a_vault_answer_without_a_value_is_an_error_that_does_not_show_it() {
        // §5.8.6 and §5.8.7.
        let secret = secret_value(&serde_json::json!({"value": "endpoint=x"})).unwrap();
        assert_eq!(secret.expose(), "endpoint=x");

        let error = secret_value(&serde_json::json!({"valeu": "endpoint=x"})).unwrap_err();
        assert!(!error.to_string().contains("endpoint"), "{error}");
    }
}
