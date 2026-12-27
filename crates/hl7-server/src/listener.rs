//! The MLLP socket.
//!
//! Implements `spec/07-hl7-server.md` §2 and the shutdown of §8.
//!
//! Framing is [`hl7_2_mllp::decode`]; everything here is what to do with
//! what it produces, and when to hang up.
//!
//! # A failure is a NACK, then a close
//!
//! §4.3: a message that was not forwarded is answered with an `AR` or `AE`
//! and the connection then closes. A connection that is not speaking MLLP
//! at all (§2.4) or that has gone silent (§2.6) gets nothing: there is no
//! message to refer a NACK to.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use hl7_2_mllp::{CARRIAGE_RETURN, END_BLOCK, START_BLOCK};
use ihb_bus::sink::MessageSink;
use ihb_runtime::shutdown::Watcher;
use ihb_telemetry::events::EventLogger;
use ihb_telemetry::otel::Work;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::pipeline::{Mint, Pipeline};

/// How much of an oversized message goes into the `MESSAGE_FAILED` event.
///
/// Normative: `size_limited_mllp_request_handler.py ::
/// MAX_PARTIAL_MESSAGE_LOG_SIZE` (`spec/07-hl7-server.md` §2.3). Enough to
/// identify the sender and the message type, bounded so that a peer cannot
/// make this process log a gigabyte.
pub const MAX_PARTIAL_MESSAGE_LOG_SIZE: usize = 1000;

/// The `validation_result` on the oversize event (§2.3).
const SIZE_LIMIT_EXCEEDED: &str = "Message size limit exceeded";

/// The `validation_result` when a frame is not UTF-8 (§2.2).
const INVALID_ENCODING: &str = "Invalid message encoding";

/// What bounds a connection, and the wait for the last of them
/// (`spec/07-hl7-server.md` §2.8, §8.4).
///
/// Fixed rather than read from the environment: they are set far above what a
/// working sender does, so nobody needs to tune them. A type so that a test
/// can shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Connections served at once; more wait in the listen backlog.
    pub connections: usize,
    /// Aggregate framed wire bytes (`§2.8`). One configured frame always fits.
    pub frame_bytes: usize,
    /// From a frame's first byte to its last. Never less than the read
    /// timeout.
    pub frame: Duration,
    /// How long shutdown waits for frames already being received or served.
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            frame_bytes: 64 * 1024 * 1024,
            frame: Duration::from_secs(300),
            drain: Duration::from_secs(20),
        }
    }
}

/// The pause after a failed accept (`spec/07-hl7-server.md` §2.8). Out of file
/// descriptors, every accept fails at once, and without it the loop spins.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Accept connections until the watcher says stop.
///
/// Each connection is served on its own task, so a slow sender does not
/// hold up the rest. `spec/07-hl7-server.md` §8.3 requires in-flight
/// messages to complete, so shutdown stops *accepting* and then waits, for at
/// most [`Limits::drain`].
///
/// # Errors
///
/// [`io::Error`] if the address cannot be bound. A failure to bind is a
/// startup failure: there is no useful degraded mode for a server that
/// cannot listen.
pub async fn serve<E, S, M>(
    address: SocketAddr,
    pipeline: std::sync::Arc<Pipeline<E, S, M>>,
    watcher: Watcher,
) -> io::Result<()>
where
    E: MessageSink + 'static,
    S: MessageSink + 'static,
    M: Mint + 'static,
{
    serve_within(address, pipeline, watcher, Limits::default()).await
}

