//! Against a real MLLP listener.
//!
//! Implements `spec/10-senders.md` §6.6 and §6.7.
//!
//! The listener is a few lines of `tokio` rather than a mock, because what
//! is under test is the socket handling: connection reuse, the single
//! timeout retry, and what a half-open connection does. None of that is
//! visible through an interface.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hl7_sender::{Destination, MllpClient};
use ihb_sender::{Delivery, DeliveryError, NackClass, Verdict};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MESSAGE: &str = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|MSGID1|P|2.5\r\
                       PID|||8888888^^^252^PI";

/// How a fake receiver answers one connection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// A positive acknowledgement.
    Accept,
    /// Two replies to one message, coalesced into one write.
    Duplicate,
    /// A negative one.
    Reject(&'static str),
    /// A message with no `MSA` segment at all.
    NotAnAck,
    /// Read the message and say nothing.
    Silence,
    /// Close the connection without replying.
    Hangup,
    /// A positive acknowledgement, then close: the peer that restarts
    /// between messages (§3.2).
    AcceptThenClose,
}

/// A listener that answers each *connection* from a script, in order.
///
/// Per connection rather than per message, because §3.4's retry opens a new
/// one — which is the property the retry test turns on.
struct Receiver {
    address: std::net::SocketAddr,
    /// How many connections have been accepted.
    connections: Arc<AtomicUsize>,
    /// How many connections the receiver has closed after replying.
    closed: Arc<AtomicUsize>,
    /// The listener task, kept alive for the test's duration.
    _task: tokio::task::JoinHandle<()>,
}

async fn listener(script: Vec<Answer>) -> Receiver {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&connections);
    let closed = Arc::new(AtomicUsize::new(0));
    let closed_counter = Arc::clone(&closed);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let answer = script.get(index).copied().unwrap_or(Answer::Accept);

            let closed = Arc::clone(&closed_counter);
            tokio::spawn(async move {
                // One exchange per connection is all these tests need,
                // except the reuse test, which loops.
                loop {
                    let mut buffer = vec![0_u8; 8192];
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }

                    match answer {
                        Answer::Hangup => return,
                        Answer::AcceptThenClose => {
                            reply(&mut stream, "AA").await;
                            // The FIN is sent when the socket is dropped, so
                            // the counter is raised only after it.
                            drop(stream);
                            closed.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                        Answer::Silence => {
                            // Hold the connection open, saying nothing.
                            tokio::time::sleep(Duration::from_secs(3600)).await;
                        }
                        Answer::Duplicate => {
                            let mut frames = hl7_2_mllp::encode(ack("CA", "").as_bytes());
                            frames.extend(hl7_2_mllp::encode(ack("AA", "").as_bytes()));
                            let _ = stream.write_all(&frames).await;
                        }
                        Answer::Accept => reply(&mut stream, "AA").await,
                        Answer::Reject(code) => reply(&mut stream, code).await,
                        Answer::NotAnAck => {
                            let body = "MSH|^~\\&|100|100|252|252|20250505||ADT^A31|MSGID1|P|2.5";
                            let _ = stream.write_all(&hl7_2_mllp::encode(body.as_bytes())).await;
                            let _ = stream.flush().await;
                        }
                    }
                }
            });
        }
    });

    Receiver {
        address,
        connections,
        closed,
        _task: task,
    }
}

/// Write a framed acknowledgement with this `MSA-1`.
async fn reply(stream: &mut TcpStream, code: &str) {
    let body = format!(
        "MSH|^~\\&|100|100|252|252|20250505232332||ACK^A31^ACK|MSGID1|P|2.5\rMSA|{code}|MSGID1"
    );
    let _ = stream.write_all(&hl7_2_mllp::encode(body.as_bytes())).await;
    let _ = stream.flush().await;
}

/// A client pointed at `receiver`, with a short timeout so the timeout
/// tests do not take thirty seconds each.
fn client(receiver: &Receiver, ack_timeout: Duration) -> MllpClient {
    MllpClient::new(Destination {
        host: receiver.address.ip().to_string(),
        port: receiver.address.port(),
        ack_timeout,
    })
}

#[tokio::test]
async fn a_positive_acknowledgement_is_accepted() {
    // spec/10-senders.md §3.7 and §6.6.
    let receiver = listener(vec![Answer::Accept]).await;
    let mut client = client(&receiver, Duration::from_secs(5));

    let verdict = client
        .deliver(MESSAGE)
        .await
        .expect("the exchange succeeds");

    assert!(verdict.is_accepted());
    assert!(verdict.acknowledgement().contains("MSA|AA|MSGID1"));
}

