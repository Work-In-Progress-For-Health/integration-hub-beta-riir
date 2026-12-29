//! The endpoints, over real HTTP.
//!
//! Implements `spec/19-rest-servers.md` §1, §2 and §12: the Python's
//! `test_message_route.py` and `test_health_routes.py`.
//!
//! Driven with a hand-written HTTP/1.1 client so the tests see exactly what
//! a source system sees: the status line, the content type and the body.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hl7_rest_server::config::{Hl7Settings, Identity};
use hl7_rest_server::http::Hl7Http;
use hl7_rest_server::process::{Mint, Processor};
use hl7_rest_server::serve::{Limits, serve, serve_within};
use ihb_bus::error::BusError;
use ihb_bus::fake::{FakeBus, FakeSender};
use ihb_bus::retry::Disposition;
use ihb_config::Reader;
use ihb_runtime::shutdown::Shutdown;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const VALID: &str = "MSH|^~\\&|252|252|MPI|MPI|20240101120000||ADT^A28^ADT_A05|MSGID12345|P|2.5\r\
                     EVN|A28|20240101120000\r\
                     PID|1||123456^^^NHS||SMITH^JOHN||19800101|M";

const RISP_A40: &str = "MSH|^~\\&|349|349|MPI|MPI|20240101120000||ADT^A40^ADT_A39|RISPMSG002|P|2.5.1\r\
                        EVN|A40|20240101120000\r\
                        PID|1||654321^^^NHS||DOE^JANE||19900101|F\r\
                        MRG|123456^^^NHS";

/// The Python test's `_er7_to_min_xml`.
const MIN_XML: &str = concat!(
    r#"<ADT_A05 xmlns="urn:hl7-org:v2xml"><MSH><MSH.1>|</MSH.1><MSH.2>^~\&amp;</MSH.2>"#,
    "<MSH.3><HD.1>252</HD.1></MSH.3><MSH.4><HD.1>252</HD.1></MSH.4>",
    "<MSH.5><HD.1>MPI</HD.1></MSH.5><MSH.6><HD.1>MPI</HD.1></MSH.6>",
    "<MSH.7><TS.1>20240101120000</TS.1></MSH.7>",
    "<MSH.9><MSG.1>ADT</MSG.1><MSG.2>A28</MSG.2><MSG.3>ADT_A05</MSG.3></MSH.9>",
    "<MSH.10>MSGID12345</MSH.10><MSH.11><PT.1>P</PT.1></MSH.11>",
    "<MSH.12><VID.1>2.5</VID.1></MSH.12></MSH>",
    "<EVN><EVN.1>A28</EVN.1><EVN.2><TS.1>20240101120000</TS.1></EVN.2></EVN>",
    "<PID><PID.1>1</PID.1><PID.3><CX.1>123456</CX.1></PID.3>",
    "<PID.5><XPN.1><FN.1>SMITH</FN.1></XPN.1><XPN.2>JOHN</XPN.2></PID.5></PID></ADT_A05>",
);

struct Fixed;
impl Mint for Fixed {
    fn correlation_id(&self) -> String {
        "fixed-correlation-id".into()
    }
    fn received_at(&self) -> String {
        "2026-08-20T09:15:00+00:00".into()
    }
    fn ack_timestamp(&self) -> String {
        "20260820091500".into()
    }
    fn control_id(&self) -> String {
        "GENERATED".into()
    }
}

struct Server {
    address: SocketAddr,
    bus: FakeBus,
    shutdown: Shutdown,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn stop(self) {
        self.shutdown.stop();
        self.task.await.unwrap().unwrap();
    }
}

struct Answer {
    status: u16,
    headers: String,
    body: String,
}

