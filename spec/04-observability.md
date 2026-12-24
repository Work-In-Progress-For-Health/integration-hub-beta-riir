# 04 — Observability

Event logging, PII redaction, metrics, tracing, and trace propagation.
Implemented by `crates/ihb-telemetry`.

Reference implementation:
`Integration-Hub-Beta/shared_libs/event_logger_lib/`,
`Integration-Hub-Beta/shared_libs/metric_sender_lib/`,
`Integration-Hub-Beta/shared_libs/otel_lib/`.

Every name in this document — event types, metric names, dimension keys,
field names — is consumed by Log Analytics queries, by the NOC dashboard,
and by the alert rules in `Integration-Hub-Beta/docs/ALERT_STRATEGY.md`.
**They MUST NOT change.**

---

## §1 Events

### §1.1 Event types

`event_logger_lib/log_event.py :: EventType`. Serialised as the exact
strings below.

| Value | Emitted when |
| --- | --- |
| `MESSAGE_RECEIVED` | A message arrives at a component |
| `MESSAGE_PROCESSED` | A component finished with a message successfully |
| `MESSAGE_SENT` | Reserved; emitted by no current component |
| `MESSAGE_FAILED` | A component could not process a message |
| `VALIDATION_SUCCESS` | A validation step passed |
| `VALIDATION_FAILED` | A validation step failed |

### §1.2 Event shape

`event_logger_lib/log_event.py :: LogEvent`, flattened into the log record's
structured fields.

| Field | Type | Notes |
| --- | --- | --- |
| `workflow_id` | string | `WORKFLOW_ID` |
| `microservice_id` | string | `MICROSERVICE_ID` |
| `event_type` | string | §1.1 |
| `timestamp` | string | RFC 3339, UTC |
| `message_content` | string | **Redacted** per §2 unless redaction is disabled |
| `validation_result` | string? | Human-readable outcome |
| `error_details` | string? | Present on `MESSAGE_FAILED` |
| `correlation_id` | string? | Absent when unknown; never the literal `N/A` |
| `otel_trace_id` | string? | 32 hex characters, when a span is active |
| `otel_span_id` | string? | 16 hex characters, when a span is active |

§1.2.1 The log message text is the literal `Integration Hub Event`. When
telemetry export is disabled the whole event is rendered into the message
text as `Integration Hub Event: {…}`; when enabled it is the message text
plus structured fields. Log Analytics queries match on this string.

§1.2.2 An event whose emission fails MUST log the failure at error and
re-raise (`event_logger.py :: _send_log_event`), because a component that
silently stops producing audit events is worse than one that crashes.

§1.2.2a **In Rust this clause is vacuous, and deliberately so.** Emission is
a `tracing` macro call, which cannot fail: there is no fallible step to
catch and nothing a caller could do if there were. The Python's `try`/
`raise` existed because `configure_azure_monitor` could throw during a log
call. `ihb-telemetry` initialises the exporter once, from one place
(§6.5), so that failure mode does not exist on the emission path. The intent
of §1.2.2 — never silently stop producing audit events — is met by
construction rather than by error handling.

§1.2.3 **`MESSAGE_FAILED` and `VALIDATION_FAILED` are logged at error, and
every other event at info**, as `event_logger.py` does. Most services default to
`LOG_LEVEL=ERROR` ([`02-configuration.md`](02-configuration.md) §2). Every event
used to be emitted at info, so under that default no failure event reached the
log, and the alert rules that match on `MESSAGE_FAILED` had nothing to match
(found 2026-12-22 with the default filter). Test:
`a_failure_event_survives_a_log_level_of_error`
(`crates/ihb-telemetry/tests/emitted_events.rs`).

### §1.3 The event API

`ihb-telemetry::events::EventLogger` MUST expose:

| Method | Event type |
| --- | --- |
| `log_message_received(content, validation_result?, correlation_id?)` | `MESSAGE_RECEIVED` |
| `log_message_processed(content, validation_result?, correlation_id?)` | `MESSAGE_PROCESSED` |
| `log_message_failed(content, error_details, validation_result?, correlation_id?)` | `MESSAGE_FAILED` |
| `log_validation_result(content, validation_result, is_success, correlation_id?)` | `VALIDATION_SUCCESS` or `VALIDATION_FAILED` |

