# Integration Hub Beta — Rewrite It In Rust (RIIR)

A rewrite of the NHS Wales [Integration Hub](../Integration-Hub-Beta) in
Rust: the cloud-native platform that receives HL7 v2 clinical messages from
NHS Wales systems, validates and transforms them, and delivers them to the
Master Patient Index and other destinations.

This is a **work in progress**. The Python it replaces is still in place and
is still what runs; nothing here is deployed. See [`tasks.md`](tasks.md) for
where the work has reached.

---

## Where to start

| If you want to                         | Read                                                   |
| -------------------------------------- | ------------------------------------------------------ |
| Know what is being built and why       | [`plan.md`](plan.md)                                   |
| Know exactly how something must behave | [`spec/`](spec/)                                       |
| Know what is done and what is next     | [`tasks.md`](tasks.md)                                 |
| Understand the flows and queues        | [`spec/01-architecture.md`](spec/01-architecture.md)   |
| Configure a service                    | [`spec/02-configuration.md`](spec/02-configuration.md) |
| Find any document at all               | [`index.md`](index.md)                                 |
| Work here as an AI agent               | [`AGENTS.md`](AGENTS.md)                               |
| Cut a container over to Rust           | [`docs/cutover-runbook.md`](docs/cutover-runbook.md)   |

**[`spec/`](spec/) is the source of truth.** Code implements a section
there; a section there does not describe code. Where the two disagree, the
specification is right and the code is a defect. Every public item's rustdoc
names the section it implements.

---

## Build

```sh
cargo build --workspace
cargo test  --workspace
```

Development happens on current stable. The **minimum supported Rust version
is current stable minus two** — 1.99 at the time of writing — recorded in
the root `Cargo.toml` and checked by the gate. See
[`spec/rust-msrv-n-minus-2.md`](spec/rust-msrv-n-minus-2.md).

```sh
rustup toolchain install $(cargo xtask msrv)
cargo +$(cargo xtask msrv) check --workspace --all-targets
```

The local container runtime is **Podman**
([`spec/18-deployment.md`](spec/18-deployment.md) §5.0):

```sh
# The Service Bus emulator and its backing store, for the bus tests.
cargo xtask stack up
```

The workspace depends on the `hl7-2` family and nine crates extracted
from this workspace — **from crates.io, by version**. Nothing needs to be
checked out beside this repository.