impl Answer {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

async fn start(extra: &[(&str, &str)], max_message_size: usize) -> Server {
    let mut pairs: Vec<(String, String)> = [
        ("WORKFLOW_ID", "test-workflow"),
        ("MICROSERVICE_ID", "hl7_rest_server"),
        ("HEALTH_BOARD", "TEST"),
        ("PEER_SERVICE", "MPI"),
        ("EGRESS_QUEUE_NAME", "egress-queue"),
        ("EGRESS_SESSION_ID", "session"),
        ("MESSAGE_STORE_QUEUE_NAME", "store-queue"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    pairs.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    );

    let mut reader = Reader::from_pairs(pairs);
    let identity = Identity::read(&mut reader);
    let settings = Hl7Settings::read(&mut reader);
    reader.finish().expect("the test configuration is complete");

    let bus = FakeBus::new();
    let wrrs = settings
        .wrrs
        .as_ref()
        .map(|w| bus.sender(w.egress.entity()));
    let processor: Processor<FakeSender, FakeSender, Fixed> = Processor::with_mint(
        identity,
        settings,
        bus.sender("egress-queue"),
        wrrs,
        Some(bus.sender("store-queue")),
        Fixed,
    );
    let handler = Arc::new(Hl7Http::new(processor, "DEV".to_string(), max_message_size));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let shutdown = Shutdown::new();
    let watcher = shutdown.watcher();
    let task = tokio::spawn(async move { serve(address, handler, None, watcher).await });

    for _ in 0..200 {
        if TcpStream::connect(address).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Server {
        address,
        bus,
        shutdown,
        task,
    }
}

async fn request(address: SocketAddr, method: &str, path: &str, body: &str) -> Answer {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    let mut buffer = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut chunk)).await {
            Ok(Ok(read @ 1..)) => buffer.extend_from_slice(&chunk[..read]),
            _ => break,
        }
    }

    let text = String::from_utf8_lossy(&buffer).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Answer {
        status,
        headers: head.to_string(),
        body: body.to_string(),
    }
}

async fn post(server: &Server, content: &str) -> Answer {
    let body = serde_json::json!({ "messageContent": content }).to_string();
    request(server.address, "POST", "/hl7MessageReceiver", &body).await
}

#[tokio::test]
async fn valid_er7_returns_201_with_the_raw_ack_and_sends_once() {
    // test_valid_er7_returns_201_with_raw_ack_and_sends_once; spec/19 §2.
    let server = start(&[], 1_048_576).await;
    let answer = post(&server, VALID).await;

    assert_eq!(answer.status, 201, "{}", answer.body);
    assert!(
        answer
            .headers
            .to_lowercase()
            .contains("content-type: text/plain"),
        "{}",
        answer.headers
    );
    assert!(
        answer.body.starts_with("MSH|^~\\&|DHCW|cymru.nhs.uk|"),
        "{}",
        answer.body
    );
    assert!(answer.body.contains("MSA|AA|MSGID12345"), "{}", answer.body);
    assert_eq!(server.bus.all_sent("egress-queue").len(), 1);
    server.stop().await;
}

#[tokio::test]
async fn valid_xml_is_converted_and_returns_201() {
    // test_valid_xml_is_converted_and_returns_201; spec/19 §2.2.
    let server = start(&[], 1_048_576).await;
    let answer = post(&server, MIN_XML).await;

    assert_eq!(answer.status, 201, "{}", answer.body);
    assert!(answer.body.contains("MSA|AA|MSGID12345"), "{}", answer.body);
    let forwarded = server.bus.all_sent("egress-queue")[0].text().unwrap();
    assert!(
        forwarded.starts_with("MSH|^~\\&|"),
        "forwarded as ER7: {forwarded}"
    );
    server.stop().await;
}

#[tokio::test]
async fn xml_keeps_empty_segments_but_refuses_a_second_header() {
    // spec/19 §2.2–§2.3 and spec/06 §5.6, §5.10.6.
    let server = start(&[], 1_048_576).await;
    let with_header = MIN_XML.replace("</PID>", "</PID><BHS><BHS.1/></BHS>");
    assert_ne!(with_header, MIN_XML);
    let refused = post(&server, &with_header).await;
    assert_eq!(refused.status, 500);
    assert!(
        refused.json()["ErrorMessage"]
            .as_str()
            .unwrap()
            .contains("MSA|AE|GENERATED|")
    );
    assert_eq!(server.bus.all_sent("store-queue").len(), 0);
    assert_eq!(server.bus.all_sent("egress-queue").len(), 0);

    let accepted = post(&server, &MIN_XML.replace("</PID>", "</PID><NK1/>")).await;
    assert_eq!(accepted.status, 201);
    assert!(accepted.body.contains("MSA|AA|MSGID12345"));
    let sent = server.bus.all_sent("egress-queue");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text().unwrap().ends_with("\rNK1|"));
    server.stop().await;
}

