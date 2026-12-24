//! The client itself (`spec/20-lookup-service.md` §13.1, §13.3 to §13.6).

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, ClientConnection, StreamOwned};

use crate::cache::Cache;
use crate::http::{backoff_before, encode_component, exchange, parse_base_url, parse_response};
use crate::token::Identity;
use crate::{Config, Error, Tokens};

/// `urllib3`'s `Retry(status_forcelist=...)` in upstream (§13.5).
const RETRYABLE_STATUSES: [u16; 4] = [429, 502, 503, 504];

/// Which row of a table.
#[derive(Debug, Clone, Copy)]
pub enum Key<'a> {
    /// One value per key column, in the table's own order.
    Positional(&'a [&'a str]),
    /// `(column, value)` pairs.
    Named(&'a [(&'a str, &'a str)]),
}

/// The request path and query for one row (§13.1).
///
/// # Examples
///
/// ```
/// use ihb_lookup::{Key, request_target};
///
/// assert_eq!(
///     request_target("wds_to_cdr_codes", Key::Positional(&["Marital Status", "1"])),
///     "/api/v1/lookup/wds_to_cdr_codes?k=Marital%20Status&k=1"
/// );
/// assert_eq!(
///     request_target("pims_to_mpi_codes", Key::Named(&[("code_type", "gender")])),
///     "/api/v1/lookup/pims_to_mpi_codes?key.code_type=gender"
/// );
/// ```
#[must_use]
pub fn request_target(table: &str, key: Key<'_>) -> String {
    let query: Vec<String> = match key {
        Key::Positional(values) => values
            .iter()
            .map(|value| format!("k={}", encode_component(value)))
            .collect(),
        Key::Named(pairs) => pairs
            .iter()
            .map(|(column, value)| {
                format!(
                    "key.{}={}",
                    encode_component(column),
                    encode_component(value)
                )
            })
            .collect(),
    };
    format!(
        "/api/v1/lookup/{}?{}",
        encode_component(table),
        query.join("&")
    )
}