/// [`serve`], with limits other than the usual ones.
///
/// # Errors
///
/// As [`serve`].
pub async fn serve_within<E, S, M>(
    address: SocketAddr,
    pipeline: std::sync::Arc<Pipeline<E, S, M>>,
    watcher: Watcher,
    limits: Limits,
) -> io::Result<()>
where
    E: MessageSink + 'static,
    S: MessageSink + 'static,
    M: Mint + 'static,
{
    // Reserve a whole frame before buffering any of it. Incremental
    // reservations could deadlock if every peer holds half a frame.
    let slots = limits
        .frame_bytes
        .checked_div(pipeline.config().max_message_size)
        .ok_or_else(|| io::Error::other("MAX_MESSAGE_SIZE_BYTES must be positive"))?;
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(
        slots.max(1).min(limits.connections),
    ));
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr().unwrap_or(address);
    tracing::info!(%bound, "MLLP listener started");

    let mut connections = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            // Biased so that a pending shutdown wins over a ready
            // connection. Without it a busy port could keep accepting
            // indefinitely while the process is trying to stop.
            biased;

            () = watcher.wait() => break,

            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined {
                    tracing::warn!(%error, "connection task panicked");
                }
            }

            // §2.8 — at the cap, peers wait in the backlog until one closes.
            accepted = listener.accept(), if connections.len() < limits.connections => match accepted {
                Ok((stream, peer)) => {
                    let pipeline = std::sync::Arc::clone(&pipeline);
                    let watcher = watcher.clone();
                    let permits = permits.clone();
                    connections.spawn(async move {
                        let served = handle_connection(stream, &pipeline, &watcher, limits.frame, &permits);
                        if let Err(error) = served.await {
                            // An I/O error on one connection is that
                            // connection's problem. The peer will retry.
                            tracing::warn!(%peer, %error, "connection ended with an error");
                        }
                    });
                }
                Err(error) => {
                    // A failed accept is usually a per-connection problem
                    // (the peer vanished between the SYN and here), not a
                    // reason to stop serving.
                    tracing::warn!(%error, "could not accept a connection");
                    watcher.sleep(ACCEPT_BACKOFF).await;
                }
            },
        }
    }

    tracing::info!("MLLP listener stopped accepting; draining in-flight messages");
    // §8.3 — a message that has been acknowledged must have been forwarded,
    // so in-flight work is awaited rather than aborted. Dropping the
    // `JoinSet` here would cancel exactly the messages most at risk.
    drain(connections, limits.drain).await;
    tracing::info!("MLLP listener drained");

    Ok(())
}

/// Wait for the open connections, but not for ever
/// (`spec/07-hl7-server.md` §8.4).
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