---

## §2 Redaction

`event_logger_lib/redaction.py`. This section is a patient-safety
requirement; see [`index.md`](index.md) §0.8.

§2.1 Redaction is **on by default** and is disabled only by
`HL7_LOG_REDACTION_ENABLED` resolving to false.

§2.2 The redaction mask is the literal `***`.

§2.3 **Empty or whitespace-only input is returned unchanged.**

§2.4 **Input that is not a recognisable ER7 message MUST be replaced
entirely by the mask.** Recognisable means: after normalising `\n` to `\r`
and dropping empty segments, the first segment starts with `MSH` and is at
least 4 **characters** long — characters, not bytes; see §2.5a. Anything else — JSON, XML, a fragment, a partial
frame — is masked whole, because its content is unknown.

§2.5 For a recognisable message, the field separator is taken from the
fourth character of the `MSH` segment, not assumed to be `|`.

§2.5a **The separator is the fourth *character*, not the fourth byte.**
Taking it as a byte panics when that byte falls inside a multi-byte
character, which `MSH` followed by any non-ASCII character produces. Found
by fuzzing in seconds with a five-byte input
([`17-testing-and-quality.md`](17-testing-and-quality.md) §10.5); an ingress
server reads whatever arrives on a socket, so a five-byte frame must not be
able to stop one. A header with fewer than four characters is masked whole
per §2.4.

§2.5b **A header with unusable delimiters is not a header, and the message is
masked whole.** The separator cannot be a letter, a digit, white space or a
control character, and `MSH-2` must be one to five punctuation characters. Read
as a separator, a space after `MSH` left the `PID` segment in one piece, and it
was logged. The Python has refused such a header since `#536` (`9411113`,
2026-12-23). It also wants four or five *different* encoding characters and an
ASCII separator, and masks a payload that starts with `BHS` or `FHS`; here those
are read as headers and only §2.6's fields survive.

§2.6 **MSH allow-list.** In the `MSH` segment, these HL7 field numbers are
retained verbatim; every other populated field is masked:

```
MSH-2  encoding characters      MSH-9   message type
MSH-3  sending application      MSH-10  message control id
MSH-4  sending facility         MSH-11  processing id
MSH-5  receiving application    MSH-12  version id
MSH-6  receiving facility
MSH-7  date/time of message
```

`MSH-8` (security) is **not** in the list and is masked. `MSH-1` is
structural: it is the separator itself and is reconstructed on join.

§2.7 In every other segment, the segment identifier is retained and all
fields are masked.

§2.7a **Text that stands where a segment identifier goes, and is not one, is
masked.** A line break inside a free-text field turns the rest of the text into a
"segment" whose identifier is the text, so a note continuing with a name, a date
of birth and an NHS number was logged in full (reproduced 2026-12-22 with
synthetic data in both implementations). Fixed in the Python by `#536` and here by
`hl7-2-redact` 0.2. The two differ in what counts as an identifier, and neither
keeps free text:

| Line | Python | Here |
| --- | --- | --- |
| `LEE\|x`, `ZPD\|x`: the right shape, not a name HL7 defines | `LEE\|***` | `***\|***` |
| `NTE`: a defined name with no separator | `***` | `NTE` |
| `Some text\|x` | `***` | `***\|***` |

No sample message has a `Z` segment. If a real flow does, name it with
`Policy::keep_segment_name`.

§2.7b **Only a batch has later headers.** In a message that starts with `MSH`, a
later `MSH` line may be a line of a note, so all its fields are masked. After
`BHS` or `FHS`, a later `MSH` with the same encoding characters keeps §2.6's
fields. **Deviation from the Python**, which keeps them for any later `MSH` with
usable encoding characters.

§2.7c Compared with the Python at `9411113` on 60,000 generated messages
(2026-12-23): §2.5b, §2.7a and §2.7b are the only differences, and no planted name
or number survived below the header in either. Tests:
`text_in_the_place_of_a_segment_name_is_masked`,
`a_header_with_unusable_delimiters_is_masked_whole`,
`only_a_batch_keeps_the_routing_of_a_later_header`
(`crates/ihb-telemetry/src/redact.rs`).

