//! Every flow, through the **containers**, not through in-process services.
//!
//! Implements `tasks.md` P5.7's second half and `spec/18-deployment.md` §5.
//!
//! # What this proves that `phw_to_mpi.rs` cannot
//!
//! That test wires the same crates together inside one process. It proves
//! the services agree on queue names, sessions, properties and message
//! rendering — which is the part most likely to be wrong, and is why it
//! exists. What it cannot prove is anything about the *deployment*:
//!
//! 1. **That the image runs.** A binary that works under `cargo test` and
//!    an image that starts are different claims. P8.2 shipped a container
//!    whose `main` was `fn main() {}` — it built, it started, and it did
//!    nothing, while the task was marked done.
//! 2. **That the container's configuration is the one the service wants.**
//!    Every `.env` file in `local/` is exercised here and nowhere else. A
//!    queue name that is right in a test constant and wrong in an `.env`
//!    file is invisible to the in-process test.
//! 3. **That the services find each other by their network aliases**, over
//!    the broker the compose file starts, rather than over `127.0.0.1`.
//! 4. **That a profile is self-sufficient.** `--profile paris-to-mpi` must
//!    bring up everything that flow needs and nothing it does not.
//!
//! # The five flows
//!
//! Two shapes, deliberately both covered:
//!
//! ```text
//! phw, pims, chemo   MLLP → hl7-server → transformer → hl7-sender → mock
//! paris, mosaiq      MLLP → hl7-server →               hl7-sender → mock
//! ```
//!
//! and four HL7 releases and trigger types between them — 2.5 `ADT^A31`
//! (phw, mosaiq), 2.3.1 `ADT^A40`, 2.4 `ADT^A28`, 2.5.1 `ADT^A31`. A flow that only works
//! for the version its transformer was written against fails here.
//!
//! `lims-to-mpi` is covered separately, by
//! [`the_lims_soap_flow_reaches_its_topic`]. It differs twice over: its
//! ingress is SOAP over HTTP rather than MLLP, and the assertion is taken
//! **at the LIMS topic**, from a subscription nothing in that profile
//! consumes (`spec/01-architecture.md` §2.1.3), not at the mock receiver.
//!
//! # Running it
//!
//! ```sh
//! ./docker/build-all.sh                      # the images of §2
//! cargo test -p ihb-e2e --features compose --test in_compose -- --test-threads=1
//! ```
//!
//! Slow by nature: it starts twenty-odd containers and waits for them to
//! become healthy. Behind the `compose` feature so neither a normal
//! `cargo test` nor the `emulator` suite picks it up.

#![cfg(feature = "compose")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::large_futures)]

use std::process::Command;
use std::time::{Duration, Instant};

use ihb_bus::connection::Endpoint;
use ihb_bus::live::LiveBus;
use ihb_bus::message::Outcome;
use ihb_e2e::compose_file::{profiles, services};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The emulator, reached from the host rather than from the compose network.
const EMULATOR: &str = "Endpoint=sb://127.0.0.1;\
     SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=SAS_KEY_VALUE;\
     UseDevelopmentEmulator=true;";

/// Where every MLLP flow ends up: the topic mock receiver's verifier
/// subscription, and the session its `.env` publishes under
/// (`local/mpi-hl7-topic-mock-receiver.env`, `spec/11-mock-receivers.md` §5.6).
const TOPIC_MOCK_EGRESS: &str = "local-inthub-hl7-topic-mock-receiver";
const TOPIC_MOCK_SUBSCRIPTION: &str = "local-inthub-hl7-topic-mock-receiver-verifier";
const TOPIC_MOCK_SESSION: &str = "mock";

/// The compose file, relative to the workspace root.
const COMPOSE: &str = "local/docker-compose.yml";

/// How long a container may take to become healthy.
///
/// Generous: the Service Bus emulator waits on SQL before it opens, and
/// `spec/18-deployment.md` §5.4a's `restart: on-failure` can add a restart
/// cycle on top.
const HEALTHY_WITHIN: Duration = Duration::from_secs(240);

/// One flow: how to reach it, and what to send.
struct Flow {
    /// The compose profile that brings it up.
    profile: &'static str,
    /// The MLLP port published on the host.
    port: u16,
    /// The sample message.
    sample: &'static str,
    /// The control id in that sample, replaced per run so a queue left
    /// dirty by an earlier run cannot make this one pass
    /// (`spec/17-testing-and-quality.md` §9.2.1b).
    control_id: &'static str,
    /// Whether a transformer sits in the middle. Not used to weaken an
    /// assertion — recorded so a failure says which shape broke.
    transformed: bool,
}

