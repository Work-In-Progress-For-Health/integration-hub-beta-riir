//! The tenant's token signing keys, fetched over HTTPS and cached.
//!
//! Implements `spec/20-lookup-service.md` §12.2.
//!
//! Reference implementation: `jwt.PyJWKClient` as `security.py` uses it
//! (`JWKS_URL`, `JWKS_TIMEOUT_SECONDS = 5`).
//!
//! # Why a small client here
//!
//! One `GET` of a few kilobytes, at most every half minute. The workspace
//! has no general HTTP client (`dashboard`'s is private to it, and a second
//! TLS stack is something `deny.toml` makes you justify), so this is a
//! blocking request over the `rustls` that is already linked, run by the
//! caller on a blocking thread. `pims`'s reference-data client does the same
//! for its one call; the two are separate on purpose, since neither crate
//! should depend on the other for a socket.
//!
//! # Refresh policy
//!
//! The set is cached for [`CACHE_LIFESPAN`] (`PyJWKClient`'s default, 300 s).
//! A token naming a key id that is not cached refreshes the set, as
//! `PyJWKClient` does, but **at most once per [`MIN_REFRESH_INTERVAL`]**.
//! Upstream refreshes on every unknown id, so anyone able to send a token can
//! make the service fetch from Microsoft once per request; the interval
//! bounds that (deviation, `§12.2`).
//!
//! The lock is **never held across a fetch** (`§12.2b`). It was, and three
//! tokens with invented key ids made every good token wait for a slow key
//! host. One caller refreshes; the rest are answered from what is held, or
//! told to come back.

use crate::form::split_at_needle;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, ClientConnection, StreamOwned};

use crate::security::{KeysError, SigningKeys, rsa_public_key_der};

/// Upstream `JWKS_TIMEOUT_SECONDS`: one deadline for the whole exchange
/// (`§12.2b`), not one per read.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a fetched set is trusted (`PyJWKClient`'s default lifespan).
pub const CACHE_LIFESPAN: Duration = Duration::from_secs(300);
/// The shortest gap between two fetches while the held set is fresh.
pub const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// The gap after a failed fetch when no fresh set is held (`§12.2b`). Shorter
/// than [`MIN_REFRESH_INTERVAL`] because every caller is being refused
/// meanwhile, and not zero because that is one fetch per token.
pub const FAILURE_BACKOFF: Duration = Duration::from_secs(5);
/// The largest key document read. Entra's is about 15 KiB.
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// What has been fetched, and what is being.
#[derive(Default)]
struct Cache {
    /// kid to DER `RSAPublicKey`.
    keys: HashMap<String, Vec<u8>>,
    /// When the set was last fetched successfully.
    fetched_at: Option<Instant>,
    /// When the last fetch ended, and whether it succeeded.
    attempted: Option<(Instant, bool)>,
    /// Whether a caller is fetching now.
    refreshing: bool,
}

/// How long things last, gathered so that a test can shorten them.
#[derive(Debug, Clone, Copy)]
struct Timings {
    /// [`FETCH_TIMEOUT`].
    fetch: Duration,
    /// [`CACHE_LIFESPAN`].
    lifespan: Duration,
    /// [`MIN_REFRESH_INTERVAL`].
    interval: Duration,
    /// [`FAILURE_BACKOFF`].
    backoff: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            fetch: FETCH_TIMEOUT,
            lifespan: CACHE_LIFESPAN,
            interval: MIN_REFRESH_INTERVAL,
            backoff: FAILURE_BACKOFF,
        }
    }
}

/// The production [`SigningKeys`]: a tenant's published key set.
pub struct JwksKeys {
    /// `https://login.microsoftonline.com/{tenant}/discovery/v2.0/keys`.
    url: String,
    /// Built on first use, so constructing the service never touches the
    /// trust store.
    tls: OnceLock<Result<Arc<ClientConfig>, ()>>,
    /// The cache. Held only to look or to store, never across a fetch.
    cache: Mutex<Cache>,
    /// Signalled when a refresh ends.
    refreshed: Condvar,
    /// The policy's durations.
    timings: Timings,
}