#[tokio::test]
async fn crlf_in_the_content_reaches_the_bus_as_cr() {
    // spec/19 §2.2 and spec/index.md §0.6.
    let server = start(&[], 1_048_576).await;
    let answer = post(&server, &VALID.replace('\r', "\r\n")).await;

    assert_eq!(answer.status, 201, "{}", answer.body);
    assert_eq!(
        server.bus.all_sent("egress-queue")[0].text().unwrap(),
        VALID
    );
    server.stop().await;
}

#[tokio::test]
async fn a_validation_failure_is_a_422_envelope_and_nothing_is_sent() {
    // test_validation_failure_returns_422_envelope_without_send
    let server = start(&[("HL7_VERSION", "2.9")], 1_048_576).await;
    let answer = post(&server, VALID).await;

    assert_eq!(answer.status, 422);
    let body = answer.json();
    assert_eq!(body["StatusCode"], 422);
    assert!(
        body["ErrorMessage"]
            .as_str()
            .unwrap()
            .contains("MSA|AR|MSGID12345"),
        "{body}"
    );
    assert!(
        answer
            .body
            .starts_with("{\"StatusCode\":422,\"ErrorMessage\":"),
        "key order: {}",
        answer.body
    );
    assert_eq!(server.bus.all_sent("egress-queue").len(), 0);
    server.stop().await;
}

#[tokio::test]
async fn an_unparsable_message_is_a_500_with_a_generic_nack() {
    // test_unparsable_message_returns_500_generic_nack
    let server = start(&[], 1_048_576).await;
    let answer = post(&server, "this is not an HL7 message").await;

    assert_eq!(answer.status, 500);
    let body = answer.json();
    assert_eq!(body["StatusCode"], 500);
    let nack = body["ErrorMessage"].as_str().unwrap();
    assert!(nack.contains("MSA|AE|"), "{nack}");
    let control_id = nack
        .split("MSA|AE|")
        .nth(1)
        .unwrap()
        .split('|')
        .next()
        .unwrap();
    assert!(control_id.len() <= 20);
    assert_eq!(server.bus.all_sent("egress-queue").len(), 0);
    server.stop().await;
}

#[tokio::test]
async fn xml_that_does_not_convert_is_a_500_not_a_400() {
    // spec/19 §2.2.
    let server = start(&[], 1_048_576).await;
    let answer = post(&server, "<not-hl7/>").await;

    assert_eq!(answer.status, 500, "{}", answer.body);
    assert!(
        answer.json()["ErrorMessage"]
            .as_str()
            .unwrap()
            .contains("MSA|AE|")
    );
    server.stop().await;
}

#[tokio::test]
async fn an_oversize_message_is_a_400() {
    // test_oversize_message_returns_400; spec/19 §2.1.
    let server = start(&[], 10).await;
    let answer = post(&server, VALID).await;

    assert_eq!(answer.status, 400);
    assert_eq!(answer.json()["StatusCode"], 400);
    assert_eq!(
        answer.json()["ErrorMessage"],
        "Message exceeds the maximum allowed size."
    );
    assert_eq!(server.bus.all_sent("egress-queue").len(), 0);
    server.stop().await;
}

