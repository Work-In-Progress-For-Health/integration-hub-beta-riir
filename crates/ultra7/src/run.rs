//! The repeat-send loop.
//!
//! Implements `spec/ultra7-test-message-sender.md` `§8`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::iteration::apply_iterations;
use crate::model::{Endpoint, EndpointKind, Message, MllpMode, Project};
use crate::sender::{MllpStreamSession, SendResult, send, url_host_port};

/// Something the loop reports while it runs. Borrowed so a front end can
/// print without cloning the (possibly large) result.
#[derive(Debug)]
pub enum Event<'a> {
    /// The announce line, sent before the send (`§8.2`).
    Info(String),
    /// A finished send and its label.
    Result(&'a str, &'a SendResult),
}

/// Totals for a run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Sends attempted.
    pub sent: usize,
    /// Of which failed.
    pub failed: usize,
    /// Whether the run stopped early on the cancel flag (`§8.4`).
    pub cancelled: bool,
}

/// `message` as it is sent on repeat `repeat` (0-based): with its iteration
/// applied, or the reason it cannot be.
fn prepare(message: &Message, repeat: u32) -> Result<Message, String> {
    let mut outgoing = message.clone();
    let specs = message.all_iterations();
    if !specs.is_empty() {
        let index =
            usize::try_from(repeat).map_err(|_| "the repeat number is out of range".to_string())?;
        outgoing.content =
            apply_iterations(&message.content, &specs, index).map_err(|error| error.to_string())?;
    }
    Ok(outgoing)
}

/// One more than `count`, holding at `usize::MAX` (a tally for the summary;
/// a run that long does not finish).
const fn tally(count: usize) -> usize {
    match count.checked_add(1) {
        Some(next) => next,
        None => usize::MAX,
    }
}

/// `<host> on port <port>` for MLLP; the URL's host, with the port only when
/// the URL names one, otherwise (`§8.2`).
///
/// An MLLP endpoint with no port prints `None`, which is the Python's
/// rendering of an unset port, kept so logs from the two tools read alike.
#[must_use]
pub fn describe_destination(endpoint: &Endpoint) -> String {
    if endpoint.kind == EndpointKind::Mllp {
        let port = endpoint
            .port
            .map_or_else(|| "None".to_owned(), |p| p.to_string());
        return format!("{} on port {port}", endpoint.host);
    }
    match url_host_port(&endpoint.url) {
        (host, Some(port)) => format!("{host} on port {port}"),
        (host, None) => host,
    }
}