§2.8 **An empty field stays empty.** Only a populated field becomes `***`.
This preserves field positions so a reader can see the shape of a message
without seeing its content.

§2.9 Segments are rejoined with `\r`.

§2.10 Worked example — the input

```
MSH|^~\&|252|252|100|100|20260729095037|SEC|ADT^A28^ADT_A05|MSG1|P|2.5
PID|1||B0000010612^^^328^PI||SURNAME^FORENAME||20010909|M
```

redacts to

```
MSH|^~\&|252|252|100|100|20260729095037|***|ADT^A28^ADT_A05|MSG1|P|2.5
PID|***||***||***||***|***
```

§2.11 A future extension to JSON and XML payloads is anticipated but **not
specified**; until it is, a non-ER7 payload is masked whole per §2.4.

### §2.13 Open finding — `MSH-10` can carry an NHS number

**Status: inferred from test messages, not confirmed against live PHW traffic.
Reproduce as-is, and have it checked. Do not change unilaterally.**

`MSH-10` (message control id) is on the §2.6 allow-list, on the reasonable
assumption that a control id is an opaque identifier. For the **PHW flow it
may not be**. In `local/sample_messages/phw-to-mpi.sample.hl7`:

```
MSH-10  = 202505052323364444444444
          └── 20250505232336 ─┘└ 4444444444 ┘
            date and time?         NHS number
PID-3   = 8888888^^^252^PI~4444444444^^^NHS^NH
```

The Python's own tests hold a second PHW message of the same form
(`phw-valid-message.hl7`: `20250505232332` then `6666666666`, with that NHS
number in `PID-3`). In both, the first 14 digits read as a time four seconds
after `MSH-7`. The other five sample flows show nothing like it.

**What that does and does not show.** Two different messages agreeing is
unlikely to be chance, so PHW probably builds the control id from a timestamp
and the patient's NHS number. But both messages are synthetic, nobody here has
seen a live one, and no document found describes the convention. An earlier
version of this section stated it as fact. If it is true, the NHS number
survives redaction and reaches Azure Monitor whenever a PHW message is logged.

**What this specification requires today:** the Rust reproduces the Python
exactly, including retaining `MSH-10`. Narrowing the allow-list would change
what is logged, break Log Analytics queries that join on `MSH-10`, and do it
during a cutover, when a behavioural difference is the last thing anyone
needs to be diagnosing.

**What is owed, first:** a check of a few live PHW messages by someone
authorised to see them: do the last ten digits of `MSH-10` match the NHS number
in `PID-3`? The answer is a yes or a no, and no patient data needs copying. If
no, this finding closes.

**If yes,** it is a live data-protection question about the Python in
production now, not a rewrite decision. It goes to the Hub team and information
governance with the options — leave it, mask `MSH-10` for the PHW flow only, or
ask PHW to change the convention — and this section records their answer.

Until then the tests in `ihb-telemetry` document the behaviour rather than
asserting it is acceptable.

§2.12 `ihb-telemetry` MUST have a test that redacts a payload containing a
distinctive marker (an NHS number, a surname) and asserts the marker is
absent from the result, and a test for each of §2.3, §2.4, §2.6, §2.8.

---

## §3 Metrics

`metric_sender_lib/metric_sender.py`.

### §3.1 Instruments

| Name | Kind | Emitted by |
| --- | --- | --- |
| `messages_received` | counter, +1 | Ingress servers, on receipt |
| `messages_sent` | counter, +1 | Senders, on a positive acknowledgement |
| `retry_delay_seconds` | histogram, unit `s` | The receive loop, per [`03-message-bus.md`](03-message-bus.md) §5.4.4 |
| `messages_nack_ae` | counter, +1 | HL7 senders, on a recoverable negative acknowledgement (`MSA-1 = AE`, or an unrecognised code) |
| `messages_nack_ar` | counter, +1 | HL7 senders, on `MSA-1 = AR`; the message is dead-lettered |
| `messages_retry_attempt` | counter, +1 | HL7 senders, alongside `messages_nack_ae` |

§3.1.3 The three NACK counters carry the attributes `ack_code` (`UNKNOWN`
when there was none), `correlation_id`, `message_id` and `endpoint`
(`host:port`). Added upstream in `62b8c34`.

§3.1.1 A counter or histogram is created lazily on first use and cached by
name.

