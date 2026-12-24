//! Signing in to Service Bus with the container's managed identity.
//!
//! Implements `spec/03-message-bus.md` §1.2.
//!
//! `azservicebus` asks for a token when it opens a link and again when the token
//! it was given expires. Two things about that second request shape this module:
//!
//! - it is made **at** the expiry it was told, not before it, when the broker is
//!   already free to drop the link;
//! - if it fails, it is **never made again**, and the link dies.
//!
//! So a token is reported to expire five minutes before it does, and when a new
//! one cannot be had in that time the old one is handed back, to be asked for
//! again a minute later.

use std::time::Duration;

use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};
use azure_core::error::ErrorKind;
use ihb_identity::{Fresh, IdentityError, ManagedIdentity, SERVICE_BUS_SCOPE};
use time::OffsetDateTime;
use tokio::sync::Mutex;

/// How long before a token expires its replacement is asked for.
const EARLY: Duration = Duration::from_mins(5);

/// How soon to ask again, when there is no better time.
const SOON: Duration = Duration::from_mins(1);

/// The container's identity, as `azservicebus` wants it.
pub struct Identity {
    /// Where the tokens come from.
    source: ManagedIdentity,
    /// The last one, for when the next cannot be had.
    last: Mutex<Option<Held>>,
}

/// A token, and when it really expires.
#[derive(Clone)]
struct Held {
    /// The bearer token.
    token: String,
    /// When the broker will stop accepting it, if that is known.
    expires: Option<OffsetDateTime>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").finish_non_exhaustive()
    }
}

impl Identity {
    /// The system-assigned identity, or the user-assigned one with this client id
    /// (`AZURE_CLIENT_ID`).
    #[must_use]
    pub fn new(client_id: Option<String>) -> Self {
        Self {
            source: ManagedIdentity::new(client_id),
            last: Mutex::new(None),
        }
    }

    /// A token now, and when to ask for the next one.
    ///
    /// # Errors
    ///
    /// [`IdentityError`], when there is no new token and no old one that still
    /// works.
    pub async fn token(&self) -> Result<AccessToken, IdentityError> {
        let fetched = self.source.fresh_token(SERVICE_BUS_SCOPE).await;
        let mut last = self.last.lock().await;
        answer(fetched, &mut last, OffsetDateTime::now_utc())
    }
}

/// What to tell `azservicebus`, given what the identity endpoint said.
fn answer(
    fetched: Result<Fresh, IdentityError>,
    last: &mut Option<Held>,
    now: OffsetDateTime,
) -> Result<AccessToken, IdentityError> {
    let (held, ask_again) = match fetched {
        Ok(fresh) => {
            let held = Held {
                token: fresh.token,
                expires: fresh.expires_in.and_then(|left| after(now, left)),
            };
            *last = Some(held.clone());
            // The endpoint keeps tokens too, and can hand out one with little time
            // left. It must still have some here: a time that has passed is one
            // that is never asked about again.
            let ask_again = fresh.expires_in.map_or(SOON, |left| {
                let soon = left.min(SOON);
                left.checked_sub(EARLY)
                    .map_or(soon, |early| early.max(soon))
            });
            (held, ask_again)
        }
        Err(error) => {
            let left = last
                .as_ref()
                .and_then(|held| {
                    held.expires?
                        .unix_timestamp()
                        .checked_sub(now.unix_timestamp())
                })
                .and_then(|left| u64::try_from(left).ok())
                .filter(|left| *left > 0)
                .map(Duration::from_secs);
            let (Some(held), Some(left)) = (last.clone(), left) else {
                return Err(error);
            };
            tracing::warn!(
                %error,
                seconds_left = left.as_secs(),
                "could not renew the Service Bus token; using the last one until it expires"
            );
            (held, left.min(SOON))
        }
    };
    let expires_on = after(now, ask_again)
        .ok_or_else(|| IdentityError::Credential("the token's expiry is not a time".to_string()))?;
    Ok(AccessToken::new(held.token, expires_on))
}

/// `now` and `left` more, unless that is no time at all.
fn after(now: OffsetDateTime, left: Duration) -> Option<OffsetDateTime> {
    now.checked_add(time::Duration::try_from(left).ok()?)
}

#[async_trait::async_trait]
impl TokenCredential for Identity {
    async fn get_token(
        &self,
        _scopes: &[&str],
        _options: Option<TokenRequestOptions>,
    ) -> azure_core::Result<AccessToken> {
        self.token()
            .await
            .map_err(|error| azure_core::Error::new(ErrorKind::Credential, error))
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    const NOW: OffsetDateTime = datetime!(2026-12-24 12:00:00 UTC);

    fn fresh(token: &str, seconds: Option<u64>) -> Fresh {
        Fresh {
            token: token.to_string(),
            expires_in: seconds.map(Duration::from_secs),
        }
    }

    fn down() -> Result<Fresh, IdentityError> {
        Err(IdentityError::Endpoint("down".to_string()))
    }

    /// The token, and in how many seconds the library will ask again.
    fn told(answer: Result<AccessToken, IdentityError>, now: OffsetDateTime) -> (String, i64) {
        let token = answer.unwrap();
        (
            token.token.secret().to_string(),
            (token.expires_on - now).whole_seconds(),
        )
    }

    #[test]
    fn a_token_is_renewed_before_it_expires_and_always_in_the_future() {
        // `spec/03-message-bus.md` §1.2.2.
        for (left, ask_again) in [
            (Some(86_400), 86_100),
            (Some(3_600), 3_300),
            (Some(330), 60),
            (Some(120), 60),
            (Some(20), 20),
            (None, 60),
        ] {
            let mut last = None;
            let answer = answer(Ok(fresh("a", left)), &mut last, NOW);
            assert_eq!(told(answer, NOW), ("a".to_string(), ask_again), "{left:?}");
        }
    }

    #[test]
    fn a_failed_renewal_keeps_the_old_token_and_asks_again() {
        // §1.2.3.
        let mut last = None;
        let _ = answer(Ok(fresh("a", Some(3_600))), &mut last, NOW);

        let renewal = NOW + time::Duration::seconds(3_300);
        assert_eq!(
            told(answer(down(), &mut last, renewal), renewal),
            ("a".to_string(), 60)
        );
        let late = NOW + time::Duration::seconds(3_590);
        assert_eq!(
            told(answer(down(), &mut last, late), late),
            ("a".to_string(), 10)
        );
        assert_eq!(
            told(answer(Ok(fresh("b", Some(3_600))), &mut last, late), late),
            ("b".to_string(), 3_300)
        );

        let expired = late + time::Duration::seconds(3_600);
        assert!(answer(down(), &mut last, expired).is_err());
    }

    #[test]
    fn a_failure_with_nothing_to_fall_back_on_is_a_failure() {
        assert!(answer(down(), &mut None, NOW).is_err());
        // Nobody knows whether this one still works.
        let mut last = None;
        let _ = answer(Ok(fresh("a", None)), &mut last, NOW);
        assert!(answer(down(), &mut last, NOW).is_err());
    }
}