#[tokio::test]
async fn a_negative_acknowledgement_is_rejected_and_retried() {
    // §3.7.1 and §6.6 — `AE` and `AR` are both failures, and neither is
    // completed. A sender that completed on `AR` would discard the record.
    for code in ["AE", "AR"] {
        let receiver = listener(vec![Answer::Reject(code)]).await;
        let mut client = client(&receiver, Duration::from_secs(5));

        let verdict = client
            .deliver(MESSAGE)
            .await
            .expect("the exchange succeeds");

        assert!(!verdict.is_accepted(), "{code}");
        let Verdict::Nack { reason, .. } = &verdict else {
            panic!("{code}: expected a rejection")
        };
        assert_eq!(
            reason,
            &format!("Negative ACK received: {code} for: MSGID1")
        );
    }
}

#[tokio::test]
async fn a_reply_with_no_msa_is_not_an_acknowledgement() {
    // §3.7's first row and §6.6.
    let receiver = listener(vec![Answer::NotAnAck]).await;
    let mut client = client(&receiver, Duration::from_secs(5));

    let verdict = client
        .deliver(MESSAGE)
        .await
        .expect("the exchange succeeds");

    assert!(!verdict.is_accepted());
    let Verdict::Nack { reason, .. } = &verdict else {
        panic!("expected a rejection")
    };
    assert_eq!(reason, "Received a non-ACK message");
}

#[tokio::test]
async fn silence_times_out_after_exactly_one_retry() {
    // §3.4 and §6.6 — the wording is normative, and the retry count is the
    // point: a receiver that never answers must not be retried forever
    // inside one message's processing.
    let receiver = listener(vec![Answer::Silence, Answer::Silence]).await;
    // A whole second, not a fraction: the message names
    // `ACK_TIMEOUT_SECONDS`, which is configured in whole seconds, and a
    // sub-second timeout here would assert on "within 0 seconds" — true,
    // but not a wording any deployment can produce.
    let mut client = client(&receiver, Duration::from_secs(1));

    let error = client.deliver(MESSAGE).await.unwrap_err();

    assert_eq!(
        error,
        DeliveryError::Connection("No ACK received within 1 seconds".to_string()),
        "§3.4's exact wording"
    );
    assert_eq!(
        receiver.connections.load(Ordering::SeqCst),
        2,
        "the first attempt and exactly one retry, on a fresh connection"
    );
}

#[tokio::test]
async fn the_retry_succeeds_when_the_receiver_answers_the_second_time() {
    // §3.4 and §6.7 — the case the retry exists for: the receiver was
    // restarting when the first attempt went out.
    let receiver = listener(vec![Answer::Hangup, Answer::Accept]).await;
    let mut client = client(&receiver, Duration::from_secs(5));

    // The first attempt sees the connection close; that is a connection
    // error rather than a timeout, so it fails this message and rebuilds.
    let first = client.deliver(MESSAGE).await;
    assert!(first.is_err(), "the hangup fails the first message");

    // The next message goes out on a fresh connection and is accepted.
    let second = client.deliver(MESSAGE).await.expect("the second connects");
    assert!(second.is_accepted());
}

#[tokio::test]
async fn one_connection_serves_many_messages() {
    // §3.1 — a long-lived connection, not one per message. Opening a socket
    // per message against a receiver taking thousands an hour is a
    // different load profile than the one it was sized for.
    let receiver = listener(vec![Answer::Accept]).await;
    let mut client = client(&receiver, Duration::from_secs(5));

    for _ in 0..5 {
        assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
    }

    assert_eq!(
        receiver.connections.load(Ordering::SeqCst),
        1,
        "five messages, one connection"
    );
}

#[tokio::test]
async fn a_receiver_that_is_not_listening_is_a_connection_error() {
    // §3.5 — and it must be classified as a connection error, because
    // `spec/10-senders.md` §2.6 pairs that with its own
    // `validation_result` and an operator's dashboard separates it from a
    // defect in this code.
    let mut client = MllpClient::new(Destination {
        // Port 1 is reserved and nothing listens on it.
        host: "127.0.0.1".to_string(),
        port: 1,
        ack_timeout: Duration::from_millis(200),
    });

    let error = client.deliver(MESSAGE).await.unwrap_err();

    assert!(
        matches!(error, DeliveryError::Connection(_)),
        "{error:?} should be a connection error"
    );
    assert_eq!(
        error.validation_result(),
        "Message sending failed - connection/timeout error"
    );
}

