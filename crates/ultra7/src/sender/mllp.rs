//! MLLP over a plain socket. `spec/ultra7-test-message-sender.md` `§7.2`.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Instant;

use super::{SendResult, timeout_of};
use crate::model::{Endpoint, Message};

/// MLLP start block.
const START_BLOCK: u8 = 0x0b;
/// MLLP end block (followed by CR).
const END_BLOCK: u8 = 0x1c;
/// Maximum MLLP reply frame buffered from a downstream peer (16 MiB).
const MAX_FRAME_BYTES: usize = 16_777_216;

/// Trim whitespace and strip `[`/`]` from a bracketed IPv6 literal (`None` if empty).
fn clean_mllp_host(host: &str) -> Option<&str> {
    let trimmed = host.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    (!bare.is_empty()).then_some(bare)
}

/// Segment separators to CR, edges trimmed (`§7.2`).
///
/// Leading and trailing ones are removed. Messages typed, pasted or loaded from disk usually carry `\n` or `\r\n`,
/// which receivers fail to parse, and a trailing newline becomes an empty
/// segment, which `hl7-server` refuses.
#[must_use]
pub fn to_er7(content: &str) -> String {
    content
        .replace("\r\n", "\r")
        .replace('\n', "\r")
        .trim_matches('\r')
        .to_owned()
}

/// `MSA-1` of the first `MSA|` segment, if present and non-empty (`§7.2`).
#[must_use]
pub fn extract_ack_code(ack: &str) -> Option<String> {
    ack.replace('\n', "\r")
        .split('\r')
        .filter(|s| s.starts_with("MSA|"))
        .find_map(|s| {
            s.split('|')
                .nth(1)
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
        })
}

/// Send one framed message and judge the ACK (`§7.2`).
///
/// Success is `MSA-1` of `AA` or `CA`; any other code is `NAK: <code>`. A
/// reply with no `MSA-1` at all counts as success, because the tool judges
/// transport, not content. The reply is read until the end block, EOF or the
/// timeout, so a receiver that never closes and never sends `0x1C` yields a
/// timeout failure rather than a hang.
#[must_use]
pub fn send_mllp(endpoint: &Endpoint, message: &Message) -> SendResult {
    let Some(port) = endpoint.port.filter(|p| *p != 0) else {
        return SendResult::failure(0.0, String::new(), "Host and port are required");
    };
    let Some(host) = clean_mllp_host(&endpoint.host) else {
        return SendResult::failure(0.0, String::new(), "Host and port are required");
    };
    let frame = frame_of(message);

    let timeout = timeout_of(endpoint);
    let start = Instant::now();
    let exchange = || -> std::io::Result<Vec<u8>> {
        let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "host did not resolve")
        })?;
        let mut sock = TcpStream::connect_timeout(&addr, timeout)?;
        sock.set_read_timeout(Some(timeout))?;
        sock.set_write_timeout(Some(timeout))?;
        sock.write_all(&frame)?;
        // Read to the end block, EOF or the timeout (`§7.2`), within MAX_FRAME_BYTES.
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let n = sock.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            let read = chunk
                .get(..n)
                .ok_or_else(|| std::io::Error::other("read more than the buffer"))?;
            let done = read.contains(&END_BLOCK);
            buf.extend_from_slice(read);
            if buf.len() > MAX_FRAME_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MLLP reply exceeds maximum frame size",
                ));
            }
            if done {
                break;
            }
        }
        Ok(buf)
    };
    let response = match exchange() {
        Ok(r) => r,
        Err(e) => {
            return SendResult::failure(super::elapsed_ms(start), String::new(), e.to_string());
        }
    };
    parse_ack_result(&response, super::elapsed_ms(start))
}

/// Judge a raw reply (`§7.2`): empty is a failure, `AA` and `CA` succeed,
/// another `MSA-1` is `NAK: <code>`, none at all succeeds.
fn parse_ack_result(raw: &[u8], latency: f64) -> SendResult {
    let text = String::from_utf8_lossy(raw)
        .trim_matches(|c| matches!(c, '\x0b' | '\x1c' | '\r' | '\n'))
        .to_owned();
    if text.is_empty() {
        return SendResult::failure(
            latency,
            String::new(),
            "No ACK received (connection closed)",
        );
    }
    match extract_ack_code(&text) {
        Some(code) if code != "AA" && code != "CA" => {
            SendResult::failure(latency, text, format!("NAK: {code}"))
        }
        _ => SendResult {
            ok: true,
            latency_ms: latency,
            response_summary: text,
            error: None,
        },
    }
}

/// One MLLP frame: start block, ER7 body, end block, CR (`§7.2`).
fn frame_of(message: &Message) -> Vec<u8> {
    let mut frame = vec![START_BLOCK];
    frame.extend_from_slice(to_er7(&message.content).as_bytes());
    frame.extend_from_slice(&[END_BLOCK, b'\r']);
    frame
}