/// The one refresh in progress. Dropping it records the outcome and wakes
/// the waiters, so a fetch that panicked is a failed attempt rather than one
/// that never ends.
struct Refresh<'a> {
    /// Whose refresh.
    owner: &'a JwksKeys,
    /// The new set, once there is one.
    fetched: Option<HashMap<String, Vec<u8>>>,
}

impl Drop for Refresh<'_> {
    fn drop(&mut self) {
        let mut cache = self.owner.cache();
        let now = Instant::now();
        cache.attempted = Some((now, self.fetched.is_some()));
        if let Some(keys) = self.fetched.take() {
            cache.keys = keys;
            cache.fetched_at = Some(now);
        }
        cache.refreshing = false;
        drop(cache);
        self.owner.refreshed.notify_all();
    }
}

/// A socket on which every operation draws on one shared deadline
/// (`§12.2b`).
struct Timed {
    /// The socket.
    stream: TcpStream,
    /// When the exchange began.
    started: Instant,
    /// How long all of it may take.
    allowed: Duration,
}

impl Timed {
    /// What is left, or `TimedOut`.
    fn remaining(&self) -> std::io::Result<Option<Duration>> {
        self.allowed
            .checked_sub(self.started.elapsed())
            // A zero timeout is refused by the socket, and means the same.
            .filter(|left| !left.is_zero())
            .map(Some)
            .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
    }
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(self.remaining()?)?;
        self.stream.read(buffer)
    }
}

impl Write for Timed {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(self.remaining()?)?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

impl std::fmt::Debug for JwksKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwksKeys")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Split a key URL into `(https, authority, host, port, path)`, accepting
/// RFC 3986 bracketed IPv6 literals and refusing invalid hosts or ports.
fn parse_key_url(url: &str) -> Result<(bool, &str, &str, u16, String), &'static str> {
    let (https, rest) = match url.split_once("://") {
        Some(("https", rest)) => (true, rest),
        Some(("http", rest)) => (false, rest),
        _ => return Err("the key URL is not http or https"),
    };
    let (authority, path) = rest
        .split_once('/')
        .map_or_else(|| (rest, "/".to_owned()), |(a, p)| (a, format!("/{p}")));
    let (host, explicit_port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']').ok_or("the key host is invalid")?;
        if after.is_empty() {
            (host, None)
        } else {
            let port = after.strip_prefix(':').ok_or("the port is invalid")?;
            (host, Some(port))
        }
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err("the key host is invalid");
    }
    let port = match explicit_port {
        None => {
            if https {
                443
            } else {
                80
            }
        }
        Some(raw) => raw
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1)
            .ok_or("the port is invalid")?,
    };
    Ok((https, authority, host, port, path))
}

impl JwksKeys {
    /// The key set of `tenant_id`.
    #[must_use]
    pub fn for_tenant(tenant_id: &str) -> Self {
        Self::at(format!(
            "https://login.microsoftonline.com/{tenant_id}/discovery/v2.0/keys"
        ))
    }

    /// The key set at `url` (`http` or `https`), for tests.
    #[must_use]
    pub fn at(url: String) -> Self {
        Self {
            url,
            tls: OnceLock::new(),
            cache: Mutex::new(Cache::default()),
            refreshed: Condvar::new(),
            timings: Timings::default(),
        }
    }

    /// The cache. A poisoned lock means a holder panicked; the cache is plain
    /// data that is replaced whole, so carry on with what is in it.
    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Fetch and parse the set.
    fn fetch(&self) -> Result<HashMap<String, Vec<u8>>, KeysError> {
        let body = self.get().map_err(|reason| {
            // The reason is a fixed phrase: no URL, header or body.
            tracing::error!(reason, "Could not fetch the token signing keys");
            KeysError::Unavailable
        })?;
        parse_keys(&body)
    }

