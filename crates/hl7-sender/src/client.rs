//! The MLLP connection to the downstream system.
//!
//! Implements `spec/10-senders.md` §3.
//!
//! # One connection, rebuilt when it dies
//!
//! §3.1 — a long-lived TCP connection, not one per message. MPI and the
//! other receivers expect it, and opening a socket per message against a
//! system taking thousands an hour is a different load profile than the one
//! they were sized for.
//!
//! The cost is that a connection can go stale between messages without
//! anyone noticing, so §3.2 checks before each send and §3.4 retries once
//! on a timeout. Both are here.
//!
//! The other cost is that a reply can be left over from the message before.
//! §3.8: one that is already waiting, or that names another message, is
//! never taken as the answer to this one, and the connection it came on is
//! dropped.

use std::io;
use std::time::Duration;

use ihb_sender::{Delivery, DeliveryError, NackClass, Verdict};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::ack::{Correlation, correlate, evaluate};

/// Where to send, and how long to wait.
#[derive(Debug, Clone)]
pub struct Destination {
    /// `RECEIVER_MLLP_HOST`.
    pub host: String,
    /// `RECEIVER_MLLP_PORT`.
    pub port: u16,
    /// `ACK_TIMEOUT_SECONDS`: the most one attempt may take, from connecting
    /// to the last byte of the reply (§3.9).
    pub ack_timeout: Duration,
}