/// Remove and return the first complete reply frame from `buf` (`§7.2a`).
///
/// Leading CR and LF are dropped first. A frame ends at the first `0x1C 0x0D`;
/// failing that, at a `0x1C` that something follows, since a receiver may omit
/// the CR. A `0x1C` that is the last byte so far is not yet a frame: the CR
/// may be in the next read.
fn take_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let lead = buf
        .iter()
        .take_while(|b| matches!(**b, b'\r' | b'\n'))
        .count();
    buf.drain(..lead);
    let end = if let Some(at) = buf.windows(2).position(|w| w == [END_BLOCK, b'\r']) {
        at.checked_add(2)?
    } else {
        let at = buf.iter().position(|b| *b == END_BLOCK)?;
        let end = at.checked_add(1)?;
        if end >= buf.len() {
            return None;
        }
        end
    };
    Some(buf.drain(..end).collect())
}

/// A persistent MLLP connection, for the stream and pipelined modes
/// (`§7.2a`). It is compatible with `hl7-server`, which reads frames from one
/// socket until EOF or its idle timeout.
#[derive(Debug)]
pub struct MllpStreamSession {
    /// The target.
    endpoint: Endpoint,
    /// The open socket, once connected.
    sock: Option<TcpStream>,
    /// Bytes read but not yet part of a returned frame.
    buffer: Vec<u8>,
}

impl MllpStreamSession {
    /// A session that has not connected yet.
    #[must_use]
    pub fn new(endpoint: &Endpoint) -> Self {
        Self {
            endpoint: endpoint.clone(),
            sock: None,
            buffer: Vec::new(),
        }
    }

    /// Open the socket if it is not open.
    ///
    /// # Errors
    /// `Host and port are required`, or the connect error.
    pub fn connect(&mut self) -> std::io::Result<()> {
        if self.sock.is_some() {
            return Ok(());
        }
        let Some(port) = self.endpoint.port.filter(|p| *p != 0) else {
            return Err(std::io::Error::other("Host and port are required"));
        };
        let Some(host) = clean_mllp_host(&self.endpoint.host) else {
            return Err(std::io::Error::other("Host and port are required"));
        };
        let timeout = timeout_of(&self.endpoint);
        let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "host did not resolve")
        })?;
        let sock = TcpStream::connect_timeout(&addr, timeout)?;
        sock.set_read_timeout(Some(timeout))?;
        sock.set_write_timeout(Some(timeout))?;
        self.sock = Some(sock);
        self.buffer.clear();
        Ok(())
    }

    /// Close the socket and drop unread bytes.
    pub fn close(&mut self) {
        self.sock = None;
        self.buffer.clear();
    }

    /// Write one frame without reading its ACK.
    ///
    /// # Errors
    /// The connect or write error.
    pub fn send_frame(&mut self, message: &Message) -> std::io::Result<()> {
        self.connect()?;
        let frame = frame_of(message);
        let sock = self
            .sock
            .as_mut()
            .ok_or_else(|| std::io::Error::other("Stream is not connected"))?;
        sock.write_all(&frame)
    }

    /// Read exactly one ACK frame, keeping any bytes after it.
    ///
    /// A read error or an empty reply closes the session.
    pub fn read_next_ack(&mut self, start: Instant) -> SendResult {
        let frame = match self.read_frame() {
            Ok(frame) => frame,
            Err(e) => {
                self.close();
                return SendResult::failure(super::elapsed_ms(start), String::new(), e.to_string());
            }
        };
        if frame.is_empty() {
            self.close();
        }
        parse_ack_result(&frame, super::elapsed_ms(start))
    }

    /// Send one frame and wait for its ACK.
    pub fn send_message(&mut self, message: &Message) -> SendResult {
        let start = Instant::now();
        if let Err(e) = self.send_frame(message) {
            self.close();
            return SendResult::failure(super::elapsed_ms(start), String::new(), e.to_string());
        }
        self.read_next_ack(start)
    }

    /// The next frame; whatever is buffered at EOF, possibly nothing.
    fn read_frame(&mut self) -> std::io::Result<Vec<u8>> {
        let sock = self
            .sock
            .as_mut()
            .ok_or_else(|| std::io::Error::other("Stream is not connected"))?;
        loop {
            if let Some(frame) = take_frame(&mut self.buffer) {
                return Ok(frame);
            }
            let mut chunk = [0_u8; 4096];
            let n = sock.read(&mut chunk)?;
            if n == 0 {
                return Ok(std::mem::take(&mut self.buffer));
            }
            let read = chunk
                .get(..n)
                .ok_or_else(|| std::io::Error::other("read more than the buffer"))?;
            self.buffer.extend_from_slice(read);
            if self.buffer.len() > MAX_FRAME_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MLLP reply exceeds maximum frame size",
                ));
            }
        }
    }
}