§3.1.2 Additional instruments MAY be added; existing ones MUST NOT be
renamed or change kind.

### §3.2 Dimensions

Every metric carries these four, always:

| Key | Source |
| --- | --- |
| `workflow_id` | `WORKFLOW_ID` |
| `microservice_id` | `MICROSERVICE_ID` |
| `health_board` | `HEALTH_BOARD` |
| `peer_service` | `PEER_SERVICE` |

§3.2.1 Per-call dimensions are merged over these and MAY override them.

§3.2.2 A dimension value MUST NOT be derived from message content beyond
what §3.1 lists. In particular no patient identifier, no name, and no
free-text field ever becomes a dimension — an unbounded dimension is both a
PII leak and a cardinality explosion.

§3.2.3 When a metric dimension is not configured, these defaults apply
(`message_receiver_client.py`): `unknown-workflow`, `unknown-microservice`,
`UNKNOWN`, `service_bus`.

### §3.3 When export is disabled

§3.3.1 With no `APPLICATIONINSIGHTS_CONNECTION_STRING`, a metric MUST be
logged at info as

```
Integration Hub Metric (local log): {key}={value}, attributes: {…}
```

so local runs and tests can assert on metric emission without a collector.

### §3.4 When export is enabled

§3.4.1 Every instrument of §3.1 is sent to the collector of §6.3.5, once a
minute, and is not logged.

§3.4.2 **Temporality MUST be delta.** A cumulative counter is sent every minute
whether it moved or not. The dashboard's "last sent" alarm reads the newest
`messages_sent` row ([`15-dashboard.md`](15-dashboard.md) §5.4), so with a
cumulative counter it would never go off, and the throughput chart, which adds the
rows up, would count each message again every minute. Checked 2026-12-24 with a
two-second interval: a flow with one message and then twenty idle seconds sent each
counter once.

§3.4.3 The `message_id` and `correlation_id` of §3.1.3 are **not exported**
(deviation 35). Each value would be a time series of its own, and `message_id` is
`MSH-10`, which can hold an NHS number (§2.13). The `MESSAGE_FAILED` event sent at
the same moment names the message.

---

## §4 Tracing

`otel_lib/otel.py`.

§4.1 `configure_otel(service_name)` is called once per process, before
anything else. It MUST be idempotent: a second call is a no-op returning
success.

§4.2 `OTEL_SERVICE_NAME` is set to `service_name` only when absent or blank.
A blank value in a container configuration MUST be replaced, not respected.

§4.3 With no connection string, a **no-op tracer provider with no span
processor** is installed. It MUST NOT be an in-memory exporter: the Python
learned this the hard way, because `InMemorySpanExporter` retained every
span for the process lifetime and leaked memory in long-running services.

§4.4 Every auto-instrumentation MUST be disabled. The Python disables
`azure_sdk`, `django`, `fastapi`, `flask`, `psycopg2`, `requests`, `urllib`
and `urllib3` because their per-call metric time series grew without bound
and cost measurable CPU over a container's lifetime. The Rust has no
auto-instrumentation to disable, but MUST NOT add HTTP or SDK
instrumentation to these services without a specification change.

§4.5 Every log record MUST carry `otel_trace_id` and `otel_span_id`. With no
active span they are `"0" * 32` and `"0" * 16` respectively — the zero value
is emitted, not omitted, because a Log Analytics join on a missing column
behaves differently from one on a zero value.

§4.5a **Implemented.** `ihb_telemetry::otel::current_ids` returns the
recording span's ids, and `EventLogger::emit` puts them on every record.
Both are lower-case hex of fixed width — 32 and 16 — so one column parses
the same way whether or not a trace was in progress.

The all-zero values (`NO_TRACE_ID`, `NO_SPAN_ID`) remain, and now mean
something specific: **there is no recording span**, because export is off or
the code is outside a handler span. That is information rather than a
failure — it says this record cannot be joined to a trace, instead of
pretending it can.

§4.5b A `traceparent` is produced **only** when there is a real trace to
name (`inject`). Propagating a header of zeros would make every
unrelated message appear to belong to one trace, which is worse than
propagating nothing: §4.6.3 already covers the receiving side of a message
that arrives without one.

### §4.6 Propagation

