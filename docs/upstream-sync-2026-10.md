# Upstream sync — Python `0ae06f4` (23 Oct 2026)

The Rust workspace was written against the Python as it stood around
**21–24 Aug 2026** (it has `hl7-soap-server` and the PROMs transformer; it
has no `rest_server`, which landed 26 Aug). The Python has since taken about
100 commits. This file lists what changed, what it means here, and what has
been ported. `spec/` stays the source of truth: each item below becomes a
spec clause **before** it becomes code.

Baseline used for the diff: `10fe237` (19 Aug), deliberately early so that
nothing in the gap is missed.

## Ported

| Upstream | Rust | Spec |
| --- | --- | --- |
| `62b8c34` sender side: AE/AR/INVALID classification, `DeadLetterMessage`, `messages_nack_ae`/`_ar`, `messages_retry_attempt` | `ihb-sender` `Verdict::Nack`, `Settlement`; `ihb-bus` `LiveReceiver::dead_letter`; `hl7-sender` `ack::evaluate`; `ihb-telemetry` constants | `10-senders.md` §3.7.1, `04-observability.md` §3.1 |
| `hl7_sender` config; `387b20a` | `hl7-sender`: queue or topic ingress, `INGRESS_ACCEPT_ANY_SESSION`, `REPLAY_SESSION_ID`, per-message store session; store queue optional for both queue senders. `hl7-subscription-sender`'s old `queue_receiver("topic/sub")` is replaced by a real subscription receiver. Health-check-first **not** ported (`02` §6.1.3) | `ihb-sender` `Variant::QueueOrTopic` (then `Variant::Hl7`), `ihb-bus` `next_subscription_session_receiver` | `02-configuration.md` §6.1.1–§6.4 |
| `bfe8878` transformer topic ingress, `EGRESS_TOPIC_NAME` | `ihb-transformer` `Config::{ingress,egress}`, `ihb-bus` `LiveBus::plain_subscription_receiver` | `02-configuration.md` §5.2 |
| `mock_receivers/hl7_topic_mock_receiver` | `hl7-mock-receiver`: second binary `hl7-topic-mock-receiver`, `topic::TopicConfig`; topic optional, log-only without a connection. Deviation: NACKs are answered without forwarding, as the queue mock does (Python forwards first). Pipeline `hl7topicmockreceiverrust-build.yml` | `11-mock-receivers.md` §5, `02-configuration.md` §8.1a |
| `transformers/hl7_wds_transformer` | new `hl7-wds-transformer`: A28/A31 pass through, else `TransformError::Rejected` (new, verbatim text); pipeline added | `09-transformers.md` §7 |
| `transformers/hl7_lims_wrrs_transformer` (`#418`, `#429`, `#431`) | new `hl7-lims-wrrs-transformer`: classifies `A31`/`A40` into `LIMS_NHS_ID_UPDATE` / `ADT_A40` and fans out one unchanged copy per rule, with deterministic per-path message ids; own receive loop (the shared runtime is one in, one out); `MAX_BATCH_SIZE` defaults to 1. Local: env file, classified topic with `PT5M` duplicate detection, Compose service (own profile `lims-to-wrrs`), `lims-trrr-hl7-sender.env` and service. **Not ported:** the LIMS queue-to-topic migration, so the LIMS topic the transformer and TRRR sender subscribe to is not fed locally and its two subscriptions are not in the emulator config. Deviation: this workspace's `xml_to_er7` keeps empty components, so the compacted layout is built by hand in the tests | `09-transformers.md` §10 |
| `senders/db_sender` (`#422`, `#433`) | new `db-sender`: topic subscription to stored procedure (`EXEC proc @P1, @P2` in a transaction); transient abandons, fatal dead-letters `StoredProcedureExecutionFailed`; server messages sanitised; MSH-only logging (log lines carry the control id, not the MSH text). Deviations: `DB_ENCRYPT=Yes` and managed identity are startup failures (no TLS backend, `12` §5.8); procedure name validated; SQLSTATE is `UNKNOWN` (TDS has none). Local: `wrrs-stmsg-dbsender.env`, `sql/init-drs-db.sql` (applied by hand), Compose service, profile `risp-to-wrrs`. **Not run:** against a real SQL Server | `10-senders.md` §7 |
| `shared_libs/wrds_service` | new `wrds-service` library: `GetResultSet` SOAP client over hyper + rustls (mTLS, DTD refused, fixture mode), `to_code` | `09-transformers.md` §9 |
| `transformers/hl7_core_reference_transformer` | new `hl7-core-reference-transformer`: six PID fields via one WRDS lookup; fails closed on a WRDS error; merge-trigger `PID` found on the flat parse; pipeline added | `09-transformers.md` §8 |
| `senders/soap_sender` `SOAP_ENVELOPE_FORMAT=wis` (`0f0164b`; needed by the WDS flow) | `soap-sender` `envelope::{Format, wrap_wis}`, queue variant only, as upstream | `10-senders.md` §4.6 |
| `lookup_service` (`b835acb`, `0ae06f4`) | new `lookup-service` (lib + bin), **Phase 1, not production ready** as upstream: keys and canonical-key normalisation, `Cosmos` id encoding (hashed form byte-compatible), CSV parser and mapping engine, TTL/preload resolver, file store over seed data (compiled into the binary), seed import, JSON API, askama pages, Compose service and `local/lookup-service.env`. **Not ported:** the Cosmos store and its tests (`COSMOS_ENDPOINT` set refuses to start, so no deployed instance is writable); `/docs` and `/openapi.json`; the vendored Inter font and Bootstrap Icons; `scripts/latency_check.py`. Deviations: `invalid_request` replaces FastAPI's own 422 body; `LOOKUP_SEED_DIR` unset means embedded seed; no ADO pipeline (upstream has none; the binary is in `verify-pipelines`' `NOT_SERVICES`). An in-memory writable store exists for tests only | `20-lookup-service.md` |
| `senders/hl7_subscription_sender`, `soap_subscription_sender` (verified, no change) | Compared config, ack classification (AA/CA/AE/AR/INVALID), dead-letter reason and description, NACK metrics, batch window, lazy MLLP connect, SOAP ack rules: all match. Known gaps unchanged: health-check-first (`02` §6.1.3), `SOAP_CLIENT_CERT_PATH`/`https` in `soap-sender` | `10-senders.md` §3.7, §4 |
| `c17b134`, `15a751f` `hl7_message_processor` | `ihb-validation`: `trigger_map` (193-structure trigger table), `grammar` (XSD to recursive grammar, modular + self-contained; greedy matcher), `resolver` (version/structure to XSD), `schemas/2_5_1/{OMG_O19,ORU_R01}` vendored. hl7apy-native `validate_hl7_message` and the hl7apy converter **not** ported (no Rust hl7apy; `hl7-2` conversion/§6 cover it); contract recorded | `06-validation.md` §10 |
| `78f2d23` Cosmos container `dashboard` + `type` discriminator | `dashboard`: default `COSMOS_CONTAINER=dashboard`; `alarm::documents` (`stamp`/`strip`, six `type`s); `AlarmStore` gains `documents`/`upsert_document`/`create_document`/`delete_document` (Cosmos query/upsert/create/delete, `InMemory`); `state_document` typed. `main` now actually builds the Cosmos store (it always passed `Disabled`). `spec/02` still says `alarms` (not mine to edit) | `15-dashboard.md` §10.1 |
| `5eae123` scheduled alarm pauses | `dashboard::alarm::pause` (scopes rule/flows/all, UK-time validation, status, retention), `rules::evaluate_all_with_pauses`, `/alarms/pauses`, `/api/alarm-pauses[/options|/{id}/cancel]`, `pause_summary`, row pause fields. **Not ported:** `/alarmN/pause\|unpause` shims, per-flow alarm config / by-flow screens (no alarm config UI exists here), flow-page badges, seed script | `15-dashboard.md` §10.2 |
| `e0c9d88` Contacts page | `dashboard::contacts`, `csv`, `/contacts`, `/api/contacts*`, `CONTACT_RETENTION_DAYS`, daily purge. Deviations: CSV import body is `text/csv` not multipart; flow ids validated against the closed `FLOWS`. **Not ported:** contacts on the Flows page | `15-dashboard.md` §10.3 |
| `4b4f589`, `326b3ec`, `cdde18d` Network Test + endpoint upload | `dashboard::network_test`, `flow_sources`, `/network-test[/config]`, `/api/network-test/*` (run, history + delete, list with description, sources CRUD, CSV import). Runs inside the dashboard; the separate `network_test_app` is an exec-into container with no dashboard behaviour and is **not** ported. Destination picker not ported (needs discovery, `§3.1`). Finding recorded: unauthenticated probe | `15-dashboard.md` §10.4 |
| `f7da495` topics on the dashboard | `dashboard::topics`, `Observatory::topics`, ARM topics/subscriptions, `/service-bus` section, `topics` + `namespace_kpis` on `/api/servicebus-metrics`. **Not ported:** per-flow topic health/ownership, consumer-app discovery, entity filters on Messages/throughput (all need Container App discovery + topic names in `FLOWS`) | `15-dashboard.md` §10.5 |
| `daf7fdb` alarms operator guide | `crates/dashboard/docs/working_with_alarms.md`, written for this port's pages, no screenshots; the two seed-rule/modal fixes are Python-UI defects with no counterpart | `15-dashboard.md` §10.6 |
| `45751ba` BusWatch aligned with dashboard | `buswatch`: dark/light theme with override, refresh bar (last updated, Refresh now, optional auto refresh, in-place swap), `topic:subscription` discovery and live reading (`discover_subscriptions`, `split_subscription_entity`). Bootstrap/icons/Inter **not** vendored. Emulator-backed subscription read not run | `14-buswatch.md` §2.2.1, §7.5 |
| `rest_server` (`26 Aug`+) incl. `e090e23`; `hl7_rest_server` (retired upstream, same pipeline) | `rest-server` (`generic` + `hl7` pipelines, one image); `hl7-rest-server` (the HL7 pipeline as library and standalone binary). `ihb-validation`: `xsd::validate_file`, `resolver::custom_schema`. `pipeline-ado/{rest,hl7rest}serverrust-build.yml`, `local/{rest-server-lims,rest-server-risp,hl7-rest-server}.env`, Compose `rest-server`. Deviations: no Swagger/OpenAPI; `hl7apy` validator is `hl7-2` standard validation and is more lenient; RISP ORU/OMG checked by grammar, not XSD; `hl7-xsd` via the flow dictionary | `19-rest-servers.md`, `02-configuration.md` §11-§12, `06-validation.md` §11 |
| `d9cc216`, `b2d0978`, `2b26c7f`, `9e797ac`, `7157ee3`, `03a11bf`, `8c1d012` (parts), `4c7f006`, `8e0d25a`: the queue to topic migrations for RISP, CAV Paris and Mosaiq. **Not "env files and Compose, no new code"** as first recorded: they changed behaviour | **Code:** `hl7-server` `validate::check_paris` (`MSH-9.2` in A28/A31/A40, two new messages), `routing::{standard_properties, mosaiq_properties, flow_properties}` (standard set on every flow, `mpi`/`wds` add the death fields, `mosaiq` only `SendingApplication`+`TriggerEvent`), `Pipeline` now calls `flow_properties`; `hl7-rest-server` RISP `MessageType` + `MessageStructure` was already ported, now tested for the `MSH-9.3` fallback. **Config:** emulator topics for Paris, Mosaiq, RISP, core-reference, WRRS and the topic mock receiver; `cav-paris-hl7-server.env` (renamed, `cav_paris_hl7_server`), `mosaiq-hl7-server.env`, `rest-server-risp.env`, `hl7-rest-server.env` to `EGRESS_TOPIC_NAME`/`WRRS_TOPIC_NAME`; new `{paris,mosaiq,risp}-mpi-hl7-sender.env`, `mpi-hl7-topic-mock-receiver.env`; Compose: three dedicated `hl7-sender` services, `mpi-hl7-topic-mock-receiver`, `cav-paris-hl7-server`, new `risp-to-mpi` profile. `ihb-e2e` `in_compose` reads Paris and Mosaiq from the topic mock's verifier subscription (compiles under `--features compose`; **not run**, no broker). `hl7_sender` (`8e0d25a`, `387b20a` parts of `8c1d012`) was already ported and is verified. **Deviations:** WDS server and PHW/Chemo/PIMS keep the shared queue (see below); the dashboard needs no change (`4c7f006` edits a Python docstring; `FLOWS` has no sender field); `release-apps.yml` and `docs/MESSAGE_REPLAY.md` / `local/README.md` have no counterpart here, so the replay redirect rule is recorded in the spec and `build-apps.yml` already builds `hl7-sender` once for every instance | `07-hl7-server.md` §3.3.3, §6.2; `03-message-bus.md` §4; `01-architecture.md` §2.1.3-§2.1.4, §4.1; `13-message-replay.md` §4.3; `18-deployment.md` §5.1.1; `19-rest-servers.md` §7.2.1-§7.2.2 |
| `dev_tools/ultra7` (to `2f86e4b`) | new `ultra7` (lib + bin, developer tool, no image or pipeline): Python-compatible project JSON model, iteration field, format detect/pretty-print, export naming, project store, MLLP/REST/SOAP senders, repeat loop, terminal CLI. **Not ported:** the Tk GUI, themes, `settings.json`, widget tests. Deviations: no `https` (plain `std` HTTP/1.1), JSON keys sorted on format, CLI instead of GUI | `ultra7-test-message-sender.md` |
| `dev_tools/integration_hub_tester` (to `0ae06f4`) | new `integration-hub-tester` (lib + bin, developer tool, no image or pipeline): twelve plugins (PHW, Chemo, PIMS, core reference, PROMs, HL7 server, REST server, HL7 SOAP server, MLLP frame, ACK classification, SOAP sender and subscription sender) each calling the component's own library, terminal CLI `list`/`samples`/`run`/`mock`. Upstream has **no tests**; the Rust ones are written from the spec. **Not ported:** the Tk GUI and themes. (The four `TEMP` PROMs samples were ported later: see the `TEMP` samples row.) Deviations: real `soap_sender::envelope::{wrap,evaluate}` instead of the plugin's private copy; the HL7 server tab also applies the `07` §7.1 allow-list; PIMS has no reference-data client to build; mock receiver is run in the foreground, not in a new console | `integration-hub-tester-component-preview.md` |
| `f7f9c5b`, `47b66ae`, `2060a7f` (#443-#445, #436) `hl7_server` | `hl7-server`: `MLLP_TIMEOUT_SECONDS` (default 30, was fixed 10) with the mid-frame timeout event; a frame that does not parse is NACKed with the sender's own `MSH-10` (`ack::sniff_control_id`); the `wds` flow check (`A28`/`A31`/`A40`), which the Rust had never had. Persistent connections already held (`07` §2.5). `build_pims_properties` was already covered by the standard set. `local/wds-hl7-server.env` gains the timeout | `07-hl7-server.md` §2.6-§2.6.2, §3.3.3a; `02-configuration.md` §3 |
| `senders/fhir_sender` (`66dce7b` #441, `0d06ba5` #448; tester plugin `ab69395` #442 not ported) | new `fhir-sender` (lib + bin): queue session in, Promptly `$process-message` out with the asynchronous 202-and-poll pattern; API-key and OAuth2 client-credentials auth; retry, `Retry-After` and polling deadline as upstream; status URL pinned to the endpoint's origin, redirects never followed. Dispositions: delivered completes, `4xx`/error `OperationOutcome` dead-letters `PromptlyRejected`, `401`/`403`/transient abandon. Real transport over hyper + rustls behind a `Transport` trait, so the policy is tested with a scripted transport and a clock that does not wait (43 tests), plus 3 over a real socket. Local: `local/fhir-sender.env`, emulator queue `local-inthub-fhir-sender` (session-enabled), pipeline `fhirsenderrust-build.yml` (ACR `proms-fhirsender`) and `build-apps.yml`. **Deviations:** audit events carry the Bundle's size, not the Bundle (patient data, `10` §8.6). **Not ported / not done:** `release-apps.yml` (no counterpart here), the `integration-hub-tester` plugin. **Not run:** against Promptly or any TLS peer | `10-senders.md` §8 |
| `http_mock_receiver` FHIR handler (`ab69395` #442) and forward (`7768e32` #454) | `http-mock-receiver`: `fhir::FhirMock`, the Promptly `$process-message` mock, scenarios by `Bundle.id` as upstream, retention of finished jobs, routes beside the SOAP endpoint; accepted Bundles forwarded to `EGRESS_QUEUE_NAME`. Tested alone (scenario by scenario) and with the real `fhir-sender` client over a socket. Local: `promptly-mock-receiver.env`, Compose `promptly-mock-receiver` and `fhir-sender` (profile `wpas-to-proms`). **Deviation:** a failed forward answers `500`, upstream answers `202`. **Not ported:** `GET /health` (no Rust counterpart on this binary). **Also added, the whole `wpas-to-proms` profile:** `wpas-rest-server` (`rest-server`, generic pipeline, `xml-raw`), `proms-fhir-transformer`, the WPAS topic and subscription and the mock's queue in the emulator, env files, the sample `wpas-to-proms.sample.xml`, and the compose test `the_wpas_flow_reaches_the_promptly_mock` (**run: passes, 188 s**). It found that the mock did not match the `%24`-encoded path (fixed, `11` §3.10.0) | `11-mock-receivers.md` §3.10 |
| `4d78384` (#452) `transformer_base_lib` parse/serialise hooks for non-HL7 payloads | **No code change.** The Python bug (every payload run through the HL7 parser, so PROMs XML dead-lettered) has no Rust counterpart: `ihb_transformer::PayloadTransformer` is a separate path, and `xml-fhir-proms-transformer` has used it from the start; the `wpas-to-proms` compose run carried PROMs XML through it end to end. Pinned by `tests/payload_path.rs`, which ports upstream's utf-16-declared UTF-8 body through the real `Proms` type | `16-proms-transformer.md` §1.1 |
| `fc7f39f` (#455) `db_sender` Queue ID Update handler | `db-sender`: `DB_PROCEDURE_TYPE=queue_id_update`, `SOURCE_SYSTEM`; `ids` (PID-3/MRG-1 from ER7 and XML, standard and compacted CX), `idupdate::plan` (A31, A40, six dead-letter reasons), `SqlRunner::execute_id_update`; `MshInfo` gains trigger and sending app. `local/sql/init-drs-db.sql` gains `QueueIdUpdate` and `prQueueIdUpdate`. **Run against SQL Edge** (`tests/against_sql_server.rs`, feature `sqlserver`): the first real-server run of either procedure, and it found that SQL Server **silently truncates** an over-long identifier into a different one, so `plan` refuses it (`IdentifierTooLong`; upstream has the hole). **Deviations:** unknown `DB_PROCEDURE_TYPE` is a startup failure; no regex fallback for broken XML. **LIMS routing, also from #455:** topic `local-inthub-lims-hl7-input` and its three subscriptions (`-lims-mpi-sender-sub`, `-lims-trrr-sender-sub`, `-lims-wrrs-sender-sub`, filters as upstream), session `lims-soapserver` everywhere, the classified topic removed, `wrrs-idupd-dbsender` (env, Compose service, profile `lims-to-wrrs`) replacing the `lims-wrrs-hl7-transformer` service (the crate and its pipeline are kept), and `rest-server`'s `ALLOWED_TRIGGER_EVENTS` (`19` §9.5.4; the `LIMS` env sets `A28,A31,A40`). **Not ported:** the `hl7apy` validator's trigger-to-structure tolerance (no deployed use here); the secondary WRRS destination was ported afterwards (row below); `wrrs-stmsg-outbound` topic (nothing reads it locally); the deletion of the legacy servers: upstream removed `hl7_soap_server` and `hl7_rest_server`; the Rust crates are kept and tested, but **Compose now runs the LIMS ingress as `rest-server`** (`lims-soap-hl7-server`, `rest-server-lims.env`), because the legacy SOAP server stamps no `MessageType` and the new subscription filters need it, which the compose run showed. **Run, both pass (269 s):** `the_lims_soap_flow_reaches_its_topic` (now an `A31` variant, since the sample is an `A28`) and the new `the_lims_flow_writes_a_queue_id_update_row` (SOAP to a `QueueIdUpdate` row in SQL Edge) | `10-senders.md` §7.8 |
| `#446` `mock_db_receiver` (found while reading it) | Upstream's README says the real WRRS `dbo.prQueueMessage` signals rejection with `RETURN 55555` and no SQL error, and that its `db_sender` ignores return codes, so a rejected message is completed unstored. **Deviation:** `db-sender` reads the return code (`DECLARE @rc INT; EXEC @rc = …; SELECT @rc;`); non-zero or missing is Fatal, dead-lettered with the code only. `local/sql/init-drs-db.sql` gains `SCENARIO-REJECT`/`-ERROR`/`-TIMEOUT` tokens. **Run against SQL Edge, 8 pass:** reject (nothing stored, runner recovers), raised error (fatal, 50001), command timeout (transient). **Assumption, unverified against production:** every non-zero code means not stored | `10-senders.md` §7.3a |
| `8a7f6f3` tester `TEMP` samples | `integration-hub-tester` `proms` plugin gains `SURGERY-PERF`, `SURGERY-DN`, `PREOP-VIS`, `PREOP-AR` (ten samples); the transformer already routed those codes, so the earlier blocker was stale. NHS numbers moved to the `999` test range (checksum-valid). Upstream's field values are placeholders pending real WPAS payloads. Test `proms_builds_a_bundle_for_every_supported_event_code` covers all ten | `integration-hub-tester-component-preview.md` §4.5 |
| PROMS referral rework: `c074825` (#423, second half), `2ab0b66` (#435 foundation), `ef9ca9d` (#437), `662b60b` (#438), `58a7809` (#439), `e15fc89` (#440), `bb13f36` (#447), `f7f9c5b` (reference data) | `xml-fhir-proms-transformer`: the Referral bundle moved to the Promptly WPAS Integration IG. New seven-slot shape (referrer `Practitioner`, consultant `PractitionerRole` and `Practitioner`, `Organization`; **no `Location`**), IG profiles on every Referral resource and `Bundle.meta`, lowercase event code and no `definition`, `ServiceRequest.code` is the pathway and `occurrenceDateTime` a plain date, `requester`/`performer` are Practitioners, specialty only for the 87 national codes, practitioner identifiers under each board's own system (Betsi under `central-pas-identifier`; none for an unknown board), `Organization` by the board's ODS code, `Patient` title prefix back and `name.use` gone, no NHS-number verification on the IG patient, spoken language `9` omitted, gender `I` is `other`, full Swansea name. **Verified by regenerating the golden corpus from the Python at HEAD (`uv`, isolated environment, nothing written to the Python repo) and diffing whole bundles: all 18 equal.** The old per-clause tests (`revised_mapping.rs`) were rewritten to the new clauses. The tester's four `TEMP` PROMs samples were ported afterwards | `16-proms-transformer.md` §3, §5.2.0, §10.6 |

## Not yet ported
| `62b8c34`, `349351a` server side | `hl7-server`: `ack::build_nack`, `build_generic_nack`, `Rejection::ack_code` (`AR` validation / `AE` everything else), `Pipeline::nack`; oversized and non-UTF-8 frames get a generic `AE`. Deviation: `MSA-3` delimiters are escaped | `07-hl7-server.md` §4.3–§4.3.4 |
| `330f1a7` | `hl7-mock-receiver`: `reject` trigger answers `AR`, beats `fail` | `11-mock-receivers.md` §1.1 |
| `bd6c697` | Already true: `hl7-sender` `probe` (then `is_stale`) treats a socket error as closed | none needed |

### LIMS ingress moved to a topic

*Superseded by `#455`: the topic is now `local-inthub-lims-hl7-input`, the session `lims-soapserver`, and the classifier hop is gone; see `01-architecture.md` §2.1.3a and the `#455` row of the table above.*

Upstream's `local-inthub-lims-transformer-ingress` is a topic with three
subscriptions. Done here: emulator config copied exactly (queue removed; the
`buswatch` queue floor drops from eight to seven), `lims-soap-hl7-server.env`
and `rest-server-lims.env` use `EGRESS_TOPIC_NAME` with session `lims-to-mpi`,
new `lims-mpi-hl7-sender` (upstream `lims-mpi-hl7-sender.env`), and the
`lims-to-wrrs` / `lims-to-trrr` profiles start `hl7-soap-server`. The code
already supported topic egress (`hl7-soap-server`, and `rest-server` via the
shared `Identity`); tests were added for `rest-server`. Deviation: upstream's
TRRR sender uses session `lims-soapserver`, which nothing publishes, so ours
uses `lims-to-mpi` (`01-architecture.md` §2.1.3a).

### Left on the shared queue on purpose

`8c1d012` also moved the shared `local-inthub-mpi-sender-ingress` (PHW,
ChemoCare, PIMS and WDS to MPI) from a queue to a topic. Not done: a queue
and a topic cannot share a name, and `ihb-e2e`'s `phw_to_mpi` and `in_compose`
fixtures and `spec/18` §5.3 are written against the queue. Doing it means
changing those emulator-backed tests, which need a broker (`01-architecture.md`
§2.1.4). The `hl7-sender` side is already ready (`INGRESS_ACCEPT_ANY_SESSION`).

### Cross-cutting behaviour changes to existing crates

| Upstream | What changed | Rust crate |
| --- | --- | --- |
| `servicebus_client_factory.py` | **`MESSAGE_STORE_ENABLED` now defaults to `false`** (was `true`). `session_id` on a store event may be `None` and is sent as `""`. Rust does not read the variable at all today (`spec/02` §2.1.2 describes it; the code keys off `MESSAGE_STORE_QUEUE_NAME`). Needs a decision, because flipping the default changes what a deployment with the queue name set does | `hl7-server`, `hl7-soap-server`, `hl7-sender`, `soap-sender` |
| `387b20a` | `hl7-soap-server` requires `MESSAGE_STORE_QUEUE_NAME` today; upstream status unchecked | `hl7-soap-server` |
| `c17b134`, `15a751f` | New `hl7_message_processor` library: XSD-structure validation, trigger/structure map; `hl7_validation` gains `2_5_1`, `2_6` schemas and per-flow dictionaries | `ihb-validation` |

### Services with no Rust equivalent

| Python | Size (src / tests, lines) | Notes |
| --- | --- | --- |
| `senders/hl7_subscription_sender` | 562 / 946 | Rust `hl7-sender` already builds a binary of this name; **verify it matches the new behaviour** |
| `senders/soap_subscription_sender` | 486 / 240 | As above, for `soap-sender` |
| `mock_receivers/hl7_topic_mock_receiver` | 328 / 301 | |
| `transformers/hl7_core_reference_transformer` | 235 / 361 | |
| `transformers/hl7_wds_transformer` | 80 / 55 | |
| `shared_libs/wrds_service` | 293 / 302 | |

## Known pre-existing gate failures (not caused by this work)

*(Resolved: those `assert_is_empty` lints and the later `--all-features`
Clippy lints in `db-sender`, `message-store-service` and `buswatch` are fixed,
so `cargo clippy --workspace --all-targets --all-features -- -D warnings` passes
cleanly.)*

## Port of `9e797ac..HEAD`: lookup service, PIMS and style leftovers

| Upstream | Rust | Spec |
| --- | --- | --- |
| `2a220e3` (#426) lookup_service auth Phase 1.5, DEV/TST trial switch, seed layout | `lookup-service`: `security` (bearer RS256 verifier, Easy Auth principal, roles, CSRF), `jwks` (cached key set, blocking HTTPS), `Config` auth settings with the fail-closed rules, `SeedLocation::None` default, `writes_disabled` replaced by 401/403/`csrf_failed`, page banner and CSRF fields, seed fixtures moved to `tests/fixtures/seed`, `local/lookup-seed`. Deviation: unknown-`kid` refresh limited to one per 30 s. **Not ported:** `lookup-build.yml` ADO definition (the crate has none, `20` §10.4) | `20-lookup-service.md` §2.7-§2.9, §7.0, §7.5, §8, §12 |
| `cd833d6` (#430) trust `X-Forwarded-Proto` | Nothing to change: pages link assets by path. Pinned by a test | `20` §10.6 |
| `c1d2a74` (#394, never ported) and `04b30e7` (#427) PIMS reference-data enrichment, topics, `MessageType` | `hl7-pims-transformer`: `reference_data` (blocking `http`/`https` client with urllib3 retry rules), `PimsTransformer`, `enrich_pid`, `egress_properties`; `ihb-transformer` gains `Transformer::egress_properties` and `PayloadTransformer::transform_payload_with_properties` (additive). `Pims.map` stays the unenriched mapping for the golden corpus and the tester. Compose: PIMS on topics, `pims-mpi-hl7-sender`, `lookup-service` in the `pims-to-mpi` profile | `09-transformers.md` §1.3.3, §5.10-§5.12 |
| `servers/hl7_server` `build_pims_properties` | Already true: the standard set carries `MessageType`; test added | `07-hl7-server.md` §6.2 item 5 |
| `shared_libs/hl7_message_processor` `converter.py` (omit unsupplied components), `message_fields.py` (`get_sendingapp` etc.) | **Not applicable**: the hl7apy-to-XML converter is not ported (see above), and the accessors have no Rust caller | none |
| `fc7f39f` (#455) REST server secondary WRRS destination | `rest-server` `generic` pipeline: optional `WRRS_QUEUE_NAME`/`WRRS_TOPIC_NAME` with `WRRS_EGRESS_SESSION_ID`, `WRRS_WORKFLOW_ID` (required once one is named, all errors together) and `WRRS_TRIGGER_EVENTS` (default `A31,A40`); a listed trigger is sent to it after the primary send with the WRRS session and workflow, same correlation id. A WRRS failure is a 500, as upstream. 8 new tests (config and processor). **Not run** against a broker: no environment here configures it | `19-rest-servers.md` §9.7 |

## 17–20 November: `#458`–`#465` and `5673db8`

| Upstream | Rust | Spec |
| --- | --- | --- |
| `#462` WCRS `update_identifier` handler (and its multi-patient refusal) | `db-sender`: `ProcedureType::UpdateIdentifier`, `idupdate::plan_update_identifier`, `ids::count_segments`, `SqlRunner::execute_update_identifier`; tests in `ids`, `idupdate`, `processor`, `config`, `db` | `10-senders.md` §7.9 |
| `#458` `db_sender_trrr` (`NHS_ID_UPDATE` and `MERGE`) | **Not a new crate**: `DB_PROCEDURE_TYPE=trrr` plus `TRRR_MAPPING_TYPE`, module `trrr.rs`, `SqlRunner::execute_trrr`; the one `db-sender` image serves both instances, as `§7` intended. The TRRR build pipeline was not ported at first (same image), and has been since: `db-sender-trrr`, §7.10.0. Local: two emulator subscriptions, `trrr-dbsender.env`, `trrr-merge-dbsender.env`, services under profile `lims-to-trrr`, `sql/init-clinical-results-db.sql`. **Deviation:** upstream's default DB credentials (`TRRR`/`trrr`) and server name are not defaults here | `10-senders.md` §7.10 |
| `#458` `convert.py` nested separator fix (`xml_to_er7`) | No port: the converter is the `hl7-2` crate's. Its tests ported to `ihb-validation` as pins (`internal_empty_components_are_kept…`, `subcomponents_are_joined_with_an_ampersand`, `the_assigning_authority_survives_a_round_trip`); they pass | `06-validation.md` |
| `#465` `SourceSystem` from the first component of `MSH-3` | **Defect found here too**: `read(msg, "MSH-3")` returns the composite (`COMP_APP^1.2.3.4^ISO`). `ihb_fields::source_system` (`MSH-3.1`, else `MSH-3`) used by `hl7-server` and `hl7-rest-server`; tests in both | `07` §6, `19` §3 |
| `#460`/`#459` return code of the procedure | Already ported (`09cfd3b`, `check_return_code`) | `10` §7.3a |
| `#461` dashboard performance and Cosmos fixes | Cosmos back-off only: `cosmos_store::Backoff`. The rest is Python-server specific (see the spec) | `15-dashboard.md` §5.6.4 |
| `#463` local WCRS flow, NDR mock | Ported (the SOAP server and XML sample here were **replaced by `hl7-server` and ER7 under `#466`**, below): the PMS topic with its two subscriptions (`local-inthub-pms-wcrs-sender-sub` filtered `MessageType = 'A40' AND SourceSystem = '140'`) in `ServiceBusEmulatorConfig.json`; `pms-soap-hl7-server` (the generic `rest-server`, `rest-server-pms.env`, host port 8086) and `wcrs-idupd-dbsender` (`wcrs-idupd-dbsender.env`) under the `cav-pms-to-wcrs` profile; `sql/init-ndr-db.sql` (NDR, `IdentifierUpdate`, `spUpdateIdentifier`); the XSD-valid sample `sample_messages/cav-pms-to-wcrs.sample.xml`. **Not run** (no Podman VM). The upstream release entry is not needed: the one `db-sender` image serves it. The `mock-db-receiver` edits do not apply: the local stack uses SQL Edge | `10-senders.md` §7.9 |
| `#464`, `5673db8` | `#464` is the Python mock DB receiver (not applicable, SQL Edge). `5673db8`: the six `dictionary.json` files are **byte-identical** to `crates/ihb-validation/schemas/*/dictionary.json`; `hl7_mock_receiver_rust` is this workspace's `hl7-mock-receiver`; `hl7apy_fidelity` fixes an hl7apy `Decimal` re-render (`03` became `3`), which this parser does not do, pinned by `ihb-fields::numeric_looking_values_keep_their_text` | `06-validation.md` |

**Not run.** The gate, the `lims-to-trrr` Compose flow and the SQL Edge tests
(`--features sqlserver`) were not run for this batch; the unit tests of the
touched crates were. `spUpdateIdentifier`'s parameter widths are unknown, so
§7.8.1's truncation check is not applied to it (`10-senders.md` §7.9).


## 23–27 November: `#466`, `#468`, `#479`, `#482` (local stack)

| Upstream | Rust | Spec |
| --- | --- | --- |
| `#466` (`8008e0d`) PMS on `hl7_server` (MLLP) instead of the SOAP receiver | Nothing to change in `hl7-server`: the `phw` flow, `SENDING_APP=140`, and a topic egress already do it. Three tests in `crates/hl7-server/tests/ordering.rs` pin it (A28 and A40 carry `SourceSystem=140` and `MessageType`; another sender is refused and nothing is forwarded). Local: `pms-hl7-server` (port 2585, `pms-hl7-server.env`) replaces `pms-soap-hl7-server` and `rest-server-pms.env`; `pms-mpi-hl7-sender` added; profile `pms-to-mpi` (the SOAP profile name `pms-soap-to-mpi` never existed here); session id `pms-to-mpi` also in `wcrs-idupd-dbsender.env`; the two PMS samples are ER7 (`*.sample.hl7`), the XML one is deleted | `07` §3, §6 |
| `#468` CAV PMS to WRRS | Topic subscription `local-inthub-pms-wrrs-sender-sub` (`MessageType = 'A40' AND SourceSystem = '140'`), `pms-wrrs-idupd-ca` (the one `db-sender` image, `queue_id_update` on `dbo.prQueueIdUpdate` in `DRS`), profile `cav-pms-to-wrrs`, sample `cav-pms-to-wrrs.sample.hl7`. **Not run.** The release entry is not needed | `10` §7.8 |
| `#479` retired shared HL7 Sender in `release-apps.yml` | Not applicable: there is no `release-apps.yml` here, and the build pipelines are unchanged | none |
| `#482` Compose fixes | Ported where this stack has the same fault: `fhir-sender` waits for `promptly-mock-receiver` to be healthy (TCP probe, not `/health`: a distroless image has no `curl`), `pims-hl7-transformer` waits for `lookup-service`, `cosmos-emulator` gets its `/ready` check, and `wpas-rest-server.env` says `PEER_SERVICE="PROMPTLY"`. **Not applicable**: the sqledge entrypoint (this stack never had it), the 8085/8086 clash (nothing else here uses 8086 now that the PMS REST server is gone), the `everything` and `rest-to-mpi` profiles (neither exists here) | `18` §5 |
| `#474`, `#477` | CI triggers and Python quality tooling: not applicable | none |

**Run, 2026-11-29** (images rebuilt first; emulator and SQL Edge, one profile at a time; SQL Edge published on 1435 because 1433 was held by an unrelated container, and `init-drs-db.sql` / `init-clinical-results-db.sql` applied by hand with the host `sqlcmd -N disable`, go-sqlcmd cannot parse Edge's TLS certificate):

- `pms-to-mpi`: the A28 sample to `pms-hl7-server` :2585 returned `MSA|AA`; `pms-mpi-hl7-sender` delivered it to the topic mock, which acknowledged it. Pass.
- `cav-pms-to-wrrs`: the A40 sample returned `MSA|AA`; `QueueIdUpdate` in DRS holds old `U692047`, new `U363137`, authority `140` (`dbo.prQueueIdUpdate`). Pass.
- Not run: `cav-pms-to-wcrs` (changed only by the session id; run 2026-12-24, see `#488`), the lookup, dashboard and WPAS profiles.

## `#467` LIMS TRRR mapper and per-board senders (`1c2d314`)

| Upstream | Rust | Spec |
| --- | --- | --- |
| New `transformers/lims_trrr_mapper` (two instances: NHS-ID update and merge) | New crate **`lims-trrr-mapper`** (library and binary): `mapping` (`#458`'s `trrr.rs`, moved out of `db-sender`, plus `to_json`), `msh` (shared in `ihb_fields::msh`), `processor`, `main_loop`. Registered in the workspace, the `xtask` member list, and `pipeline-ado/limstrrrmapperrust-build.yml` plus its `build-apps.yml` stage (ACR name `limstrrrmapper`, as upstream). 35 unit and 6 doc tests. **Deviation:** `WORKFLOW_ID`, `MICROSERVICE_ID`, `HEALTH_BOARD`, `PEER_SERVICE` are required (upstream defaults them) | `09` §11 |
| `db_sender_trrr`: body is the mapper's JSON (`request_payload.py`), one procedure `dbo.spProcessIdUpdate` for both types, logs by `MessageControlId`/`MessageType` properties | `db-sender`: `trrr.rs` is now `parse_request` (`InvalidPayload`); `ProcedureType::Trrr` carries no mapping; `TRRR_MAPPING_TYPE` and `db_sender_trrr_merge` removed; default procedure `dbo.spProcessIdUpdate`; `processor::trrr_log_info` stands in for the MSH. The `#458` mapping tests moved to the new crate | `10` §7.10 |
| Per-board TRRR senders ABMU/ABHB/BCU/CT/CAV/HD, board subscriptions, `lims-to-trrr-update/-merge/-mllp` profiles | Topic `local-inthub-lims-trrr-mapped` with six session subscriptions; the two LIMS subscriptions renamed `…-lims-trrr-nhsid-mapper-sub` / `…-merge-mapper-sub`; `lims-trrr-{nhsid,merge}-mapper.env`, `trrr-<board>-dbsender.env`; services `lims-trrr-*-mapper`, `trrr-<board>-dbsender`; profiles as upstream (the emulator's connection quota); `lims-trrr-hl7-sender` moved to `lims-to-trrr-mllp`; `sql/init-clinical-results-db.sql` now defines `dbo.spProcessIdUpdate` and drops the old procedures. `trrr-dbsender.env`, `trrr-merge-dbsender.env` deleted | `09` §11.2, `10` §7.10 |
| Release entries, `pr-validation`/`code-coverage` additions, unittest conversion | Not applicable: no `release-apps.yml` here; the gate covers the workspace; the board senders use the one `dbsender` image | none |

**Run, 2026-11-29** (against the Service Bus emulator and SQL Edge):

- `lims-to-trrr`: a LIMS `A31` with an NHS number gave one `TRRRIdentifierUpdate` row (LIMS id to NHS number) from `NHS_ID_UPDATE`; a LIMS `A40` gave one `TRRRIdentifierMerge` row (`U692047` to `U363137`, authority `328`) from `MERGE`. Pass.
- `lims-to-trrr-update` and `-merge`: one message gave six rows, one per board sender. The board subscriptions carry no filter, as upstream. Pass.
- `lims-to-trrr-mllp`: the `A31` reached the topic mock receiver through `lims-trrr-hl7-sender`. Pass.
- `ihb-bus --features emulator`: 8 of 8 pass (506 s).
- The A40 envelope was the old CAV merge sample with `MSH-3` and both identifiers' authority set to `328`, since this repository has no LIMS A40 sample.

**Still not run:** `ihb-sql`, `message-store-service`, `message-replay-job` and
`db-sender` `--features sqlserver` against a live database (`MSSQL_TEST_HOST` /
`MSSQL_TEST_PORT` and `SQL_PORT` on `ihb-sql` now allow pointing them at a
non-1433 port when port 1433 is occupied); anything against real Azure Service
Bus or Log Analytics (no credentials); the dashboard's new KQL.

## `#488` CAV PMS merges to TRRR (`578a829`)

**Ported 2026-12-24**: the topic `local-inthub-cav-trrr-id-update`, the filtered
subscription of the PMS topic, two `.env` files, the sample and the profile
`cav-pms-to-trrr` ([`spec/09`](../spec/09-transformers.md) §11.8). Not ported:
publishing with the inbound `message_id` (§11.5 there says why); the rollback when
`db-sender` closes, which a dropped connection already does; the release entries,
which are in the Hub's own pipeline.

**Run, 2026-12-24**, by the new Compose test
`every_cav_pms_merge_reaches_its_database`: the A40 samples of `cav-pms-to-wcrs`,
`cav-pms-to-wrrs` and `cav-pms-to-trrr` each became the expected row in `NDR`,
`DRS` and `Clinical_Results`. Pass.

## Upstream commits after `#488`, to `#536` (`9411113`, 2026-12-23)

Listed from a fresh clone on 2026-12-23. The local reference copy had stopped at
`#493` (3 December), so comparisons "with the current Python" before this date
were with that copy.

| Upstream | Summary | Status |
| --- | --- | --- |
| `#519` (`f5f4ecf`), `#535` (`da4d287`), `#506` (`54c4b1a`) | FHIR sender: never resend after a `202`; a `404` from the status URL is unconfirmed; read `statusUrl` and the status wrapper | **Ported 2026-12-23.** `fhir-sender`, [`spec/10`](../spec/10-senders.md) §8.1a, §8.2a, §8.2b, with two deviations |
| `#525` (`bc616f4`) | `DateDeath` and `ReasonDeath` normalised | **Ported 2026-12-23.** `ihb-fields`, `hl7-server`, `hl7-rest-server`, [`spec/03`](../spec/03-message-bus.md) §4.1a |
| `#536` (`9411113`) | Log redaction masks text that is not a segment name | **Ported 2026-12-23.** `hl7-2-redact` 0.2, [`spec/04`](../spec/04-observability.md) §2.7a |
| `#520` (`e079a59`) | Log every `OperationOutcome` issue in full | **Not ported, on purpose**: the text can quote the patient ([`spec/10`](../spec/10-senders.md) §8.6) |
| `#523` (`907f243`), and the flow settings before it | Core reference transformer: triggers, reference types, systems and receiver set per flow, for WDS to CDR | **Ported 2026-12-24.** [`spec/09`](../spec/09-transformers.md) §8.7a |
| `#512`, `#514`–`#517`, `#532`–`#534` | PROMs transformer: Surgery, Inpatient, To Come In, Discharge and Cancelled bundles to the WPAS IG; `basedOn`; GP `gmpNumber`; `Appointment.start` required | **Ported 2026-12-24.** [`spec/16`](../spec/16-proms-transformer.md) §10.7, compared with the Python on 390 payloads. `ultra7`'s event-code list came with `#489` |
| `#531` (`ed0859a`) | `soap_sender`: topic ingress, accept any session, `REPLAY_SESSION_ID` | **Ported 2026-12-24.** [`spec/02`](../spec/02-configuration.md) §6.3.1 |
| `#503` (`8ff5916`) | WDS to CDR: `rest_sender` replaces `fhir_sender`, with the CDR profile, RS512 token requests, topic ingress and `REST_*` names; the CDR mock | **Ported 2026-12-24.** `fhir-sender` is now `rest-sender` and its image `restsender`, as upstream; `FHIR_*` names still work. [`spec/10`](../spec/10-senders.md) §8.3a, §8.7, §8.9, [`spec/11`](../spec/11-mock-receivers.md) §3.11. Not run against the CDR. Compose profile `wds-to-cdr`, with a topic of its own because `…-mpi-sender-ingress` is a queue here ([`spec/01`](../spec/01-architecture.md) §2.1.5). The flow is on the dashboard ([`spec/15`](../spec/15-dashboard.md) §3.1.3) |
| `#518` (`a2e476e`), `#530` (`2c7d6d4`) | A shared lookup client with an Entra token; core reference through the lookup service | **Ported 2026-12-24.** New crate `ihb-lookup`, used by the PIMS and core reference transformers. [`spec/20`](../spec/20-lookup-service.md) §13, [`spec/09`](../spec/09-transformers.md) §5.10.4, §8.5a. A token is sent only over `https`. Not run with a real identity |
| `#498` (`526e6a7`) | A send that timed out three times returned as if it had worked, and the message was lost | **Not affected.** `LiveSender::send` returns the error; [`spec/03`](../spec/03-message-bus.md) §3.2.3 now says it must |
| `#500` (`f90090b`) | WDS dead-letters an unsupported trigger at once; `hl7_message_processor` refuses a message it cannot parse | **Ported 2026-12-24** for WDS, [`spec/09`](../spec/09-transformers.md) §1.6a. The second half never applied: an unparseable message is already refused |
| `#502`, `#505` | Receiver links kept open; receivers apart from sender recovery; a drained session let go after 1 s | The 1 s wait **ported 2026-12-24** ([`spec/03`](../spec/03-message-bus.md) §5.1.5d). The rest was already so (§1.4a, §5.1.3) |
| `#499`, `#504`, `#507`, `#508` | REST body limit while streaming; MLLP buffering without rescans; no temporary files; schemas and senders ready before the first message | **Not affected.** Bodies are capped as they arrive, frames are rescanned only when a control byte arrives, nothing is written to disk, and senders open at start. A flow dictionary loads on first use in under 1 ms (release build, measured 2026-12-24) |
| `#490`–`#493`, `#521`, `#522`, `#524`, `#526` | Dashboard: overview redesign, help pages, Welsh chart text, threshold inputs, `SeverityLevel` | **Ported 2026-12-24** where there is a counterpart; [`spec/15`](../spec/15-dashboard.md) §10.8 has each one. The port also found that nine flows were missing from our dashboard and that LIMS had an id nothing sends (§3.1.2) |
| `#489` (`855f548`), `#509` | `ultra7`: message validation; Python lint | **Ported 2026-12-24**: `ultra7 validate` and `send --validate`, [`spec/ultra7`](../spec/ultra7-test-message-sender.md) §11. `#509` has no counterpart |
| `#497` (`6ae076f`) | Every MLLP flow delivers to the topic mock receiver | **Ported 2026-12-24.** [`spec/11`](../spec/11-mock-receivers.md) §5.6. The port found that `lims-to-mpi` did not start the mock its sender calls ([`spec/18`](../spec/18-deployment.md) §5.2.5) |
| `#528` (`1f4fc12`) | `MOCK_ERROR` in the WCRS and TRRR mock procedures | **Ported 2026-12-24.** [`spec/10`](../spec/10-senders.md) §7.9a |
| `#511` (`1abe901`) | `promslens`: PROMs Bundle to WPAS XML and back | **Ported 2026-12-24** as a terminal tool, `crates/promslens`, [`spec/promslens`](../spec/promslens.md). It runs the transformer to find which field feeds which, where upstream keeps a table. Same fields as upstream on 16 Bundles, but for `<pathway>`, which upstream loses on every event after a referral (its §3.4) |
| `#494`, `#510`, `#513`, `#527`, `#529`, `3d2aaeb` | Agent skills, their release pipeline, `uv` flags, a local commit | Not applicable |

The captured outputs were replayed through the Python at `9411113`: PHW (2),
ChemoCare (9), PIMS with its looked-up fields (5, `python-enriched.json`) and XML
to ER7 (11) are all unchanged.

## Reference checkout review, 2026-12-28

The remote `main` still points to `9411113` (#536). The sibling checkout
has one additional local commit, `ac16e83` (`Add validation`). It adds a
Rust mock receiver, a numeric fidelity helper for `hl7apy`, generated
dictionaries, a regeneration script and tests. No production module in
that checkout installs the helper. Keep the PIMS lookup behaviour in
[`spec/09`](../spec/09-transformers.md) §5.10.1a.

All 31 XSD files in the six flow groups match byte for byte. The
`dictionary.json` copies alongside them match the sibling. Comparing
the dictionaries embedded by Rust separately, all types, segments and
structures match. The generator descriptions differ. For PIMS, the
sibling script applies the same aliases to every flow. Rust maps A04,
A08, A28 and A31 to ADT_A01 and keeps ADT_A40 distinct from ADT_A39
(`xtask/src/main.rs`, `PIMS_ALIASES`).
