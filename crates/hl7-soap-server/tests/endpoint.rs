//! The endpoint, over real HTTP.
//!
//! Implements `spec/08-hl7-soap-server.md` §8.1, §8.2, §8.5, §8.6 and §8.7.
//!
//! Driven with a hand-written HTTP/1.1 client rather than a library, so the
//! tests can send the malformed requests §2 is about: a missing
//! `Content-Length`, one that lies, one that is not a number. A well-behaved
//! client cannot produce those, and they are exactly what has to be refused.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use hl7_soap_server::config::Config;
use hl7_soap_server::process::{Mint, Processor};
use hl7_soap_server::serve::{Limits, serve_within};
use ihb_bus::fake::{FakeBus, FakeSender};
use ihb_runtime::shutdown::Shutdown;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The egress queue.
const EGRESS: &str = "lims-transformer-ingress";

/// The message-store queue.
const STORE: &str = "messagestore";

/// The real LIMS request.
const LIMS: &str = include_str!("../../../local/sample_messages/lims-to-mpi.sample.xml");

/// Fixed values, so a whole message can be asserted on.
struct FixedMint;

impl Mint for FixedMint {
    fn correlation_id(&self) -> String {
        "fixed-correlation-id".to_string()
    }
    fn received_at(&self) -> String {
        "2026-08-20T09:15:00+00:00".to_string()
    }
}

