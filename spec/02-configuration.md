# 02 — Configuration

Every environment variable this workspace reads, with its type, default and
parse rule. Normative: these names and defaults are the deployment contract.

Implemented by `crates/ihb-config`.

Reference implementation: the `app_config.py` of each Python service, and
`Integration-Hub-Beta/shared_libs/transformer_base_lib/app_config.py`.

---

## §1 Parse rules

These rules apply to every variable in this document unless a row says
otherwise.

§1.1 **Blank is absent.** A variable set to the empty string, or to
whitespace only, MUST be treated exactly as if it were unset. This is the
Python's dominant behaviour (`_read_required_env` tests
`value.strip() == ""`) and the Rust MUST apply it *uniformly*, including to
integer variables where the Python would have raised on `int("")`. See
[`plan.md` §9.7](../plan.md#9-deliberate-deviations-from-the-python).

§1.2 **Values are trimmed.** Leading and trailing whitespace is stripped
before use.

§1.3 **A missing required variable is a startup failure.** The process MUST
exit non-zero before binding any socket, with a message naming the variable:

```
missing required configuration: EGRESS_QUEUE_NAME
```

§1.4 **All problems are reported at once.** Unlike the Python, which fails
on the first missing variable, a service MUST collect every configuration
error and report them together, one per line. This turns a five-restart
debugging loop into one.

§1.5 **Booleans.** Where a variable is a boolean, the strings `false`, `0`,
`no` and `off` (case-insensitive, after trimming) mean false and **any other
non-blank value means true**. Absent means the row's default. This
reproduces `event_logger.py :: _REDACTION_DISABLED_VALUES` and
`servicebus_client_factory.py :: _read_bool_env`, which differ from each
other in the Python; the union above is normative.

§1.6 **Integers.** Parsed as `i64` then range-checked into the target type.
A non-numeric non-blank value is a startup failure naming the variable and
saying what was expected. It MUST NOT be silently defaulted.

§1.7 **Comma-separated lists.** Split on `,`, each element trimmed, empty
elements dropped. A list variable that resolves to zero elements after this
is a startup failure if the row says the list must be non-empty.

§1.8 **Precedence.** No variable is read from a file. There is no `.env`
loading in a container; the `local/*.env` files are consumed by the compose
runner, not by the process. `configparser`-based `config.ini` files in the
Python are replaced by environment variables — see §7.

§1.9 **A variable listed here is read, or its row says "Accepted and ignored".** One
that is neither does nothing and says nothing. Two such rows were found on
2026-12-24, one of them a defect ([`15-dashboard.md`](15-dashboard.md) §3.5.4). Test:
`every_setting_in_the_specification_is_read` in `xtask`.

§1.10 **What the Python accepts and a service here refuses** is a container that will
not start at cutover. Every Python environment file was given to both on 2026-12-24,
whole and then with each setting removed, blank, padded, zero, negative and not a
number: 4,158 cases over 52 containers. Whole, all were accepted by both. Beyond §5.0,
which was a defect, what is refused here only is refused on purpose:

| Setting | Refused |
| --- | --- |
| `DB_PORT`, `DB_CONNECTION_TIMEOUT`, `DB_COMMAND_TIMEOUT`, `HEALTH_CHECK_PORT`, `MAX_BATCH_SIZE` of `db-sender` | `0`, which the Python takes for "not set", and a negative number |
| `MAX_BATCH_SIZE` of a transformer | `0` and a negative number (§5.1) |
| `DEFAULT_IS_PRIORITY`, and every number of the dashboard and BusWatch | a negative number |
| `BUSWATCH_PEEK_COUNT`, `BUSWATCH_DETAIL_SEARCH_LIMIT` | `0` |
| `ALARM_BACKGROUND_EVAL_INTERVAL_SECONDS` | less than 30, which the Python raises to 30 |
| `ALERT_EMAIL_ENABLED`, `ALARM_BACKGROUND_EVAL_ENABLED` | neither a yes nor a no |
| `DB_ENCRYPT`, `SQL_ENCRYPT`, and the two `…_TRUST_SERVER_CERTIFICATE` | anything but yes, no, true, false, 1 or 0. ODBC also knows `Mandatory`, `Optional` and `Strict` |
| a queue, topic, session or workflow name of a server | spaces alone (§1.1) |
| `PORT` | not a number, which the Python finds out later |

§1.10.1 **What both accept and read differently.** The values were then compared, field
by field: 48,525 of them, from the same cases, and 260 more cases for the dashboard,
`lookup-service` and BusWatch, for which only whether each side noticed a change was
compared. Every environment file as it stands is read alike. Changed, these are not:

| Setting | Python | Here |
| --- | --- | --- |
| any text with spaces at its ends | usually keeps them | trimmed (§1.2) |
| `INGRESS_ACCEPT_ANY_SESSION`, `MESSAGE_STORE_ENABLED`, **blank** | **yes**: only `false` is no | no (§1.1) |
| the same, `0`, `no` or `off` | yes | no (§1.5) |
| `ALERT_EMAIL_ENABLED`, `ALARM_BACKGROUND_EVAL_ENABLED`, `COSMOS_DISABLE_SSL_VERIFY`, `1` or `yes` | no: only `true` is yes | yes (§1.5) |
| `ALARM_BACKGROUND_EVAL_ENABLED`, blank | no | yes, its default |
| `DB_SERVER` of `db-sender-trrr`, unset | `TES06SRVSQLNOD1` | `localhost` ([`10-senders.md`](10-senders.md) §7.10) |
| `PORT` of `rest-server`, `0` | `8080` | a free port, as the tests use |

It found a transformer that accepted a batch size of `0` (§5.1), and a dashboard that
listened where nothing could reach it ([`18-deployment.md`](18-deployment.md) §2.8.1).

The credentials, the settings of the SOAP senders and the three `REST_AUTH_MODE`s were
compared next, in 1,179 cases. They are read alike, but for these:

| Setting | Python | Here |
| --- | --- | --- |
| `DB_USERNAME` or `DB_PASSWORD` without the other | managed identity | refused |
| `MSSQL_SA_PASSWORD` alone, `db-sender-trrr` | managed identity | signs in as `sa`, as `db-sender` does in both |
| `WS_SECURITY_ENABLED` meaning yes | ignored | refused ([`10-senders.md`](10-senders.md) §4.5) |
| `SOAP_TIMEOUT_SECONDS`, `0` | 30 | refused |
| a URL with a user name or password in it | used | refused (§1.11) |

§1.11 **A value that can have a secret in it is never shown**, in a log or in the message
that refuses it. A refused URL is shown only when it has no `@`, `;` or `?`. Until
2026-12-24 a refused `SOAP_ENDPOINT_URL` and `WRDS_ENDPOINT_URL` were printed with the
password in them, as was a `COSMOS_ENDPOINT` refused with
`COSMOS_DISABLE_SSL_VERIFY`. Test:
`a_refused_url_is_shown_only_when_it_can_have_no_secret`.

§1.12 **Secret mounts (`<NAME>_FILE`).** Every secret variable read through
`ihb_config::optional_secret` or `ihb_config::required_secret` ALSO accepts
a mounted file path in `<NAME>_FILE` (for example `MSSQL_SA_PASSWORD_FILE`,
`SERVICE_BUS_CONNECTION_STRING_FILE`, `COSMOS_KEY_FILE`), per
`spec/containerization-with-podman/index.md` ("Limit privileges"). Trailing
`\r` and `\n` are stripped. Setting both `<NAME>` and `<NAME>_FILE`, naming
an unreadable path, or mounting a blank file is a startup failure naming the
variable, path, and `io::ErrorKind` — never the secret value. Test:
`a_secret_is_read_from_a_mounted_file_without_exposing_it`.

---

## §2 Common to every service

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `LOG_LEVEL` | level | `INFO` | Root log level. Servers default `INFO`; the Python's workers defaulted `ERROR`, which is preserved per-service in §3–§6. Accepts `TRACE`, `DEBUG`, `INFO`, `WARN`/`WARNING`, `ERROR`. |
| `AZURE_LOG_LEVEL` | level | `WARN` | Level for the Azure SDK targets. |
| `RUST_LOG` | filter | *(unset)* | If set, overrides `LOG_LEVEL` and `AZURE_LOG_LEVEL` with a `tracing-subscriber` `EnvFilter` directive. Rust-only addition; absent means the two variables above are used. |
| `WORKFLOW_ID` | string | — | **Required.** Flow identifier; a telemetry dimension. |
| `MICROSERVICE_ID` | string | — | **Required.** This component's identifier; a telemetry dimension and the OTel service name. |
| `HEALTH_BOARD` | string | — | **Required** for services that emit metrics, except as §5.0. Metric dimension. |
| `PEER_SERVICE` | string | — | **Required** for services that emit metrics, except as §5.0. Metric dimension and the message store's default `TargetSystem`. |
| `HEALTH_CHECK_HOST` | string | `127.0.0.1` | Health-check bind address (§2.2). |
| `HEALTH_CHECK_PORT` | u16 | `9000` | Health-check port. Absent means the default; see [`05-health-check.md`](05-health-check.md) §2. |
| `APPLICATIONINSIGHTS_CONNECTION_STRING` | string | *(unset)* | Blank or absent disables telemetry export entirely. Its value is the collector's to use, not the service's. |
| `INSIGHTS_UAMI_CLIENT_ID` | string | *(unset)* | **Accepted and ignored.** The collector has the credential ([`04-observability.md`](04-observability.md) §6.4). |
| `OTEL_SERVICE_NAME` | string | `MICROSERVICE_ID` | Set only if absent or blank. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | URL | *(unset)* | The OpenTelemetry collector that audit events, metrics and traces go to, over gRPC, for example `http://localhost:4317` for a sidecar. **Needed as well as the connection string**: without it nothing is exported ([`04-observability.md`](04-observability.md) §6.3.5). Rust-only addition. |
| `HL7_LOG_REDACTION_ENABLED` | bool (§1.5) | `true` | `false` logs full payloads. Never `false` in an environment holding real patient data. |
| `AZURE_MONITOR_OWNER` | string | — | **Accepted and ignored.** See [`plan.md` §9.4](../plan.md#9-deliberate-deviations-from-the-python). |
| `SSL_CERT_FILE` | path | *(unset)* | PEM bundle of additional trusted roots. Not used for Service Bus ([`03-message-bus.md`](03-message-bus.md) §1.2.5). |

### §2.1 Service Bus connection, common to every bus client

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `SERVICE_BUS_CONNECTION_STRING` | string | *(unset)* | Full connection string. **Wins when both are set.** |
| `SERVICE_BUS_NAMESPACE` | string | *(unset)* | Namespace short name; `.servicebus.windows.net` is appended and the container's managed identity is used ([`03-message-bus.md`](03-message-bus.md) §1.2). |
| `AZURE_CLIENT_ID` | string | *(unset)* | With a namespace: the user-assigned identity to use, instead of the container's own. |

§2.1.1 If neither is set, a service that requires the bus MUST fail at
startup. `hl7-mock-receiver` is the exception: it MAY run with neither and
log what it would have forwarded.

§2.1.2 `MESSAGE_STORE_ENABLED` (bool, **default `false`**) gates every
message-store send. The store sender is created only when it is true **and**
`MESSAGE_STORE_QUEUE_NAME` is set; otherwise no store sender exists and a
store send is skipped. Upstream flipped the default from `true` to `false`
in `387b20a`, so a deployment that sets the queue name and not this variable
**stores nothing**, as upstream does.

§2.1.2a The services this applies to are those upstream builds through
`create_message_store_client`: `hl7-server`, `hl7-soap-server`,
`rest-server`, `hl7-rest-server`, `hl7-sender` and `soap-sender`. It is read
with `ihb_config::message_store_queue`, so the rule is stated once.

§2.1.2b **Deviation.** Booleans follow §1.5 (`false`, `0`, `no`, `off` are
false). Upstream's factory is stricter in the other direction: only `false`
is false, so `MESSAGE_STORE_ENABLED=0` enables the store there and disables
it here. No upstream file sets such a value; use `true` or `false`.

§2.1.2c A service that has a queue name but is disabled MUST say so at
startup, at warn level naming both variables. A silent absence of the audit
trail is the failure this default makes possible.

§2.2 **`HOST` and `HEALTH_CHECK_HOST` are an IP address or `localhost`.** Any
other value MUST stop startup, reported with every other problem (§1.4). The rule
is one function, `ihb_config::socket_address`, which every service calls. Until
2026-12-23 most of them bound the loopback instead: with a mistyped `0.0.0.0` a
service started, passed its own checks and could be reached by nobody. Test:
`a_listen_address_is_an_address_or_a_startup_failure` (`crates/ihb-config`).

---

## §3 `hl7-server`

`Integration-Hub-Beta/hl7_server/hl7_server/app_config.py`.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `HOST` | string | `127.0.0.1` | MLLP bind address (§2.2). |
| `PORT` | u16 | `2575` | MLLP port. |
| `EGRESS_QUEUE_NAME` | string | — | Destination queue. |
| `EGRESS_TOPIC_NAME` | string | — | Destination topic. |
| `EGRESS_SESSION_ID` | string | — | **Required.** Session for the outgoing message. |
| `MESSAGE_STORE_QUEUE_NAME` | string | *(unset)* | Message-store queue. Absent means no store sender. Ignored unless `MESSAGE_STORE_ENABLED` is true (§2.1.2). |
| `MESSAGE_STORE_ENABLED` | bool | `false` | Gates the store (§2.1.2). |
| `HL7_VERSION` | string | *(unset)* | If set, `MSH-12` must equal it. |
| `SENDING_APP` | csv | *(unset)* | If set, `MSH-3` must be in the list. |
| `HL7_VALIDATION_FLOW` | string | *(unset)* | Flow schema group; see [`06-validation.md`](06-validation.md) §3. |
| `HL7_VALIDATION_STANDARD` | string | *(unset)* | If set, validate against this HL7 release. One of `2.4`, `2.5`, `2.5.1`, `2.6`. |
| `MAX_MESSAGE_SIZE_BYTES` | usize | `1048576` | Largest frame accepted. |
| `MLLP_TIMEOUT_SECONDS` | u64 | `30` | Socket idle timeout. Absent, unparseable or non-positive defaults, as §3.2 does for the size. |
| `LOG_LEVEL` | level | `INFO` | |

§3.1 Exactly one of `EGRESS_QUEUE_NAME` and `EGRESS_TOPIC_NAME` MUST be
set. Neither is a startup failure —
`"Either EGRESS_QUEUE_NAME or EGRESS_TOPIC_NAME must be provided"`. Both is
a startup failure —
`"Cannot specify both EGRESS_QUEUE_NAME and EGRESS_TOPIC_NAME."`

§3.2 `MAX_MESSAGE_SIZE_BYTES` that is absent, non-positive, or unparseable
resolves to the default. A value above `104857600` (100 MiB, the Azure
Service Bus Premium limit) is a startup failure. Note the asymmetry: a
*negative or zero* value is silently defaulted, while an *oversized* value
fails. This reproduces `_read_and_validate_message_size` and is deliberate.

§3.3 `HL7_VALIDATION_STANDARD` set to a release outside
`{2.4, 2.5, 2.5.1, 2.6}` is a startup failure.

---

## §4 `hl7-soap-server`

`Integration-Hub-Beta/hl7_soap_server/hl7_soap_server/app_config.py`.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `HOST` | string | `127.0.0.1` | HTTP bind address (§2.2). |
| `PORT` | u16 | `8080` | HTTP port. |
| `SOAP_ENDPOINT_PATH` | path | `/soap` | MUST start with `/`, else a startup failure. |
| `EGRESS_QUEUE_NAME` / `EGRESS_TOPIC_NAME` | string | — | As §3.1. |
| `EGRESS_SESSION_ID` | string | — | **Required.** |
| `MESSAGE_STORE_QUEUE_NAME` | string | — | **Required** for this service (upstream still requires it), but only used when `MESSAGE_STORE_ENABLED` is true (§2.1.2). |
| `MESSAGE_STORE_ENABLED` | bool | `false` | Gates the store (§2.1.2). |
| `HL7_SCHEMA_GROUP` | string | `phw` | Which flow's schemas validate the payload. |
| `ALLOWED_HL7_STRUCTURES` | csv, non-empty | `ADT_A05,ADT_A39` | Accepted payload root elements. |
| `ALLOWED_ASSIGNING_AUTHORITIES` | csv, non-empty | `328` | Accepted assigning authorities. |
| `MAX_REQUEST_SIZE_BYTES` | usize | `1048576` | As §3.2, same 100 MiB ceiling. |
| `TLS_CERT_FILE` | path | *(unset)* | With `TLS_KEY_FILE`, enables TLS. |
| `TLS_KEY_FILE` | path | *(unset)* | |

§4.1 TLS is enabled only when **both** files are configured. One without the
other is a startup failure (the Python silently ran plaintext; that is a
security defect and is corrected here).

---

## §5 Transformers

`Integration-Hub-Beta/shared_libs/transformer_base_lib/app_config.py`.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `INGRESS_QUEUE_NAME` | string | — | Source queue. Exactly one ingress transport; see §5.2. |
| `INGRESS_TOPIC_NAME` | string | — | Source topic. Requires `INGRESS_SUBSCRIPTION_NAME`. |
| `INGRESS_SUBSCRIPTION_NAME` | string | — | Subscription on `INGRESS_TOPIC_NAME`. |
| `INGRESS_SESSION_ID` | string | *(unset)* | |
| `EGRESS_QUEUE_NAME` | string | — | Destination queue. Exactly one egress transport; see §5.2. |
| `EGRESS_TOPIC_NAME` | string | — | Destination topic. |
| `EGRESS_SESSION_ID` | string | *(unset)* | |
| `MAX_BATCH_SIZE` | u32 | `100` | Messages requested per receive. |
| `LOG_LEVEL` | level | `ERROR` | The Python's transformer default. |

§5.0 **`HEALTH_BOARD` defaults to `UNKNOWN` and `PEER_SERVICE` to `service_bus`** in a
transformer, as in the Python (`message_receiver_client.py`). Both were required here
until 2026-12-24, so a container that had never set them would have run for years in
the Python and stopped at once in the Rust. `lims-trrr-mapper` has upstream's defaults
for all four identifiers ([`09-transformers.md`](09-transformers.md) §11.2). Tests:
`a_metric_dimension_is_defaulted_and_an_identifier_is_not` and
`the_identifiers_have_the_defaults_of_the_python`.

Every receiver parses MAX_BATCH_SIZE directly as a positive u32, the
broker API type. Reject larger values at startup (audit F09, spec/17 §2.4a).

§5.1 `MAX_BATCH_SIZE` came from a `config.ini` shipped inside each Python
package (`[DEFAULT] MAX_BATCH_SIZE = 100`). In Rust it is an environment
variable with the same default. An unparseable value MUST fail at startup
rather than silently falling back to `1` as the Python did — a batch size of
1 in production is a 100× throughput regression that would be attributed to
Rust. So MUST `0`, for the reason of [`10-senders.md`](10-senders.md) §2.3.1. It was
accepted here until 2026-12-24.

§5.2 Topic transports were added upstream in `transformer_base_lib`
(`bfe8878`, 10 Sep 2026). Ingress is **either** `INGRESS_QUEUE_NAME`, **or**
`INGRESS_TOPIC_NAME` together with `INGRESS_SUBSCRIPTION_NAME`; egress is
**either** `EGRESS_QUEUE_NAME` **or** `EGRESS_TOPIC_NAME`. Each of the
following is a startup failure, and every problem found is reported
together (§1.4):

| Condition | Message |
| --- | --- |
| No ingress | `Missing required configuration: set either INGRESS_QUEUE_NAME, or both INGRESS_TOPIC_NAME and INGRESS_SUBSCRIPTION_NAME.` |
| Queue and topic ingress | `Invalid ingress configuration: INGRESS_QUEUE_NAME cannot be set together with INGRESS_TOPIC_NAME/INGRESS_SUBSCRIPTION_NAME. Configure only one ingress transport.` |
| Topic without subscription, or the reverse | `Missing required configuration: INGRESS_TOPIC_NAME and INGRESS_SUBSCRIPTION_NAME must both be set when using topic-based ingress.` |
| No egress | `Missing required configuration: set either EGRESS_QUEUE_NAME or EGRESS_TOPIC_NAME.` |
| Queue and topic egress | `Invalid egress configuration: EGRESS_QUEUE_NAME cannot be set together with EGRESS_TOPIC_NAME. Configure only one egress transport.` |

A topic subscription is reported as `topic/subscription`
(`03-message-bus.md` §2.2). With `INGRESS_SESSION_ID` unset the receiver is
a plain one; with it set, a session receiver.

---

## §6 Senders

### §6.1 `hl7-sender`

`Integration-Hub-Beta/hl7_sender/hl7_sender/app_config.py`.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `INGRESS_QUEUE_NAME` | string | — | Source queue. Exactly one ingress transport; see §6.1.1. |
| `INGRESS_TOPIC_NAME` | string | — | Source topic. Requires `INGRESS_SUBSCRIPTION_NAME`. |
| `INGRESS_SUBSCRIPTION_NAME` | string | — | Subscription on `INGRESS_TOPIC_NAME`. |
| `INGRESS_SESSION_ID` | string | *(unset)* | A fixed session. Exclusive with `INGRESS_ACCEPT_ANY_SESSION`. |
| `INGRESS_ACCEPT_ANY_SESSION` | bool | `false` | Take whichever session is next available, so replicas compete for distinct sessions. |
| `REPLAY_SESSION_ID` | string | *(unset)* | Fallback session recorded on a stored message; see §6.1.2. |
| `RECEIVER_MLLP_HOST` | string | — | **Required.** |
| `RECEIVER_MLLP_PORT` | u16 | — | **Required.** |
| `MESSAGE_STORE_QUEUE_NAME` | string | *(unset)* | Absent means no store sender (§6.1.4). |
| `MESSAGE_STORE_ENABLED` | bool | `false` | Gates the store (§2.1.2). |
| `ACK_TIMEOUT_SECONDS` | u64 | `30` | |
| `MAX_MESSAGES_PER_MINUTE` | u32 | *(unset)* | Absent means unthrottled. A value ≤ 0 is a startup failure. |
| `MAX_BATCH_SIZE` | u32 | `100` | Positive; zero is a startup failure ([`10-senders.md`](10-senders.md) §2.3.1). Reduced automatically per §2.3 there. |
| `LOG_LEVEL` | level | `ERROR` | |

§6.1.1 Ingress is a queue **xor** a topic with its subscription, with the
messages of §5.2. A fixed session together with
`INGRESS_ACCEPT_ANY_SESSION=true` is a startup failure:
`Invalid configuration: INGRESS_SESSION_ID cannot be set together with INGRESS_ACCEPT_ANY_SESSION=true. Configure only one session-selection mode.`
With accept-any and no session yet available, the sender waits with backoff
rather than failing; an idle queue is normal.

§6.1.2 The session on a store event is, in order: the session the message
arrived on; `INGRESS_SESSION_ID`; `REPLAY_SESSION_ID`. A store queue with
none of `INGRESS_SESSION_ID`, `REPLAY_SESSION_ID` or accept-any is a startup
failure: `Missing required configuration: set REPLAY_SESSION_ID when MESSAGE_STORE_QUEUE_NAME is configured without INGRESS_SESSION_ID (unless INGRESS_ACCEPT_ANY_SESSION=true).`
A message that nonetheless has no session is not stored, and is logged, and
delivered all the same.

§6.1.3 **Deliberately not ported:** upstream binds the health check before
the Service Bus and MLLP clients are built, so a container reports healthy
while its dependencies are down. `AGENTS.md` records why that is the wrong
trade here — a service that reports healthy and does nothing is the failure
this workspace has already had — so the health check still starts only once
the sender can receive.

### §6.2 `hl7-subscription-sender`

As §6.1 with these differences:

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `INGRESS_TOPIC_NAME` | string | — | **Required.** Replaces `INGRESS_QUEUE_NAME`. |
| `INGRESS_SUBSCRIPTION_NAME` | string | — | **Required.** |
| `MESSAGE_STORE_QUEUE_NAME` | — | — | Not read by this service. |

§6.1.4 `MESSAGE_STORE_QUEUE_NAME` is optional for `hl7-sender` and
`soap-sender` (upstream `387b20a`). Absent means the sender never writes to
the store, and so does `MESSAGE_STORE_ENABLED` being false (§2.1.2).

### §6.3 `soap-sender` and `soap-subscription-sender`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `SOAP_ENDPOINT_URL` | url | — | **Required.** |
| `SOAP_TIMEOUT_SECONDS` | u64 | `30` | |
| `SOAP_API_KEY` | string | *(unset)* | Sent as `Authorization: ApiKey <key>`. |
| `SOAP_CLIENT_CERT_PATH` | path | *(unset)* | PEM client certificate for mTLS. |
| `WS_SECURITY_ENABLED` | bool | `false` | Reserved; MUST be `false` until specified. |
| `SOAP_ENVELOPE_FORMAT` | string | *(unset)* | `soap-sender` only ([`10-senders.md`](10-senders.md) §4.6.1). |
| ingress variables | | | `soap-sender` as §6.1, session rules and message store included; `soap-subscription-sender` as §6.2. |

§6.3.1 `soap-sender` takes a queue or a topic subscription since upstream
`#531`. Before it, a queue and `INGRESS_SESSION_ID` were both required, so an
existing deployment's settings mean what they did. It reads the ingress through
the same code as `hl7-sender`, so §6.1.1 and §6.1.2 cannot come to differ
between the two.

---

## §7 Persistence

### §7.1 `message-store-service`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `INGRESS_QUEUE_NAME` | string | — | **Required.** The message-store queue. |
| `MAX_BATCH_SIZE` | u32 | `100` | |
| `SQL_SERVER` | string | — | **Required.** As ODBC names a server: `host`, `host,port` or `tcp:host,port` ([`12-message-store.md`](12-message-store.md) §5.11). |
| `SQL_PORT` | u16 | `1433` | Positive TCP port; mirrors `DB_PORT` (`10-senders.md` §7.6) so local and test runs can target a non-default port when 1433 is occupied. |
| `SQL_DATABASE` | string | — | **Required.** |
| `SQL_USERNAME` | string | *(unset)* | |
| `MSSQL_SA_PASSWORD` | secret | *(unset)* | Note the name: the password variable is not `SQL_PASSWORD`. |
| `SQL_ENCRYPT` | `Yes`/`No` | `Yes` | |
| `SQL_TRUST_SERVER_CERTIFICATE` | `Yes`/`No` | `No` | |
| `MANAGED_IDENTITY_CLIENT_ID` | string | *(unset)* | User-assigned identity for SQL. Absent uses the system-assigned identity. |

§7.1.1 `SQL_USERNAME` and `MSSQL_SA_PASSWORD` MUST be supplied together or
not at all. One without the other is a startup failure naming the missing
one. Both present selects password authentication; both absent selects
managed-identity authentication.

### §7.2 `message-replay-job`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `REPLAY_BATCH_ID` | uuid | — | **Required.** Not a valid UUID is a startup failure. |
| `REPLAY_BATCH_SIZE` | usize | `100` | Must be a positive integer; blank means the default. |
| `PRIORITY_QUEUE_NAME` | string | — | **Required.** |
| SQL variables | | | As §7.1. |

---

## §8 Mock receivers

### §8.1 `hl7-mock-receiver`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `HOST` | string | `127.0.0.1` | |
| `PORT` | u16 | `2576` | |
| `EGRESS_QUEUE_NAME` | string | — | **Required.** |
| `EGRESS_SESSION_ID` | string | *(unset)* | |
| `MAX_MESSAGE_SIZE_BYTES` | usize | `16777216` | 16 MiB, the `hl7-2-mllp` default. |

### §8.1a `hl7-topic-mock-receiver`

As §8.1, except `EGRESS_TOPIC_NAME` (string, *optional*, absent means
log-only) replaces `EGRESS_QUEUE_NAME`. `spec/11-mock-receivers.md` §5.

### §8.2 `http-mock-receiver`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `HOST` | string | `127.0.0.1` | |
| `PORT` | u16 | `8080` | |
| `EGRESS_QUEUE_NAME` | string | *(unset)* | Absent means log-only mode. |
| `EGRESS_SESSION_ID` | string | *(unset)* | |

---

## §9 Observation surfaces

### §9.1 `buswatch`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `SERVICEBUS_CONNECTION_STRING` | string | `Endpoint=sb://localhost` | Note: **not** `SERVICE_BUS_CONNECTION_STRING`. Buswatch's own spelling. |
| `BUSWATCH_QUEUE_NAMES` | csv | *(unset)* | Blank means discover queues. |
| `BUSWATCH_PEEK_COUNT` | usize | `25` | Messages peeked per queue. |
| `BUSWATCH_DETAIL_SEARCH_LIMIT` | usize | `250` | Messages scanned when resolving a sequence number. |
| `HOST` | string | `127.0.0.1` | Where the page binds. Loopback by default: [`14-buswatch.md`](14-buswatch.md) §1.2 means this is not a page to expose by accident. The container image overrides it to `0.0.0.0` ([`18-deployment.md`](18-deployment.md) §2.8.1). |
| `PORT` | u16 | `8080` | The port of the Python's image. |
| `BUSWATCH_MAX_PARALLEL_QUEUE_FETCHES` | usize | `2` | Queues refreshed at once ([`14-buswatch.md`](14-buswatch.md) §3.3). The Python's spelling, kept for the same reason `SERVICEBUS_CONNECTION_STRING` is. Bounded because the emulator's connection quota is what an unbounded fan-out exhausts. |

§9.1.1 BusWatch MUST start with no queues configured and none discovered,
serving a page that says what to set. A developer tool that refuses to start
is a developer wondering why.

### §9.2 `dashboard`

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `HOST` | string | `127.0.0.1` | The container image overrides it to `0.0.0.0` ([`18-deployment.md`](18-deployment.md) §2.8.1). |
| `PORT` | u16 | `8080` | The port of the Python's image. |
| `AZURE_TENANT_ID` | string | *(unset)* | |
| `AZURE_CLIENT_ID` | string | *(unset)* | |
| `AZURE_CLIENT_SECRET` | secret | *(unset)* | |
| `AZURE_SUBSCRIPTION_ID` | string | *(unset)* | |
| `AZURE_RESOURCE_GROUP` | string | *(unset)* | |
| `AZURE_SERVICE_BUS_NAMESPACE` | string | *(unset)* | |
| `AZURE_LOG_ANALYTICS_WORKSPACE_ID` | string | *(unset)* | |
| `AZURE_APP_INSIGHTS_RESOURCE_ID` | string | *(unset)* | Narrows the queries that honour it to one resource ([`15-dashboard.md`](15-dashboard.md) §4.3.3). |
| `AZURE_CONTAINER_APPS_ENVIRONMENT` | string | *(unset)* | **Accepted and ignored.** The Python only checks that it is set. |
| `AZURE_CONTAINER_APPS_RESOURCE_GROUP` | string | *(`AZURE_RESOURCE_GROUP`)* | Where the container apps are, if not beside the Service Bus ([`15-dashboard.md`](15-dashboard.md) §3.5.4). |
| `FLASK_SECRET_KEY` | secret | *(unset)* | **Accepted and ignored**: nothing is signed (§9.2.3). |
| `COSMOS_ENDPOINT` | url | *(unset)* | Blank disables alarm persistence; reads return empty. |
| `COSMOS_KEY` | secret | *(unset)* | Present selects key auth and auto-creation; blank selects AAD RBAC. |
| `COSMOS_DATABASE` | string | `integration-hub` | The Python's default. See §9.2.2. |
| `COSMOS_CONTAINER` | string | `dashboard` | Partition key `/pk`. Documents carry a `type` discriminator ([`15-dashboard.md`](15-dashboard.md) §10; upstream `78f2d23` renamed the container from `alarms`). |
| `COSMOS_DISABLE_SSL_VERIFY` | bool | `false` | True only for the local emulator, and refused against any other host. |
| `QUEUE_WARNING_THRESHOLD` | u64 | `10` | |
| `QUEUE_CRITICAL_THRESHOLD` | u64 | `50` | |
| `DLQ_WARNING_THRESHOLD` | u64 | `1` | |
| `API_CACHE_TTL` | u64 | `30` | Seconds `/api/status` is cached ([`15-dashboard.md`](15-dashboard.md) §2.2.1). |
| `DEFAULT_LANGUAGE` | string | `en` | `en` or `cy`. |
| `DASHBOARD_REDACT_MESSAGES` | bool | `true` | [`15-dashboard.md`](15-dashboard.md) §1.3. No Python equivalent: the Python never redacts. |
| `ALERT_EMAIL_ENABLED` | bool | `false` | |
| `ALERT_EMAIL_TO` | string | *(unset)* | One address, or several separated by commas ([`15-dashboard.md`](15-dashboard.md) §5.8.2). |
| `ALARM_BACKGROUND_EVAL_ENABLED` | bool | `true` | Evaluate alarms without a page view ([`15-dashboard.md`](15-dashboard.md) §5.9). Every replica may have it on: one of them sends each e-mail (§5.9.5). |
| `ALARM_BACKGROUND_EVAL_INTERVAL_SECONDS` | u64 | `60` | At least 30; less is a startup failure. |
| `DASHBOARD_FLOWS` | list | *(unset)* | The `WORKFLOW_ID` of each flow this environment runs, comma-separated ([`15-dashboard.md`](15-dashboard.md) §3.6). Unset shows every flow, and one that does not run here reads Unknown. |
| `DASHBOARD_FLOW_QUEUES` | list | *(unset)* | `{WORKFLOW_ID}.pre={queue}`, `{WORKFLOW_ID}.post={queue}` or `{WORKFLOW_ID}.sub={topic}/{subscription}`, comma-separated ([`15-dashboard.md`](15-dashboard.md) §3.4). A flow not named here reads Unknown. |
| `DASHBOARD_FLOW_CONTAINERS` | list | *(unset)* | `{WORKFLOW_ID}={container app}`, comma-separated ([`15-dashboard.md`](15-dashboard.md) §3.5). A flow with a transformer and no entry cannot read Healthy. |
| `ALERT_EMAIL_FROM` | string | *(unset)* | |
| `ALERT_EMAIL_MAX_RETRIES` | u32 | `3` | Retries on an ACS `429`. |
| `ALERT_EMAIL_RETRY_BACKOFF_SECONDS` | f64 | `2` | Doubled per attempt, unless the response carries `Retry-After`. |
| `AZURE_KEY_VAULT_URL` | url | *(unset)* | Where the ACS connection string is read from. Blank falls back to `ACS_CONNECTION_STRING`. |
| `ACS_EMAIL_SECRET_NAME` | string | `acs-email-connection-string` | |
| `ACS_CONNECTION_STRING` | secret | *(unset)* | Local development only. |
| `ACS_SECRET_CACHE_TTL` | u64 | `3600` | Seconds the Key Vault fetch is cached. |

§9.2.1 The dashboard MUST start and serve every page when no Azure
configuration is present, returning empty state rather than errors. This is
load-bearing for local development and for the test suite.

§9.2.2 `COSMOS_DATABASE` defaults to **`integration-hub`**. An earlier draft
of this table said `integration-hub-dashboard`, which is not what
`dashboard/config.py` reads. The default decides which Cosmos database
alarm configuration is loaded from, so getting it wrong would have made
every alarm rule silently disappear at cutover while the dashboard reported
no error at all — it would simply have found an empty database. Corrected
against the source.

§9.2.3 **`FLASK_SECRET_KEY` has no effect.** This dashboard keeps no session and
signs no cookie, so there is nothing to sign with and no key is generated. The
name is accepted so a deployment that sets it still starts. If a session is ever
added, a missing key MUST NOT become the Python's literal default, which is in a
public repository ([`15-dashboard.md`](15-dashboard.md) §9.3).

§9.2.4 `FLASK_DEBUG`, `DEMO_MODE`, `SPLASH_SCREEN_ENABLED`,
`ENVIRONMENT_LABEL_MAP` and `ENVIRONMENT_COLOR_MAP` are **not** read. Debug
mode is a Flask concept with no analogue here; demo mode is superseded by
§1.2, which makes every page work with no Azure at all; the other three are
presentation settings deferred with the i18n work of
[`15-dashboard.md`](15-dashboard.md) §6.

### §9.3 `lookup-service`

Phase 1, not production ready ([`20-lookup-service.md`](20-lookup-service.md)
§1.1). Nothing is required.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `ENVIRONMENT` | string | `DEV` | Upper-cased. Writes are allowed only in `LOCAL` ([`20`](20-lookup-service.md) §2.3). |
| `HOST` | string | `0.0.0.0` | An IP address. Not loopback, unlike `buswatch` and `dashboard`: [`20`](20-lookup-service.md) §2.2. |
| `PORT` | u16 | `8080` | |
| `LOG_LEVEL` | string | `INFO` | Via the telemetry crate. Request access logging is never on ([`20`](20-lookup-service.md) §1.3). |
| `AZURE_LOG_LEVEL` | string | `WARN` | Keep at `WARN` or above: SDK request logs carry URLs, and a Cosmos row URL carries the lookup key. |
| `LOOKUP_SEED_DIR` | path | *(unset)* | Directory of `*.csv` and `tables.json`. Unset means the seed data compiled into the binary ([`20`](20-lookup-service.md) §10.1), where the Python defaulted to `./seed`. |
| `LOOKUP_DEFAULT_TTL_SECONDS` | u32 ≥ 1 | `300` | Cache TTL for a table without `ttl_seconds`. |
| `LOOKUP_CACHE_MAX_ENTRIES` | usize ≥ 1 | `10000` | Rows cached per TTL table. |
| `LOOKUP_MAX_UPLOAD_MB` | usize ≥ 1 | `50` | Upload size limit. |
| `LOOKUP_UPLOAD_CONCURRENCY` | usize ≥ 1 | `32` | Concurrent Cosmos batch requests during an upload. Read and validated for the Python's contract; unused until the Cosmos store exists. |
| `COSMOS_ENDPOINT` | url | *(unset)* | **Set means refuse to start**: the Cosmos store is not ported ([`20`](20-lookup-service.md) §2.5). |
| `COSMOS_KEY` | secret | *(unset)* | Read, unused. |
| `COSMOS_DATABASE` | string | `integration-hub` | Read, unused (shared with the dashboard in the Python). |
| `COSMOS_DISABLE_SSL_VERIFY` | bool | `false` | Refused with any endpoint that does not name `localhost`, `127.0.0.1` or `cosmos-emulator` ([`20`](20-lookup-service.md) §2.4). |
| `LOOKUP_ROWS_CONTAINER` | string | `lookup-rows` | Read, unused. |
| `LOOKUP_CONFIG_CONTAINER` | string | `lookup-config` | Read, unused. |

---

## §10 The `ihb-config` contract

§10.1 `ihb-config` MUST expose readers for: required string, optional
string, required/optional integer of a given type, boolean per §1.5,
comma-separated list, path, URL, UUID, and a level.

§10.2 Every reader MUST apply §1.1 and §1.2 before doing anything else.

§10.3 A service's configuration type MUST be constructed by a single
`from_env()` that accumulates errors per §1.4 and returns
`Result<Config, ConfigErrors>` where `ConfigErrors` renders one problem per
line.

§10.4 A configuration type MUST NOT implement `Debug` in a way that prints a
secret. Fields holding `SERVICE_BUS_CONNECTION_STRING`, `MSSQL_SA_PASSWORD`,
`AZURE_CLIENT_SECRET`, `COSMOS_KEY`, `FLASK_SECRET_KEY` and `SOAP_API_KEY`
MUST render as `<redacted>`. There MUST be a test asserting a known secret
value does not appear in the `Debug` output.

§10.5 `ihb-config` MUST NOT read the process environment at any point other
than an explicit call. Its parsing functions MUST take values, not names, so
they are testable without mutating the global environment.

---

## §11 `hl7-rest-server`

`Integration-Hub-Beta/servers/hl7_rest_server/hl7_rest_server/app_config.py`.
Behaviour: [`19-rest-servers.md`](19-rest-servers.md) §1–§8.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `WORKFLOW_ID`, `MICROSERVICE_ID`, `HEALTH_BOARD`, `PEER_SERVICE` | string | — | **Required.** |
| `HOST` | string | `0.0.0.0` | HTTP bind address (the standalone service's default; `rest-server`'s is `127.0.0.1`). |
| `PORT` | u16 | `8080` | HTTP port. |
| `ENVIRONMENT` | string | `DEV` | Upper-cased; returned by `/ping`. Gated Swagger upstream; see `19` §1.1. |
| `EGRESS_QUEUE_NAME` / `EGRESS_TOPIC_NAME` | string | — | Exactly one, as §3.1. |
| `EGRESS_SESSION_ID` | string | — | **Required.** |
| `MESSAGE_STORE_QUEUE_NAME` | string | *(unset)* | Optional; unset skips the store send. |
| `MESSAGE_STORE_ENABLED` | bool | `false` | Gates the store (§2.1.2). |
| `HL7_VERSION` | string | *(unset)* | Expected `MSH-12`. |
| `SENDING_APP` | csv | *(unset)* | Allowed `MSH-3` values. Ignored for `risp`. |
| `HL7_VALIDATION_FLOW` | string | *(unset)* | A schema group, `mpi` or `risp`. An unknown value is a startup failure (upstream failed on the first message). |
| `HL7_VALIDATION_STANDARD` | string | *(unset)* | One of `2.4`, `2.5`, `2.5.1`, `2.6`. |
| `MAX_MESSAGE_SIZE_BYTES` | i64 | `1048576` | As §3.2: non-positive or unparseable defaults; above 100 MiB is a startup failure. |
| `WRRS_QUEUE_NAME` / `WRRS_TOPIC_NAME` | string | — | `risp` only: exactly one. |
| `WRRS_EGRESS_SESSION_ID`, `WRRS_WORKFLOW_ID` | string | — | `risp` only: **required**. |
| `SERVICE_BUS_CONNECTION_STRING` / `SERVICE_BUS_NAMESPACE` | secret / string | — | As §2.1. |
| `HL7_LOG_REDACTION_ENABLED` | bool (§1.5) | `true` | As `hl7-server`. |

§11.1 The `risp` flow's four `WRRS_*` rules are startup failures, all reported
together (§1.4): `The 'risp' flow requires either WRRS_QUEUE_NAME or
WRRS_TOPIC_NAME to be provided.`, `Cannot specify both WRRS_QUEUE_NAME and
WRRS_TOPIC_NAME.`, `The 'risp' flow requires WRRS_EGRESS_SESSION_ID to be
provided.`, `The 'risp' flow requires WRRS_WORKFLOW_ID to be provided.` For any
other flow the `WRRS_*` variables are read and ignored.

§11.2 There is no TCP health check on the standalone service (upstream has
none; `/hl7MessageReceiver/ping` is the probe).

---

## §12 `rest-server`

`Integration-Hub-Beta/servers/rest_server/rest_server/app_config.py`.
Behaviour: [`19-rest-servers.md`](19-rest-servers.md) §9–§10.

Everything in §11 applies to `PIPELINE=hl7`, with these differences:
`HOST` defaults to `127.0.0.1`; the size limit is `MAX_REQUEST_SIZE_BYTES`
(below), not `MAX_MESSAGE_SIZE_BYTES`; and the variables below exist.

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `PIPELINE` | string | `generic` | `generic` or `hl7`; anything else is a startup failure. |
| `ENDPOINT_PATH` | path | `/ingest` | MUST start with `/`. `generic` only. |
| `CONTENT_ADAPTER` | string | — | **Required** for `generic`: `soap` or `xml-raw`. |
| `VALIDATOR_TYPE` | string | — | **Required** for `generic`: `hl7-xsd`, `hl7apy`, `xsd`, `none`. |
| `OUTPUT_FORMAT` | string | — | **Required** for `generic`: `er7` or `raw`. |
| `VALIDATION_SCHEMA` | string | — | **Required** for `hl7-xsd` (a schema group) and `xsd` (a file path). |
| `ALLOWED_HL7_STRUCTURES` | csv, non-empty | `ADT_A05,ADT_A39` | `hl7-xsd` and `hl7apy`. |
| `ALLOWED_SOURCE_IDENTIFIERS` | csv | *(empty)* | Empty means no allow-list. |
| `ALLOWED_TRIGGER_EVENTS` | csv | *(empty)* | Empty means any trigger. Otherwise `MSH-9.2` must be listed, else 400 (`19-rest-servers.md` §9.5.4). |
| `WRRS_QUEUE_NAME` / `WRRS_TOPIC_NAME` | string | *(unset)* | `generic`: optional secondary destination, one of the two; then `WRRS_EGRESS_SESSION_ID` and `WRRS_WORKFLOW_ID` are required (`19-rest-servers.md` §9.7). |
| `WRRS_TRIGGER_EVENTS` | csv | `A31,A40` | Triggers also sent to the secondary destination. |
| `SOURCE_IDENTIFIER_LOCATOR` | `/`-path | *(unset)* | `xml-raw` only. |
| `MESSAGE_CONTROL_ID_LOCATOR` | `/`-path | *(unset)* | `xml-raw` only. |
| `MAX_REQUEST_SIZE_BYTES` | i64 | `1048576` | `0` or unset: default. `-1`: the 100 MiB ceiling. Below `-1`, or above the ceiling: startup failure. |
| `HEALTH_CHECK_HOST` / `HEALTH_CHECK_PORT` | string / u16 | per `05-health-check.md` | The TCP health check. |
| `TLS_CERT_FILE` / `TLS_KEY_FILE` | path | *(unset)* | Both or neither, as §4.1. |

§12.1 `CONTENT_ADAPTER`, `VALIDATOR_TYPE` and `OUTPUT_FORMAT` set while
`PIPELINE=hl7` is a startup failure, not a silent no-op:
`{name} is only valid when PIPELINE=generic (current PIPELINE=hl7).`

§12.2 `hl7-xsd` names a `Flow` (`06-validation.md` §3.1); an unknown group
is a startup failure. `VALIDATION_SCHEMA` is not required by `hl7apy`.

§12.3 `.env` files are not read (§1; upstream loaded one with
`python-dotenv`).