impl Destination {
    /// `host:port` (bracketing bare IPv6 literals), for connecting and for log lines.
    #[must_use]
    pub fn address(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// An MLLP client that keeps its connection between messages.
#[derive(Debug)]
pub struct MllpClient {
    /// Where it sends.
    destination: Destination,
    /// The connection, when there is one.
    stream: Option<TcpStream>,
}

impl MllpClient {
    /// A client that will connect on its first send.
    #[must_use]
    pub const fn new(destination: Destination) -> Self {
        Self {
            destination,
            stream: None,
        }
    }

    /// Where this sends.
    #[must_use]
    pub const fn destination(&self) -> &Destination {
        &self.destination
    }

    /// One attempt, bounded as a whole by `ACK_TIMEOUT_SECONDS` (§3.9).
    ///
    /// One deadline rather than one per read: a peer that sent a byte before
    /// each timeout, or that never read what it was sent, held the sender
    /// for as long as it liked, and the session with it. On a timeout the
    /// connection may be part-way through a frame, so every caller drops it.
    async fn attempt(&mut self, message: &str) -> Result<String, Attempt> {
        let limit = self.destination.ack_timeout;
        tokio::time::timeout(limit, self.exchange(message))
            .await
            .unwrap_or(Err(Attempt::Timeout))
    }

    /// Send once over the current connection, opening one if needed.
    ///
    /// Returns the reply's payload, MLLP framing already stripped (§3.6).
    /// Unbounded in itself; [`Self::attempt`] is what holds it to a deadline.
    async fn exchange(&mut self, message: &str) -> Result<String, Attempt> {
        // §3.2 and §3.8.1 — check before sending, and rebuild if the peer
        // has gone or has already said something we did not ask for.
        match self.probe() {
            Probe::Usable => {}
            Probe::Closed => {
                tracing::info!(
                    address = %self.destination.address(),
                    "the connection was closed by the peer; rebuilding"
                );
                self.stream = None;
            }
            Probe::Unread => {
                tracing::warn!(
                    address = %self.destination.address(),
                    "unread data from the peer is waiting before a send; \
                     rebuilding so it cannot be read as this message's ACK"
                );
                self.stream = None;
            }
        }

        if self.stream.is_none() {
            let stream = TcpStream::connect(self.destination.address())
                .await
                .map_err(|error| Attempt::Connection(error.to_string()))?;
            tracing::info!(address = %self.destination.address(), "connected");
            self.stream = Some(stream);
        }

        let Some(stream) = self.stream.as_mut() else {
            return Err(Attempt::Connection("no connection".to_string()));
        };

        stream
            .write_all(&hl7_2_mllp::encode(message.as_bytes()))
            .await
            .map_err(|error| Attempt::Connection(error.to_string()))?;
        stream
            .flush()
            .await
            .map_err(|error| Attempt::Connection(error.to_string()))?;

        let mut framer = hl7_2_mllp::Framer::new();
        let reply = read_frame(stream, &mut framer).await?;
        // §3.8.1 also covers bytes already taken off the socket. A peek
        // before the next send cannot see them, and more may be in flight.
        if !framer.is_empty() {
            tracing::warn!(
                address = %self.destination.address(),
                "unexpected bytes after the acknowledgement; closing the connection"
            );
            self.disconnect();
        }
        Ok(reply)
    }

    /// Whether the next send may use the connection.
    ///
    /// A zero-byte read on a readable socket means the far end is gone. A
    /// byte already waiting belongs to an earlier exchange, since nothing
    /// has been sent that it could be answering: a second acknowledgement
    /// (`CA` then `AA`), or a duplicate. It is not drained, because there is
    /// no way to know how much more of it is still on its way (§3.8.1).
    fn probe(&self) -> Probe {
        let Some(stream) = self.stream.as_ref() else {
            return Probe::Usable;
        };

        let mut probe = [0_u8; 1];
        let mut buffer = tokio::io::ReadBuf::new(&mut probe);
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);

        match stream.poll_peek(&mut context, &mut buffer) {
            // Readable and empty means the peer closed; an error on the
            // socket is as good as closed. Either way the next send needs a
            // new connection.
            std::task::Poll::Ready(Ok(0) | Err(_)) => Probe::Closed,
            std::task::Poll::Ready(Ok(_)) => Probe::Unread,
            // Nothing to say yet: open, and in step.
            std::task::Poll::Pending => Probe::Usable,
        }
    }

    /// Read what `reply` says about `message` (§3.7, §3.8).
    ///
    /// Drops the connection when the reply is not an acknowledgement of
    /// `message`: the real one may still arrive, and the next message must
    /// not find it.
    fn judge(&mut self, message: &str, reply: &str) -> Verdict {
        let verdict = match correlate(message, reply) {
            // Before the code is read: an `AR` for another message must not
            // dead-letter this one, any more than its `AA` may complete it.
            Correlation::Another => {
                let reason = "the acknowledgement names a different message".to_string();
                tracing::error!("{reason}");
                Verdict::Nack {
                    class: NackClass::Invalid,
                    code: None,
                    reason,
                    acknowledgement: reply.to_string(),
                }
            }
            Correlation::Ours => evaluate(reply),
            Correlation::Unnamed => {
                let verdict = evaluate(reply);
                if verdict.is_accepted() {
                    tracing::warn!(
                        address = %self.destination.address(),
                        "the acknowledgement carries no MSA-2; accepting it unmatched"
                    );
                }
                verdict
            }
        };

        if matches!(
            verdict,
            Verdict::Nack {
                class: NackClass::Invalid,
                ..
            }
        ) {
            self.disconnect();
        }
        verdict
    }

    /// Drop the connection, so the next send opens a new one.
    fn disconnect(&mut self) {
        self.stream = None;
    }
}

/// What [`MllpClient::probe`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// Open and silent, or not opened yet.
    Usable,
    /// The peer has gone (§3.2).
    Closed,
    /// Something is waiting to be read that no send asked for (§3.8.1).
    Unread,
}

/// What one attempt produced.
#[derive(Debug)]
enum Attempt {
    /// Not finished within the timeout. Retryable once (§3.4).
    Timeout,
    /// A socket error. Not retried here (§3.5).
    Connection(String),
}

impl Delivery for MllpClient {
    fn endpoint(&self) -> String {
        self.destination.address()
    }