/// Turn a final answer into a value (§13.4).
///
/// The value is as the service gave it. `""` is a value: the row is there and
/// says so.
///
/// # Errors
///
/// [`Error`]. A `404` is [`Error::KeyNotFound`] only when the service says
/// so: a proxy's own `404`, or a missing table, is not an answer about a key.
pub fn interpret(status: u16, body: &[u8]) -> Result<String, Error> {
    let payload = serde_json::from_slice::<serde_json::Value>(body);
    match status {
        200 => payload
            .map_err(|_| Error::Unparseable)?
            .get("value")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or(Error::NoValue),
        404 => {
            let code = payload.ok().and_then(|payload| {
                let code = payload.get("error")?.as_str()?;
                // One of the service's code words, and nothing longer.
                (code.len() <= 64 && code.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
                    .then(|| code.to_owned())
            });
            Err(match code.as_deref() {
                Some("key_not_found") => Error::KeyNotFound,
                Some(code) if !code.is_empty() => Error::NotFound(code.to_owned()),
                _ => Error::NotFound("with no error code".to_owned()),
            })
        }
        other => Err(Error::Status(other)),
    }
}

/// The client: `http` and `https`, with `urllib3`'s retry rules.
pub struct Client {
    /// The settings.
    config: Config,
    /// TLS settings, built once: assembling the root store per request is
    /// measurable (`dashboard`'s `HttpsClient` does the same).
    tls: Arc<ClientConfig>,
    /// Where a token comes from, when there is an audience.
    tokens: Option<Box<dyn Tokens>>,
    /// Values already asked for.
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Neither the credentials nor the cached codes.
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl Client {
    /// A client for `config`.
    ///
    /// # Errors
    ///
    /// [`ihb_tls::TrustError`] when `SSL_CERT_FILE` names an unusable bundle
    /// (`spec/18-deployment.md` §4.3: fatal, not a fallback).
    pub fn new(config: Config) -> Result<Self, ihb_tls::TrustError> {
        let tokens = config
            .audience
            .as_deref()
            .map(|audience| -> Box<dyn Tokens> {
                Box::new(Identity::new(audience, config.identity_client_id.clone()))
            });
        Self::with_tokens(config, tokens)
    }

    /// A client whose tokens come from somewhere else, for tests.
    ///
    /// # Errors
    ///
    /// As [`Client::new`].
    pub fn with_tokens(
        config: Config,
        tokens: Option<Box<dyn Tokens>>,
    ) -> Result<Self, ihb_tls::TrustError> {
        Ok(Self {
            cache: Mutex::new(Cache::new(config.cache_ttl, config.cache_max_entries)),
            tls: Arc::new(ihb_tls::client_config()?),
            config,
            tokens,
        })
    }

    /// The value of one row of `table` (§13.1), blocking until there is an
    /// answer or no retry is left.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn get(&self, table: &str, key: Key<'_>) -> Result<String, Error> {
        let target = request_target(table, key);
        let cached = self.cache().get(&target, Instant::now());
        if let Some(value) = cached {
            return Ok(value);
        }
        // `block_in_place` panics on a current-thread runtime and is
        // meaningless outside one, so it is used only where it is valid.
        let value = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| self.ask(&target))
            }
            _ => self.ask(&target),
        }?;
        self.cache().put(&target, &value, Instant::now());
        Ok(value)
    }

    /// The cache. A panic elsewhere cannot leave it half changed in a way that
    /// matters: at worst an entry is missing.
    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask the service, with a token if there is an audience.
    fn ask(&self, target: &str) -> Result<String, Error> {
        let base = self
            .config
            .base_url
            .as_deref()
            .ok_or(Error::NotConfigured)?;
        let Some(tokens) = &self.tokens else {
            let (status, body) = self.send(base, target, None)?;
            return interpret(status, &body);
        };
        let token = tokens.token(false)?;
        let (mut status, mut body) = self.send(base, target, Some(&token))?;
        if status == 401 {
            // The one it had may have been revoked, or its key rotated. Being
            // given the same one again says that asking again is no use.
            let fresh = tokens.token(true)?;
            if fresh != token {
                (status, body) = self.send(base, target, Some(&fresh))?;
            }
        }
        interpret(status, &body)
    }

    /// Up to `max_retries + 1` attempts, with [`backoff_before`] between them.
    fn send(&self, base: &str, target: &str, token: Option<&str>) -> Result<(u16, Vec<u8>), Error> {
        let mut retry = 0_u32;
        loop {
            let outcome = self.attempt(base, target, token);
            let retryable = match &outcome {
                Ok((status, _)) => RETRYABLE_STATUSES.contains(status),
                Err(_) => true,
            };
            // The next retry and the wait before it; either that cannot be
            // computed (or a negative wait) ends the retrying here, as running
            // out of retries does (§13.5).
            let next = retry.checked_add(1);
            let wait = next
                .and_then(|next| backoff_before(next, self.config.backoff_seconds))
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
            match (retryable && retry < self.config.max_retries, next, wait) {
                (true, Some(next), Some(wait)) => {
                    retry = next;
                    std::thread::sleep(wait);
                }
                _ => return outcome.map_err(Error::Request),
            }
        }
    }

    /// One attempt: the status and body, or what failed.
    fn attempt(
        &self,
        base: &str,
        target: &str,
        token: Option<&str>,
    ) -> Result<(u16, Vec<u8>), String> {
        let (https, authority, host, port, path) =
            parse_base_url(base, target).map_err(str::to_owned)?;

        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\n\
             Connection: close\r\n"
        );
        let bearer = token.map(|token| format!("Bearer {token}"));
        let key = self.config.api_key.as_ref().map(ihb_config::Secret::expose);
        for (name, value) in [("Authorization", bearer.as_deref()), ("X-API-Key", key)] {
            let Some(value) = value else { continue };
            // A line break would start a header of its own.
            if value.chars().any(|c| !(' '..='~').contains(&c)) {
                return Err("a credential cannot be sent as a header".to_owned());
            }
            for part in [name, ": ", value, "\r\n"] {
                request.push_str(part);
            }
        }
        request.push_str("\r\n");

        let deadline = Instant::now()
            .checked_add(self.config.timeout)
            .ok_or_else(|| "the timeout is out of range".to_owned())?;
        let address = (host, port)
            .to_socket_addrs()
            .map_err(|_| "the host could not be resolved".to_owned())?
            .next()
            .ok_or_else(|| "the host has no address".to_owned())?;
        let stream = TcpStream::connect_timeout(&address, self.config.timeout)
            .map_err(|_| "could not connect".to_owned())?;
        // A deadline per read and write, not for the whole exchange: the
        // exchange is one small request and one small response, and the
        // `Instant` above bounds the total below.
        stream
            .set_read_timeout(Some(self.config.timeout))
            .and_then(|()| stream.set_write_timeout(Some(self.config.timeout)))
            .map_err(|_| "could not set a deadline".to_owned())?;

        let raw = if https {
            let name = ServerName::try_from(host.to_owned())
                .map_err(|_| "the host is not a valid TLS name".to_owned())?;
            let connection = ClientConnection::new(Arc::clone(&self.tls), name)
                .map_err(|_| "could not start TLS".to_owned())?;
            exchange(StreamOwned::new(connection, stream), &request, deadline)?
        } else {
            exchange(stream, &request, deadline)?
        };
        parse_response(&raw)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ihb_config::Secret;

    use super::*;

    /// Serve `answers` (raw HTTP responses), one per connection; returns the
    /// base URL and the requests seen.
    fn serve(answers: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::clone(&seen);
        std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                let mut buffer = [0_u8; 4096];
                let n = socket.read(&mut buffer).unwrap_or(0);
                requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buffer[..n]).into_owned());
                let _ = socket.write_all(answer.as_bytes());
            }
        });
        (base, seen)
    }

    fn answer(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn ok() -> String {
        answer(200, r#"{"value":"M"}"#)
    }

    fn config(base: &str, max_retries: u32) -> Config {
        Config {
            base_url: Some(base.to_owned()),
            max_retries,
            backoff_seconds: 0.0,
            ..Config::default()
        }
    }

    const KEY: Key<'static> = Key::Positional(&["Sex", "1"]);

    #[test]
    fn the_request_names_the_table_and_the_key_and_carries_no_credential() {
        // spec/20-lookup-service.md §13.1, §13.3.
        let (base, seen) = serve(vec![ok()]);
        let client = Client::new(config(&base, 0)).unwrap();
        assert_eq!(
            client.get("codes", Key::Positional(&["Sex", "a/b"])),
            Ok("M".to_string())
        );
        let request = seen.lock().unwrap()[0].clone();
        assert!(
            request.starts_with("GET /api/v1/lookup/codes?k=Sex&k=a%2Fb HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(request.contains("Accept: application/json"));
        assert!(!request.contains("Authorization") && !request.contains("X-API-Key"));
    }

    #[test]
    fn a_transient_status_is_retried_and_the_retries_are_bounded() {
        // spec/20-lookup-service.md §13.5.
        let (base, seen) = serve(vec![answer(503, ""), answer(429, ""), ok()]);
        let client = Client::new(config(&base, 3)).unwrap();
        assert_eq!(client.get("codes", KEY), Ok("M".to_string()));
        assert_eq!(seen.lock().unwrap().len(), 3);

        let (base, seen) = serve(vec![answer(503, ""), answer(503, ""), ok()]);
        let client = Client::new(config(&base, 1)).unwrap();
        assert_eq!(client.get("codes", KEY), Err(Error::Status(503)));
        assert_eq!(seen.lock().unwrap().len(), 2, "one try and one retry");
    }

    #[test]
    fn an_answer_that_retrying_cannot_change_is_not_retried() {
        for status in [400, 401, 403, 404, 500] {
            let (base, seen) = serve(vec![answer(status, ""), ok()]);
            let client = Client::new(config(&base, 3)).unwrap();
            assert!(client.get("codes", KEY).is_err(), "{status}");
            assert_eq!(seen.lock().unwrap().len(), 1, "{status}");
        }
    }

    #[test]
    fn a_service_that_is_not_there_and_one_that_is_not_named_are_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let error = Client::new(config(&base, 1)).unwrap().get("codes", KEY);
        assert_eq!(error, Err(Error::Request("could not connect".to_owned())));

        let client = Client::new(Config::default()).unwrap();
        assert_eq!(client.get("codes", KEY), Err(Error::NotConfigured));
    }

    #[test]
    fn only_the_services_own_word_says_a_key_is_missing() {
        // spec/20-lookup-service.md §13.4; upstream #530's second commit.
        assert_eq!(
            interpret(404, br#"{"error":"key_not_found"}"#),
            Err(Error::KeyNotFound)
        );
        assert_eq!(
            interpret(404, br#"{"error":"table_not_found"}"#),
            Err(Error::NotFound("table_not_found".to_owned()))
        );
        for body in [
            "",
            "<html>",
            "{}",
            r#"{"error":""}"#,
            r#"{"error":"No row for SMITH"}"#,
        ] {
            let error = interpret(404, body.as_bytes()).unwrap_err();
            assert_eq!(error, Error::NotFound("with no error code".to_owned()));
        }
        assert_eq!(interpret(200, b"<html>"), Err(Error::Unparseable));
        assert_eq!(interpret(200, br#"{"value":3}"#), Err(Error::NoValue));
        assert_eq!(interpret(200, br#"{"value":""}"#), Ok(String::new()));
    }

    /// Tokens `t1`, `t2`, … one more each time a renewal is asked for, up to
    /// `last`.
    struct Numbered {
        renewals: AtomicUsize,
        last: usize,
    }

    impl Tokens for Numbered {
        fn token(&self, renew: bool) -> Result<String, Error> {
            if renew {
                self.renewals.fetch_add(1, Ordering::SeqCst);
            }
            let number = (self.renewals.load(Ordering::SeqCst) + 1).min(self.last);
            Ok(format!("t{number}"))
        }
    }

    #[test]
    fn a_refused_token_is_renewed_once_and_not_sent_twice() {
        // spec/20-lookup-service.md §13.3.
        for (last, requests, value) in [
            (2, vec!["Bearer t1", "Bearer t2"], Ok("M".to_string())),
            (1, vec!["Bearer t1"], Err(Error::Status(401))),
        ] {
            let (base, seen) = serve(vec![answer(401, ""), ok()]);
            let tokens = Numbered {
                renewals: AtomicUsize::new(0),
                last,
            };
            let client = Client::with_tokens(config(&base, 0), Some(Box::new(tokens))).unwrap();
            assert_eq!(client.get("codes", KEY), value);
            let seen = seen.lock().unwrap().clone();
            assert_eq!(seen.len(), requests.len());
            for (request, header) in seen.iter().zip(requests) {
                assert!(
                    request.contains(&format!("Authorization: {header}\r\n")),
                    "{request}"
                );
            }
        }
    }

    #[test]
    fn a_credential_is_a_header_and_cannot_be_two() {
        let (base, seen) = serve(vec![ok()]);
        let mut config = config(&base, 0);
        config.api_key = Some(Secret::new("k3y"));
        let client = Client::new(config.clone()).unwrap();
        client.get("codes", KEY).unwrap();
        assert!(seen.lock().unwrap()[0].contains("X-API-Key: k3y\r\n"));
        assert!(!format!("{client:?}").contains("k3y"), "never printed");

        config.api_key = Some(Secret::new("k3y\r\nX-Other: 1"));
        let error = Client::new(config).unwrap().get("codes", KEY).unwrap_err();
        assert!(!error.to_string().contains("k3y"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cached_value_is_asked_for_once_and_a_failure_is_not_cached() {
        // spec/20-lookup-service.md §13.6, on the runtime a service has.
        let (base, seen) = serve(vec![answer(404, r#"{"error":"key_not_found"}"#), ok()]);
        let mut config = config(&base, 0);
        config.cache_ttl = Duration::from_secs(600);
        let client = Client::new(config).unwrap();
        assert_eq!(client.get("codes", KEY), Err(Error::KeyNotFound));
        for _ in 0..3 {
            assert_eq!(client.get("codes", KEY), Ok("M".to_string()));
        }
        assert_eq!(seen.lock().unwrap().len(), 2);
    }
}