#[tokio::test]
async fn a_connection_the_peer_closed_is_rebuilt_rather_than_reused() {
    // §3.2 — the reason the staleness check exists. A receiver that
    // restarts between messages leaves a socket that looks open and is not;
    // writing to it succeeds and the reply never comes.
    let receiver = listener(vec![Answer::AcceptThenClose, Answer::Accept]).await;
    let mut client = client(&receiver, Duration::from_secs(5));

    assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());

    // Wait for the receiver to have closed its end, not for a guess at how
    // long that takes (spec/17 §5.3). The counter rises after the drop, so
    // the FIN is already queued on the client's socket.
    tokio::time::timeout(Duration::from_secs(5), async {
        while receiver.closed.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the receiver closed its end within the deadline");
    // One turn of the runtime's I/O driver. `probe` peeks with a waker
    // that does nothing, so it sees the close only once the driver has
    // recorded it; a yield does not turn the driver, a timer sleep does. In
    // service the connection has been idle for far longer than a turn.
    // pause-ok: the driver turn is the thing being waited for.
    tokio::time::sleep(Duration::from_millis(5)).await;

    assert!(
        client.deliver(MESSAGE).await.unwrap().is_accepted(),
        "the second message is delivered over a rebuilt connection"
    );
    assert_eq!(
        receiver.connections.load(Ordering::SeqCst),
        2,
        "the closed connection was not reused: a second one was opened"
    );
}

/// One reply frame's text: `code` for the message `control_id`.
fn ack(code: &str, control_id: &str) -> String {
    format!(
        "MSH|^~\\&|100|100|252|252|20250505232332||ACK^A31^ACK|A9|P|2.5\rMSA|{code}|{control_id}"
    )
}

/// A listener that answers each *message*, on whatever connection it arrives,
/// with the next entry of `script`: every frame of it, each in its own write
/// so a second one lands after the first has been read.
async fn frames_per_message(script: Vec<Vec<String>>) -> Receiver {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&connections);
    let messages = Arc::new(AtomicUsize::new(0));

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let script = script.clone();
            let messages = Arc::clone(&messages);
            tokio::spawn(async move {
                let mut buffer = vec![0_u8; 8192];
                while let Ok(read) = stream.read(&mut buffer).await
                    && read > 0
                {
                    let index = messages.fetch_add(1, Ordering::SeqCst);
                    for frame in script.get(index).into_iter().flatten() {
                        let _ = stream
                            .write_all(&hl7_2_mllp::encode(frame.as_bytes()))
                            .await;
                        let _ = stream.flush().await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            });
        }
    });

    Receiver {
        address,
        connections,
        closed: Arc::new(AtomicUsize::new(0)),
        _task: task,
    }
}