    /// One `GET`, returning the body of a `200`.
    fn get(&self) -> Result<Vec<u8>, &'static str> {
        let (https, authority, host, port, path) = parse_key_url(&self.url)?;
        let address = (host, port)
            .to_socket_addrs()
            .map_err(|_| "the key host could not be resolved")?
            .next()
            .ok_or("the key host has no address")?;
        let started = Instant::now();
        let stream = Timed {
            stream: TcpStream::connect_timeout(&address, self.timings.fetch)
                .map_err(|_| "could not connect to the key host")?,
            started,
            allowed: self.timings.fetch,
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\n\
             Connection: close\r\n\r\n"
        );
        let raw = if https {
            let tls = self
                .tls
                .get_or_init(|| ihb_tls::client_config().map(Arc::new).map_err(|_| ()))
                .as_ref()
                .map_err(|()| "the trust store is unusable")?;
            let name =
                ServerName::try_from(host.to_owned()).map_err(|_| "the host is not a TLS name")?;
            let connection =
                ClientConnection::new(Arc::clone(tls), name).map_err(|_| "could not start TLS")?;
            exchange(StreamOwned::new(connection, stream), &request)?
        } else {
            exchange(stream, &request)?
        };
        split_ok_body(&raw)
    }
}

/// Send `request` and read to the close, bounded.
fn exchange<S: Read + Write>(mut stream: S, request: &str) -> Result<Vec<u8>, &'static str> {
    stream
        .write_all(request.as_bytes())
        .map_err(|_| "the key request could not be sent")?;
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                // `read` never reports more than the buffer, so `get` always
                // answers; a lie from a broken `Read` is an error, not a panic.
                let read = chunk.get(..n).ok_or("the key document could not be read")?;
                raw.extend_from_slice(read);
                if raw.len() > MAX_DOCUMENT_BYTES {
                    return Err("the key document is too large");
                }
            }
            // A TLS peer closing without `close_notify`; `Connection: close`
            // means the body is complete, and parsing it checks that.
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) => return Err("the key document could not be read"),
        }
    }
    Ok(raw)
}

/// The body of a `200`, de-chunked.
fn split_ok_body(raw: &[u8]) -> Result<Vec<u8>, &'static str> {
    let (head, body) = split_at_needle(raw, b"\r\n\r\n").ok_or("the key answer was incomplete")?;
    let head = String::from_utf8_lossy(head).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|l| l.split(' ').nth(1));
    if status != Some("200") {
        return Err("the key host did not answer 200");
    }
    let chunked = lines.any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    if !chunked {
        return Ok(body.to_vec());
    }
    dechunk(body)
}

/// A chunked body, reassembled. A chunk size is read off the network, so it
/// is never added to: `split_at_checked` refuses one that runs past the data
/// (RCA-LEN-3).
fn dechunk(body: &[u8]) -> Result<Vec<u8>, &'static str> {
    const MALFORMED: &str = "the chunked answer was malformed";
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let (size_line, after_line) = split_at_needle(rest, b"\r\n").ok_or(MALFORMED)?;
        let size = std::str::from_utf8(size_line)
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok())
            .ok_or(MALFORMED)?;
        if size == 0 {
            return Ok(out);
        }
        let (data, after_data) = after_line
            .split_at_checked(size)
            .ok_or("the chunked answer was truncated")?;
        out.extend_from_slice(data);
        rest = after_data
            .strip_prefix(b"\r\n")
            .ok_or("the chunked answer was truncated")?;
    }
}

/// The RSA signing keys in a JWKS document, by `kid`.
///
/// A key that is not RSA is not ours and is skipped. An RSA key whose `kid`,
/// `n` or `e` is missing or is not base64url is **corrupt data from the key
/// host** (RCA-IN-6): the whole fetch is an error, reported with a fixed
/// phrase and nothing from the document, and no key from it is trusted. It is
/// not skipped quietly, which would leave tokens failing for a reason nobody
/// can see (`spec/20-lookup-service.md` §12.2a).
fn parse_keys(body: &[u8]) -> Result<HashMap<String, Vec<u8>>, KeysError> {
    let document: Value = serde_json::from_slice(body).map_err(|_| KeysError::Unavailable)?;
    let mut keys = HashMap::new();
    for jwk in document
        .get("keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if jwk.get("kty").and_then(Value::as_str) != Some("RSA") {
            continue;
        }
        let field = |name: &str| {
            jwk.get(name)
                .and_then(Value::as_str)
                .and_then(|v| URL_SAFE_NO_PAD.decode(v.trim_end_matches('=')).ok())
        };
        let der = match (
            jwk.get("kid").and_then(Value::as_str),
            field("n"),
            field("e"),
        ) {
            (Some(kid), Some(n), Some(e)) => rsa_public_key_der(&n, &e).map(|der| (kid, der)),
            _ => None,
        };
        let Some((kid, der)) = der else {
            tracing::error!("The token signing key document holds a malformed RSA key");
            return Err(KeysError::Unavailable);
        };
        keys.insert(kid.to_owned(), der);
    }
    Ok(keys)
}