/// Serve one connection until it closes, misbehaves, or the server stops.
#[expect(
    clippy::too_many_lines,
    reason = "one read-frame-ack loop; its arms share the framer and the connection state"
)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "the permit must survive partial reads until the frame buffer is released"
)]
async fn handle_connection<E, S, M>(
    mut stream: TcpStream,
    pipeline: &Pipeline<E, S, M>,
    watcher: &Watcher,
    frame_limit: Duration,
    permits: &tokio::sync::Semaphore,
) -> io::Result<()>
where
    E: MessageSink,
    S: MessageSink,
    M: Mint,
{
    let limit = pipeline.config().max_message_size;
    // §2.6 — `MLLP_TIMEOUT_SECONDS`, 30 by default.
    let read_timeout = pipeline.config().mllp_timeout;
    let events = EventLogger::new(
        &pipeline.config().workflow_id,
        &pipeline.config().microservice_id,
    )
    .with_redaction(pipeline.config().redaction_enabled);

    // One wire buffer, also used for partial-message reporting. Borrow
    // its payload for processing, then release it before the permit.
    let mut permit = None;
    let mut accumulated = Vec::new();
    let mut saw_first_frame = false;
    let mut chunk = vec![0_u8; 8192];
    // §2.8 — runs from a frame's first byte, and is only looked at while one is
    // part-received. The read timeout restarts at every byte, so a peer sending
    // one now and then would otherwise hold its connection for ever.
    let frame_limit = frame_limit.max(read_timeout);
    let mut frame_clock = Box::pin(tokio::time::sleep(frame_limit));

    loop {
        let receiving = !accumulated.is_empty();
        let read = tokio::select! {
            biased;

            // §8.4 — between frames there is nothing to finish. A frame that
            // has started is received, answered, and then this ends the loop.
            () = watcher.wait(), if !receiving => return Ok(()),

            () = frame_clock.as_mut(), if receiving => None,

            read = tokio::time::timeout(read_timeout, stream.read(&mut chunk)) => read.ok(),
        };
        let read = match read {
            Some(Ok(0)) => {
                // §2.7 — the peer closed. If a frame was half-arrived, say
                // so: that message is lost and nobody else will report it.
                if !accumulated.is_empty() {
                    tracing::warn!(
                        buffered = accumulated.len(),
                        "peer closed mid-frame; the partial message is lost"
                    );
                }
                return Ok(());
            }
            Some(Ok(read)) => read,
            Some(Err(error)) => return Err(error),
            None => {
                // §2.6 — a silent connection is closed.
                // Mid-frame, upstream also logs a MESSAGE_FAILED event
                // (§2.6): the partial message would otherwise vanish.
                if accumulated.is_empty() {
                    tracing::debug!(seconds = read_timeout.as_secs(), "read timed out; closing");
                } else {
                    tracing::warn!("socket timeout while receiving message body; closing");
                    events.log_message_failed(
                        &partial_for_log(&accumulated),
                        "Socket timeout while receiving message body",
                        Some("MLLP Timeout"),
                        None,
                    );
                }
                return Ok(());
            }
        };

        // `read` never exceeds the buffer; a `Read` that says otherwise is an
        // error, not a panic (RCA-LEN-2).
        let mut received = chunk
            .get(..read)
            .ok_or_else(|| io::Error::other("a read reported more than the buffer"))?;
        while !received.is_empty() {
            if accumulated.is_empty() {
                if saw_first_frame {
                    // §2.6.1 allows CR/LF only between complete frames.
                    while let Some((&CARRIAGE_RETURN | &b'\n', rest)) = received.split_first() {
                        received = rest;
                    }
                    if received.is_empty() {
                        break;
                    }
                }
                if received.first() != Some(&START_BLOCK) {
                    tracing::debug!("bytes outside a frame; closing");
                    return Ok(());
                }
                frame_clock = Box::pin(tokio::time::sleep(frame_limit));
                permit = Some(tokio::select! {
                    biased;
                    () = watcher.wait() => return Ok(()),
                    () = frame_clock.as_mut() => return Ok(()),
                    slot = permits.acquire() => slot.map_err(io::Error::other)?,
                });
                accumulated
                    .try_reserve_exact(limit)
                    .map_err(io::Error::other)?;
            }

            // Only scan the new bytes. Include the byte after FS if present,
            // leaving pipelined frames for the next iteration (§2.5).
            let width = if accumulated.last() == Some(&END_BLOCK) {
                1
            } else if let Some(end) = received.iter().position(|byte| *byte == END_BLOCK) {
                end.checked_add(2)
                    .ok_or_else(|| io::Error::other("frame offset overflow"))?
                    .min(received.len())
            } else {
                received.len()
            };
            let (piece, rest) = received
                .split_at_checked(width)
                .ok_or_else(|| io::Error::other("invalid frame boundary"))?;
            received = rest;
            let size = accumulated
                .len()
                .checked_add(piece.len())
                .ok_or_else(|| io::Error::other("frame size overflow"))?;
            if size > limit {
                if accumulated.len() < MAX_PARTIAL_MESSAGE_LOG_SIZE {
                    accumulated.extend(
                        piece.iter().take(
                            MAX_PARTIAL_MESSAGE_LOG_SIZE
                                .checked_sub(accumulated.len())
                                .ok_or_else(|| io::Error::other("partial size overflow"))?,
                        ),
                    );
                }
                reject_oversize(&mut stream, &events, &accumulated, limit, size).await;
                return Ok(());
            }
            if piece
                .iter()
                .skip(usize::from(accumulated.is_empty()))
                .any(|b| *b == START_BLOCK)
            {
                tracing::debug!("embedded start block; closing");
                return Ok(());
            }
            let complete = accumulated.last() == Some(&END_BLOCK)
                || piece
                    .split_last()
                    .is_some_and(|(_, prefix)| prefix.last() == Some(&END_BLOCK));
            accumulated.extend_from_slice(piece);
            if complete {
                let Ok(frame) = hl7_2_mllp::decode(&accumulated) else {
                    tracing::debug!("invalid MLLP trailer; closing");
                    return Ok(());
                };
                if !serve_frame(&mut stream, pipeline, &events, frame).await? {
                    return Ok(());
                }
                saw_first_frame = true;
                drop(std::mem::take(&mut accumulated));
                drop(permit.take());
            }
        }
    }
}

/// Log an oversize failure and send a generic `AE` NACK (`spec/07-hl7-server.md` §2.3).
async fn reject_oversize(
    stream: &mut TcpStream,
    events: &EventLogger,
    bytes: &[u8],
    limit: usize,
    reported_size: usize,
) {
    report_oversize(events, bytes, limit, reported_size);
    send_generic_nack(
        stream,
        &format!(
            "Message size ({reported_size} bytes) exceeds maximum allowed size ({limit} bytes)"
        ),
    )
    .await;
}

