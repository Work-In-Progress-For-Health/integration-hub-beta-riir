# The workspace

41 crates plus `xtask`. Shared libraries first, then runtimes, then the
binaries that assemble them.

---

## Shared libraries

| Crate | What it owns |
| --- | --- |
| `ihb-config` | Reading configuration out of the environment |
| `ihb-health` | The TCP health-check listener, and `health-probe` |
| `ihb-telemetry` | Audit events, redaction, metrics, tracing |
| `ihb-fields` | HL7 field navigation, copying, timestamps |
| `ihb-validation` | HL7 validation, ER7 ↔ v2.xml |
| `ihb-runtime` | Signals, graceful shutdown, backoff |
| `ihb-bus` | Azure Service Bus: sessions, peek-lock, renewal, and the one receive loop every queue consumer runs |
| `ihb-sql` | Azure SQL over TDS — see `spec/12` §5.8 |
| `ihb-tls` | Client trust roots, the CA-bundle startup check, and the one named TLS provider (`aws-lc-rs`, post-quantum key exchange preferred; `spec/17` §8.2a) |
| `ihb-identity` | A managed-identity token for Azure SQL, cached until shortly before it expires |

## Runtimes

| Crate | What it owns |
| --- | --- |
| `ihb-transformer` | The transformer trait and runtime |
| `ihb-sender` | The sender runtime, throttle and delivery pipeline |

A transformer binary is eight lines around a `PayloadTransformer`. A sender
binary is similar around a `Delivery`. If a change to one transformer looks
like it belongs in all three, it belongs in the runtime.

## Binaries

| Crate | Role |
| --- | --- |
| `hl7-server` | MLLP ingress, one deployment per flow |
| `hl7-soap-server` | SOAP/HTTP ingress, for the LIMS flow |
| `hl7-rest-server` | REST ingress: JSON carrying ER7 or v2.xml, answered with an HL7 ACK; RISP fan-out. Also the library `rest-server` runs for `PIPELINE=hl7` |
| `rest-server` | One image, `PIPELINE=generic` (SOAP or plain XML) or `hl7` |
| `hl7-phw-transformer`, `hl7-chemo-transformer`, `hl7-pims-transformer` | PHW, ChemoCare, PIMS → MPI |
| `xml-fhir-proms-transformer` | WPAS XML → FHIR R4B PROMs bundles |
| `hl7-core-reference-transformer` | RISP → MPI and WDS → CDR: translates coded `PID` fields through WRDS or `lookup-service` |
| `hl7-wds-transformer` | WDS → WIS: passes `A28`/`A31`, refuses the rest |
| `hl7-lims-wrrs-transformer` | LIMS → WRRS classifier: publishes each `A31`/`A40` once per matching mapping type |
| `lims-trrr-mapper` | LIMS → TRRR: maps `A31`/`A40` to stored-procedure parameters as JSON |
| `wrds-service` | Client for WRDS `GetResultSet` (Welsh Reference Data Service) code translation |
| `ihb-lookup` | Client for `lookup-service`, shared by the PIMS and core reference transformers: retries, Entra token, optional cache |
| `hl7-sender` | MLLP egress; also builds `hl7-subscription-sender` |
| `soap-sender` | SOAP egress (http, or https with mTLS); also builds `soap-subscription-sender` |
| `db-sender` | One topic subscription in, one SQL Server stored procedure out (WRRS, WCRS, TRRR) |
| `rest-sender` | REST egress, by profile: `fhir_async` posts a Bundle to Promptly and is completed only on a non-error `OperationOutcome`; `cdr_hl7_b64` posts an HL7 v2 message to the CDR and is completed only when it is given a resource name |
| `message-store-service` | Drains the store queue into SQL |
| `message-replay-job` | Replays stored messages onto the bus |
| `hl7-mock-receiver`, `http-mock-receiver` | Test doubles |
| `buswatch` | Developer tool: browse queues and messages |
| `ultra7` | Developer tool: send synthetic HL7/XML/JSON test messages over MLLP, REST or SOAP, repeating with one field changing, and check a message before it goes. Terminal port of the Tk GUI (`spec/ultra7-test-message-sender.md`); in no image |
| `promslens` | Developer tool: turn a PROMs FHIR Bundle back into WPAS XML, compare the two, and show which XML field feeds which FHIR field, by running the transformer (`spec/promslens.md`); in no image |
| `integration-hub-tester` | Developer tool: run one message through one component's real library code (transformers, servers, senders) with no Service Bus, and show the result. Terminal port of the Tk "Component Tester" (`spec/integration-hub-tester-component-preview.md`); in no image |
| `dashboard` | Operations dashboard: flow health, alarms, e-mail |
| `lookup-service` | Reference-data lookup service for transformers: keyed tables over HTTP, CSV upload, GUI. Phase 1, not production ready; read-only seed store only (`spec/20-lookup-service.md`) |
| `ihb-e2e` | Tests only — the whole chain, in process and in Compose |

---

## Adding a crate

Four places, and the gate catches three of them:

1. `crates/<name>/Cargo.toml` — inherit `version`, `edition`,
   `rust-version`, `license`, `repository` and `[lints] workspace = true`,
   and set `publish = false`.
2. Root `Cargo.toml` — add to `[workspace] members`, and add a
   `[workspace.dependencies]` entry for any internal crate depended on by
   another workspace member (`spec/17` §8.1).
3. `xtask/src/main.rs` — add to `MEMBERS`, or `cargo xtask fmt-check`
   fails.
4. `pipeline-ado/<name>rust-build.yml` if it ships as a container, or
   `cargo xtask verify-pipelines` fails (`spec/18-deployment.md` §6.6).

A second integration-test file means one test binary: `autotests = false`,
`[[test]] name = "main"`, and `tests/main.rs` declaring each file as a
module (`spec/17` §4.3a). Nothing catches a file left undeclared, because
with `autotests = false` it is simply not compiled.

## Dependencies

Declared once in `[workspace.dependencies]`; members write
`foo.workspace = true`. Adding one is a decision — this workspace is
deliberately thin, and `cargo deny` enforces licence and advisory policy.

The `hl7-2` family and nine crates extracted from this workspace come from
crates.io by version. They were path dependencies until the container builds
needed a build context that could reach them; local edits now need a publish,
or a `[patch.crates-io]` entry that is not committed.

## MSRV

Current stable minus two, declared **once** as `rust-version` under
`[workspace.package]`. `cargo xtask msrv` prints it so nothing else has to
repeat it. See [`../spec/rust-msrv-n-minus-2.md`](../spec/rust-msrv-n-minus-2.md).
