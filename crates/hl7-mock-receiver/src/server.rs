//! The MLLP listener.
//!
//! Implements `spec/11-mock-receivers.md` §2.1, §2.2 and §2.3.
//!
//! One task per connection, each holding a [`Framer`] so a message split
//! across reads — or several arriving in one — is reassembled correctly.
//! The Python could not do the second: it read until the buffer *ended*
//! with `<FS><CR>`, so two pipelined frames were decoded as one blob
//! (`plan.md` §9.1).

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hl7_2_mllp::{AckCode, Framer};
use ihb_bus::message::Outgoing;
use ihb_bus::sink::MessageSink;
use ihb_runtime::shutdown::Watcher;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::ack;

/// How much to read at once. Messages are small; this only bounds syscalls.
const READ_BUFFER: usize = 8 * 1024;

/// What a connection needs to answer a frame.
///
/// Grouped into one type so `serve` takes a handful of arguments rather
/// than threading four of them through every function.
pub struct Receiver<S> {
    /// Where a received message is forwarded.
    sink: S,
    /// `EGRESS_SESSION_ID`, when the queue is session-enabled.
    session_id: Option<String>,
    /// The framer's limit.
    max_message_size: usize,
}

impl<S: MessageSink> Receiver<S> {
    /// A receiver forwarding to `sink`.
    ///
    /// `session_id` is stamped on every forwarded message; `max_message_size`
    /// is in bytes and bounds a single MLLP frame.
    pub const fn new(sink: S, session_id: Option<String>, max_message_size: usize) -> Self {
        Self {
            sink,
            session_id,
            max_message_size,
        }
    }
}

/// What bounds a connection, and the wait for the last of them
/// (`spec/11-mock-receivers.md` §2.9.1).
///
/// They are `hl7-server`'s, so a sender under test meets here what
/// it would meet there. A type so that a test can shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Connections served at once; more wait in the listen backlog.
    pub connections: usize,
    /// From a frame's first byte to its last.
    pub frame: Duration,
    /// How long shutdown waits for frames already being received or served.
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            frame: Duration::from_secs(300),
            drain: Duration::from_secs(20),
        }
    }
}

/// The pause after a failed accept. Out of file descriptors, every accept
/// fails at once, and without it the loop spins.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Accept connections until the watcher says stop.
///
/// # Errors
///
/// [`io::Error`] if the address cannot be bound.
pub async fn serve<S>(
    address: SocketAddr,
    receiver: Arc<Receiver<S>>,
    watcher: Watcher,
) -> io::Result<()>
where
    S: MessageSink + 'static,
{
    serve_within(address, receiver, watcher, Limits::default()).await
}

/// [`serve`], with limits other than the usual ones.
///
/// # Errors
///
/// As [`serve`].
pub async fn serve_within<S>(
    address: SocketAddr,
    receiver: Arc<Receiver<S>>,
    watcher: Watcher,
    limits: Limits,
) -> io::Result<()>
where
    S: MessageSink + 'static,
{
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr().unwrap_or(address);
    tracing::info!(%bound, queue = %receiver.sink.entity(), "mock receiver listening");

    let mut connections = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            biased;

            () = watcher.wait() => break,

            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined {
                    tracing::warn!(%error, "connection task panicked");
                }
            }

            accepted = listener.accept(), if connections.len() < limits.connections => match accepted {
                Ok((stream, peer)) => {
                    let receiver = Arc::clone(&receiver);
                    let watcher = watcher.clone();
                    connections.spawn(async move {
                        tracing::debug!(%peer, "connection opened");
                        if let Err(error) = handle(stream, &receiver, &watcher, limits.frame).await {
                            tracing::warn!(%peer, %error, "connection ended with an error");
                        }
                        tracing::debug!(%peer, "connection closed");
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "could not accept a connection");
                    watcher.sleep(ACCEPT_BACKOFF).await;
                }
            },
        }
    }

    tracing::info!("no longer accepting connections");
    // A message that has been acknowledged was forwarded first, so
    // in-flight work is awaited rather than cancelled.
    drain(connections, limits.drain).await;

    Ok(())
}

/// Wait for the open connections, but not for ever
/// (`spec/11-mock-receivers.md` §2.9.1).
///
/// Whatever is left is dropped: its peer has had no answer, so it sends again.
async fn drain(mut connections: tokio::task::JoinSet<()>, limit: Duration) {
    let all = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(limit, all).await.is_err() {
        tracing::warn!(
            open = connections.len(),
            seconds = limit.as_secs(),
            "shutdown did not wait for the connections still open"
        );
    }
}