/// Run one frame through the pipeline and write whatever comes back.
///
/// Returns whether the connection should continue.
async fn serve_frame<E, S, M>(
    stream: &mut TcpStream,
    pipeline: &Pipeline<E, S, M>,
    events: &EventLogger,
    frame: &[u8],
) -> io::Result<bool>
where
    E: MessageSink,
    S: MessageSink,
    M: Mint,
{
    // §2.2 — invalid UTF-8 is a rejection, and the connection closes.
    let Ok(text) = std::str::from_utf8(frame) else {
        // Lossily, because the point of the event is to show what arrived,
        // and what arrived is by definition not decodable.
        let lossy = String::from_utf8_lossy(frame);
        tracing::error!("message is not valid UTF-8; closing the connection");
        events.log_message_failed(
            &lossy,
            "message is not valid UTF-8",
            Some(INVALID_ENCODING),
            None,
        );
        send_generic_nack(stream, "message is not valid UTF-8").await;
        return Ok(false);
    };

    // §0.6 — a `\n` in received text is normalised to `\r` before parsing.
    // Some senders write `\r\n`; collapsing the pair first stops that
    // becoming an empty segment.
    let normalised = text.replace("\r\n", "\r").replace('\n', "\r");

    let work = Work::receiving();
    match work.run(pipeline.handle(&normalised)).await {
        Ok(acknowledgement) => {
            stream
                .write_all(&hl7_2_mllp::encode(acknowledgement.as_bytes()))
                .await?;
            stream.flush().await?;
            Ok(true)
        }
        Err(rejection) => {
            work.failed("rejected");
            // §4.3 — the pipeline has already logged and emitted; what is
            // left is telling the sender. A failed write changes nothing
            // (§4.3.4): the connection is closing either way.
            let nack = pipeline.nack(&normalised, &rejection);
            write_nack(stream, &nack, rejection.ack_code).await;
            Ok(false)
        }
    }
}

/// §4.3.2 — an `AE` for a frame that never became a message.
async fn send_generic_nack(stream: &mut TcpStream, reason: &str) {
    let nack = crate::ack::build_generic_nack(reason, None, &crate::ack::timestamp());
    write_nack(stream, &nack, crate::ack::ERROR).await;
}

/// §4.3.4 — write a NACK; a failure is logged and nothing more.
async fn write_nack(stream: &mut TcpStream, nack: &str, code: &str) {
    let written = async {
        stream
            .write_all(&hl7_2_mllp::encode(nack.as_bytes()))
            .await?;
        stream.flush().await
    }
    .await;
    match written {
        // Positive confirmation, so "no error logged" is not read as proof
        // the sender was told.
        Ok(()) => tracing::info!(code, bytes = nack.len(), "NACK written to client"),
        Err(error) => tracing::warn!(code, %error, "could not write the NACK"),
    }
}

/// §2.3 — the log line and the event for an oversized message.
fn report_oversize(events: &EventLogger, accumulated: &[u8], limit: usize, reported_size: usize) {
    // The wording is normative — operators match on it.
    tracing::error!(
        "Message size ({reported_size} bytes) exceeds maximum allowed size ({limit} bytes). \
         Connection will be closed."
    );

    let partial = partial_for_log(accumulated);

    events.log_message_failed(
        &partial,
        &format!(
            "Message size ({reported_size} bytes) exceeds maximum allowed size ({limit} bytes)"
        ),
        Some(SIZE_LIMIT_EXCEEDED),
        None,
    );
}

