//! One `GET` over a blocking socket, and how long to wait before the next
//! (`spec/20-lookup-service.md` §13.5).
//!
//! Every error is a fixed string that names the step that failed, never the
//! request or the answer, so a failed lookup cannot put a code or a credential
//! in a log line.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::time::Instant;

/// The most answer body read. A lookup answer is a few hundred bytes; a
/// misrouted request can return a whole HTML page, and reading it all helps
/// nobody.
const MAX_BODY: u64 = 64 * 1024;

/// How much is read before giving up: the body limit plus headroom for the
/// headers (`RCA-EXC-1`: a constant expression).
const MAX_READ: u64 = MAX_BODY + 8192;

/// Percent-encode a query component.
///
/// Everything except the RFC 3986 unreserved set is encoded. Python's `urlencode` (`quote_plus`) leaves `-_.~` and
/// alphanumerics alone too, and turns a space into `+`; a space is encoded
/// as `%20` here, which the lookup service decodes identically.
///
/// # Examples
///
/// ```
/// use ihb_lookup::encode_component;
///
/// assert_eq!(encode_component("nhs-status"), "nhs-status");
/// assert_eq!(encode_component("a/b"), "a%2Fb");
/// ```
#[must_use]
pub fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Split a base URL and target suffix into `(https, authority, host, port, path)`,
/// handling RFC 3986 bracketed IPv6 literals and refusing invalid or out-of-range ports.
pub(crate) fn parse_base_url<'a>(
    base: &'a str,
    target: &str,
) -> Result<(bool, &'a str, &'a str, u16, String), &'static str> {
    let (https, rest) = match base.split_once("://") {
        Some(("http", rest)) => (false, rest),
        Some(("https", rest)) => (true, rest),
        _ => return Err("the base URL is not http or https"),
    };
    let (authority, prefix) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let (host, explicit_port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or("the base URL host is invalid")?;
        if after.is_empty() {
            (host, None)
        } else {
            let port = after
                .strip_prefix(':')
                .ok_or("the base URL port is invalid")?;
            (host, Some(port))
        }
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err("the base URL names no host");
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
            .ok_or("the base URL port is invalid")?,
    };
    let path = if prefix.is_empty() {
        target.to_owned()
    } else {
        format!("/{prefix}{target}")
    };
    Ok((https, authority, host, port, path))
}

/// Send `request`, read everything up to the close, giving up at `deadline`
/// (checked between reads) and stopping once more than `MAX_BODY` plus a
/// header allowance has arrived.
///
/// Errors are fixed strings that name the step that failed, never the
/// request or response, so a lookup failure cannot leak a code or a key into
/// a log line.
pub(crate) fn exchange<S: Read + Write>(
    mut stream: S,
    request: &str,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    stream
        .write_all(request.as_bytes())
        .map_err(|_| "the request could not be sent".to_owned())?;
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if Instant::now() > deadline {
            return Err("no answer within the deadline".to_owned());
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let read = chunk
                    .get(..n)
                    .ok_or_else(|| "the answer could not be read".to_owned())?;
                raw.extend_from_slice(read);
                if u64::try_from(raw.len()).is_ok_and(|length| length > MAX_READ) {
                    break;
                }
            }
            // A TLS peer that closes without `close_notify` surfaces as
            // `UnexpectedEof`; with `Connection: close` the body is complete
            // by then, and `parse_response` checks it parses.
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) => return Err("the answer could not be read".to_owned()),
        }
    }
    Ok(raw)
}

/// Split a raw HTTP/1.1 response into status and (de-chunked) body.
///
/// # Errors
///
/// A description with no values in it.
pub(crate) fn parse_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let (head_bytes, body) =
        split_at_needle(raw, b"\r\n\r\n").ok_or_else(|| "the answer was incomplete".to_owned())?;
    let head = String::from_utf8_lossy(head_bytes).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "the answer had no status".to_owned())?;
    let chunked = lines.any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    if !chunked {
        return Ok((status, body.to_vec()));
    }

    // uvicorn answers `Connection: close` with a content-length, but a
    // proxy in front of it may chunk; handle it rather than assume.
    let malformed = || "the chunked answer was malformed".to_owned();
    let truncated = || "the chunked answer was truncated".to_owned();
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let (size_line, after_line) = split_at_needle(rest, b"\r\n").ok_or_else(malformed)?;
        let size = std::str::from_utf8(size_line)
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok())
            .ok_or_else(malformed)?;
        if size == 0 {
            return Ok((status, out));
        }
        // The size came off the network: never added to (RCA-LEN-3).
        let (data, after_data) = after_line.split_at_checked(size).ok_or_else(truncated)?;
        out.extend_from_slice(data);
        rest = after_data.strip_prefix(b"\r\n").ok_or_else(truncated)?;
    }
}