/// Send `messages` `repeat_count` times each in order (`§8.1`, `§8.2`),
/// through `sender`, reporting to `sink`.
///
/// `repeat_count` is clamped to at least 1. The delay is slept after every
/// send when non-zero, and the cancel flag is checked before each send.
///
/// `sender` is injected so tests can run the loop without a socket. The
/// iteration index is the *repeat* number, not a running count over
/// messages, so every message in one pass sees the same index (`§8.2`). A
/// failed send does not stop the run; it is counted in [`Summary::failed`].
/// The cancel flag uses `Relaxed` ordering because it carries no data
/// other than itself.
pub fn send_messages(
    endpoint: &Endpoint,
    messages: &[&Message],
    repeat_count: u32,
    delay_ms: u64,
    cancel: &AtomicBool,
    sender: &dyn Fn(&Endpoint, &Message) -> SendResult,
    sink: &mut dyn FnMut(Event<'_>),
) -> Summary {
    let repeat_count = repeat_count.max(1);
    let destination = describe_destination(endpoint);
    let mut summary = Summary::default();
    for (repeat, ordinal) in (0..repeat_count).zip(1..=repeat_count) {
        for message in messages {
            if cancel.load(Ordering::Relaxed) {
                summary.cancelled = true;
                return summary;
            }
            let label = format!("{} [{}/{}]", message.name, ordinal, repeat_count);
            // A message the iteration cannot be applied to is a failed send,
            // named and counted, and nothing is sent (RCA-IN-2).
            let result = match prepare(message, repeat) {
                Ok(outgoing) => {
                    sink(Event::Info(format!("Sending {label} to {destination}")));
                    sender(endpoint, &outgoing)
                }
                Err(reason) => SendResult::failure(0.0, String::new(), reason),
            };
            sink(Event::Result(&label, &result));
            summary.sent = tally(summary.sent);
            if !result.ok {
                summary.failed = tally(summary.failed);
            }
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
    }
    summary
}

/// Send over one persistent MLLP connection (`§7.2a`, `§8.5`).
///
/// `Stream` sends a message and reads its ACK before the next. `Pipelined`
/// prepares every send first, writes every frame, then reads every ACK in
/// order. A connect or write failure in pipelined mode is one failed result,
/// labelled with the first message. Cancellation is checked before each send
/// and each ACK read.
fn send_streamed(
    endpoint: &Endpoint,
    messages: &[&Message],
    repeat_count: u32,
    delay_ms: u64,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(Event<'_>),
) -> Summary {
    let repeat_count = repeat_count.max(1);
    let destination = describe_destination(endpoint);
    let pipelined = endpoint.mllp_mode.effective() == MllpMode::Pipelined;
    let mut summary = Summary::default();
    let record = |summary: &mut Summary,
                  label: &str,
                  result: &SendResult,
                  sink: &mut dyn FnMut(Event<'_>)| {
        sink(Event::Result(label, result));
        summary.sent = tally(summary.sent);
        if !result.ok {
            summary.failed = tally(summary.failed);
        }
    };
    let mut planned: Vec<(String, Message)> = Vec::new();
    let mut session = MllpStreamSession::new(endpoint);
    if pipelined {
        for (repeat, ordinal) in (0..repeat_count).zip(1..=repeat_count) {
            for message in messages {
                let label = format!("{} [{}/{}]", message.name, ordinal, repeat_count);
                match prepare(message, repeat) {
                    Ok(outgoing) => planned.push((label, outgoing)),
                    Err(reason) => {
                        let result = SendResult::failure(0.0, String::new(), reason);
                        record(&mut summary, &label, &result, sink);
                    }
                }
            }
        }
        let Some((first_label, _)) = planned.first() else {
            return summary;
        };
        sink(Event::Info(format!(
            "Pipelining {} MLLP frame(s) on 1 stream to {destination}",
            planned.len()
        )));
        let first_label = first_label.clone();
        let mut written = Ok(());
        for (_, outgoing) in &planned {
            if cancel.load(Ordering::Relaxed) {
                summary.cancelled = true;
                session.close();
                return summary;
            }
            written = session.send_frame(outgoing);
            if written.is_err() {
                break;
            }
        }
        if let Err(e) = written {
            let result = SendResult::failure(0.0, String::new(), e.to_string());
            record(&mut summary, &first_label, &result, sink);
            session.close();
            sink(Event::Info(format!(
                "Closed pipelined MLLP stream to {destination}"
            )));
            return summary;
        }
        for (label, _) in &planned {
            if cancel.load(Ordering::Relaxed) {
                summary.cancelled = true;
                break;
            }
            let result = session.read_next_ack(std::time::Instant::now());
            record(&mut summary, label, &result, sink);
        }
        session.close();
        sink(Event::Info(format!(
            "Closed pipelined MLLP stream to {destination}"
        )));
        return summary;
    }

    sink(Event::Info(format!(
        "Opening persistent MLLP stream to {destination}"
    )));
    'run: for (repeat, ordinal) in (0..repeat_count).zip(1..=repeat_count) {
        for message in messages {
            if cancel.load(Ordering::Relaxed) {
                summary.cancelled = true;
                break 'run;
            }
            let label = format!("{} [{}/{}]", message.name, ordinal, repeat_count);
            let result = match prepare(message, repeat) {
                Ok(outgoing) => {
                    sink(Event::Info(format!(
                        "Streaming {label} on persistent connection to {destination}"
                    )));
                    session.send_message(&outgoing)
                }
                Err(reason) => SendResult::failure(0.0, String::new(), reason),
            };
            record(&mut summary, &label, &result, sink);
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
    }
    session.close();
    sink(Event::Info(format!("Closed MLLP stream to {destination}")));
    summary
}

/// Per-message sends, or one persistent stream when the MLLP endpoint's mode
/// asks for it (`§8.5`).
fn dispatch(
    endpoint: &Endpoint,
    messages: &[&Message],
    repeat_count: u32,
    delay_ms: u64,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(Event<'_>),
) -> Summary {
    if endpoint.kind == EndpointKind::Mllp && endpoint.mllp_mode.effective() != MllpMode::PerMessage
    {
        send_streamed(endpoint, messages, repeat_count, delay_ms, cancel, sink)
    } else {
        send_messages(
            endpoint,
            messages,
            repeat_count,
            delay_ms,
            cancel,
            &send,
            sink,
        )
    }
}

/// Batch send of a project's enabled messages (`§8.1`).
///
/// Disabled messages are skipped here but reachable by name through
/// [`send_selected_once`] (`§8.3`).
///
/// # Errors
/// `No enabled messages to send` when there is nothing to do.
pub fn send_enabled(
    project: &Project,
    repeat_count: u32,
    delay_ms: u64,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(Event<'_>),
) -> Result<Summary, String> {
    let messages: Vec<&Message> = project.messages.iter().filter(|m| m.enabled).collect();
    if messages.is_empty() {
        return Err("No enabled messages to send".to_owned());
    }
    Ok(dispatch(
        &project.endpoint,
        &messages,
        repeat_count,
        delay_ms,
        cancel,
        sink,
    ))
}

/// Send the named messages once each, at index 0, ignoring repeat, delay and
/// the enabled flag (`§8.3`).
///
/// # Errors
/// `No message selected` for an empty list; an unknown name.
pub fn send_selected_once(
    project: &Project,
    names: &[String],
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(Event<'_>),
) -> Result<Summary, String> {
    if names.is_empty() {
        return Err("No message selected".to_owned());
    }
    let mut messages = Vec::new();
    for name in names {
        let found = project
            .messages
            .iter()
            .find(|m| &m.name == name)
            .ok_or_else(|| format!("No message named '{name}' in this project"))?;
        messages.push(found);
    }
    Ok(dispatch(&project.endpoint, &messages, 1, 0, cancel, sink))
}