#[tokio::test]
async fn a_second_ack_for_one_message_is_not_credited_to_the_next() {
    // `spec/10-senders.md` §3.8.1. The receiver acknowledges message 1 twice
    // and refuses message 2. Reading the leftover `AA` as message 2's answer
    // completed a message the receiver had refused, and left every later ACK
    // on the connection one message behind.
    for blank_msa_2 in [false, true] {
        // With `MSA-2` blank only the waiting-bytes check can tell.
        let id = |id: &'static str| if blank_msa_2 { "" } else { id };
        let receiver = frames_per_message(vec![
            vec![ack("CA", id("MSGID1")), ack("AA", id("MSGID1"))],
            vec![ack("AE", id("MSGID2"))],
        ])
        .await;
        let mut client = client(&receiver, Duration::from_secs(5));

        assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
        // Long enough for the second frame to be waiting in the socket.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let second = client
            .deliver(&MESSAGE.replace("MSGID1", "MSGID2"))
            .await
            .unwrap();

        assert!(!second.is_accepted(), "{second:?}");
        assert!(
            second.acknowledgement().contains("MSA|AE|"),
            "the answer to message 2 itself: {second:?}"
        );
        assert_eq!(receiver.connections.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn a_second_reply_already_in_the_read_buffer_also_forces_a_reconnect() {
    // spec/10 §3.8.1. The socket can look idle when the read that took
    // the CA also took the duplicate AA. The new connection replies AE.
    let receiver = listener(vec![Answer::Duplicate, Answer::Reject("AE")]).await;
    let mut client = client(&receiver, Duration::from_secs(5));
    assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
    let second = client.deliver(MESSAGE).await.unwrap();
    assert!(second.acknowledgement().contains("MSA|AE|"));
    assert_eq!(receiver.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn framing_bytes_in_a_payload_cannot_earn_an_ack_for_a_partial_message() {
    // spec/10 §1.1 and §3.3. Neither an embedded start nor an early end
    // belongs inside one MLLP payload.
    let receiver = listener(vec![Answer::Accept]).await;
    let mut client = client(&receiver, Duration::from_secs(5));
    for delimiter in ["\u{000b}", "\u{001c}\r"] {
        let message = format!("{MESSAGE}{delimiter}FIELD_SENTINEL");
        let failure = client.deliver(&message).await.unwrap_err();
        assert!(!failure.to_string().contains("FIELD_SENTINEL"));
    }
    assert_eq!(receiver.connections.load(Ordering::SeqCst), 0);
    assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
}

#[tokio::test]
async fn an_ack_that_names_another_message_neither_completes_nor_dead_letters() {
    // §3.8.2 — whatever its code: `AR` for another message must not
    // dead-letter this one either. The connection goes too, so message 3
    // starts in step.
    for code in ["AA", "CA", "AE", "AR"] {
        let receiver = frames_per_message(vec![
            vec![ack(code, "SOMETHING-ELSE")],
            vec![ack("AA", "MSGID1")],
        ])
        .await;
        let mut client = client(&receiver, Duration::from_secs(5));

        let verdict = client.deliver(MESSAGE).await.unwrap();
        let Verdict::Nack {
            class,
            code: read,
            reason,
            ..
        } = verdict
        else {
            panic!("{code}: expected a retryable refusal, got {verdict:?}");
        };
        assert_eq!((class, read), (NackClass::Invalid, None), "{code}");
        assert!(!reason.contains("SOMETHING-ELSE"), "{reason}");

        assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
        assert_eq!(receiver.connections.load(Ordering::SeqCst), 2, "{code}");
    }
}

#[tokio::test]
async fn an_ack_with_a_blank_msa_2_is_still_accepted() {
    // §3.8.3 — some receivers leave it out, and the connection is known to
    // be in step, so refusing would stop a flow that works.
    let receiver = frames_per_message(vec![vec![ack("AA", "")], vec![ack("AA", "")]]).await;
    let mut client = client(&receiver, Duration::from_secs(5));

    assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
    assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
    assert_eq!(receiver.connections.load(Ordering::SeqCst), 1);
}

/// How a peer can hold a connection open without ever finishing.
#[derive(Clone, Copy, Debug)]
enum Stall {
    /// One byte of reply at a time, each well inside the timeout.
    Trickle,
    /// Accept the connection and never read from it.
    NeverRead,
}

#[tokio::test]
async fn a_peer_that_never_finishes_is_given_up_on_at_the_deadline() {
    // `spec/10-senders.md` §3.9. The timeout used to restart on every read
    // and did not cover the write at all, so both peers held the sender
    // without limit, and with it every message behind this one.
    for stall in [Stall::Trickle, Stall::NeverRead] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    if matches!(stall, Stall::NeverRead) {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                    }
                    let _ = stream.read(&mut vec![0_u8; 8192]).await;
                    let _ = stream.write_all(&[0x0B]).await;
                    while stream.write_all(b"A").await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                });
            }
        });
        let receiver = Receiver {
            address,
            connections,
            closed: Arc::new(AtomicUsize::new(0)),
            _task: task,
        };
        let mut client = client(&receiver, Duration::from_millis(500));

        // Larger than the socket buffers, so that a peer which never reads
        // blocks the write itself.
        let message = format!("{MESSAGE}\rOBX|1|ED|||{}", "A".repeat(20_000_000));
        let error = tokio::time::timeout(Duration::from_secs(30), client.deliver(&message))
            .await
            .unwrap_or_else(|_| panic!("{stall:?}: the sender was held past its deadline"))
            .unwrap_err();

        assert!(
            error.to_string().starts_with("No ACK received within"),
            "{stall:?}: {error}"
        );
        assert_eq!(
            receiver.connections.load(Ordering::SeqCst),
            2,
            "{stall:?}: §3.4 — one attempt and exactly one retry"
        );
    }
}
