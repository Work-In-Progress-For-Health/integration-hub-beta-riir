//! Ported from `test_features.py` and the #471/#481 parts of `test_senders.py`.
//! `spec/ultra7-test-message-sender.md` `§4.4`, `§4.5`, `§7.2a`, `§7.6`, `§8.5`.
#![allow(missing_docs, clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

use time::macros::datetime;
use ultra7::iteration::{IterationError, apply_iterations_with};
use ultra7::model::{
    Endpoint, EndpointKind, IterationMode, IterationSpec, Message, MessageFormat, MllpMode,
    Project, integration_hub_presets,
};
use ultra7::nhs_number::{compute_check_digit, generate_nhs_number, is_valid_nhs_number};
use ultra7::run::{Event, send_enabled};
use ultra7::sender::{send_mllp, to_er7};

const MSG: &str = "MSH|^~\\&|A|B|C|D|20250101||ADT^A01|1|P|2.5";

/// `§7.6`: the Python's `Endpoint.is_configured` cases.
#[test]
fn is_configured_matches_the_python() {
    let mllp = |host: &str, port: Option<u16>| Endpoint {
        host: host.into(),
        port,
        ..Endpoint::default()
    };
    assert!(!Endpoint::default().is_configured());
    assert!(!mllp("127.0.0.1", None).is_configured());
    assert!(!mllp("", Some(2575)).is_configured());
    assert!(!mllp("127.0.0.1", Some(0)).is_configured());
    assert!(!mllp("  ", Some(2575)).is_configured());
    assert!(mllp("127.0.0.1", Some(2575)).is_configured());

    let url = |kind, url: &str| Endpoint {
        kind,
        url: url.into(),
        ..Endpoint::default()
    };
    for bad in ["", "http://", "ftp://example.test/api", "example.test"] {
        assert!(!url(EndpointKind::Rest, bad).is_configured(), "{bad}");
    }
    for good in [
        "http://127.0.0.1:8085/hl7MessageReceiver",
        "HTTPS://example.test/Ingest?Case=Kept",
    ] {
        assert!(url(EndpointKind::Rest, good).is_configured(), "{good}");
    }
    assert!(url(EndpointKind::Soap, "https://example.test/soap").is_configured());
}

/// `§7.6`: every preset is configured; the two new REST ones are exact.
#[test]
fn presets_are_configured_and_include_the_rest_flows() {
    let presets = integration_hub_presets();
    for (label, endpoint) in &presets {
        assert!(endpoint.is_configured(), "{label}");
    }
    let find = |label: &str| presets.iter().find(|(l, _)| *l == label).unwrap().1.clone();
    assert_eq!(
        find("RISP → WRRS (REST :8085)").url,
        "http://127.0.0.1:8085/hl7MessageReceiver"
    );
    assert_eq!(
        find("WPAS → PROMS (REST :8084)").url,
        "http://127.0.0.1:8084/ingest"
    );
    assert!(presets.iter().any(|(_, e)| e.kind == EndpointKind::Mllp));
}

/// `§7.2`: leading and trailing blank lines are stripped (`hl7-server` refuses
/// an empty segment).
#[test]
fn to_er7_strips_leading_and_trailing_terminators() {
    assert_eq!(to_er7("\nMSH|x\r\nPID|1\n\n"), "MSH|x\rPID|1");
}

