//! The Entra token (`spec/20-lookup-service.md` §13.3).

use std::sync::{Arc, Mutex, PoisonError};

use ihb_identity::ManagedIdentity;

use crate::Error;

/// Where a bearer token comes from. A trait so that the `401` rule is tested
/// without a managed identity.
pub trait Tokens: Send + Sync {
    /// A token. `renew` asks for one that was not in this process's cache,
    /// after the service refused the last.
    ///
    /// # Errors
    ///
    /// [`Error::Token`].
    fn token(&self, renew: bool) -> Result<String, Error>;
}

/// The container's own managed identity.
pub(crate) struct Identity {
    /// `{audience}/.default`.
    scope: String,
    /// `AZURE_CLIENT_ID`, for a user-assigned identity.
    client_id: Option<String>,
    /// The identity and the tokens it has; replaced to forget them.
    current: Mutex<Arc<ManagedIdentity>>,
}

impl Identity {
    /// Tokens for `audience`, an Entra App ID URI.
    pub(crate) fn new(audience: &str, client_id: Option<String>) -> Self {
        Self {
            scope: scope(audience),
            current: Mutex::new(Arc::new(ManagedIdentity::new(client_id.clone()))),
            client_id,
        }
    }

    /// The identity to ask; `renew` forgets the tokens of the last one.
    fn identity(&self, renew: bool) -> Arc<ManagedIdentity> {
        // The lock guards one assignment, which cannot be left half done.
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if renew {
            *current = Arc::new(ManagedIdentity::new(self.client_id.clone()));
        }
        let identity = Arc::clone(&current);
        drop(current);
        identity
    }
}

impl Tokens for Identity {
    fn token(&self, renew: bool) -> Result<String, Error> {
        let identity = self.identity(renew);
        // The identity is asynchronous and this client is not. A thread of its
        // own is valid whatever the caller runs on, where `block_on` panics on
        // a current-thread runtime. It costs nothing without an audience.
        let failed = |what: &str| Error::Token(what.to_owned());
        std::thread::scope(|threads| {
            std::thread::Builder::new()
                .spawn_scoped(threads, || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| failed("could not start a runtime"))?
                        .block_on(identity.token(&self.scope))
                        .map_err(|error| Error::Token(error.to_string()))
                })
                .map_err(|_| failed("could not start a thread"))?
                .join()
                .map_err(|_| failed("the request for one stopped"))?
        })
    }
}

/// The scope of an audience, which may be given as one already.
fn scope(audience: &str) -> String {
    let audience = audience.trim().trim_end_matches('/');
    if audience.ends_with("/.default") {
        audience.to_owned()
    } else {
        format!("{audience}/.default")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_audience_becomes_a_scope_once() {
        // spec/20-lookup-service.md §13.3.
        for audience in ["api://abc", "api://abc/", " api://abc/.default "] {
            assert_eq!(scope(audience), "api://abc/.default");
        }
    }

    #[tokio::test]
    async fn without_an_identity_it_is_an_error_even_inside_a_runtime() {
        // As `ihb-identity`'s own test: not asserted where there is one.
        if std::env::var("IDENTITY_ENDPOINT").is_ok() {
            return;
        }
        let error = Identity::new("api://abc", None).token(true).unwrap_err();
        assert!(error.to_string().contains("IDENTITY_ENDPOINT"), "{error}");
    }
}