impl SigningKeys for JwksKeys {
    /// `spec/20-lookup-service.md` §12.2 and §12.2b.
    fn signing_key(&self, kid: &str) -> Result<Vec<u8>, KeysError> {
        let mut cache = self.cache();
        loop {
            let fresh = cache
                .fetched_at
                .is_some_and(|at| at.elapsed() < self.timings.lifespan);
            if fresh && let Some(key) = cache.keys.get(kid) {
                return Ok(key.clone());
            }

            // Someone is already asking. With a fresh set only unknown key
            // ids get here, and queueing those would let them use up the
            // threads that verify good tokens. With none, nobody can be
            // answered until the fetch ends, and it has a deadline.
            if cache.refreshing {
                if fresh {
                    return Err(KeysError::Unavailable);
                }
                cache = self
                    .refreshed
                    .wait(cache)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            }

            let gap = if fresh {
                self.timings.interval
            } else {
                self.timings.backoff
            };
            if let Some((at, succeeded)) = cache.attempted
                && at.elapsed() < gap
            {
                // After a failure the key may exist and not have been
                // fetched, so "no such key" would be a guess.
                return Err(if succeeded {
                    KeysError::Unknown
                } else {
                    KeysError::Unavailable
                });
            }

            cache.refreshing = true;
            drop(cache);
            let mut refresh = Refresh {
                owner: self,
                fetched: None,
            };
            let fetched = self.fetch()?;
            let key = fetched.get(kid).cloned().ok_or(KeysError::Unknown);
            refresh.fetched = Some(fetched);
            return key;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn answer(head_extra: &str, body: &[u8]) -> Vec<u8> {
        let mut raw = format!("HTTP/1.1 200 OK\r\n{head_extra}\r\n").into_bytes();
        raw.extend_from_slice(body);
        raw
    }

    #[test]
    fn a_plain_body_is_returned_whole() {
        assert_eq!(
            split_ok_body(&answer("", b"{\"keys\":[]}")),
            Ok(b"{\"keys\":[]}".to_vec())
        );
    }

    #[test]
    fn a_chunked_body_is_reassembled() {
        let raw = answer(
            "Transfer-Encoding: chunked\r\n",
            b"4\r\nabcd\r\n3;ext=1\r\nefg\r\n0\r\n\r\n",
        );
        assert_eq!(split_ok_body(&raw), Ok(b"abcdefg".to_vec()));
    }

    /// `RCA-LEN-3`: a chunk size off the network never overflows an addition.
    #[test]
    fn a_huge_chunk_size_is_refused_not_a_panic() {
        for size in ["ffffffffffffffff", "fffffffffffffffe", "7fffffffffffffff"] {
            let raw = answer(
                "Transfer-Encoding: chunked\r\n",
                format!("{size}\r\nabc\r\n0\r\n\r\n").as_bytes(),
            );
            assert_eq!(
                split_ok_body(&raw),
                Err("the chunked answer was truncated"),
                "{size}"
            );
        }
    }

    #[test]
    fn broken_framing_is_an_error() {
        let chunked = |body: &[u8]| answer("transfer-encoding: Chunked\r\n", body);
        assert_eq!(
            split_ok_body(&chunked(b"zz\r\nabc\r\n")),
            Err("the chunked answer was malformed")
        );
        assert_eq!(
            split_ok_body(&chunked(b"3\r\nabc")),
            Err("the chunked answer was truncated")
        );
        assert_eq!(
            split_ok_body(&chunked(b"3\r\nabcXX0\r\n\r\n")),
            Err("the chunked answer was truncated"),
            "no CRLF after the data"
        );
        assert_eq!(
            split_ok_body(b"HTTP/1.1 200 OK\r\n"),
            Err("the key answer was incomplete")
        );
        assert_eq!(
            split_ok_body(b"HTTP/1.1 404 Not Found\r\n\r\nx"),
            Err("the key host did not answer 200")
        );
    }

    fn document(key: &str) -> Vec<u8> {
        format!(r#"{{"keys":[{{"kty":"EC","kid":"ec"}},{key}]}}"#).into_bytes()
    }

    #[test]
    fn rsa_keys_are_read_and_other_kinds_are_skipped() {
        let keys = parse_keys(&document(
            r#"{"kty":"RSA","kid":"k1","n":"gAE","e":"AQAB"}"#,
        ));
        assert!(keys.is_ok_and(|keys| keys.len() == 1 && keys.contains_key("k1")));
    }

    /// RCA-IN-6: a malformed RSA key is an error, never skipped quietly.
    #[test]
    fn a_malformed_rsa_key_fails_the_whole_document() {
        for key in [
            r#"{"kty":"RSA","n":"gAE","e":"AQAB"}"#,
            r#"{"kty":"RSA","kid":"k","e":"AQAB"}"#,
            r#"{"kty":"RSA","kid":"k","n":"gAE"}"#,
            r#"{"kty":"RSA","kid":"k","n":"!!!","e":"AQAB"}"#,
            r#"{"kty":"RSA","kid":7,"n":"gAE","e":"AQAB"}"#,
        ] {
            assert!(
                matches!(parse_keys(&document(key)), Err(KeysError::Unavailable)),
                "{key}"
            );
        }
        assert!(matches!(
            parse_keys(b"not json"),
            Err(KeysError::Unavailable)
        ));
    }

    #[test]
    fn key_urls_are_parsed_and_malformed_authorities_are_refused() {
        assert_eq!(
            parse_key_url("http://localhost/keys"),
            Ok((false, "localhost", "localhost", 80, "/keys".to_owned()))
        );
        assert_eq!(
            parse_key_url("https://login.microsoftonline.com/common/keys"),
            Ok((
                true,
                "login.microsoftonline.com",
                "login.microsoftonline.com",
                443,
                "/common/keys".to_owned()
            ))
        );
        assert_eq!(
            parse_key_url("http://[::1]/keys"),
            Ok((false, "[::1]", "::1", 80, "/keys".to_owned()))
        );
        assert_eq!(
            parse_key_url("http://[::1]:8080/keys"),
            Ok((false, "[::1]:8080", "::1", 8080, "/keys".to_owned()))
        );

        assert_eq!(
            parse_key_url("ftp://localhost/keys"),
            Err("the key URL is not http or https")
        );
        assert_eq!(
            parse_key_url("http:///keys"),
            Err("the key host is invalid")
        );
        assert_eq!(
            parse_key_url("http://[::1/keys"),
            Err("the key host is invalid")
        );
        for bad in [
            "http://localhost:abc/keys",
            "http://localhost:0/keys",
            "http://localhost:99999/keys",
        ] {
            assert_eq!(parse_key_url(bad), Err("the port is invalid"), "{bad}");
        }
    }

    /// What the stub key host does with a connection.
    #[derive(Clone, Copy)]
    enum Answer {
        /// A set holding `k1`.
        Keys,
        /// A `500`.
        Fails,
        /// Accepts and says nothing.
        Stalls,
        /// One byte at a time, each well inside any per-read timeout.
        Trickles,
    }

    /// A key host answering `script` in turn and its last entry thereafter.
    fn host(script: &'static [Answer]) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/keys", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let turn = counter.fetch_add(1, Ordering::SeqCst);
                let _ = socket.read(&mut [0_u8; 2048]);
                match script.get(turn).unwrap_or_else(|| script.last().unwrap()) {
                    Answer::Keys => {
                        let body = document(r#"{"kty":"RSA","kid":"k1","n":"gAE","e":"AQAB"}"#);
                        let _ = socket.write_all(&answer("", &body));
                    }
                    Answer::Fails => {
                        let _ = socket.write_all(b"HTTP/1.1 500 X\r\n\r\n");
                    }
                    // Held open until the client gives up on it.
                    Answer::Stalls => {
                        std::thread::spawn(move || socket.read(&mut [0_u8; 1]));
                    }
                    Answer::Trickles => {
                        std::thread::spawn(move || {
                            while socket.write_all(b"H").is_ok() {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                        });
                    }
                }
            }
        });
        (url, hits)
    }

    /// Keys at `url`, with these durations in milliseconds.
    fn keys_at(url: String, fetch: u64, lifespan: u64, interval: u64, backoff: u64) -> JwksKeys {
        JwksKeys {
            timings: Timings {
                fetch: Duration::from_millis(fetch),
                lifespan: Duration::from_millis(lifespan),
                interval: Duration::from_millis(interval),
                backoff: Duration::from_millis(backoff),
            },
            ..JwksKeys::at(url)
        }
    }

    /// `spec/20-lookup-service.md` §12.2b(3): tokens with invented key ids
    /// against a failing host cause one fetch, not one each.
    #[test]
    fn a_failing_key_host_is_asked_once_per_backoff() {
        let (url, hits) = host(&[Answer::Fails, Answer::Keys]);
        let keys = keys_at(url, 5_000, 300_000, 30_000, 300);

        for i in 0..20 {
            assert_eq!(
                keys.signing_key(&format!("invented-{i}")),
                Err(KeysError::Unavailable)
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let asked = Instant::now();
        while keys.signing_key("k1").is_err() {
            assert!(asked.elapsed() < Duration::from_secs(10), "no recovery");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// `§12.2b`(1) and (2): a stalled refresh delays neither a cached key nor
    /// another unknown one.
    #[test]
    fn a_cached_key_does_not_wait_for_a_refresh() {
        let (url, hits) = host(&[Answer::Keys, Answer::Stalls]);
        let keys = Arc::new(keys_at(url, 3_000, 300_000, 0, 0));
        assert!(keys.signing_key("k1").is_ok());

        let refresher = {
            let keys = Arc::clone(&keys);
            std::thread::spawn(move || keys.signing_key("invented"))
        };
        while hits.load(Ordering::SeqCst) < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }

        let asked = Instant::now();
        assert!(keys.signing_key("k1").is_ok());
        assert_eq!(
            keys.signing_key("also-invented"),
            Err(KeysError::Unavailable)
        );
        assert!(asked.elapsed() < Duration::from_secs(1));
        assert!(!refresher.is_finished(), "the refresh was still running");

        assert_eq!(refresher.join().unwrap(), Err(KeysError::Unavailable));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one refresh at a time");
        assert!(keys.signing_key("k1").is_ok(), "a failure keeps the set");
    }

    /// `§12.2b`(2): at a cold start everyone shares the first fetch.
    #[test]
    fn callers_with_no_key_set_share_one_fetch() {
        let (url, hits) = host(&[Answer::Keys]);
        let keys = Arc::new(keys_at(url, 5_000, 300_000, 30_000, 5_000));

        let callers: Vec<_> = (0..8)
            .map(|_| {
                let keys = Arc::clone(&keys);
                std::thread::spawn(move || keys.signing_key("k1"))
            })
            .collect();
        for caller in callers {
            assert!(caller.join().unwrap().is_ok());
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// `§12.2b`(4): bytes that keep arriving do not extend the deadline.
    #[test]
    fn a_trickling_answer_meets_the_overall_deadline() {
        let (url, _) = host(&[Answer::Trickles]);
        let keys = keys_at(url, 300, 300_000, 30_000, 5_000);

        let asked = Instant::now();
        assert_eq!(keys.signing_key("k1"), Err(KeysError::Unavailable));
        assert!(asked.elapsed() < Duration::from_secs(3));
    }

    /// `§12.2b`: a set past its lifespan is not used because the host is down.
    #[test]
    fn an_expired_set_is_not_served_after_a_failure() {
        let (url, _) = host(&[Answer::Keys, Answer::Fails]);
        let keys = keys_at(url, 5_000, 100, 0, 0);

        assert!(keys.signing_key("k1").is_ok());
        let asked = Instant::now();
        while keys.signing_key("k1").is_ok() {
            assert!(asked.elapsed() < Duration::from_secs(10), "never expired");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(keys.signing_key("k1"), Err(KeysError::Unavailable));
    }
}