/// The first [`MAX_PARTIAL_MESSAGE_LOG_SIZE`] **bytes**, decoded lossily.
///
/// `spec/07-hl7-server.md` §2.3 says bytes, not characters, and the count
/// is normative. Cutting a byte slice can land in the middle of a
/// multi-byte character; `from_utf8_lossy` renders the fragment as U+FFFD
/// rather than failing, which is the "decoded lossily" the clause asks for.
///
/// Extracted from [`report_oversize`] so the cap can be tested without a
/// tracing subscriber. It is also the shape of a bug found by fuzzing
/// elsewhere in this workspace (`spec/04-observability.md` §2.5a): slicing
/// a byte buffer at a fixed offset and handing the result to something that
/// expects a `str`. Doing it through `from_utf8_lossy` cannot panic for any
/// input, which is the property the tests below pin.
///
/// # The result can be longer than the cap
///
/// The cap is on the **input**, which is what §2.3 says. Decoding lossily
/// can make the output grow: every byte that is not valid UTF-8 becomes
/// U+FFFD, which is three bytes. A thousand invalid bytes therefore render
/// as three thousand. That is the clause working as written rather than a
/// defect, but anyone sizing a log budget from `MAX_PARTIAL_MESSAGE_LOG_SIZE`
/// should know the real ceiling is three times it.
fn partial_for_log(accumulated: &[u8]) -> String {
    // `take` rather than a slice: the cap is enforced by construction, with no
    // fallback that could log more than it allows (`§2.3`).
    let head: Vec<u8> = accumulated
        .iter()
        .take(MAX_PARTIAL_MESSAGE_LOG_SIZE)
        .copied()
        .collect();
    String::from_utf8_lossy(&head).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_partial_log_is_capped_at_a_thousand_bytes() {
        // spec/07-hl7-server.md §2.3 — the cap bounds what a peer can make
        // this process log, so it is asserted rather than assumed.
        let huge = vec![b'A'; 100_000];
        assert_eq!(partial_for_log(&huge).len(), MAX_PARTIAL_MESSAGE_LOG_SIZE);
    }

    #[test]
    fn a_short_message_is_not_padded_or_truncated() {
        assert_eq!(partial_for_log(b"MSH|^~\\&|252"), "MSH|^~\\&|252");
        assert_eq!(partial_for_log(b""), "");
    }

    #[test]
    fn cutting_through_a_multi_byte_character_does_not_panic() {
        // The same shape as the defect fuzzing found in
        // `ihb_telemetry::redact` (`spec/04-observability.md` §2.5a): a
        // fixed byte offset into text that is not ASCII. Here the cut
        // always lands mid-character, for every alignment.
        for offset in 0..4 {
            let mut bytes = vec![b'A'; MAX_PARTIAL_MESSAGE_LOG_SIZE - offset];
            // A four-byte character, straddling the thousandth byte.
            bytes.extend_from_slice("🏥".as_bytes());
            bytes.extend_from_slice(b"trailing");

            let partial = partial_for_log(&bytes);

            // The cap is on the input, so the *output* may be longer: the
            // truncated fragment of the emoji becomes U+FFFD, three bytes
            // in place of one or two. Asserting the output length would be
            // asserting something §2.3 does not say — the real guarantees
            // are that no more than the cap was read, and that the result
            // is valid text.
            assert!(
                partial.starts_with(&"A".repeat(MAX_PARTIAL_MESSAGE_LOG_SIZE - offset)),
                "offset {offset}: everything before the cut survives"
            );
            assert!(
                !partial.contains("trailing"),
                "offset {offset}: nothing past the cap is read"
            );
        }
    }

    #[test]
    fn the_output_is_bounded_even_for_the_worst_input() {
        // Worst case: every byte invalid, so every one becomes a three-byte
        // U+FFFD. This is the actual ceiling on how much a peer can make a
        // single log line carry, and it is three times the cap rather than
        // the cap. Documented on `partial_for_log`.
        let all_invalid = vec![0xFF_u8; 100_000];
        let partial = partial_for_log(&all_invalid);

        assert_eq!(partial.chars().count(), MAX_PARTIAL_MESSAGE_LOG_SIZE);
        assert_eq!(partial.len(), MAX_PARTIAL_MESSAGE_LOG_SIZE * 3);
    }

    #[test]
    fn arbitrary_bytes_are_never_a_panic() {
        // A peer can send anything at all before the size limit trips, and
        // this runs on the failure path — the worst place for a second
        // failure.
        for byte in 0..=255_u8 {
            let bytes = vec![byte; MAX_PARTIAL_MESSAGE_LOG_SIZE + 7];
            let _ = partial_for_log(&bytes);
        }
    }

    #[test]
    fn the_partial_log_size_is_the_pythons() {
        // spec/07-hl7-server.md §2.3 — normative, from
        // `size_limited_mllp_request_handler.py`.
        assert_eq!(MAX_PARTIAL_MESSAGE_LOG_SIZE, 1000);
    }

    #[test]
    fn the_read_timeout_is_the_pythons() {
        // spec/07-hl7-server.md §2.6 — 30 since upstream `f7f9c5b`.
        assert_eq!(crate::config::DEFAULT_MLLP_TIMEOUT.as_secs(), 30);
    }
}