/// Read frames from one connection and answer each in turn.
///
/// Replies are written in arrival order, one per frame, so a pipelined
/// sender can match them up positionally. Returns `Ok` on a clean close or
/// a framing error (logged); `Err` only for a socket read or write failure.
///
/// On stop, a frame already started is finished and answered; between frames
/// the connection closes at once. An idle peer is otherwise kept, because a
/// test may hold one open for as long as it likes.
async fn handle<S: MessageSink>(
    mut stream: TcpStream,
    receiver: &Receiver<S>,
    watcher: &Watcher,
    frame_limit: Duration,
) -> io::Result<()> {
    let mut framer = Framer::new().with_limit(receiver.max_message_size);
    let mut buffer = vec![0_u8; READ_BUFFER];
    // Runs from a frame's first byte; only looked at while one is
    // part-received.
    let mut frame_clock = Box::pin(tokio::time::sleep(frame_limit));

    loop {
        let receiving = !framer.is_empty();
        let read = tokio::select! {
            biased;
            () = watcher.wait(), if !receiving => return Ok(()),
            () = frame_clock.as_mut(), if receiving => {
                tracing::warn!("a frame did not finish in time; closing the connection");
                return Ok(());
            }
            read = stream.read(&mut buffer) => read?,
        };
        if read == 0 {
            return Ok(());
        }
        // `read` never exceeds the buffer; a `Read` that says otherwise is an
        // error, not a panic (RCA-LEN-2).
        let bytes = buffer
            .get(..read)
            .ok_or_else(|| std::io::Error::other("a read reported more than the buffer"))?;
        if !receiving {
            frame_clock = Box::pin(tokio::time::sleep(frame_limit));
        }
        framer.push(bytes);

        loop {
            match framer.next_frame() {
                Ok(Some(payload)) => {
                    let reply = respond(&payload, receiver).await;
                    stream.write_all(&reply).await?;
                    stream.flush().await?;
                    frame_clock = Box::pin(tokio::time::sleep(frame_limit));
                }
                Ok(None) => break,
                Err(error) => {
                    // Framing is broken for the rest of this stream: the
                    // receiver can no longer tell where a message starts,
                    // so the only safe move is to hang up.
                    tracing::warn!(%error, "framing error; closing the connection");
                    return Ok(());
                }
            }
        }
    }
}

/// Forward one message and build its reply.
///
/// Forwarding happens **first**, deliberately. `spec/11-mock-receivers.md`
/// §2.3.1: an acknowledgement that says `AA` when nothing was forwarded is
/// a lie, and a test that then waits on the queue hangs rather than fails.
/// That is the same rule `hl7-server` follows at `spec/07` §5.3, for the
/// same reason.
async fn respond<S: MessageSink>(payload: &[u8], receiver: &Receiver<S>) -> Vec<u8> {
    // The same `MSH-7` `hl7-server` writes, from the same function:
    // spec/11-mock-receivers.md §2.4 makes this field spec/07 §4's.
    let timestamp = ihb_fields::timestamp::timestamp();
    let control_id = control_id(payload);
    tracing::info!(control_id = %control_id, bytes = payload.len(), "message received");

    // §1.1 — the `fail` and `reject` triggers, checked before forwarding so
    // a test can drive either unhappy path without a broker refusing
    // anything.
    if let Some(code) = ack::requested_nack(payload) {
        tracing::info!(control_id = %control_id, ?code, "answering with a NACK on request");
        return ack::reply(payload, code, &timestamp);
    }

    let mut message =
        Outgoing::new(payload.to_vec()).with_optional_session(receiver.session_id.as_deref());
    // The broker refuses an empty id, so without one there is none
    // (`spec/07-hl7-server.md` §6.3).
    if !control_id.is_empty() {
        message = message.with_message_id(control_id.clone());
    }

    match receiver.sink.send(message).await {
        Ok(()) => {
            tracing::info!(control_id = %control_id, "forwarded");
            ack::reply(payload, AckCode::Accept, &timestamp)
        }
        Err(error) => {
            tracing::error!(control_id = %control_id, %error, "could not forward; rejecting");
            ack::reply(payload, AckCode::Error, &timestamp)
        }
    }
}

/// `MSH-10`, or empty when the payload is not a message this can read.
fn control_id(payload: &[u8]) -> String {
    hl7_2_mllp::ack::parse(payload)
        .ok()
        .and_then(|message| message.get("MSH-10").ok().flatten())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_control_id_out_of_a_message() {
        let message = b"MSH|^~\\&|A|B|C|D|20250101||ADT^A01|CTRL9|P|2.5\r";
        assert_eq!(control_id(message), "CTRL9");
        assert_eq!(control_id(b"nonsense"), "");
    }
}