/// `§3.2`/`§7.2a`: an unknown or absent mode reads as per-message.
#[test]
fn mllp_mode_round_trips_and_defaults() {
    let e: Endpoint = serde_json::from_str(r#"{"mllp_mode":"pipelined"}"#).unwrap();
    assert_eq!(e.mllp_mode, MllpMode::Pipelined);
    let e: Endpoint = serde_json::from_str(r#"{"mllp_mode":"bogus"}"#).unwrap();
    assert_eq!(e.mllp_mode.effective(), MllpMode::PerMessage);
    let e: Endpoint = serde_json::from_str("{}").unwrap();
    assert_eq!(e.mllp_mode, MllpMode::PerMessage);
    let text = serde_json::to_string(&Endpoint {
        mllp_mode: MllpMode::Stream,
        ..Endpoint::default()
    })
    .unwrap();
    assert!(text.contains(r#""mllp_mode":"stream""#));
}

/// `§7.6`: the header summary tags the mode.
#[test]
fn summary_tags_the_mode() {
    let mut e = Endpoint {
        host: "h".into(),
        port: Some(1),
        ..Endpoint::default()
    };
    assert_eq!(e.summary(), "MLLP · h:1");
    e.mllp_mode = MllpMode::Pipelined;
    assert_eq!(e.summary(), "MLLP (Pipelined) · h:1");
    assert_eq!(Endpoint::default().summary(), "No endpoint configured");
}

/// `§4.4`: Mod-11. 943 476 5919 is the NHS's published example.
#[test]
fn nhs_number_check_digit() {
    assert_eq!(compute_check_digit("943476591"), Some(9));
    assert_eq!(compute_check_digit("12345678"), None);
    assert_eq!(compute_check_digit("12345678x"), None);
    assert!(is_valid_nhs_number("943 476 5919"));
    assert!(is_valid_nhs_number("943-476-5919"));
    assert!(!is_valid_nhs_number("9434765918"));
    assert!(!is_valid_nhs_number("943476591"));
    // Some bodies have remainder 10 and so no valid check digit.
    let any_none = (0_u32..1000).any(|n| compute_check_digit(&format!("{n:09}")).is_none());
    assert!(any_none);
}

/// `§4.4`: generated numbers start 999, validate, and honour spacing.
#[test]
fn generated_numbers_are_valid_synthetic() {
    let mut n = 0_u8;
    let mut next = || {
        n = n.wrapping_add(7);
        n
    };
    for _ in 0..50 {
        let plain = generate_nhs_number(&mut next, false).unwrap();
        assert!(plain.starts_with("999") && plain.len() == 10);
        assert!(is_valid_nhs_number(&plain));
        let spaced = generate_nhs_number(&mut next, true).unwrap();
        assert_eq!(spaced.len(), 12);
        assert_eq!(spaced.chars().nth(3), Some(' '));
        assert!(is_valid_nhs_number(&spaced));
    }
    // A constant source terminates either way, never loops.
    let _ = generate_nhs_number(&mut || 0, false);
}

/// `§4.5`: several ranges change together; later ranges first so offsets hold.
#[test]
fn multiple_iterations_apply_together() {
    let content = "AA|0001|ZZ|0100";
    let a = IterationSpec::new(3, 7, IterationMode::Increment);
    let mut b = IterationSpec::new(11, 15, IterationMode::Increment);
    b.step = 10;
    let now = datetime!(2025-01-01 00:00:00 UTC);
    let out = apply_iterations_with(content, &[a.clone(), b.clone()], 2, now, &mut || 0).unwrap();
    assert_eq!(out, "AA|0003|ZZ|0120");
    // Order of the slice does not matter.
    let out = apply_iterations_with(content, &[b, a], 2, now, &mut || 0).unwrap();
    assert_eq!(out, "AA|0003|ZZ|0120");
}

#[test]
fn overlapping_iterations_are_refused() {
    let a = IterationSpec::new(0, 4, IterationMode::Increment);
    let b = IterationSpec::new(3, 6, IterationMode::Increment);
    let now = datetime!(2025-01-01 00:00:00 UTC);
    assert_eq!(
        apply_iterations_with("123456", &[a, b], 1, now, &mut || 0),
        Err(IterationError::RangeOutOfBounds)
    );
}

#[test]
fn nhs_number_mode_replaces_the_range_and_keeps_spacing() {
    let spec = IterationSpec::new(0, 12, IterationMode::NhsNumber);
    let now = datetime!(2025-01-01 00:00:00 UTC);
    let mut n = 0_u8;
    let out = apply_iterations_with("000 000 0000|x", &[spec], 0, now, &mut || {
        n = n.wrapping_add(3);
        n
    })
    .unwrap();
    assert!(out.ends_with("|x"));
    assert!(is_valid_nhs_number(out.get(..12).unwrap()));
    assert_eq!(out.chars().nth(3), Some(' '));
}

/// `§4.5`: a file with only `iteration` and one with `iterations` both load;
/// a message writes both.
#[test]
fn iterations_load_from_either_shape_and_write_both() {
    let old: Message = serde_json::from_str(
        r#"{"name":"m","format":"hl7","content":"x","iteration":{"start":0,"end":1}}"#,
    )
    .unwrap();
    assert_eq!(old.all_iterations().len(), 1);
    let mut m = Message::new("m", MessageFormat::Hl7, "abcdef");
    m.set_iterations(vec![
        IterationSpec::new(4, 5, IterationMode::List),
        IterationSpec::new(0, 1, IterationMode::Increment),
    ]);
    assert_eq!(m.iteration.as_ref().unwrap().start, 0);
    assert_eq!(m.all_iterations()[1].start, 4);
    let json = serde_json::to_value(&m).unwrap();
    assert_eq!(json["iterations"].as_array().unwrap().len(), 2);
    assert_eq!(json["iteration"]["start"], 0);
    let nhs = serde_json::to_string(&IterationMode::NhsNumber).unwrap();
    assert_eq!(nhs, r#""nhs_number""#);
}

// ---------------------------------------------------------------- streaming

/// A server on one connection that ACKs every frame it reads, recording each
/// frame and the number of connections accepted.
type Frames = Arc<Mutex<Vec<Vec<u8>>>>;

fn streaming_server(ack_count: usize) -> (u16, Frames, Arc<Mutex<u32>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let conns = Arc::new(Mutex::new(0_u32));
    let (f, c) = (Arc::clone(&frames), Arc::clone(&conns));
    thread::spawn(move || {
        while let Ok((mut conn, _)) = listener.accept() {
            *c.lock().unwrap() += 1;
            let f = Arc::clone(&f);
            thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                let mut acked = 0;
                while acked < ack_count {
                    while let Some(at) = buf.windows(2).position(|w| w == [0x1c, b'\r']) {
                        let frame: Vec<u8> = buf.drain(..at + 2).collect();
                        f.lock().unwrap().push(frame);
                        acked += 1;
                        conn.write_all(format!("\x0bMSA|AA|{acked}\x1c\r").as_bytes())
                            .unwrap();
                    }
                    let n = conn.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            });
        }
    });
    (port, frames, conns)
}

fn project(port: u16, mode: MllpMode) -> Project {
    let mut p = Project::new("p");
    p.endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        timeout_seconds: 2.0,
        mllp_mode: mode,
        ..Endpoint::default()
    };
    let mut m = Message::new("A01", MessageFormat::Hl7, &format!("{MSG}\nPID|0001\n"));
    m.iteration = Some(IterationSpec::new(
        MSG.len() + 5,
        MSG.len() + 9,
        IterationMode::Increment,
    ));
    p.messages.push(m);
    p
}

fn run(p: &Project, repeat: u32) -> (Vec<String>, usize) {
    let mut lines = Vec::new();
    let mut failed = 0;
    let summary = send_enabled(p, repeat, 0, &AtomicBool::new(false), &mut |e| match e {
        Event::Info(s) => lines.push(s),
        Event::Result(label, r) => {
            lines.push(format!("{label} {}", r.response_summary));
            failed += usize::from(!r.ok);
        }
    })
    .unwrap();
    assert_eq!(summary.failed, failed);
    (lines, summary.sent)
}

/// `§8.5`: stream mode uses one connection and each frame carries its own
/// iterated value.
#[test]
fn stream_mode_reuses_one_connection() {
    let (port, frames, conns) = streaming_server(3);
    let (lines, sent) = run(&project(port, MllpMode::Stream), 3);
    assert_eq!(sent, 3);
    assert_eq!(*conns.lock().unwrap(), 1);
    let frames = frames.lock().unwrap().clone();
    assert_eq!(frames.len(), 3);
    for (i, f) in frames.iter().enumerate() {
        let text = String::from_utf8_lossy(f).into_owned();
        assert!(text.contains(&format!("PID|000{}", i + 1)), "{text}");
        assert!(!text.contains('\n') && !text.ends_with("\r\x1c\r"));
    }
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Opening persistent MLLP stream"))
    );
    assert!(lines.iter().any(|l| l.starts_with("Closed MLLP stream")));
    assert!(
        lines
            .iter()
            .any(|l| l.contains("A01 [3/3]") && l.contains("MSA|AA|3"))
    );
}

/// `§8.5`: pipelined mode writes every frame, then reads ACKs in order.
#[test]
fn pipelined_mode_orders_acks() {
    let (port, frames, conns) = streaming_server(3);
    let (lines, sent) = run(&project(port, MllpMode::Pipelined), 3);
    assert_eq!(sent, 3);
    assert_eq!(*conns.lock().unwrap(), 1);
    assert_eq!(frames.lock().unwrap().len(), 3);
    let results: Vec<&String> = lines.iter().filter(|l| l.contains("MSA|AA|")).collect();
    assert_eq!(results.len(), 3);
    assert!(results[0].contains("[1/3]") && results[0].contains("MSA|AA|1"));
    assert!(results[2].contains("[3/3]") && results[2].contains("MSA|AA|3"));
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Pipelining 3 MLLP frame(s)"))
    );
}

/// `§8.5`: a pipelined run that cannot connect is one failed result.
#[test]
fn pipelined_connect_failure_is_one_failed_result() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let p = project(port, MllpMode::Pipelined);
    let mut results = 0;
    let summary = send_enabled(&p, 3, 0, &AtomicBool::new(false), &mut |e| {
        if let Event::Result(label, r) = e {
            results += 1;
            assert!(!r.ok);
            assert_eq!(label, "A01 [1/3]");
        }
    })
    .unwrap();
    assert_eq!((results, summary.sent, summary.failed), (1, 1, 1));
}

/// `§7.2`: the single-send path strips blank lines too.
#[test]
fn per_message_send_strips_blank_lines() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = Arc::clone(&got);
    thread::spawn(move || {
        let (mut c, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 512];
        while !buf.contains(&0x1c) {
            let n = c.read(&mut chunk).unwrap();
            buf.extend_from_slice(&chunk[..n]);
        }
        *g.lock().unwrap() = buf;
        c.write_all(b"\x0bMSA|AA|1\x1c\r").unwrap();
    });
    let e = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        timeout_seconds: 2.0,
        ..Endpoint::default()
    };
    let m = Message::new("A01", MessageFormat::Hl7, &format!("\n{MSG}\r\nPID|1\n\n"));
    assert!(send_mllp(&e, &m).ok);
    let mut want = vec![0x0b];
    want.extend_from_slice(format!("{MSG}\rPID|1").as_bytes());
    want.extend_from_slice(&[0x1c, b'\r']);
    assert_eq!(*got.lock().unwrap(), want);
}