#[tokio::test]
async fn a_body_that_is_not_the_expected_json_is_a_400() {
    // test_missing_body_field_returns_400
    let server = start(&[], 1_048_576).await;
    for body in [
        r#"{"wrong":"field"}"#,
        r#"{"messageContent":5}"#,
        "not json",
        "",
    ] {
        let answer = request(server.address, "POST", "/hl7MessageReceiver", body).await;
        assert_eq!(answer.status, 400, "{body}: {}", answer.body);
        assert_eq!(
            answer.json()["ErrorMessage"],
            "Invalid or missing request body."
        );
    }
    server.stop().await;
}

/// A string no fixture or fault message contains.
const MARK: &str = "ZQXMARK7";

#[tokio::test]
async fn a_refusal_never_repeats_what_the_caller_chose() {
    // spec/17 §6.1 and plan.md §7 "Errors": the same rule at the HTTP edge,
    // and the twin of `rest-server`'s test (spec/19 §11.1). The marker is
    // never put in MSH-10: the NACK's MSA-2 returns the control id by HL7's
    // own rule, which is the one echo a NACK exists to make.
    let version_mismatch = start(&[("HL7_VERSION", "2.9")], 1_048_576).await;
    let a = version_mismatch.address;

    let in_sender = VALID.replacen("252|252", &format!("{MARK}|{MARK}"), 1);
    let in_name = VALID.replace("SMITH^JOHN", &format!("{MARK}^{MARK}"));
    let in_structure = VALID.replace("ADT^A28^ADT_A05", &format!("ADT^A28^{MARK}"));
    let junk = format!("this is not an HL7 message {MARK}");
    let xml = format!("<{MARK}/>");
    let json_key = format!("{{\"{MARK}\":\"x\"}}");

    let cases: Vec<(&str, Answer)> = vec![
        ("sender", post(&version_mismatch, &in_sender).await),
        ("patient name", post(&version_mismatch, &in_name).await),
        ("structure", post(&version_mismatch, &in_structure).await),
        ("junk", post(&version_mismatch, &junk).await),
        ("xml element", post(&version_mismatch, &xml).await),
        (
            "json key",
            request(a, "POST", "/hl7MessageReceiver", &json_key).await,
        ),
        ("path", request(a, "POST", &format!("/{MARK}"), "{}").await),
        (
            "query key",
            request(a, "POST", &format!("/hl7MessageReceiver?{MARK}=1"), "x").await,
        ),
        (
            "method",
            request(a, "DELETE", &format!("/hl7MessageReceiver?{MARK}"), "").await,
        ),
    ];
    version_mismatch.stop().await;

    // The bus-failure refusal is not here: its NACK carries the broker's
    // error text by contract (spec/19 §11.1).

    // An ACK is addressed back to its sender, so it carries the sending
    // application and facility as MSH-5 and MSH-6. That is the protocol, as
    // MSA-2 is; those two fields of the "sender" case are the only echo
    // allowed, and nothing else in any refusal.
    let without_ack_address = |what: &str, text: &str| -> String {
        if what != "sender" {
            return text.to_string();
        }
        let mut fields: Vec<&str> = text.split('|').collect();
        for field in fields.iter_mut().skip(4).take(2) {
            *field = "";
        }
        fields.join("|")
    };
    let sender = cases.iter().find(|(what, _)| *what == "sender").unwrap();
    assert!(
        sender.1.body.contains(&format!("|{MARK}|{MARK}|")),
        "the ACK is addressed to the sender: {}",
        sender.1.body
    );

    let mut leaks = Vec::new();
    for (what, answer) in &cases {
        if answer.status >= 400
            && (without_ack_address(what, &answer.body).contains(MARK)
                || answer.headers.contains(MARK))
        {
            leaks.push(format!("{what}: {} {}", answer.status, answer.body));
        }
    }
    assert!(
        leaks.is_empty(),
        "a refusal repeated the marker:\n{}",
        leaks.join("\n")
    );

    // The loop above cannot pass by every request succeeding.
    for (what, answer) in &cases {
        assert!(
            answer.status >= 400,
            "{what} was not refused: {}",
            answer.status
        );
    }
}