§4.6.1 On send, W3C trace context MUST be injected into a **copy** of the
application properties; the caller's map MUST NOT be mutated.

§4.6.2 On receive, the trace context is extracted from the application
properties and attached for the duration of the handler, then detached —
including when the handler fails.

§4.6.3 If tracing is on and no `traceparent` is present, the handler MUST log a
warning naming the message's `CorrelationId`, stating that this attempt will
appear under a new operation id, and pointing at `CorrelationId` as the way to
correlate attempts. The Python names the message id, which at an ingress is
`MSH-10` and can hold an NHS number (§2.13).

§4.6.4 Non-string property values MUST be dropped from the extraction
carrier per [`03-message-bus.md`](03-message-bus.md) §4.2.

### §4.7 Spans

§4.7.1 The work on one message is wrapped in a span,
`ihb_telemetry::otel::Work`:

| Span | Kind | Around |
| --- | --- | --- |
| `"{service_name}.receive_message"` | server | An ingress server's work on a message from outside, up to its acknowledgement. A trace begins here |
| `"{service_name}.process_message"` | consumer | The handler of a message from a queue or subscription, in the trace the message names |

`process_message` has these attributes:

| Attribute | Value |
| --- | --- |
| `messaging.system` | `azure_service_bus` |
| `messaging.destination` | The queue or `topic/subscription` name |
| `integration_hub.correlation_id` | `CorrelationId`, when it has the form of a UUID, which is what the hub mints |

**Two differences from the Python** (deviation 35). It has
`messaging.message_id`, which is `MSH-10` from an ingress and can hold an NHS
number (§2.13): a trace is a new place to put one, so it is not there. And it has
no span at the ingress, so its first queue always logs the warning of §4.6.3 and
the trace begins one service late.

§4.7.2 A failure MUST set the span's status to error, with one word of ours
(`rejected`, `abandoned` or `dead-lettered`) and **never the error's text**, which
can quote the message.

§4.7.3 When tracing is not configured, the handler MUST be invoked with
**zero** wrapping overhead: no span is made, whatever the log level.

§4.7.4 **What is exported is those spans and nothing else.** The trace layer has a
filter of its own, which takes them alone:

- **No log record is attached to a span.** `tracing-opentelemetry` attaches every
  event to the span it is written in. A log line is allowed by §2 for the log; nobody has
  allowed it for a trace, so none goes there. No other crate's span goes either
  (§4.4).
- `LOG_LEVEL` has no say in it. With one filter for both, at `ERROR`, most
  services' default, no span was ever made.

§4.7.5 A handler that takes its whole batch at once
(`Handler::takes_batches`; `message-store-service`) has no span. Its one call is
the work of many messages, each with a trace of its own.

§4.7.6 The last spans are flushed when a service stops (§6.3.6).

§4.7.7 **Proven on 2026-12-24** (F27; until then no service called any of this).
`hl7-server` and `hl7-phw-transformer`, at `LOG_LEVEL=ERROR` for the second, against
the Service Bus emulator and an OpenTelemetry collector: one trace, the
transformer's span the child of the server's, and the sample message's control id,
which has the test NHS number in it, in neither. With a collector that refuses
connections the message was still acknowledged and both services stopped cleanly.
`a_trace_crosses_a_queue` in `ihb-bus` repeats the join in the stack tier. What
Azure Monitor would be sent is in §6.6.

---

## §5 Logging

§5.1 Logs are structured, emitted through `tracing`.

§5.2 The default level is per-service, per
[`02-configuration.md`](02-configuration.md) §2. Azure SDK targets default
to `WARN`.

§5.3 The Python's plain-text format is
`%(asctime)s [%(levelname)s] %(message)s`. The Rust default is the
`tracing-subscriber` compact formatter with timestamps, which is close
enough that no downstream consumer depends on the difference; JSON output
MAY be enabled and is preferable in Container Apps.

§5.4 **No log line, at any level, may contain an unredacted payload or a
field value taken from one**, except the allow-list of §2.6. This includes
`debug` and `trace`, which are enabled in production more often than anyone
intends.

---

## §6 Export

§6.1 An empty or absent `APPLICATIONINSIGHTS_CONNECTION_STRING` disables
export entirely, for traces, metrics and events alike. The process MUST
start cleanly and log at info that telemetry is disabled.