/// A running server.
struct Server {
    address: std::net::SocketAddr,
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

/// One raw HTTP response.
struct Answer {
    status: u16,
    headers: String,
    body: String,
}

/// Start a server on an ephemeral port.
async fn start(extra: &[(&str, &str)]) -> Server {
    start_within(extra, Limits::default()).await
}

/// [`start`], with limits a test can wait for.
async fn start_within(extra: &[(&str, &str)], limits: Limits) -> Server {
    let mut pairs: Vec<(String, String)> = [
        ("WORKFLOW_ID", "lims-soapserver"),
        ("MICROSERVICE_ID", "hl7-soap-server"),
        ("HEALTH_BOARD", "WLIMS"),
        ("PEER_SERVICE", "MPI"),
        ("EGRESS_QUEUE_NAME", EGRESS),
        ("EGRESS_SESSION_ID", "lims-soapserver"),
        ("MESSAGE_STORE_QUEUE_NAME", STORE),
        ("PORT", "0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    for (key, value) in extra {
        pairs.retain(|(name, _)| name != key);
        pairs.push(((*key).to_string(), (*value).to_string()));
    }

    let config = Config::from_pairs(pairs).expect("the test configuration is complete");
    let bus = FakeBus::new();
    let processor: Arc<Processor<FakeSender, FakeSender, FixedMint>> =
        Arc::new(Processor::with_mint(
            config.clone(),
            bus.sender(EGRESS),
            Some(bus.sender(STORE)),
            FixedMint,
        ));

    let listener = tokio::net::TcpListener::bind(config.listen).await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let shutdown = Shutdown::new();
    let watcher = shutdown.watcher();
    let task =
        tokio::spawn(async move { serve_within(address, processor, None, watcher, limits).await });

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

/// Send raw bytes and read the whole response.
async fn raw(address: std::net::SocketAddr, request: &[u8]) -> Answer {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    stream.flush().await.unwrap();

    let mut buffer = Vec::new();
    // The server closes or stalls after the response; a short read timeout
    // ends the read without waiting for keep-alive to expire.
    loop {
        let mut chunk = [0_u8; 4096];
        // A closed peer, a read error and a quiet socket all end the
        // response the same way, so they share an arm.
        match tokio::time::timeout(Duration::from_millis(400), stream.read(&mut chunk)).await {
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

/// A well-formed POST of `body`.
async fn post(address: std::net::SocketAddr, body: &str) -> Answer {
    let request = format!(
        "POST /soap HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/xml\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    raw(address, request.as_bytes()).await
}

#[tokio::test]
async fn the_real_lims_request_is_accepted_and_forwarded() {
    // spec/08-hl7-soap-server.md §8.5 — the whole path, over real HTTP,
    // with the actual sample.
    let server = start(&[]).await;

    let answer = post(server.address, LIMS).await;

    assert_eq!(answer.status, 200, "{}\n{}", answer.headers, answer.body);
    assert!(
        answer.body.contains("<Status>Success</Status>"),
        "{}",
        answer.body
    );
    assert!(
        answer.body.contains("6778031837018553261z82215"),
        "the control id comes back: {}",
        answer.body
    );

    // §1.1.
    assert!(
        answer
            .headers
            .to_lowercase()
            .contains("content-type: text/xml; charset=utf-8"),
        "{}",
        answer.headers
    );

    // The ER7 reached the queue.
    let sent = server.bus.all_sent(EGRESS);
    assert_eq!(sent.len(), 1);
    let er7 = String::from_utf8_lossy(&sent[0].body);
    assert!(er7.starts_with("MSH|^~\\&"), "{er7}");
    assert!(er7.contains("ADT^A28"), "{er7}");
    assert_eq!(
        sent[0].message_id.as_deref(),
        Some("6778031837018553261z82215")
    );

    // §3 step 12 — RawPayload is the whole SOAP request, not the ER7.
    let stored = server.bus.all_sent(STORE);
    assert_eq!(stored.len(), 1);
    let event =
        ihb_bus::store::StoreEvent::from_json(std::str::from_utf8(&stored[0].body).unwrap())
            .unwrap();
    assert!(
        event.raw_payload.contains("SOAP-ENV:Envelope"),
        "the whole request"
    );
    assert!(
        event
            .xml_payload
            .as_deref()
            .unwrap()
            .starts_with("<ns0:ADT_A05"),
        "and the payload element on its own"
    );

    server.stop().await;
}

#[tokio::test]
async fn every_admission_check_of_section_two() {
    // spec/08-hl7-soap-server.md §2 and §8.1 — one table, so a change to
    // one row cannot be made without seeing the others.
    let server = start(&[("MAX_REQUEST_SIZE_BYTES", "2048")]).await;
    let a = server.address;

    // No Content-Length.
    let answer = raw(
        a,
        b"POST /soap HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(
        answer.status, 411,
        "headers={:?} body={:?}",
        answer.headers, answer.body
    );
    assert!(
        answer.body.contains("Content-Length header is required."),
        "{}",
        answer.body
    );

    // Unparseable Content-Length. §2 asks for 400 with a fault envelope;
    // hyper rejects it as a protocol violation before the handler runs and
    // answers 400 with an empty body. The status — which is what a client
    // acts on — is right; the body is not. See `spec/08` §2.2 and
    // `plan.md` §9.10.
    let answer = raw(
        a,
        b"POST /soap HTTP/1.1\r\nHost: localhost\r\nContent-Length: banana\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 400, "{}", answer.headers);

    // Zero Content-Length.
    let answer = raw(
        a,
        b"POST /soap HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 400);
    assert!(
        answer.body.contains("SOAP request body is empty."),
        "{}",
        answer.body
    );

    // Over the limit — refused on the declared length, before reading.
    let answer = raw(
        a,
        b"POST /soap HTTP/1.1\r\nHost: localhost\r\nContent-Length: 99999\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 413);
    assert!(
        answer
            .body
            .contains("exceeds configured limit of 2048 bytes. Received: 99999 bytes."),
        "{}",
        answer.body
    );

    // Not UTF-8.
    let mut request =
        b"POST /soap HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\n"
            .to_vec();
    request.extend_from_slice(&[0xFF, 0xFE, 0xFD, 0xFC]);
    let answer = raw(a, &request).await;
    assert_eq!(answer.status, 400);
    assert!(
        answer.body.contains("must be UTF-8 encoded."),
        "{}",
        answer.body
    );

    server.stop().await;
}

#[tokio::test]
async fn the_endpoint_table_of_section_one() {
    // spec/08-hl7-soap-server.md §1.
    let server = start(&[]).await;
    let a = server.address;

    // GET without ?wsdl → 405.
    let answer = raw(
        a,
        b"GET /soap HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 405);
    assert!(
        answer.body.contains("SOAP endpoint accepts POST only."),
        "{}",
        answer.body
    );

    // POST to another path → 404.
    let answer = raw(
        a,
        b"POST /other HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(answer.status, 404);
    assert!(
        answer.body.contains("Unknown SOAP endpoint path."),
        "{}",
        answer.body
    );

    server.stop().await;
}

#[tokio::test]
async fn the_wsdl_is_served_in_both_request_target_forms() {
    // spec/08-hl7-soap-server.md §1.2 and §8.6. Azure Container Apps
    // ingress forwards absolute-form targets, and splitting on '?' to find
    // the path would take `https://host/soap` as the path and answer 404 to
    // every WSDL request in production while passing every local test.
    let server = start(&[]).await;
    let a = server.address;

    let origin = raw(
        a,
        b"GET /soap?wsdl HTTP/1.1\r\nHost: lims.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(origin.status, 200, "origin-form: {}", origin.headers);
    // §6.4. A generated client must send v2.xml directly in the body.
    // The old WSDL described a SendHL7Message wrapper the POST rejects.
    assert!(hl7_2_soap::xml::parse_single(&origin.body).is_ok());
    for required in [
        r#"targetNamespace="urn:inthub:hl7-soap-server""#,
        r#"xmlns:hl7="urn:hl7-org:v2xml""#,
        r#"targetNamespace="urn:hl7-org:v2xml""#,
        r#"<xsd:element name="ADT_A05" type="xsd:anyType"/>"#,
        r#"<xsd:element name="ADT_A39" type="xsd:anyType"/>"#,
        r#"<part name="payload" element="hl7:ADT_A05"/>"#,
        r#"<part name="payload" element="hl7:ADT_A39"/>"#,
        r#"<operation name="SubmitADT_A05">"#,
        r#"<operation name="SubmitADT_A39">"#,
        r#"<part name="ack" element="tns:AckResponse"/>"#,
    ] {
        assert!(origin.body.contains(required), "missing {required}");
    }
    assert!(!origin.body.contains("xsd:include"));
    assert!(!origin.body.contains("SendHL7Message"));

    let absolute = raw(
        a,
        b"GET http://lims.example/soap?wsdl HTTP/1.1\r\nHost: lims.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(absolute.status, 200, "absolute-form: {}", absolute.headers);
    assert_eq!(absolute.body, origin.body);

    server.stop().await;
}

#[tokio::test]
async fn the_wsdl_address_follows_x_forwarded_proto() {
    // spec/08-hl7-soap-server.md §6.2 — behind an ingress the connection
    // into this process is plaintext even when the client used HTTPS, so
    // without this the WSDL advertises an address nothing can reach.
    let server = start(&[]).await;

    let answer = raw(
        server.address,
        b"GET /soap?wsdl HTTP/1.1\r\nHost: lims.example\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n",
    )
    .await;

    assert_eq!(answer.status, 200);
    assert!(
        answer.body.contains("https://lims.example/soap"),
        "the advertised address should be the client's, not the socket's: {}",
        answer.body
    );

    server.stop().await;
}

#[tokio::test]
async fn an_xml_bomb_is_refused_without_expanding() {
    // spec/08-hl7-soap-server.md §3.5 and §8.7. The billion-laughs attack:
    // ten nested entities, each referencing the previous ten times. A
    // parser that expands them allocates gigabytes from a request of a few
    // hundred bytes.
    let server = start(&[]).await;

    let bomb = concat!(
        r#"<?xml version="1.0"?><!DOCTYPE lolz ["#,
        r#"<!ENTITY lol "lol">"#,
        r#"<!ENTITY lol1 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">"#,
        r#"<!ENTITY lol2 "&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;&lol1;">"#,
        r#"<!ENTITY lol3 "&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;&lol2;">"#,
        r#"<!ENTITY lol4 "&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;&lol3;">"#,
        r#"<!ENTITY lol5 "&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;&lol4;">"#,
        r#"<!ENTITY lol6 "&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;&lol5;">"#,
        r#"<!ENTITY lol7 "&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;&lol6;">"#,
        r#"<!ENTITY lol8 "&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;&lol7;">"#,
        r#"<!ENTITY lol9 "&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;&lol8;">"#,
        r#"]><Envelope><Body><ADT_A05>&lol9;</ADT_A05></Body></Envelope>"#,
    );

    let started = std::time::Instant::now();
    let answer = post(server.address, bomb).await;
    let elapsed = started.elapsed();

    assert!(
        answer.status >= 400,
        "the bomb must be refused, not processed: {}",
        answer.status
    );
    // The real assertion. A parser that expanded this would take far longer
    // than a second and allocate gigabytes; one that does not is fast.
    assert!(
        elapsed < Duration::from_secs(5),
        "expansion appears to have happened: {elapsed:?}"
    );
    assert!(
        server.bus.all_sent(EGRESS).is_empty(),
        "and nothing forwarded"
    );

    server.stop().await;
}

#[tokio::test]
async fn an_external_entity_is_not_resolved() {
    // spec/08-hl7-soap-server.md §3.5 and §8.7 — XXE. If the parser
    // resolved this, the response would carry the contents of a file from
    // the container, which is how a SOAP endpoint becomes a file server.
    let server = start(&[]).await;

    let xxe = concat!(
        r#"<?xml version="1.0"?>"#,
        r#"<!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>"#,
        r#"<Envelope><Body><ADT_A05>&xxe;</ADT_A05></Body></Envelope>"#,
    );

    let answer = post(server.address, xxe).await;

    assert!(answer.status >= 400, "refused: {}", answer.status);
    assert!(
        !answer.body.contains("root:"),
        "no file content may appear in the response: {}",
        answer.body
    );
    assert_eq!(server.bus.all_sent(EGRESS), [] as [ihb_bus::Incoming; 0]);

    server.stop().await;
}

#[tokio::test]
async fn every_fault_of_section_three_one() {
    // spec/08-hl7-soap-server.md §3.1 and §8.1 — status and fault string,
    // for each row that can be reached from outside.
    let server = start(&[]).await;
    let a = server.address;

    let cases: [(&str, u16, &str); 6] = [
        ("not xml at all", 400, "Malformed SOAP XML request."),
        ("<NotAnEnvelope/>", 400, "SOAP Envelope element is missing."),
        (
            "<Envelope><Header/></Envelope>",
            400,
            "SOAP Body element is missing.",
        ),
        (
            "<Envelope><Body/></Envelope>",
            400,
            "SOAP Body must contain exactly one business payload element.",
        ),
        (
            "<Envelope><Body><SendHL7Message><ADT_A05/></SendHL7Message></Body></Envelope>",
            400,
            "Unsupported HL7 message structure &apos;SendHL7Message&apos;. \
             Allowed values: ADT_A05, ADT_A39",
        ),
        (
            "<Envelope><Body><ORU_R01><MSH/></ORU_R01></Body></Envelope>",
            400,
            // §5.3 — the fault string is XML-escaped, so the quotes are
            // `&apos;` on the wire. Asserting the escaped form is asserting
            // what the sender actually receives.
            "Unsupported HL7 message structure &apos;ORU_R01&apos;. \
             Allowed values: ADT_A05, ADT_A39",
        ),
    ];

    for (body, status, fault) in cases {
        let answer = post(a, body).await;
        assert_eq!(answer.status, status, "for {body}: {}", answer.body);
        assert!(answer.body.contains(fault), "for {body}: {}", answer.body);
    }

    server.stop().await;
}

#[tokio::test]
async fn the_declared_schema_must_match_the_message_inside_it() {
    // spec/08 §3 steps 4–7, spec/06 §2. Both schemas exist in PHW.
    let server = start(&[]).await;
    let wrong_root = LIMS.replace("ns0:ADT_A05", "ns0:ADT_A39");
    assert_ne!(wrong_root, LIMS);
    let answer = post(server.address, &wrong_root).await;
    assert_eq!(answer.status, 400);
    assert!(answer.body.contains("Client.Validation"));
    assert!(answer.body.contains("Payload schema validation failed:"));
    assert!(answer.body.contains("MSH-9"));
    assert_eq!(server.bus.all_sent(STORE).len(), 0);
    assert_eq!(server.bus.all_sent(EGRESS).len(), 0);
    server.stop().await;
}

#[tokio::test]
async fn an_unauthorised_assigning_authority_is_forbidden() {
    // spec/08-hl7-soap-server.md §3.1 — a 403, not a 400. The message is
    // well formed; the sender is not permitted.
    let server = start(&[("ALLOWED_ASSIGNING_AUTHORITIES", "999")]).await;

    let answer = post(server.address, LIMS).await;

    assert_eq!(answer.status, 403, "{}", answer.body);
    assert!(
        answer
            .body
            .contains("Assigning authority &apos;328&apos; is not authorised. Allowed values: 999"),
        "{}",
        answer.body
    );
    assert_eq!(server.bus.all_sent(EGRESS), [] as [ihb_bus::Incoming; 0]);

    server.stop().await;
}

#[tokio::test]
async fn a_payload_naming_no_authority_is_refused() {
    // spec/08-hl7-soap-server.md §4.1 — a message that names none of the
    // three cannot be attributed to a system.
    let server = start(&[]).await;

    let anonymous = concat!(
        r#"<Envelope><Body><ADT_A05 xmlns="urn:hl7-org:v2xml">"#,
        r#"<MSH><MSH.1>|</MSH.1><MSH.9><MSG.1>ADT</MSG.1><MSG.2>A28</MSG.2></MSH.9>"#,
        r#"<MSH.10>M1</MSH.10></MSH></ADT_A05></Body></Envelope>"#,
    );

    let answer = post(server.address, anonymous).await;

    assert_eq!(answer.status, 400, "{}", answer.body);
    assert!(
        answer
            .body
            .contains("Unable to determine assigning authority from payload."),
        "{}",
        answer.body
    );

    server.stop().await;
}

#[tokio::test]
async fn the_same_envelope_is_read_in_every_prefix_spelling() {
    // spec/08-hl7-soap-server.md §3.2 and §8.2. Four sending stacks, four
    // spellings, one meaning.
    for prefix in ["soapenv:", "soap:", "SOAP-ENV:", ""] {
        let server = start(&[]).await;

        let request = LIMS
            .replace("SOAP-ENV:", prefix)
            .replace("xmlns:=", "xmlns:SOAP-ENV=");

        let answer = post(server.address, &request).await;

        assert_eq!(
            answer.status, 200,
            "prefix {prefix:?} should be accepted: {}",
            answer.body
        );
        assert_eq!(server.bus.all_sent(EGRESS).len(), 1, "prefix {prefix:?}");

        server.stop().await;
    }
}

#[tokio::test]
async fn a_control_id_with_xml_metacharacters_is_escaped() {
    // spec/08-hl7-soap-server.md §5.3 and §8.4. An unescaped control id
    // would let a sender inject elements into the response envelope.
    let dangerous = r#"<&"'>"#;
    let escaped = hl7_2_soap::response::success_in(dangerous, "urn:inthub:hl7-soap-server");

    // All five characters §5.3 names, each in its escaped form.
    let element = escaped
        .split("<MessageControlId>")
        .nth(1)
        .and_then(|rest| rest.split("</MessageControlId>").next())
        .expect("the response carries a control id");

    assert_eq!(
        element, "&lt;&amp;&quot;&apos;&gt;",
        "every metacharacter is escaped, so nothing a sender supplies can \
         become markup in the response"
    );

    // And the raw forms are nowhere in the element.
    for raw in ['<', '>', '&', '"', '\''] {
        assert!(
            !element.contains(raw) || raw == '&',
            "{raw} appears unescaped: {element}"
        );
    }
}

#[tokio::test]
async fn keep_alive_connection_drains_promptly_on_shutdown() {
    let server = start(&[]).await;
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    let req = format!(
        "POST /soap HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/xml; charset=utf-8\r\n\
         SOAPAction: \"urn:inthub:hl7-soap-server\"\r\nContent-Length: {}\r\n\
         Connection: keep-alive\r\n\r\n{LIMS}",
        LIMS.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut buf = [0_u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let reply = String::from_utf8_lossy(&buf[..n]);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");

    // Hold `stream` open; shutdown must trigger graceful HTTP/1.1 close.
    server.shutdown.stop();
    tokio::time::timeout(Duration::from_secs(5), server.task)
        .await
        .expect("SOAP server must drain open keep-alive connections on shutdown")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn completed_connections_are_reaped_while_accepting() {
    let server = start(&[]).await;
    for _ in 0..15 {
        let answer = post(server.address, LIMS).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
    }
    assert_eq!(server.bus.all_sent(EGRESS).len(), 15);
    server.stop().await;
}

#[tokio::test]
async fn only_the_body_payload_is_stored_and_forwarded() {
    // `spec/08-hl7-soap-server.md` §3.6 — a header entry with the payload's
    // name comes first in the document and has been checked by nobody.
    let server = start(&[]).await;
    let start_of_payload = LIMS.find("<ns0:ADT_A05").unwrap();
    let end_of_payload = LIMS.find("</ns0:ADT_A05>").unwrap() + "</ns0:ADT_A05>".len();
    let payload = &LIMS[start_of_payload..end_of_payload];
    let decoy = payload.replace("6778031837018553261z82215", "DECOY");
    assert_ne!(decoy, payload);
    let request = format!(
        "<S:Envelope xmlns:S=\"http://schemas.xmlsoap.org/soap/envelope/\">\
         <S:Header>{decoy}</S:Header><S:Body>{payload}</S:Body></S:Envelope>"
    );

    let answer = post(server.address, &request).await;

    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(
        answer.body.contains("6778031837018553261z82215"),
        "{}",
        answer.body
    );
    let sent = server.bus.all_sent(EGRESS);
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].text().unwrap().contains("DECOY"));
    let stored = server.bus.all_sent(STORE);
    let event = stored[0].text().unwrap();
    let (_, xml_payload) = event.split_once("\"XmlPayload\"").expect("it is stored");
    assert!(xml_payload.contains("6778031837018553261z82215"));
    assert!(!xml_payload.contains("DECOY"), "{xml_payload}");

    server.stop().await;
}

#[tokio::test]
async fn soap_forwards_the_exact_escape_and_deletion_scope() {
    // spec/08 §5.5 and spec/06 §5.2, §5.10.7. The receiver must see a
    // deletion of FN.1 and the encoded separator in XPN.2 on the wire.
    let server = start(&[]).await;
    let (before, rest) = LIMS.split_once("<ns0:PID.5>").unwrap();
    let (_, after) = rest.split_once("</ns0:PID.5>").unwrap();
    let name = concat!(
        r#"<ns0:XPN.1><ns0:FN.1>""</ns0:FN.1></ns0:XPN.1>"#,
        r"<ns0:XPN.2>a\F\b</ns0:XPN.2>",
    );
    let request = format!("{before}<ns0:PID.5>{name}</ns0:PID.5>{after}");
    let answer = post(server.address, &request).await;
    assert_eq!(answer.status, 200);
    let sent = server.bus.all_sent(EGRESS);
    assert_eq!(sent.len(), 1);
    let er7 = sent[0].text().unwrap();
    let name = er7
        .split('\r')
        .find(|segment| segment.starts_with("PID|"))
        .and_then(|pid| pid.split('|').nth(5));
    assert_eq!(name, Some(r#"""&^a\F\b"#));
    server.stop().await;
}

#[tokio::test]
async fn an_empty_second_header_is_refused_before_storage_or_delivery() {
    // spec/06 §5.10.6 and spec/08 §3.1, §5.5. Removing blank field
    // padding used to hide a second MSH and acknowledge the altered payload.
    let server = start(&[]).await;
    let request = LIMS.replacen("</ns0:MSH>", "</ns0:MSH><ns0:MSH/>", 1);
    assert_ne!(request, LIMS);
    let answer = post(server.address, &request).await;
    assert_eq!(answer.status, 400);
    assert!(
        answer
            .body
            .contains("Unable to convert XML payload to ER7 format.")
    );
    assert_eq!(server.bus.all_sent(STORE).len(), 0);
    assert_eq!(server.bus.all_sent(EGRESS).len(), 0);
    server.stop().await;
}

#[tokio::test]
async fn an_unrepresentable_escape_is_never_dropped_and_acknowledged() {
    // spec/08 §5.5 and spec/06 §5.10.4. The empty-looking element carries
    // data. Dropping it used to leave a valid, altered LIMS message.
    let server = start(&[]).await;
    let request = LIMS.replacen("</ns0:PID.8>", r#"<ns0:escape V=".br"/></ns0:PID.8>"#, 1);
    assert_ne!(request, LIMS);
    let answer = post(server.address, &request).await;
    assert_eq!(answer.status, 400);
    assert!(
        answer
            .body
            .contains("Unable to convert XML payload to ER7 format.")
    );
    assert_eq!(server.bus.all_sent(STORE).len(), 0);
    assert_eq!(server.bus.all_sent(EGRESS).len(), 0);
    server.stop().await;
}

#[tokio::test]
async fn content_after_the_envelope_is_refused() {
    // `spec/08-hl7-soap-server.md` §3.7 — the second message would be lost
    // while the sender was told it had been taken.
    let server = start(&[]).await;
    let second = LIMS
        .find("<SOAP-ENV:Envelope")
        .map(|at| &LIMS[at..])
        .unwrap();

    for trailing in [second, "text", "<x/>"] {
        let answer = post(server.address, &format!("{LIMS}{trailing}")).await;
        assert_eq!(answer.status, 400);
        assert!(
            answer.body.contains("Malformed SOAP XML request."),
            "{}",
            answer.body
        );
    }
    assert_eq!(server.bus.all_sent(EGRESS), [] as [ihb_bus::Incoming; 0]);

    // A comment and white space are not content.
    let answer = post(server.address, &format!("{LIMS}<!-- end -->\n")).await;
    assert_eq!(answer.status, 200, "{}", answer.body);

    server.stop().await;
}

#[tokio::test]
async fn the_forwarded_message_carries_what_subscriptions_filter_on() {
    // `spec/08-hl7-soap-server.md` §3.8 — a rule compares `SourceSystem` with
    // `=`, so the rest of a composite MSH-3 must not be in it.
    let server = start(&[]).await;
    let composite = LIMS.replacen(
        "<ns0:HD.1>328</ns0:HD.1>",
        "<ns0:HD.1>328</ns0:HD.1><ns0:HD.2>1.2.3.4</ns0:HD.2>",
        1,
    );
    assert_ne!(composite, LIMS);

    for request in [LIMS, composite.as_str()] {
        let answer = post(server.address, request).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
    }

    let sent = server.bus.all_sent(EGRESS);
    assert_eq!(sent.len(), 2);
    for message in &sent {
        assert_eq!(message.properties["MessageType"], "A28");
        assert_eq!(message.properties["SourceSystem"], "328");
    }
    // The store's event has its own fields and no property bag.
    assert!(server.bus.all_sent(STORE)[0].properties.is_empty());

    server.stop().await;
}

#[tokio::test]
async fn a_body_cut_short_is_not_reported_as_too_large() {
    // `spec/08-hl7-soap-server.md` §2.3.
    let server = start(&[]).await;

    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream
        .write_all(b"POST /soap HTTP/1.1\r\nHost: h\r\nContent-Length: 500\r\n\r\n<cut")
        .await
        .unwrap();
    // The sender's half closes; it can still hear the answer.
    stream.shutdown().await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();

    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    assert!(
        answer.contains("SOAP request body could not be read."),
        "{answer}"
    );
    assert_eq!(server.bus.all_sent(EGRESS), [] as [ihb_bus::Incoming; 0]);

    server.stop().await;
}

/// Send `request`, then nothing, and read until the server closes.
async fn send_and_stall(address: std::net::SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer))
        .await
        .expect("the server closes the connection")
        // A reset is a close too; what was read before it is kept.
        .ok();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn a_request_that_stalls_is_cut_off() {
    // `spec/08-hl7-soap-server.md` §2.4.
    let brief = Duration::from_millis(200);
    let limits = Limits {
        header: brief,
        body: brief,
        ..Limits::default()
    };
    let server = start_within(&[], limits).await;

    let headers = send_and_stall(server.address, b"POST /soap HTTP/1.1\r\nHost: h").await;
    assert!(!headers.contains("200 OK"), "{headers}");

    let body = send_and_stall(
        server.address,
        b"POST /soap HTTP/1.1\r\nHost: h\r\nContent-Length: 500\r\n\r\n<cut",
    )
    .await;
    assert!(body.starts_with("HTTP/1.1 400"), "{body}");
    assert!(
        body.contains("SOAP request body could not be read."),
        "{body}"
    );

    server.stop().await;
}

#[tokio::test]
async fn a_stalled_request_does_not_hold_shutdown_open() {
    // `spec/08-hl7-soap-server.md` §2.4.
    let limits = Limits {
        drain: Duration::from_millis(200),
        ..Limits::default()
    };
    let server = start_within(&[], limits).await;

    let mut stream = TcpStream::connect(server.address).await.unwrap();
    // The interim answer proves the handler is waiting for the body.
    stream
        .write_all(
            b"POST /soap HTTP/1.1\r\nHost: h\r\nContent-Length: 500\r\n\
              Expect: 100-continue\r\n\r\n",
        )
        .await
        .unwrap();
    let mut interim = [0_u8; 12];
    stream.read_exact(&mut interim).await.unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100");

    tokio::time::timeout(Duration::from_secs(10), server.stop())
        .await
        .expect("the drain gave up on it");
}

#[tokio::test]
async fn a_refused_pid_authority_never_reaches_a_fault_or_event() {
    // spec/08 §3.1, §3.3, §4 and §5.4, spec/index §0.8.
    // The server and its connection tasks run on this test's one thread.
    use tracing_subscriber::fmt::MakeWriter;
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
    impl<'a> MakeWriter<'a> for Capture {
        type Writer = <std::sync::Mutex<Vec<u8>> as MakeWriter<'a>>::Writer;
        fn make_writer(&'a self) -> Self::Writer {
            self.0.make_writer()
        }
    }
    let output = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Capture(writer))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let server = start(&[]).await;
    let request = concat!(
        "<Envelope><Body><ADT_A05><PID><PID.3><CX.4>",
        "<HD.1>PID_SENTINEL</HD.1>",
        "</CX.4></PID.3></PID></ADT_A05></Body></Envelope>",
    );
    let answer = post(server.address, request).await;
    assert_eq!(answer.status, 403);
    assert!(answer.body.contains("Client.Authorization"));
    assert!(!answer.body.contains("PID_SENTINEL"));
    assert_eq!(server.bus.all_sent(EGRESS).len(), 0);
    assert_eq!(server.bus.all_sent(STORE).len(), 0);
    server.stop().await;
    let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    for expected in [
        "VALIDATION_FAILED",
        "MESSAGE_FAILED",
        "SOAP request rejected",
    ] {
        assert!(log.contains(expected), "missing {expected}");
    }
    assert!(!log.contains("PID_SENTINEL"));
}