They are what makes this tractable: MLLP framing, SOAP envelopes, the HL7 v2
dictionary, and ER7 ↔ v2.xml conversion are solved there rather than
reimplemented here. See [`plan.md` §6](plan.md#6-dependencies).

They were path dependencies until the container builds needed a build
context that could reach them (`spec/18-deployment.md` §2.4). The trade is
explicit: a local edit to `hl7-rust` or `er7-rust` no longer appears here
without a publish, or a `[patch.crates-io]` entry that is not committed.

## The gate

Every change passes `cargo xtask gate`
([`spec/21-local-ci.md`](spec/21-local-ci.md) §1, the one definition of the
gate; `.github/workflows/gate.yml` calls the same task):

```sh
cargo xtask gate                        # tier 1: fmt-check, clippy,
                                        # checked-arithmetic, test-pauses,
                                        # test (nextest), doctest, doc,
                                        # verify-dictionaries, verify-pipelines,
                                        # verify-containers, deny, and MSRV when
                                        # toolchain files changed
cargo xtask gate --keep-going           # report every failing step
cargo xtask gate --tier fast            # tier 0: fmt-check only
cargo xtask gate --tier smoke           # tier 0.5: static checks, clippy, --lib tests
cargo xtask gate --tier smoke --changed # changed-crate smoke (0 Cargo on docs-only)
cargo xtask gate --tier stack           # tier 2: emulator and SQL Edge suites
cargo xtask gate --tier flows           # tier 3: Compose profiles, one at a time
```

`Makefile` shortcuts:

```sh
make smoke                              # cargo xtask gate --tier smoke
make test-changed                       # cargo xtask gate --tier smoke --changed
make gate                               # cargo xtask gate
make ci-minimum-supported-rust-version  # MSRV (N-2) and N-1 checks
make test-coverage                      # cargo llvm-cov nextest --workspace
make test-benchmarks                    # cargo bench --workspace
```

Beyond the gate:

```sh
cargo bench                            # criterion benchmarks
cd fuzz && cargo +nightly fuzz run redact -- -max_total_time=60
```

Note `cargo xtask fmt-check` rather than `cargo fmt --all`. `--all` reaches
beyond this workspace — it once rewrote files in the `hl7-rust` and
`er7-rust` checkouts, when those were path dependencies. The task is kept
because it does something `cargo fmt` cannot: it fails when its member list
has drifted from the manifest's, which is how a newly added crate gets
noticed instead of sitting silently unformatted.

## Automation

```sh
cargo xtask fmt                   # format this workspace only
cargo xtask fmt-check             # check formatting, changing nothing
cargo xtask check-arithmetic      # checked-arithmetic check (spec/17 §2.4a)
cargo xtask check-pauses          # test-pause check (spec/17 §5.3.1)
cargo xtask build-dictionaries    # regenerate the HL7 schema dictionaries
cargo xtask verify-dictionaries   # fail if the committed ones drifted
cargo xtask verify-pipelines      # ADO build definitions vs the workspace
cargo xtask verify-containers     # Podman/OCI policy, pins, least privilege
cargo xtask container <cmd>       # build|scan|package|verify-release|smoke|check-digests|rescan|test-independence
cargo xtask msrv                  # print the declared MSRV
cargo xtask gate                  # run the gate (see tiers above)
cargo xtask install-hooks         # configure .githooks/ as core.hooksPath
cargo xtask stack                 # up|down|status for local emulator + SQL Edge
cargo xtask schedule              # nightly tier 2 + 3 launchd helper
```

---

## Layout

```
Cargo.toml          workspace: members, shared dependencies, lints
AGENTS.md           instructions for AI agents; CLAUDE.md for Claude Code
plan.md             what is being built, and why
tasks.md            the ordered work list
spec/               the normative specification
agents/             longer per-area guides for agents
docs/               cutover runbook, deviation sign-off
xtask/              workspace automation
local/              Compose stack, .env files, sample messages
Containerfile       one parameterised Podman build for every service
pipeline-ado/       Azure DevOps build definitions
fuzz/               fuzz targets (own workspace; needs nightly)
crates/
  ihb-config                      environment configuration
  ihb-tls                         trust roots, CA-bundle check, aws-lc-rs TLS provider
  ihb-health                      the TCP health check, and health-probe
  ihb-telemetry                   events, redaction, metrics, tracing
  ihb-runtime                     signals, shutdown, backoff, checked float helpers
  ihb-fields                      HL7 field navigation, copying, timestamps
  ihb-validation                  HL7 validation, ER7 <-> v2.xml
  ihb-bus                         Azure Service Bus clients
  ihb-identity                    managed-identity token cache for Azure SQL
  ihb-sql                         Azure SQL access — see spec/12 §5.8
  ihb-transformer                 the transformer runtime and its trait
  ihb-sender                      the sender runtime, throttle and pipeline
  wrds-service                    WRDS GetResultSet SOAP client
  ihb-lookup                      Lookup service client the transformers share
  hl7-server                      MLLP ingress, one deployment per flow      [bin]
  hl7-soap-server                 SOAP/HTTP ingress for the LIMS flow        [bin]
  hl7-rest-server                 REST ingress (RISP REST to HL7)            [bin]
  rest-server                     REST ingress (generic SOAP/XML or hl7)     [bin]
  hl7-phw-transformer             PHW → MPI                                  [bin]
  hl7-chemo-transformer           ChemoCare → MPI                            [bin]
  hl7-pims-transformer            PIMS → MPI                                 [bin]
  hl7-wds-transformer             WDS → WIS (passes A28/A31)                 [bin]
  hl7-core-reference-transformer  RISP → MPI, WDS → CDR (PID codes)          [bin]
  hl7-lims-wrrs-transformer       LIMS → WRRS classifier                     [bin]
  lims-trrr-mapper                LIMS → TRRR stored-procedure JSON mapper   [bin]
  xml-fhir-proms-transformer      WPAS XML → FHIR PROMs bundles              [bin]
  hl7-sender                      MLLP egress, queue and subscription        [bin]
  soap-sender                     SOAP egress, queue and subscription        [bin]
  db-sender                       topic subscription → SQL stored procedure  [bin]
  rest-sender                     REST egress: Promptly (FHIR), CDR (HL7 v2) [bin]
  message-store-service           drains the store queue into SQL            [bin]
  message-replay-job              replays stored messages onto the bus       [bin]
  hl7-mock-receiver               a downstream MLLP system, for tests        [bin]
  http-mock-receiver              a downstream SOAP/REST system, for tests   [bin]
  buswatch                        browse queues and messages                 [bin]
  dashboard                       flow health, alarms, e-mail                [bin]
  lookup-service                  reference-data lookup service (Phase 1)    [bin]
  ultra7                          synthetic HL7/XML/JSON test sender CLI     [bin]
  promslens                       PROMs Bundle to WPAS XML and back, CLI     [bin]
  integration-hub-tester          one-component preview CLI                  [bin]
  ihb-e2e                         the whole chain, in process and in Compose
```

41 crates plus `xtask`. [`agents/workspace.md`](agents/workspace.md)
explains how they fit together; [`tasks.md`](tasks.md) is the order they
were built in.

---

## The rules that matter most

Two, from [`spec/index.md`](spec/index.md), worth knowing before reading any
code.

**Patient data does not go in a log.** A log line, an error message, a span
attribute, a metric dimension or an HTTP response body must never carry an
unredacted payload or a field value from one. Errors carry a structural path
and a reason, never a value. The message store is the one place a full
payload is kept, because replay needs it.

**Never acknowledge a message that was not delivered.** A failure to
persist is logged and swallowed; a failure to forward stops everything and
returns no acknowledgement, so the source system retries. Getting this
backwards loses a clinical message silently, which is the one failure this
system must not produce.

---

## Relationship to the Python

The Python at [`../Integration-Hub-Beta`](../Integration-Hub-Beta) is the
reference implementation and the oracle. Where this specification records an
exact string, default or ordering, it is because the Python produces it and
something outside this workspace depends on it.

Where the Rust knowingly differs, it is listed in one place:
[`plan.md` §9](plan.md#9-deliberate-deviations-from-the-python). Nothing is
changed silently.

Cutover is per-container and reversible, and the local Compose stack runs
mixed — some containers Rust, some Python — because that is what a cutover
looks like. See [`spec/18-deployment.md`](spec/18-deployment.md) §7.

## Licence

MIT.