/// What comes before and after the first `needle` in `haystack`.
fn split_at_needle<'a>(haystack: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = haystack
        .windows(needle.len())
        .position(|window| window == needle)?;
    let (before, from_needle) = haystack.split_at_checked(at)?;
    Some((before, from_needle.get(needle.len()..)?))
}

/// Seconds to sleep before retry number `retry` (1-based): none before the
/// first, `backoff * 2^(retry-1)` after (`urllib3` 2.x
/// `Retry.get_backoff_time`, §13.5).
///
/// # Examples
///
/// ```
/// use ihb_lookup::backoff_before;
///
/// assert_eq!(backoff_before(1, 0.5), Some(0.0));
/// assert_eq!(backoff_before(2, 0.5), Some(1.0));
/// assert_eq!(backoff_before(3, 0.5), Some(2.0));
/// // 2^40 does not fit a `u32`: there is no delay to name, so no retry.
/// assert_eq!(backoff_before(41, 0.5), None);
/// ```
///
/// `None` when the delay cannot be computed; no ceiling is declared for it
/// (§13.5), so none is invented, and the caller stops retrying.
#[must_use]
pub fn backoff_before(retry: u32, backoff_seconds: f64) -> Option<f64> {
    if retry <= 1 {
        return Some(0.0);
    }
    let factor = 2_u32.checked_pow(retry.checked_sub(1)?)?;
    ihb_runtime::float::mul(backoff_seconds, f64::from(factor))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(extra: &str, body: &[u8]) -> Vec<u8> {
        let mut raw = format!("HTTP/1.1 200 OK\r\n{extra}\r\n").into_bytes();
        raw.extend_from_slice(body);
        raw
    }

    /// RCA-LEN-3: a chunk size off the network is never added to.
    #[test]
    fn a_huge_chunk_size_is_refused_not_a_panic() {
        for size in ["ffffffffffffffff", "fffffffffffffffe", "7fffffffffffffff"] {
            let raw = answer(
                "Transfer-Encoding: chunked\r\n",
                format!("{size}\r\nabc\r\n0\r\n\r\n").as_bytes(),
            );
            assert_eq!(
                parse_response(&raw),
                Err("the chunked answer was truncated".to_owned()),
                "{size}"
            );
        }
    }

    #[test]
    fn a_chunked_body_is_reassembled_and_broken_framing_is_an_error() {
        let ok = answer(
            "transfer-encoding: Chunked\r\n",
            b"4\r\nabcd\r\n3\r\nefg\r\n0\r\n\r\n",
        );
        assert_eq!(parse_response(&ok), Ok((200, b"abcdefg".to_vec())));
        let bad = answer("transfer-encoding: chunked\r\n", b"zz\r\nabc\r\n");
        assert_eq!(
            parse_response(&bad),
            Err("the chunked answer was malformed".to_owned())
        );
        assert_eq!(
            parse_response(&answer("transfer-encoding: chunked\r\n", b"3\r\nabcXX")),
            Err("the chunked answer was truncated".to_owned()),
            "no CRLF after the data"
        );
    }

    /// §13.5: a delay that cannot be computed is no delay, not a cap.
    #[test]
    fn a_backoff_that_overflows_is_none() {
        assert_eq!(backoff_before(33, 1.0), None);
        assert_eq!(backoff_before(32, 1.0), Some(f64::from(1_u32 << 31)));
        assert_eq!(backoff_before(0, 1.0), Some(0.0));
    }

    #[test]
    fn the_backoff_schedule_matches_urllib3() {
        // spec/20-lookup-service.md §13.5.
        assert_eq!(backoff_before(1, 0.5), Some(0.0));
        assert_eq!(backoff_before(4, 0.5), Some(4.0));
    }

    #[test]
    fn base_urls_are_parsed_strictly_without_inventing_a_port() {
        assert_eq!(
            parse_base_url("http://lookup", "/api/v1/lookup"),
            Ok((false, "lookup", "lookup", 80, "/api/v1/lookup".to_owned()))
        );
        assert_eq!(
            parse_base_url("https://lookup/ref", "/api/v1/lookup"),
            Ok((
                true,
                "lookup",
                "lookup",
                443,
                "/ref/api/v1/lookup".to_owned()
            ))
        );
        assert_eq!(
            parse_base_url("http://[::1]", "/api"),
            Ok((false, "[::1]", "::1", 80, "/api".to_owned()))
        );
        assert_eq!(
            parse_base_url("http://[::1]:8080", "/api"),
            Ok((false, "[::1]:8080", "::1", 8080, "/api".to_owned()))
        );

        assert_eq!(
            parse_base_url("http:///v1", "/api"),
            Err("the base URL names no host")
        );
        assert_eq!(
            parse_base_url("http://[::1", "/api"),
            Err("the base URL host is invalid")
        );
        for bad in [
            "http://localhost:99999",
            "http://localhost:0",
            "http://localhost:abc",
        ] {
            assert_eq!(
                parse_base_url(bad, "/api"),
                Err("the base URL port is invalid"),
                "{bad}"
            );
        }
    }
}