#[tokio::test]
async fn unknown_paths_are_404_and_wrong_methods_405() {
    // test_unknown_route_returns_404; spec/19 §1.
    let server = start(&[], 1_048_576).await;
    assert_eq!(
        request(server.address, "GET", "/does-not-exist", "")
            .await
            .status,
        404
    );
    assert_eq!(
        request(server.address, "GET", "/hl7MessageReceiver", "")
            .await
            .status,
        405
    );
    assert_eq!(
        request(server.address, "POST", "/hl7MessageReceiver/ping", "")
            .await
            .status,
        405
    );
    // spec/19 §1.1 — the generated docs are not served.
    assert_eq!(
        request(server.address, "GET", "/docs", "").await.status,
        404
    );
    assert_eq!(
        request(server.address, "GET", "/openapi.json", "")
            .await
            .status,
        404
    );
    server.stop().await;
}

#[tokio::test]
async fn a_service_bus_failure_is_a_500_and_there_is_no_ack() {
    // test_service_bus_send_failure_returns_500_no_ack; AGENTS.md rule 2.
    // A deployment with no message store, so the armed failure lands on the
    // egress send: the store is sent to first and would otherwise take it.
    let mut reader = Reader::from_pairs([
        ("WORKFLOW_ID", "w"),
        ("MICROSERVICE_ID", "m"),
        ("HEALTH_BOARD", "h"),
        ("PEER_SERVICE", "p"),
        ("EGRESS_QUEUE_NAME", "egress-queue"),
        ("EGRESS_SESSION_ID", "s"),
    ]);
    let identity = Identity::read(&mut reader);
    let settings = Hl7Settings::read(&mut reader);
    let bus = FakeBus::new();
    let processor: Processor<FakeSender, FakeSender, Fixed> = Processor::with_mint(
        identity,
        settings,
        bus.sender("egress-queue"),
        None,
        None,
        Fixed,
    );
    let handler = Arc::new(Hl7Http::new(processor, "DEV".to_string(), 1_048_576));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let shutdown = Shutdown::new();
    let watcher = shutdown.watcher();
    let task = tokio::spawn(async move { serve(address, handler, None, watcher).await });
    // Wait for the listener, not for a guess at how long binding takes
    // (spec/17 §5.3).
    for _ in 0..200 {
        if TcpStream::connect(address).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    bus.fail_next_send(BusError::Send {
        destination: "egress-queue".into(),
        attempts: 1,
        reason: "Service Bus unavailable".into(),
        disposition: Disposition::Fatal,
    });
    let body = serde_json::json!({ "messageContent": VALID }).to_string();
    let answer = request(address, "POST", "/hl7MessageReceiver", &body).await;

    assert_eq!(answer.status, 500, "{}", answer.body);
    // The NACK names the broker's error by contract (spec/19 §2.4, §11.1), so
    // it is not checked against the marker.
    assert_eq!(answer.json()["StatusCode"], 500);
    assert!(!answer.body.contains("MSA|AA|"), "no ACK: {}", answer.body);
    assert_eq!(bus.all_sent("egress-queue").len(), 0);

    shutdown.stop();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn risp_a40_reaches_both_destinations_over_http() {
    // spec/19 §6.
    let server = start(
        &[
            ("HL7_VALIDATION_FLOW", "risp"),
            ("WRRS_TOPIC_NAME", "wrrs-topic"),
            ("WRRS_EGRESS_SESSION_ID", "risp-to-wrrs"),
            ("WRRS_WORKFLOW_ID", "risp-to-wrrs"),
        ],
        1_048_576,
    )
    .await;
    let answer = post(&server, RISP_A40).await;

    assert_eq!(answer.status, 201, "{}", answer.body);
    assert_eq!(server.bus.all_sent("egress-queue").len(), 1);
    assert_eq!(server.bus.all_sent("wrrs-topic").len(), 1);
    server.stop().await;
}

#[tokio::test]
async fn ping_reports_the_environment_and_the_client() {
    // test_ping_returns_ok; spec/19 §1.2.
    let server = start(&[], 1_048_576).await;
    let answer = request(server.address, "GET", "/hl7MessageReceiver/ping", "").await;

    assert_eq!(answer.status, 200);
    let body = answer.json();
    assert_eq!(body["environment"], "DEV");
    assert_eq!(body["version"], "1.0");
    assert_eq!(body["revision"], "0");
    assert_eq!(body["clientIp"], "127.0.0.1");
    server.stop().await;
}

#[tokio::test]
async fn status_remembers_the_previous_request() {
    // test_status_reports_ok_without_timeout; spec/19 §1.3.
    let server = start(&[], 1_048_576).await;
    let first = request(server.address, "GET", "/hl7MessageReceiver/status", "")
        .await
        .json();
    let second = request(server.address, "GET", "/hl7MessageReceiver/status", "")
        .await
        .json();

    assert_eq!(first["status"], 200);
    assert_eq!(first["timeout"], false);
    assert_eq!(first["application"], "HL7 Message Receiver");
    assert_eq!(first["lastRequested"], "Never");
    assert_ne!(second["lastRequested"], "Never");
    assert_ne!(second["lastHealthy"], "Never");
    server.stop().await;
}

#[tokio::test]
async fn keep_alive_connection_drains_promptly_on_shutdown() {
    let server = start(&[], 1_048_576).await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let payload = serde_json::json!({ "messageContent": VALID }).to_string();
    let raw = format!(
        "POST /hl7MessageReceiver HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(raw.as_bytes()).await.unwrap();

    let mut buf = [0_u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let reply = String::from_utf8_lossy(&buf[..n]);
    assert!(reply.starts_with("HTTP/1.1 201 "), "{reply}");

    // Keep `stream` open and trigger shutdown: HTTP/1.1 keep-alive connections
    // must gracefully close rather than wedging drain forever.
    server.shutdown.stop();
    tokio::time::timeout(Duration::from_secs(5), server.task)
        .await
        .expect("server must drain open keep-alive connections on shutdown")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn completed_connections_are_reaped_while_accepting() {
    let server = start(&[], 1_048_576).await;
    let payload = serde_json::json!({ "messageContent": VALID }).to_string();
    for _ in 0..15 {
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        let raw = format!(
            "POST /hl7MessageReceiver HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut buf = [0_u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 201 "));
    }
    server.stop().await;
}

/// Answers nothing: these tests are about requests that never arrive.
struct Silent;

impl hl7_rest_server::serve::Handler for Silent {
    async fn handle(
        &self,
        request: hyper::Request<hyper::body::Incoming>,
        _: SocketAddr,
    ) -> hyper::Response<http_body_util::Full<hyper::body::Bytes>> {
        let body = hl7_rest_server::serve::read_body(request.into_body(), 1024, FOREVER).await;
        panic!("the body was never sent: {body:?}");
    }
}

/// Longer than any test runs.
const FOREVER: Duration = Duration::from_secs(3600);

#[tokio::test]
async fn a_stalled_request_is_cut_off_and_does_not_hold_shutdown_open() {
    // `spec/19-rest-servers.md` §1.4.
    let limits = Limits {
        header: Duration::from_millis(200),
        drain: Duration::from_millis(200),
        ..Limits::default()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let shutdown = Shutdown::new();
    let watcher = shutdown.watcher();
    let task = tokio::spawn(async move {
        serve_within(address, Arc::new(Silent), None, watcher, limits).await
    });
    for _ in 0..200 {
        if TcpStream::connect(address).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut stream = TcpStream::connect(address).await.unwrap();

    // Headers that stop part-way.
    stream.write_all(b"POST / HTTP/1.1\r\nHost:").await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut rest))
        .await
        .expect("closed by the server")
        .ok();

    // A body that does. The interim answer proves the handler is waiting.
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 9\r\nExpect: 100-continue\r\n\r\n",
        )
        .await
        .unwrap();
    let mut interim = [0_u8; 12];
    stream.read_exact(&mut interim).await.unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100");

    shutdown.stop();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the drain gave up on it")
        .unwrap()
        .unwrap();
}