/// The five MLLP flows.
///
/// `lims-to-mpi` is absent: SOAP over HTTP needs a different client, and a
/// test that quietly covered four flows while claiming five would be worse
/// than one that says so.
const FLOWS: &[Flow] = &[
    Flow {
        profile: "phw-to-mpi",
        port: 2575,
        sample: include_str!("../../../local/sample_messages/phw-to-mpi.sample.hl7"),
        control_id: "202505052323364444444444",
        transformed: true,
    },
    Flow {
        profile: "pims-to-mpi",
        port: 2579,
        sample: include_str!("../../../local/sample_messages/pims-to-mpi.sample.hl7"),
        control_id: "48209218",
        transformed: true,
    },
    Flow {
        profile: "chemo-to-mpi",
        port: 2578,
        sample: include_str!("../../../local/sample_messages/chemocare-to-mpi.sample.hl7"),
        control_id: "951317629075403",
        transformed: true,
    },
    Flow {
        profile: "paris-to-mpi",
        port: 2577,
        sample: include_str!("../../../local/sample_messages/paris-to-mpi.sample.hl7"),
        control_id: "185352920250619115040",
        transformed: false,
    },
    Flow {
        profile: "mosaiq-to-mpi",
        port: 2583,
        sample: include_str!("../../../local/sample_messages/mosaiq-to-mpi.sample.hl7"),
        control_id: "185352920250619115040",
        transformed: false,
    },
];

/// A marker unique to this run.
fn marker(label: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos() % 1_000_000_000)
        .expect("the clock is after the epoch");
    format!("E2E{label}{nanos}")
}

/// The workspace root, from this crate's manifest.
fn root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root resolves")
}

/// Run `podman-compose` with the given arguments (`spec/21-local-ci.md` §6.2).
fn compose(args: &[&str]) -> std::process::Output {
    let mut command = Command::new("podman-compose");
    command.current_dir(root()).arg("-f").arg(COMPOSE);
    command.args(args);
    command
        .output()
        .expect("podman-compose is installed and on PATH")
}