§6.2 Export failures MUST NOT stop the process. A failure to initialise the
exporter is logged at error and the process continues with export disabled.

§6.3 Export is via OTLP. There is no Azure Monitor exporter for Rust; see
[`plan.md` §8](../plan.md#8-known-gaps-and-how-they-are-closed).
`ihb-telemetry` MUST keep the exporter behind a trait so an Azure-native
exporter can replace it without touching a call site.

§6.3.1 The trait is `ihb_telemetry::export::Exporter` and the
implementation is `Otlp`. `configure` uses the latter; `configure_with`
takes any of them, which is how the tests exercise §6.2's failure path
without a collector.

§6.3.2 **Setting a global tracer provider does not, by itself, export
anything.** `tracing` spans become OTel spans only through
`tracing-opentelemetry`'s layer, so the layer is installed in the same call
that builds the provider. Without it the provider is inert and
`tracing_installed` would report success while nothing was ever sent — a
green flag over a dead path, which is the failure mode this specification
keeps having to name.

§6.3.3 Building the OTLP exporter requires a **Tokio runtime**, because the
batch pipeline spawns onto it. `configure` must therefore be called from
inside the runtime, which every service's `main` already does. A test that
wants the decision without the transport uses `configure_with` and a fake.

§6.3.5 The collector is named by `OTEL_EXPORTER_OTLP_ENDPOINT`. Without it
nothing is exported, and one error at startup says so (§6.2). The exporter's own
default is a collector on `localhost`; in a container there is none, and everything
would be made, kept and dropped. **`APPLICATIONINSIGHTS_CONNECTION_STRING` alone
therefore sends nothing**, where in the Python it was enough.

§6.3.6 Everything is exported in batches, so the last MUST be flushed when a
service stops. The wait is bounded by the export timeout (5 s, for all three
signals together), and a failure is a warning.

§6.3.4 `Outcome` carries `export_enabled` **and** `tracing_installed`. They
differ exactly when export was asked for and could not be set up — the case
§6.2 makes non-fatal, and therefore the case an operator would otherwise
have no way to see.

§6.4 The credential for ingestion belongs to the collector, which is what talks to
Azure Monitor. In the Python the service had it: a user-assigned managed identity
when `INSIGHTS_UAMI_CLIENT_ID` was set, and the ambient credential otherwise. A
service here ignores that variable, and its identity is the one to give the
collector.

§6.5 Exactly one component initialises export. The Python's
`AZURE_MONITOR_OWNER` arbitration between `event_logger_lib`,
`metric_sender_lib` and `otel_lib` has no Rust counterpart: `ihb-telemetry`
initialises once, from `configure_otel`, and the variable is accepted and
ignored.

§6.6 **What is exported: audit events, metrics, and the spans of §4.7.** Nothing
else that is logged.

| Signal | Table | Who reads it |
| --- | --- | --- |
| Audit events (§1), whatever `LOG_LEVEL` is | `AppTraces` | The dashboard's messages, trace page and alarms 1 and 3; the alert rules |
| Metrics (§3) | `AppMetrics` | The dashboard's throughput and retry delays, and alarm 2 |
| Spans (§4.7) | `AppRequests` | People |

§6.6.1 **Until 2026-12-24 only the log had them.** Events and metrics were written to
the container's log and went nowhere else, so every one of those panels would have
been empty after a cutover, and the alarms for silence would have gone off for each
flow as it moved (the rest of F27; found when the trace export was tried).

§6.6.2 **Proven as far as Azure's door.** `hl7-server` and `hl7-phw-transformer`,
the Service Bus emulator, the OpenTelemetry collector with its `azure_monitor`
exporter, and in place of Application Insights a server that prints what it is sent.
The message text is `Integration Hub Event`; `workflow_id`, `event_type`,
`microservice_id` and the metric dimensions are properties, which is where the
dashboard's queries look (`crates/dashboard/src/kql.rs`); the role name is the
service's; and both services' events have one operation id. Azure itself was not
reached, so the collector's credential and the workspace are unproven.

§6.6.3 **`AppExceptions` stays empty.** The Python's logger sends every logged
exception there. An error here is in the container's log, so the dashboard's
Exceptions page says nothing about a Rust service.