    /// §3.3, §3.4 and §3.5.
    async fn deliver(&mut self, message: &str) -> Result<Verdict, DeliveryError> {
        // §1.1 and §3.3. An embedded frame boundary can make the peer
        // acknowledge only a prefix of the message.
        if !hl7_2_mllp::is_framable(message.as_bytes()) {
            return Err(DeliveryError::Unexpected(
                "the message contains an MLLP framing byte".to_string(),
            ));
        }
        match self.attempt(message).await {
            Ok(reply) => return Ok(self.judge(message, &reply)),

            Err(Attempt::Timeout) => {
                // §3.4 — close, reopen, and retry **exactly once**. A
                // receiver that was restarting when the first attempt went
                // out will answer the second.
                let seconds = self.destination.ack_timeout.as_secs();
                tracing::warn!(
                    seconds,
                    "no ACK within the timeout; retrying once on a new connection"
                );
                self.disconnect();
            }

            Err(Attempt::Connection(reason)) => {
                // §3.5 — rebuild for next time, and fail this message now.
                self.disconnect();
                return Err(DeliveryError::Connection(format!(
                    "Connection error while sending message: {reason}"
                )));
            }
        }

        match self.attempt(message).await {
            Ok(reply) => Ok(self.judge(message, &reply)),
            Err(Attempt::Timeout) => {
                self.disconnect();
                // §3.4's exact wording.
                Err(DeliveryError::Connection(format!(
                    "No ACK received within {} seconds",
                    self.destination.ack_timeout.as_secs()
                )))
            }
            Err(Attempt::Connection(reason)) => {
                self.disconnect();
                Err(DeliveryError::Connection(format!(
                    "Connection error while sending message: {reason}"
                )))
            }
        }
    }
}

/// Read one MLLP frame. The caller's deadline bounds it (§3.9).
///
/// §3.6 — the framing is stripped before the reply is evaluated.
async fn read_frame(
    stream: &mut TcpStream,
    framer: &mut hl7_2_mllp::Framer,
) -> Result<String, Attempt> {
    let mut chunk = vec![0_u8; 8192];

    loop {
        let read = match stream.read(&mut chunk).await {
            Ok(0) => {
                // The peer closed mid-reply. Not a timeout: retrying on a
                // fresh connection is right, but so is saying what
                // happened.
                return Err(Attempt::Connection(
                    "the receiver closed the connection before replying".to_string(),
                ));
            }
            Ok(read) => read,
            Err(error) => return Err(Attempt::Connection(error.to_string())),
        };

        // `read` never exceeds the buffer; one that does is a connection
        // failure, not a panic (RCA-LEN-2).
        let Some(received) = chunk.get(..read) else {
            return Err(Attempt::Connection(
                "a read reported more than the buffer".to_string(),
            ));
        };
        framer.push(received);

        match framer.next_frame() {
            Ok(Some(frame)) => {
                return String::from_utf8(frame).map_err(|_| {
                    Attempt::Connection("the acknowledgement is not valid UTF-8".to_string())
                });
            }
            Ok(None) => {}
            Err(error) => return Err(Attempt::Connection(error.to_string())),
        }
    }
}

/// An `io::Error` is a connection failure by default.
impl From<io::Error> for Attempt {
    fn from(error: io::Error) -> Self {
        Self::Connection(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_renders_as_host_and_port() {
        for (host, expected) in [
            ("mpi.example", "mpi.example:2575"),
            ("127.0.0.1", "127.0.0.1:2575"),
            ("::1", "[::1]:2575"),
            ("[::1]", "[::1]:2575"),
        ] {
            let destination = Destination {
                host: host.to_string(),
                port: 2575,
                ack_timeout: Duration::from_secs(30),
            };

            assert_eq!(destination.address(), expected);
        }
    }

    #[test]
    fn a_new_client_holds_no_connection() {
        // §3.1 — the connection is opened on the first send, not at
        // construction, so a receiver that is down does not stop the sender
        // from starting and reporting healthy.
        let client = MllpClient::new(Destination {
            host: "127.0.0.1".to_string(),
            port: 1,
            ack_timeout: Duration::from_secs(1),
        });

        assert!(client.stream.is_none());
        assert_eq!(
            client.probe(),
            Probe::Usable,
            "no connection is not a stale one"
        );
    }
}