/// Connect to the broker, retrying until it will actually talk.
///
/// `wait_for_health` cannot cover this. The Service Bus emulator container
/// declares **no health check**, so it reports a bare `Up` the moment the
/// process starts — and its AMQP port accepts TCP roughly ten seconds
/// before it will complete a SASL exchange, because it waits on SQL first.
/// A readiness check that believed either signal returns too early, and
/// the test then fails with `Waiting for SASL header exchange` as though
/// the broker were broken.
///
/// The only probe that answers the real question is a real connection.
/// Same lesson as `spec/17-testing-and-quality.md` §9.2.1e, from the other
/// side: there, TCP-open was too weak to prove readiness; here it is too
/// weak again.
async fn connect_when_ready(endpoint: &Endpoint) -> LiveBus {
    let started = Instant::now();
    let mut last = String::new();
    while started.elapsed() < HEALTHY_WITHIN {
        match LiveBus::connect(endpoint).await {
            Ok(bus) => return bus,
            Err(error) => {
                last = error.to_string();
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
    panic!("the broker never became ready within {HEALTHY_WITHIN:?}; last error: {last}");
}

/// Bring up **one** profile, and wait for health.
///
/// One at a time, not all five at once. That was the first design and the
/// emulator refused it: `spec/14-buswatch.md` §6.1 records that the local
/// emulator has a hard connection quota, and five profiles is eleven
/// bus-connected containers plus BusWatch's fan-out. The broker then
/// closes new connections, and the host sees
/// `Connection must have been closed` — which is neither of the two
/// substrings §6.1 teaches the code to recognise, so nothing explains it.
///
/// Running one profile at a time also tests something the combined run
/// could not: that a profile is **self-sufficient**, which is what
/// `spec/18-deployment.md` §5.2 claims.
fn bring_up(profile: &str) {
    let output = compose(&["--profile", profile, "up", "-d"]);
    assert!(
        output.status.success(),
        "compose up failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for_health();
}

/// Every profile in `local/docker-compose.yml`, for tearing down.
///
/// `podman-compose down` **only stops services in the profiles it is
/// given**. A bare `down` leaves every profile-scoped container running,
/// silently: the command succeeds, prints a network-removal line, and the
/// containers stay up. That defeated the one-profile-at-a-time rule this
/// file depends on — each run simply added to the last, until the
/// emulator's connection quota (`spec/14-buswatch.md` §6.1) refused the
/// next connection.
///
/// So every profile is named, every time, and the names are read from the file:
/// `compose` accepts a profile that does not exist without complaint, and the
/// list once kept here had missed two that did.
fn all_profiles() -> Vec<String> {
    let text = std::fs::read_to_string(root().join(COMPOSE)).expect("the compose file is there");
    let all = profiles(&services(&text));
    assert!(!all.is_empty(), "no profile read from {COMPOSE}");
    all
}

/// Stop everything, so the next profile starts from nothing.
fn tear_down() {
    let every = all_profiles();
    let mut args = Vec::new();
    for profile in &every {
        args.push("--profile");
        args.push(profile);
    }
    args.extend_from_slice(&["down", "--remove-orphans"]);

    let output = compose(&args);
    assert!(
        output.status.success(),
        "compose down failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Believe the container list, not the exit code.
    let listed = Command::new("podman")
        .args(["ps", "--filter", "name=ihb-rs-", "--format", "{{.Names}}"])
        .output()
        .expect("podman ps runs");
    let left = String::from_utf8_lossy(&listed.stdout);
    let left: Vec<_> = left.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        left.is_empty(),
        "compose down reported success but left {} container(s) running: {left:?}",
        left.len()
    );
}

/// Wait until every container that declares a health check reports healthy.
///
/// Three consecutive clean readings, not one. The first version asked
/// `podman ps` once and returned as soon as nothing read `(starting)` —
/// which is true **before the application containers exist at all**. It
/// polled while only `sqledge` and `sb-emulator` were up, neither of which
/// declares a health check, saw no `(starting)`, and declared the stack
/// ready. The test then failed against a SOAP server that was still
/// restarting.
///
/// So: a reading is clean only if something reports `(healthy)` and
/// nothing reports `(starting)` or `(unhealthy)`, and it must stay clean.
fn wait_for_health() {
    /// Consecutive clean readings required.
    const SETTLED: usize = 3;

    let started = Instant::now();
    let mut clean = 0;

    loop {
        let output = Command::new("podman")
            .args([
                "ps",
                "--filter",
                "name=ihb-rs-",
                "--format",
                "{{.Names}}\t{{.Status}}",
            ])
            .output()
            .expect("podman ps runs");
        let last = String::from_utf8_lossy(&output.stdout);

        let unsettled = last
            .lines()
            .any(|line| line.contains("(starting)") || line.contains("(unhealthy)"));
        let any_healthy = last.lines().any(|line| line.contains("(healthy)"));

        if any_healthy && !unsettled {
            clean += 1;
            if clean >= SETTLED {
                return;
            }
        } else {
            clean = 0;
        }

        assert!(
            started.elapsed() <= HEALTHY_WITHIN,
            "containers did not become healthy within {HEALTHY_WITHIN:?}:\n{last}"
        );
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Send one MLLP frame and read the reply, or say why that failed.
async fn try_send_mllp(port: u16, message: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;

    let mut frame = vec![0x0b];
    frame.extend_from_slice(message.as_bytes());
    frame.extend_from_slice(&[0x1c, 0x0d]);
    stream.write_all(&frame).await?;

    let mut reply = vec![0_u8; 4096];
    let read = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut reply))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "no reply in 30 s"))??;

    Ok(String::from_utf8_lossy(&reply[..read])
        .trim_matches(|c| c == '\x0b' || c == '\x1c' || c == '\r')
        .to_string())
}

/// Send until the ingress accepts, for up to two minutes.
///
/// An `hl7-server` opens its listener, and so reports healthy, before its
/// egress sender has connected; on a cold emulator the entity answers
/// `NotFound`, the server exits, and `restart: on-failure` brings it back.
/// A frame that lands in that window is reset or closed unanswered. A real
/// sender retries a message that was never acknowledged
/// (`spec/07-hl7-server.md`), so this does too; it returns the last reply,
/// which the caller asserts on, if the ingress never accepts.
async fn send_mllp(port: u16, message: &str) -> String {
    let mut last = String::new();
    for _ in 0..60 {
        match try_send_mllp(port, message).await {
            Ok(reply) if reply.contains("MSA|AA") => return reply,
            Ok(reply) => last = reply,
            Err(error) => last = format!("(no reply: {error})"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    last
}

/// A sample with its control id replaced, and its line endings made ER7's.
fn prepared(flow: &Flow, marker: &str) -> String {
    flow.sample
        .trim_end()
        .replace("\r\n", "\n")
        .replace('\n', "\r")
        .replace(flow.control_id, marker)
}

/// Open a receiver on the topic mock's session.
///
/// The session may not exist until the first message lands, so ask
/// again for a while, as `phw_to_mpi` does for its sessions.
async fn open_sink(bus: &LiveBus) -> ihb_bus::live::LiveReceiver {
    for _ in 0..240 {
        if let Ok(receiver) = bus
            .subscription_receiver(
                TOPIC_MOCK_EGRESS,
                TOPIC_MOCK_SUBSCRIPTION,
                TOPIC_MOCK_SESSION,
            )
            .await
        {
            return receiver;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("the topic mock receiver's session became available");
}

/// Whether the message carrying `marker` was delivered to the topic mock.
async fn reached_the_mock(bus: &LiveBus, marker: &str) -> bool {
    // Drain the mock receiver's egress until this run's marker appears.
    // Everything received on the way is settled, so a queue left dirty
    // by an earlier run is cleaned up rather than getting in the way.
    let mut receiver = Some(open_sink(bus).await);

    // Twelve receives, not three. Each hop waits out its own receive
    // window on an idle queue (§5.1.2's sixty seconds), and there are
    // three hops: measured end to end at roughly **four minutes** on a
    // cold emulator. An earlier version of this test allowed a third
    // of that and reported a working flow as broken.
    let mut arrived = false;
    for _ in 0..12 {
        // No `tokio::time::timeout` around this receive: cancelling one
        // loses messages the broker has already handed over
        // (`spec/03-message-bus.md` §5.5).
        //
        // A session receiver here has no lock renewer, and this wait
        // outlives a lock. A lost session is reopened, not retried, as
        // the services do (`spec/03-message-bus.md` §5.1.5).
        let live = receiver.take().expect("a receiver is open");
        let batch = match live.receive(50).await {
            Ok(batch) => batch,
            Err(error) if error.is_session_lost() => {
                // The dead receiver goes first: while it lives it still
                // holds the session, and the broker refuses a second
                // receiver on it (§8.1.3).
                drop(live);
                receiver = Some(open_sink(bus).await);
                continue;
            }
            Err(error) => panic!("receiving works: {error}"),
        };
        receiver = Some(live);
        for message in &batch {
            if String::from_utf8_lossy(&message.body).contains(marker) {
                arrived = true;
            }
            receiver
                .as_ref()
                .expect("a receiver is open")
                .settle(message, Outcome::Accepted)
                .await
                .expect("settling works");
        }
        if arrived {
            break;
        }
    }
    arrived
}

#[tokio::test(flavor = "multi_thread")]
async fn every_mllp_flow_carries_its_sample_through_the_containers() {
    let endpoint = Endpoint::from_config(Some(EMULATOR), None).expect("the endpoint parses");
    let mut carried = Vec::new();

    for flow in FLOWS {
        tear_down();
        bring_up(flow.profile);

        let bus = connect_when_ready(&endpoint).await;
        let marker = marker(flow.profile.split('-').next().unwrap_or("x"));

        let reply = send_mllp(flow.port, &prepared(flow, &marker)).await;
        assert!(
            reply.contains("MSA|AA"),
            "{}: the ingress did not accept the sample. Reply was:\n{reply}",
            flow.profile
        );
        assert!(
            reply.contains(&marker),
            "{}: the ACK does not carry the control id that was sent",
            flow.profile
        );

        let arrived = reached_the_mock(&bus, &marker).await;
        assert!(
            arrived,
            "{} ({}) did not deliver marker {marker} to the mock receiver",
            flow.profile,
            if flow.transformed {
                "with a transformer"
            } else {
                "straight to the sender"
            }
        );

        carried.push(flow.profile);
        let _ = bus.close().await;
    }

    tear_down();
    assert_eq!(carried.len(), FLOWS.len(), "every flow ran: {carried:?}");
}

/// The LIMS flow, which is shaped differently from the other five.
///
/// `spec/01-architecture.md` §2.1.3: LIMS → MPI runs
///
/// ```text
/// SOAP/HTTP → rest-server (generic, soap) → topic local-inthub-lims-hl7-input
///                                 ├─ …-lims-mpi-sender-sub   → lims-mpi-hl7-sender
///                                 ├─ …-lims-trrr-sender-sub  → lims-trrr-hl7-sender (A31/A40, 328)
///                                 └─ …-lims-wrrs-sender-sub  → wrrs-idupd-dbsender  (A31/A40, 328)
/// ```
///
/// The assertion is taken at the **topic**, from the `-trrr-sender-sub`
/// subscription. The `lims-to-mpi` profile runs `lims-mpi-hl7-sender`, which
/// owns `-ingress-sub` and would race this test for its messages; nothing in
/// that profile reads `-trrr-sub`, so a copy of every message waits there.
/// The session receiver is a *subscription* receiver, as the session-enabled
/// subscriptions of `local/ServiceBusEmulatorConfig.json` require.
#[tokio::test(flavor = "multi_thread")]
async fn the_lims_soap_flow_reaches_its_topic() {
    /// The SOAP ingress, published by `local/docker-compose.yml`.
    const SOAP_PORT: u16 = 8082;
    /// `ENDPOINT_PATH` in `local/rest-server-lims.env`.
    const SOAP_PATH: &str = "/soap";
    /// Where the SOAP server writes (`EGRESS_TOPIC_NAME`).
    const LIMS_INGRESS: &str = "local-inthub-lims-hl7-input";
    /// A subscription no container of the `lims-to-mpi` profile consumes.
    const LIMS_SUBSCRIPTION: &str = "local-inthub-lims-trrr-sender-sub";
    /// `EGRESS_SESSION_ID`.
    const LIMS_SESSION: &str = "lims-soapserver";
    tear_down();
    bring_up("lims-to-mpi");

    let endpoint = Endpoint::from_config(Some(EMULATOR), None).expect("the endpoint parses");
    let bus = connect_when_ready(&endpoint).await;

    let marker = marker("lims");
    let envelope = lims_a31(&marker, &marker);

    let response = post_soap(SOAP_PORT, SOAP_PATH, &envelope).await;
    assert!(
        response.contains("MSA") || response.contains("Envelope"),
        "the SOAP ingress did not answer with an envelope:\n{response}"
    );
    assert!(
        !response.contains("Fault"),
        "the SOAP ingress returned a fault:\n{response}"
    );

    // The session may not exist until the first message has been copied to
    // the subscription, so ask again for a while, as the MLLP flows do.
    let mut accepted = None;
    for _ in 0..60 {
        if let Ok(receiver) = bus
            .subscription_receiver(LIMS_INGRESS, LIMS_SUBSCRIPTION, LIMS_SESSION)
            .await
        {
            accepted = Some(receiver);
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let receiver = accepted.expect("the LIMS topic's subscription session became available");

    let mut arrived = false;
    for _ in 0..8 {
        let batch = receiver.receive(50).await.expect("receiving works");
        for message in &batch {
            if String::from_utf8_lossy(&message.body).contains(&marker) {
                assert_eq!(
                    message.properties.get("SourceSystem").map(String::as_str),
                    Some("328"),
                    "LIMS subscription message carried unexpected SourceSystem"
                );
                assert_eq!(
                    message.properties.get("MessageType").map(String::as_str),
                    Some("A31"),
                    "LIMS subscription message carried unexpected MessageType"
                );
                arrived = true;
            }
            receiver
                .settle(message, Outcome::Accepted)
                .await
                .expect("settling works");
        }
        if arrived {
            break;
        }
    }

    assert!(
        arrived,
        "the SOAP ingress accepted the message but {marker} never reached {LIMS_INGRESS}/{LIMS_SUBSCRIPTION}"
    );

    // And at the far end. The topic alone did not show that the profile had
    // no receiver for its sender (`spec/18-deployment.md` §5.2.5).
    assert!(
        reached_the_mock(&bus, &marker).await,
        "{marker} reached the topic but lims-mpi-hl7-sender did not deliver it"
    );

    let _ = receiver.close().await;
    let _ = bus.close().await;
    tear_down();
}

/// The WPAS → PROMS flow, through the containers to the Promptly mock.
///
/// `wpas-rest-server` → topic → `proms-fhir-transformer` → queue →
/// `fhir-sender` (the `rest-sender` image) → `promptly-mock-receiver`, which
/// forwards what it accepted to a queue (`spec/11-mock-receivers.md` §3.10.1). The assertion is
/// taken **there**, so it proves the Bundle was delivered through the whole
/// `$process-message` exchange (the sender completes a message only after the
/// poll ends in a non-error outcome), not merely that something was queued.
///
/// What this reaches that nothing else does: the PROMs transformer on a
/// **topic** ingress, `fhir-sender`'s session receiver against the emulator,
/// and the `%24process-message` URL surviving Compose.
#[tokio::test(flavor = "multi_thread")]
async fn the_wpas_flow_reaches_the_promptly_mock() {
    /// `local/docker-compose.yml`: `wpas-rest-server`'s published port.
    const WPAS_PORT: u16 = 8084;
    /// `ENDPOINT_PATH` in `local/wpas-rest-server.env`.
    const WPAS_PATH: &str = "/ingest";
    /// `EGRESS_QUEUE_NAME` in `local/promptly-mock-receiver.env`.
    const MOCK_QUEUE: &str = "local-inthub-promptly-mock-receiver";
    /// `EGRESS_SESSION_ID` in `local/promptly-mock-receiver.env`.
    const MOCK_SESSION: &str = "wpas-to-proms";
    /// The patient reference in the sample, replaced per run.
    const SAMPLE_CRN: &str = "PROMSTEST1";

    tear_down();
    bring_up("wpas-to-proms");

    let endpoint = Endpoint::from_config(Some(EMULATOR), None).expect("the endpoint parses");
    let bus = connect_when_ready(&endpoint).await;

    let marker = marker("wpas");
    let body = include_str!("../../../local/sample_messages/wpas-to-proms.sample.xml")
        .replace(SAMPLE_CRN, &marker);

    let response = post_xml(WPAS_PORT, WPAS_PATH, &body).await;
    assert!(
        response.starts_with("HTTP/1.1 2"),
        "the WPAS ingress did not accept the message:\n{response}"
    );

    let text = arrival(&bus, MOCK_QUEUE, MOCK_SESSION, &marker)
        .await
        .unwrap_or_else(|| {
            panic!(
                "the WPAS ingress accepted the message but {marker} never reached the Promptly \
                 mock's queue {MOCK_QUEUE}"
            )
        });
    assert!(
        text.contains("\"resourceType\":\"Bundle\"")
            || text.contains("\"resourceType\": \"Bundle\""),
        "what reached the mock is not a FHIR Bundle:\n{text}"
    );

    let _ = bus.close().await;
    tear_down();
}

/// The first message on a mock's session queue that contains `marker`, waiting
/// for it to come through the containers.
///
/// Each hop waits out its own receive window on a cold queue, so this takes
/// minutes (CLAUDE.md), not seconds. The queue has sessions
/// (`spec/01-architecture.md` §4.1 allows two that have not), and the session may
/// not exist until the first message does.
async fn arrival(bus: &LiveBus, queue: &str, session: &str, marker: &str) -> Option<String> {
    let mut opened = None;
    for _ in 0..120 {
        if let Ok(receiver) = bus.session_receiver(queue, session).await {
            opened = Some(receiver);
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let receiver = opened.expect("the mock's queue session became available");
    let mut arrived = None;
    for _ in 0..6 {
        let batch = receiver.receive(50).await.expect("receiving works");
        for message in &batch {
            let text = String::from_utf8_lossy(&message.body);
            if text.contains(marker) {
                arrived = Some(text.into_owned());
            }
            receiver
                .settle(message, Outcome::Accepted)
                .await
                .expect("settling works");
        }
        if arrived.is_some() {
            break;
        }
    }
    let _ = receiver.close().await;
    arrived
}

/// The WDS → CDR flow, through the containers to the CDR mock.
///
/// `wds-hl7-server` → topic → `wds-cdr-coreref-transformer`, which asks
/// `lookup-service` → topic → `wds-cdr-sender` (the `rest-sender` image) →
/// `cdr-mock-receiver`, which forwards what it stored to a queue
/// (`spec/11-mock-receivers.md` §3.11). The assertion is taken there, so the
/// message was unwrapped from the CDR's JSON envelope by something other than
/// the sender that wrapped it.
///
/// What this reaches that nothing else does: `rest-sender` on a topic
/// subscription, the `sys.SessionId` and `user.MessageType` filter of
/// `spec/18-deployment.md` §5.2.4, and the core reference transformer in a
/// container at all.
#[tokio::test(flavor = "multi_thread")]
async fn the_wds_flow_reaches_the_cdr_mock() {
    /// `local/docker-compose.yml`: `wds-hl7-server`'s published port.
    const WDS_PORT: u16 = 2582;
    /// `EGRESS_QUEUE_NAME` in `local/cdr-mock-receiver.env`.
    const MOCK_QUEUE: &str = "local-inthub-cdr-mock-receiver";
    /// `EGRESS_SESSION_ID` in `local/cdr-mock-receiver.env`.
    const MOCK_SESSION: &str = "wds-to-cdr";

    tear_down();
    bring_up("wds-to-cdr");

    let endpoint = Endpoint::from_config(Some(EMULATOR), None).expect("the endpoint parses");
    let bus = connect_when_ready(&endpoint).await;

    let marker = marker("wds");
    let message = format!(
        "MSH|^~\\&|129|129|100|100|20260101000000||ADT^A28^ADT_A05|{marker}|P|2.5|||NE|NE\r\
         EVN||20260101000000\r\
         PID|1||1000000001^^^NHS^NH||TEST^TEST^^^DOCTOR||20000101|1|||||||EN\r\
         PV1|1|N\r"
    );
    let ack = send_mllp(WDS_PORT, &message).await;
    assert!(ack.contains("MSA|AA|"), "the server refused it:\n{ack}");

    let text = arrival(&bus, MOCK_QUEUE, MOCK_SESSION, &marker)
        .await
        .unwrap_or_else(|| {
            panic!(
                "the WDS server accepted the message but {marker} never reached the CDR mock's \
                 queue {MOCK_QUEUE}"
            )
        });
    // Codes from local/lookup-seed/wds_to_cdr_codes.csv; the language is not one
    // of this flow's types (`spec/09-transformers.md` §8.7a).
    assert!(text.contains("|TEST^TEST^^^Dr|"), "the title:\n{text}");
    assert!(text.contains("|20000101|M|"), "the sex:\n{text}");
    assert!(text.contains("|EN"), "the language:\n{text}");
    assert!(text.contains("|129|129|370|370|"), "the address:\n{text}");

    let _ = bus.close().await;
    tear_down();
}

/// The LIMS sample as an `A31` carrying an NHS number.
///
/// The sample is an `A28`, which the topic's `A31`/`A40` subscriptions
/// deliberately drop (`spec/01-architecture.md` §2.1.3a), so the flows that
/// read those subscriptions need a message they keep. `control_id` replaces
/// the sample's `MSH-10`; `nhs` becomes a second `PID-3` repetition.
fn lims_a31(control_id: &str, nhs: &str) -> String {
    /// The control id in the sample.
    const SAMPLE_CONTROL_ID: &str = "6778031837018553261z82215";
    let sample = include_str!("../../../local/sample_messages/lims-to-mpi.sample.xml")
        .replace(SAMPLE_CONTROL_ID, control_id)
        .replace("<ns0:MSG.2>A28</ns0:MSG.2>", "<ns0:MSG.2>A31</ns0:MSG.2>");
    let repetition = format!(
        "<ns0:PID.3><ns0:CX.1>{nhs}</ns0:CX.1><ns0:CX.4><ns0:HD.1>NHS</ns0:HD.1></ns0:CX.4>\
         <ns0:CX.5>NH</ns0:CX.5></ns0:PID.3>"
    );
    let end = sample.find("</ns0:PID.3>").expect("the sample has a PID-3") + "</ns0:PID.3>".len();
    format!("{}{repetition}{}", &sample[..end], &sample[end..])
}

/// The LIMS flow to WRRS: SOAP in, a `dbo.QueueIdUpdate` row out.
///
/// `lims-soap-hl7-server` (the REST server) → topic → `wrrs-idupd-dbsender` (its own
/// subscription, filtered to `A31`/`A40` from `328`) → `dbo.prQueueIdUpdate`.
/// The assertion is taken **in SQL Server**, so it proves what the whole
/// chain exists for: the identifiers reached the table as the six parameters.
///
/// Nothing applies `local/sql/init-drs-db.sql` on start-up (Edge ships no
/// `sqlcmd`, `spec/18-deployment.md` §5.3.5), so the test does, after the
/// containers are up. The sender connects lazily, so it does not mind.
#[tokio::test(flavor = "multi_thread")]
async fn the_lims_flow_writes_a_queue_id_update_row() {
    /// The SOAP ingress, published by `local/docker-compose.yml`.
    const SOAP_PORT: u16 = 8082;

    tear_down();
    bring_up("lims-to-wrrs");
    apply_drs_script().await;

    let marker = marker("idupd");
    let nhs = marker.chars().take(20).collect::<String>();
    let response = post_soap(SOAP_PORT, "/soap", &lims_a31(&marker, &nhs)).await;
    assert!(
        !response.contains("Fault"),
        "the SOAP ingress faulted:\n{response}"
    );

    let mut found = None;
    for _ in 0..90 {
        found = drs_scalar(&format!(
            "SELECT CONCAT(ProviderPatientIdentifier, '|', ProviderAssigningAuthority, '|', \
             ISNULL(OldIdentifier, 'NULL'), '|', NewIdentifier, '|', NewIdentifierAssigningAuthority) \
             FROM dbo.QueueIdUpdate WHERE NewIdentifier = '{nhs}'"
        ))
        .await;
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    // B0000010612 is the LIMS identifier in the sample, authority 328.
    assert_eq!(
        found,
        Some(format!("B0000010612|328|NULL|{nhs}|NHS")),
        "the A31 was accepted but no QueueIdUpdate row for {nhs} appeared"
    );
    tear_down();
}

/// The CAV PMS merges: MLLP in, a row in each of the three databases out.
///
/// `pms-hl7-server` → the PMS topic → a subscription filtered to `A40` from
/// `140` → `db-sender`, and for TRRR the merge mapper and a topic of its own in
/// between (`spec/09-transformers.md` §11.8). One profile each, one at a time.
///
/// The new identifier is this run's own, so a row left by another cannot pass.
#[tokio::test(flavor = "multi_thread")]
async fn every_cav_pms_merge_reaches_its_database() {
    struct Merge {
        profile: &'static str,
        sample: &'static str,
        script: &'static str,
        database: &'static str,
        /// The row as one text, less `WHERE NewIdentifier = …`.
        select: &'static str,
        /// That text, with `NEW` for the new identifier.
        row: &'static str,
    }
    const MERGES: [Merge; 3] = [
        Merge {
            profile: "cav-pms-to-wcrs",
            sample: include_str!("../../../local/sample_messages/cav-pms-to-wcrs.sample.hl7"),
            script: include_str!("../../../local/sql/init-ndr-db.sql"),
            database: "NDR",
            select: "SELECT CONCAT(OldIdentifier, '|', OldIdentifierAssigningAuthority, '|', \
                     NewIdentifier) FROM dbo.IdentifierUpdate",
            row: "U692047|140|NEW",
        },
        Merge {
            profile: "cav-pms-to-wrrs",
            sample: include_str!("../../../local/sample_messages/cav-pms-to-wrrs.sample.hl7"),
            script: include_str!("../../../local/sql/init-drs-db.sql"),
            database: "DRS",
            select: "SELECT CONCAT(OldIdentifier, '|', OldIdentifierAssigningAuthority, '|', \
                     NewIdentifier, '|', NewIdentifierAssigningAuthority) FROM dbo.QueueIdUpdate",
            row: "U692047|140|NEW|140",
        },
        Merge {
            profile: "cav-pms-to-trrr",
            sample: include_str!("../../../local/sample_messages/cav-pms-to-trrr.sample.hl7"),
            script: include_str!("../../../local/sql/init-clinical-results-db.sql"),
            database: "Clinical_Results",
            select: "SELECT CONCAT(OldIdentifier, '|', OldIdentifierAssigningAuthority, '|', \
                     NewIdentifier, '|', NewIdentifierAssigningAuthority) \
                     FROM dbo.TRRRIdentifierMerge",
            row: "U692047|140|NEW|140",
        },
    ];
    /// `local/pms-hl7-server.env`.
    const PMS_PORT: u16 = 2585;

    for merge in MERGES {
        tear_down();
        bring_up(merge.profile);
        apply_script(merge.script).await;

        // Twenty characters is the narrowest of the three columns.
        let new: String = marker("U").chars().take(20).collect();
        let message = merge
            .sample
            .trim_end()
            .replace("\r\n", "\n")
            .replace('\n', "\r")
            .replace("U363137", &new);
        assert!(message.contains(&new), "the sample's PID-3 has moved");
        let ack = send_mllp(PMS_PORT, &message).await;
        assert!(ack.contains("MSA|AA"), "{}: {ack}", merge.profile);

        let query = format!("{} WHERE NewIdentifier = '{new}'", merge.select);
        let mut found = None;
        for _ in 0..90 {
            found = scalar(merge.database, &query).await;
            if found.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        assert_eq!(
            found,
            Some(merge.row.replace("NEW", &new)),
            "{}: the merge was accepted and is not in {}",
            merge.profile,
            merge.database
        );
    }
    tear_down();
}

/// The `sa` password the compose stack was started with (`local/.secrets`).
fn sql_password() -> String {
    std::fs::read_to_string(root().join("local/.secrets"))
        .expect("local/.secrets exists (spec/18-deployment.md §5)")
        .lines()
        .find_map(|line| line.strip_prefix("MSSQL_SA_PASSWORD="))
        .map(|value| value.trim().trim_matches('"').to_string())
        .expect("local/.secrets sets MSSQL_SA_PASSWORD")
}

/// The SQL Server host to inspect (`MSSQL_TEST_HOST`, defaulting to `127.0.0.1`).
fn sql_host() -> String {
    std::env::var("MSSQL_TEST_HOST")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// The SQL Server port to inspect (`MSSQL_TEST_PORT`, defaulting to `1433`).
fn sql_port() -> u16 {
    std::env::var("MSSQL_TEST_PORT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map_or(1433, |value| {
            value
                .parse::<u16>()
                .expect("MSSQL_TEST_PORT must be a valid u16 port")
        })
}

/// A raw client to the compose stack's SQL, retried until it will log in
/// (the port opens before the server accepts a login, as the emulator's does).
async fn sql_client(
    database: &str,
) -> tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>> {
    use tokio_util::compat::TokioAsyncWriteCompatExt;
    let host = sql_host();
    let port = sql_port();
    let started = Instant::now();
    loop {
        let mut config = tiberius::Config::new();
        config.host(&host);
        config.port(port);
        config.database(database);
        config.encryption(tiberius::EncryptionLevel::NotSupported);
        config.authentication(tiberius::AuthMethod::sql_server("sa", sql_password()));
        config.trust_cert();
        let attempt = async {
            let stream = TcpStream::connect((host.as_str(), port)).await.ok()?;
            stream.set_nodelay(true).ok()?;
            tiberius::Client::connect(config, stream.compat_write())
                .await
                .ok()
        }
        .await;
        match attempt {
            Some(client) => return client,
            None if started.elapsed() < HEALTHY_WITHIN => {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            None => panic!("SQL Server never accepted a login within {HEALTHY_WITHIN:?}"),
        }
    }
}

/// Apply `local/sql/init-drs-db.sql`.
async fn apply_drs_script() {
    apply_script(include_str!("../../../local/sql/init-drs-db.sql")).await;
}

/// Apply a script, batch by batch (`GO` is a client-side separator).
async fn apply_script(script: &str) {
    let mut client = sql_client("master").await;
    let mut batches = Vec::new();
    let mut batch = String::new();
    for line in script.lines() {
        if line.trim().eq_ignore_ascii_case("go") {
            batches.push(std::mem::take(&mut batch));
        } else {
            batch.push_str(line);
            batch.push('\n');
        }
    }
    batches.push(batch);
    for batch in batches.iter().filter(|b| !b.trim().is_empty()) {
        client
            .simple_query(batch.as_str())
            .await
            .unwrap_or_else(|error| panic!("applying a SQL script: {error}\n{batch}"))
            .into_results()
            .await
            .expect("the batch completes");
    }
}

/// The first column of the first row of `sql` in `DRS`, as text.
async fn drs_scalar(sql: &str) -> Option<String> {
    scalar("DRS", sql).await
}

/// The first column of the first row of `sql` in `database`, as text.
async fn scalar(database: &str, sql: &str) -> Option<String> {
    let mut client = sql_client(database).await;
    client
        .query(sql, &[])
        .await
        .ok()?
        .into_row()
        .await
        .ok()?
        .and_then(|row| row.get::<&str, _>(0).map(str::to_string))
}

/// `POST` XML and return the whole response, status line included.
async fn post_xml(port: u16, path: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap_or_else(|error| panic!("connecting to the WPAS ingress on {port}: {error}"));
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: application/xml\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("the request is written");

    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut reply))
        .await
        .expect("the WPAS ingress replies within thirty seconds")
        .expect("the reply is readable");
    String::from_utf8_lossy(&reply).into_owned()
}

/// `POST` a SOAP envelope and return the body.
async fn post_soap(port: u16, path: &str, envelope: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap_or_else(|error| panic!("connecting to the SOAP ingress on {port}: {error}"));

    // Written by hand rather than with an HTTP client: this crate has no
    // dependency on one, and the request is four headers.
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: text/xml; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{envelope}",
        envelope.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("the request is written");

    let mut body = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut body))
        .await
        .expect("the SOAP ingress replies within thirty seconds")
        .expect("the reply is readable");

    String::from_utf8_lossy(&body).into_owned()
}
