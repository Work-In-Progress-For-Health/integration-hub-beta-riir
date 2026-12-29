# 10 — Senders

Egress: delivering a message from Service Bus to a destination system over
MLLP or SOAP. Implemented by `crates/hl7-sender`,
`crates/hl7-subscription-sender`, `crates/soap-sender`,
`crates/soap-subscription-sender`.

Reference implementation: `Integration-Hub-Beta/hl7_sender/`,
`hl7_subscription_sender/`, `soap_sender/`, `soap_subscription_sender/`.

The four are one pipeline with two axes: **source** (queue or topic
subscription) and **transport** (MLLP or SOAP). §2 is common; §3 and §4 are
the transports; §5 is the `-subscription-sender` variant. `hl7-sender` and
`soap-sender` can read a topic subscription themselves
([`02-configuration.md`](02-configuration.md) §6.1.1, §6.3.1), and then still
write to the message store; §5's do not.

---

## §1 Shape

Each sender is a receive loop that, per message: emits an audit event,
optionally persists the message, waits for its throttle slot, delivers it,
evaluates the acknowledgement, and reports handled or not handled.

§1.1 A sender MUST report **not handled** for anything short of a positive
acknowledgement, so the message is abandoned and retried. It MUST NOT
complete a message it did not deliver.

---

## §2 Common processing

`hl7_sender/application.py :: _process_message`.

```
1  decode the body as UTF-8
2  read the incoming application_properties
3  log CorrelationId / WorkflowID / SourceSystem / MessageReceivedAt at info
4  MESSAGE_RECEIVED event, audit text "Message received for HL7 sending"
5  parse the ER7, read MSH-10 as the message id, log it at info
6  if this is the first delivery attempt (§2.2), send to the message store
7  throttle (§2.4)
8  deliver (§3 or §4)
9  evaluate the acknowledgement
10 on success: messages_sent metric +1
11 MESSAGE_PROCESSED event, audit text
   "Message sent successfully, received ACK: {ack}"
12 return the acknowledgement's verdict
```

§2.1 Invalid UTF-8 at step 1 is dead-lettered as InvalidMessageEncoding.
The bytes never reach the store, receiver or log. Continue with the next
message because redelivery cannot repair the encoding (spec/index §0.9,
audit F06). Receiver NACK ordering in §3.7.1 is unchanged.

Step 11 emits `MESSAGE_PROCESSED` **even when the acknowledgement was
negative**. The Python does this, and the verdict is carried by the return
value rather than the event. A negative acknowledgement is therefore visible
as a `MESSAGE_PROCESSED` whose audit text names the code — not as a
`MESSAGE_FAILED`.

§2.2 **First-attempt detection.** The Service Bus delivery count is read;
zero or less means a first attempt. A missing or unparseable value MUST be
treated as a first attempt. On a retry, the store send is skipped and the
skip is logged at info naming the correlation id and the delivery count.

§2.3 **Batch sizing.** The receive batch size is `MAX_BATCH_SIZE`, reduced
so a whole batch fits inside the Service Bus lock-renewal window:

```
window    = LOCK_RENEWAL_DURATION_SECONDS (300) - 30
allowable = floor(window / throttle_interval) + 1
batch     = clamp(allowable, 1, MAX_BATCH_SIZE)
```

With no throttle configured the batch is `MAX_BATCH_SIZE`. A reduction MUST
be logged at warn naming both sizes, the limit and the interval.

§2.3.1 `MAX_BATCH_SIZE` MUST be positive. Zero is a **startup failure** naming
the variable: a sender that asks for no messages receives none, for ever, with
its health check green. `rest-sender` (§8.7) and `message-store-service`
already refused it.

§2.4 **Throttling.** `message_throttler.py`. Configured by
`MAX_MESSAGES_PER_MINUTE`; absent means unthrottled. The interval is
`60 / max_messages_per_minute` seconds.

§2.4.1 The first message is never delayed.

§2.4.2 Subsequent messages wait until `last_target + interval`. If that
moment has already passed — the sender was idle, or is behind — the target
is reset to *now* rather than to the overdue moment, so a burst is not
emitted to catch up. This is the subtle part and MUST be reproduced: the
recorded time is the *target*, not the actual send time.

§2.4.3 A configured value of zero or less is a startup failure.

§2.4.4 **Checked arithmetic** (`rust-checked-arithmetic`; `ihb-sender`,
`rest-server`, `message-store-service`, `message-replay-job` and `buswatch` deny
`arithmetic_side_effects`, `as_conversions`, `indexing_slicing`,
`string_slice`, `integer_division` and `unreachable`). Declarations for the
throttle: a slot too far ahead to represent as an `Instant` is treated as
passed, so the target is now (§2.4.2); a window that fits more messages than a
`usize` can count is bounded by the configured batch size, which is the
declared ceiling (`batch_size` is never above it and never below 1).

§2.5 **Store event.** Built per [`03-message-bus.md`](03-message-bus.md) §6
with `RawPayload` = the message body, `XmlPayload` = the schema-unaware
v2.xml conversion, `SessionId` = the sender's own `INGRESS_SESSION_ID`, and
the received metadata for the rest. A conversion failure is logged at error,
emitted as `VALIDATION_FAILED` with
`Failed to generate XML payload for message store: {error}`, and the event
is still sent with a null `XmlPayload`.

§2.5.1 **A store event holds only values the message carried.** `N/A` is how a
log line shows an absent value ([`03-message-bus.md`](03-message-bus.md) §4.3)
and MUST NOT enter the event. An absent `CorrelationId` or `SourceSystem` is
stored blank, and the event then has no broker `message_id`, because a shared
one invites duplicate detection to drop all but the first. An absent
`MessageReceivedAt` means **no event is sent**: it is logged at error and the
delivery goes on, as for a missing session. The store requires a valid time and
refuses the whole batch without one ([`12-message-store.md`](12-message-store.md)
§3.6, §4.3), so sending it would cost up to 99 other messages their audit copy;
and no time is invented, because the column records when the message reached the
Hub. Found 2026-12-22 by replaying a message through a sender: its event read
`"MessageReceivedAt":"N/A"` and the store answered `Invalid received_at
timestamp`. [`13-message-replay.md`](13-message-replay.md) §4.1.3 removes the
usual cause.

§2.6 **Failure classification.**

| Failure | Log | `MESSAGE_FAILED` validation result |
| --- | --- | --- |
| Timeout or connection error | `Failed to send message {id}: {e}` | `Message sending failed - connection/timeout error` |
| Anything else | `Unexpected error while processing message: {e}` | `Unexpected processing error` |

Both return not handled.

---

## §3 MLLP delivery

`hl7_sender/hl7_sender_client.py`.

§3.1 One long-lived TCP connection to `RECEIVER_MLLP_HOST:RECEIVER_MLLP_PORT`,
each attempt bounded by `ACK_TIMEOUT_SECONDS` (§3.9).

§3.2 Before each send, the connection is checked for closure and rebuilt if
the peer has gone away. A rebuild is logged at info.

A connection with **unread data waiting** is rebuilt too, and logged at warn
(§3.8.1).

§3.2.1 The staleness check sees a close only after the runtime's I/O driver
has registered it (`poll_peek` with a waker that does nothing). A peer that
closes in the instant before a send is therefore not detected, and that send
fails with a connection error rather than being rebuilt. A connection idle
for longer than one driver turn is detected. Found by
`a_connection_the_peer_closed_is_rebuilt_rather_than_reused`, which waits a
driver turn for this reason.

§3.3 The message is MLLP-framed, written, and a framed reply is read.

§3.3.1 One payload must fit in one frame. A literal `<VT>` or `<FS>` in
the payload makes that impossible. Before opening or writing the socket,
refuse it under §2.6's second row. A receiver could otherwise acknowledge
a prefix ending at an embedded `<FS><CR>` and the sender would complete the
whole message, contrary to §1.1. Test
`framing_bytes_in_a_payload_cannot_earn_an_ack_for_a_partial_message`
checks both bytes.

§3.4 **Timeout retry.** An attempt that times out (§3.9) closes the connection, opens a new
one, and retries the send **exactly once**. A second timeout closes the
connection and fails with
`No ACK received within {n} seconds`, classified as a timeout by §2.6.

§3.5 Any other socket error closes and rebuilds the connection, and fails
with `Connection error while sending message: {e}`, classified as a
connection error.

§3.6 The reply's MLLP framing is stripped before evaluation.

### §3.7 Acknowledgement evaluation

`ack_processor.py :: get_ack_result`.

| Condition | Verdict |
| --- | --- |
| Reply has no `MSA` segment | failure, logged `Received a non-ACK message` |
| `MSA-1` in `{AA, CA}` | success, logged `Valid ACK received.` at info |
| Any other `MSA-1` | failure, logged `Negative ACK received: {code} for: {control_id}` where the control id is the reply's `MSH-10` |
| The reply cannot be parsed | failure, logged with a backtrace |

§3.7.1 **`AR` is dead-lettered; everything else is retried.** Upstream
`62b8c34` (`ack_processor.py :: AckOutcome`) classifies a reply as one of:

| Outcome | When | Settlement | Event | Metrics |
| --- | --- | --- | --- | --- |
| `SUCCESS` | `MSA-1` in `{AA, CA}` | complete | `MESSAGE_PROCESSED` | `messages_sent` |
| `AE` | any other `MSA-1` except `AR`, recognised or not | abandon; the rest of the batch waits | `MESSAGE_FAILED`, validation result `Recoverable NACK (AE) - message will be retried` | `messages_nack_ae`, `messages_retry_attempt` |
| `AR` | `MSA-1 = AR` | **dead-letter** with reason `AR` and description `Application Reject ACK (AR) for message_id={MSH-10}, correlation_id={id}`; the rest of the batch waits | `MESSAGE_FAILED`, validation result `Non-recoverable NACK (AR) - message routed to dead-letter/escalation path` | `messages_nack_ar` |
| `INVALID` | no `MSA`, or the reply cannot be parsed | abandon | `MESSAGE_FAILED`, validation result `Recoverable NACK (INVALID) - message will be retried` | none |

The three NACK metrics carry `ack_code`, `correlation_id`, `message_id` and
`endpoint` (`04-observability.md` §3.1.3). The dead-letter description
carries identifiers and **never** payload (`index.md` §0.8): a dead-letter
queue is read by people who are not entitled to the message.

An acknowledgement that names another message is `INVALID` whatever its code
(§3.8.2).

This supersedes the earlier rule that `AR` and `AE` were both retried until
`MaxDeliveryCount`. It applies to the two HL7 senders only; the SOAP senders
are unchanged (§4.4), and keep the single-state `Rejected` verdict and
the `MESSAGE_PROCESSED` event that goes with it (§2.1).

### §3.8 An acknowledgement must be this message's

Deviation from the Python, which reads the next frame on the connection as the
answer to the message it has just sent. On a long-lived connection (§3.1) that
is unsafe: a receiver that sends two frames for one message (`CA` then `AA`
in enhanced mode, or a duplicate) leaves one behind, the next message takes it
as its own, and from then on every answer is one message late. Found
2026-12-22: a receiver that acknowledged message 1 twice and answered `AE` to
message 2 had message 2 **completed**, which §1.1 forbids.

§3.8.1 **Data waiting before a send is never read as a reply.** Nothing has
been sent that it could be answering, so the connection is dropped and a new
one opened. The rest of the frame may still be in flight. This includes
surplus bytes returned by the same read as the previous reply. A socket
peek cannot see those bytes. Keep the first reply and close the connection.
Test `a_second_reply_already_in_the_read_buffer_also_forces_a_reconnect`
reproduced the missed reconnect on 2026-12-29.

§3.8.2 **A non-blank `MSA-2` that differs from the sent `MSH-10` is not a
delivery**, whatever `MSA-1` says: outcome `INVALID` (§3.7.1), abandoned and
redelivered. It is judged before the code, so another message's `AR` cannot
dead-letter this one. The comparison ignores surrounding white space and
nothing else. The log line carries neither id. The message may in fact have
been accepted; redelivering it is the safe direction.

§3.8.3 **A blank `MSA-2` is accepted**, with a warning, and judged by its code
alone. HL7 requires the field but receivers omit it, and refusing would stop a
working flow. §3.8.1 is then the only protection.

§3.8.4 After any `INVALID` outcome the connection is dropped, because the real
acknowledgement may still arrive on it.

*Assumption, unverified against production:* MPI and the other receivers echo
`MSH-10` in full. One that truncates or rewrites it would have every message
refused, retried and dead-lettered; check each receiver before cutover.

### §3.9 One deadline per attempt

`ACK_TIMEOUT_SECONDS` bounds a **whole attempt**: connecting, writing and
reading the reply to its last byte. Deviation from the Python, whose socket
timeout applies to each operation. Until 2026-12-22 the timeout here restarted
on every read and covered neither the connect nor the write: with a timeout of
500 ms, a peer sending one byte every 50 ms and a peer that never read were
both still holding the sender after 10 s, and nothing would have ended it. With
§3.4's retry a message therefore takes at most twice `ACK_TIMEOUT_SECONDS`.
A large message on a slow link now has to be written, as well as answered,
inside the timeout.

---

## §4 SOAP delivery

`soap_sender/soap_sender_client.py`.

§4.1 An HTTP client with `Content-Type: text/xml; charset=utf-8`, an
`Authorization: ApiKey {key}` header when `SOAP_API_KEY` is set, and a
client certificate when `SOAP_CLIENT_CERT_PATH` is set.

§4.2 The ER7 is wrapped:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/">
  <soapenv:Header/>
  <soapenv:Body>
    <SendHL7Message>
      <hl7Message>{escaped}</hl7Message>
    </SendHL7Message>
  </soapenv:Body>
</soapenv:Envelope>
```

with `&`, `<` and `>` escaped — and only those three, matching the Python.

§4.3 A request timeout retries **once** with a fresh client, then fails with
`No SOAP response within {n} seconds`. A connection error fails immediately
with `SOAP connection error: {e}`.

### §4.4 Response evaluation

`soap_ack_processor.py :: get_ack_result`.

| Condition | Verdict |
| --- | --- |
| HTTP status not in `{200, 202}` | failure |
| Body contains the substring `Fault` | failure — checked before parsing, and independent of status |
| A `Status` element with text in `{AA, CA}` | success |
| A `Status` element with any other text | failure |
| Body is empty, or only white space | **success** |
| Body is XML whose root element is an `Envelope`, with no `Status` element | **success** |
| Any other body | failure (§4.4.1b) |

§4.4.1 The two success rows without a `Status` are deliberate: some endpoints
answer a minimal 200 with an empty body. They are also the reason the `Fault` substring check in row 2
exists at all — a fault must not slip through as "no status element".

§4.4.1a **Checked arithmetic** (`rust-checked-arithmetic`): `soap-sender` denies
`arithmetic_side_effects`, `as_conversions`, `indexing_slicing`, `string_slice`,
`integer_division` and `unreachable`. `status_element` parses XML via
`roxmltree` and reads the first element whose local name is `Status`
(concatenating its text nodes across attributes and comments). White space
around the document is ignored.

§4.4.1b **A body that is not SOAP is not a delivery.** Deviation from the
Python, which accepts any 200 or 202 that carries neither a fault nor a
`Status`. A gateway's sign-in page, a proxy's error page or a truncated
response all answer 200, and none says the endpoint saw the message; completing
it would lose it (§1.1). Found 2026-12-22: an HTML page answered with 200
completed the message. The root is matched by local name, because SOAP 1.1, 1.2
and WIS (§4.6.2) use different namespaces. A `Status` element is still believed
wherever it is, envelope or not, as in the Python. The failure is retried like
any other in this table. *Unverified against production:* an endpoint that
answers success with bare text or JSON would now have every message retried.

§4.4.2 Failure acknowledgements and logs MUST NEVER include raw SOAP response
bodies, `<faultstring>` text, or unrecognised `<Status>` text (`spec/index.md`
§0.8): record only the HTTP status, byte length, or an allow-listed status token
(`UNRECOGNISED` otherwise).

§4.4.3 **Checked arithmetic** (`rust-checked-arithmetic`): `rest-sender` denies
`arithmetic_side_effects`, `as_conversions`, `indexing_slicing`, `string_slice`,
`integer_division` and `unreachable`. An attempt number that cannot be advanced
ends the attempts (the delivery fails as "failed after N attempt(s)"); the
back-off is `base * 2^(attempt - 1)` computed as `2^attempt / 2`, so it has no
subtraction to underflow; `join_url` finds the path after the authority
without matching the lowercased origin as a prefix (the same results as before
on 200,000 generated URL pairs and the cases with an uppercase host).

§4.5 `WS_SECURITY_ENABLED` is reserved and MUST be `false`. A `true` value
is a startup failure until this section specifies the header. `SOAP_ENDPOINT_URL`
MUST be a valid `http://` or `https://` URL without embedded credentials,
checked at startup; `SOAP_CLIENT_CERT_PATH` supplies a PEM certificate+key
bundle for mutual TLS on `https://` endpoints.

### §4.6 The WIS envelope (`SOAP_ENVELOPE_FORMAT=wis`)

Upstream `soap_sender` after `0f0164b` (the WDS → WIS flow).

§4.6.1 `soap-sender` reads `SOAP_ENVELOPE_FORMAT`,
trimmed and lower-cased. `wis` selects the envelope below; **any other value,
including unset, selects §4.2's**, as the Python does. The subscription
variant does not read it, as the Python's does not.

§4.6.2 The WIS envelope carries HL7 v2 **XML**, not ER7. The ER7 is
converted with `ihb_validation::convert::er7_to_xml` and the result is
escaped for `&`, `<`, `>` **and `"`** (unlike §4.2) and placed as text:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<ns1:Envelope xmlns:ns1="http://Cypris.Nhs.Wales.Uk/CaptureFromFiorona/Input">
  <ns1:Body>
    <ns3:CaptureFromFiorona xmlns:ns3="http://Cypris.Nhs.Wales.Uk/">
      <ns3:inputString>{escaped v2 XML}</ns3:inputString>
    </ns3:CaptureFromFiorona>
  </ns1:Body>
</ns1:Envelope>
```

§4.6.3 A message that cannot be converted is a delivery failure of the
`Unexpected` class (§2.6): abandoned and retried, not posted. The error text
carries the converter's structural reason, never message content.

§4.6.4 §4.3 and §4.4 apply unchanged. Tests: the Python's four envelope
assertions (element names, escaped namespace `urn:hl7-org:v2xml`, the
`ADT_A05` structure, well-formed XML), `"` escaped, the default format
unchanged, and an unconvertible message not posted.

---

## §5 The subscription variant

§5.1 Identical to §2–§4 except that the receiver is a topic subscription
(`INGRESS_TOPIC_NAME`, `INGRESS_SUBSCRIPTION_NAME`) and the session is
optional.

§5.2 `hl7-subscription-sender` does **not** write to the message store: the
message was already stored by whichever component published to the topic.
It has no `MESSAGE_STORE_QUEUE_NAME`.

§5.3 Everything a receiver labels with its queue name uses
`"{topic}/{subscription}"`, per
[`03-message-bus.md`](03-message-bus.md) §2.2.

---

## §6 Tests

§6.1 Unit: §2.2's first-attempt detection, including missing and
unparseable delivery counts.

§6.2 Unit: §2.3's batch sizing, at each boundary — unthrottled, a fast
interval, and an interval so slow that only one message fits.

§6.3 Unit: §2.4's throttle, with a virtual clock: the first send is
immediate, a second within the interval waits exactly the remainder, and a
send after a long idle does not burst (§2.4.2).

§6.4 Unit: §3.7 and §4.4's evaluation tables, every row.

§6.5 Unit: §4.2's envelope, including the escaping and, crucially, that `"`
and `'` are *not* escaped.

§6.6 Integration: `hl7-sender` against a real MLLP listener that answers
`AA`, `AE`, a non-ACK message, and nothing at all — asserting the verdict
and the disposition in each case.

§6.7 Integration: §3.4's single retry, by having the listener drop the first
connection and answer on the second.

§6.8 Integration: `soap-sender` against `wiremock` covering every row of
§4.4.

---

## §7 Database sender (`db-sender`)

Reference implementation: `Integration-Hub-Beta/senders/db_sender/`
(upstream `#422`, `#433`, after `9e797ac`; the local service was renamed
`wrrs-stmsg-dbsender` in `#433`). Implemented by `crates/db-sender`.

§7.1 **Shape.** A generic outbound service: one topic subscription in, one
SQL Server stored procedure call out, per message. It is **not** the §2
pipeline: no throttle, no message-store write, no acknowledgement to
evaluate. The first deployment is RISP → WRRS (`dbo.prQueueMessage` in
database `DRS`); another database flow is a new environment file, not new
code. §1.1 holds: a message is completed only after the procedure
**committed**.

§7.2 **Per message**, in order:

```
1  decode the body as UTF-8 (invalid: dead-letter, reason InvalidMessageEncoding)
2  read the incoming application_properties for the correlation id
3  extract the MSH only, for logging (§7.5)
4  MESSAGE_RECEIVED event, text "Message received for execution of {proc}"
5  BEGIN; EXEC {proc} @Message, @IsPriority; COMMIT
6  messages_sent metric, best effort
7  MESSAGE_PROCESSED event, best effort: the procedure has committed, so a
   logging failure MUST NOT cause redelivery
8  complete the message
```

§7.3 **Failure classes** (`db_client.py`):

| Class | Meaning | Action |
| --- | --- | --- |
| Transient | connection or login transport failure, timeout, deadlock (`1205`), `233`, `10054`, `10060`, the codes of §7.3b, or a message containing `timeout`, `deadlock` or `communication link failure` (case-insensitive) | log at warn, **abandon** the message and the rest of the batch (`03-message-bus.md` §5.2.2); no `MESSAGE_FAILED` |
| Fatal | any other error the server reported (procedure missing `2812`, permission, conversion, login `18456`) | `MESSAGE_FAILED` event, **dead-letter** with reason `StoredProcedureExecutionFailed` and description `SQLState: {state}, Code: {code}: {message}`; the batch continues |
| Unexpected | anything else | log, abandon |

TDS does not carry a SQLSTATE, so `{state}` is `UNKNOWN`, which is the
Python's own default. The connection is discarded after **any** failure
(`12-message-store.md` §5.2).

§7.3a **A non-zero return code is a failure** (deviation from upstream,
recorded in `docs/upstream-sync-2026-10.md`). Upstream's `db_sender` ignores
the procedure's return code; its own `mock_db_receiver` (#446) documents that
the real WRRS `dbo.prQueueMessage` rejects a message with `RETURN 55555` and
raises **no SQL error**, so upstream completes a message that was never
stored. Here the statement is `DECLARE @rc INT; EXEC @rc = {procedure} …;
SELECT @rc;` and the call fails unless the final result set carries `0`:

- a non-zero code rolls the transaction back and is **Fatal** (the content
  was refused; a retry is refused again): dead-letter, reason
  `StoredProcedureExecutionFailed`, description
  `SQLState: UNKNOWN, Code: {abs(code)}: the stored procedure returned code
  {code}; nothing was stored`;
- a missing return code is Fatal too: no evidence of storage is never
  evidence of success;
- the description carries the **code only**. The procedure has no message
  text, and none is taken from the message, so no patient data can reach the
  dead-letter queue by this route (§7.4).

*Assumption, unverified against production:* every non-zero code means "not
stored". If the production procedure returns non-zero for a harmless case,
those messages are dead-lettered rather than lost and can be replayed; narrow
this clause to the codes that mean rejection. Tested on SQL Edge with the
`SCENARIO-REJECT`, `SCENARIO-ERROR` and `SCENARIO-TIMEOUT` tokens in
`local/sql/init-drs-db.sql` (`crates/db-sender/tests/against_sql_server.rs`).

§7.3b **A server that is unavailable or busy is transient** (deviation from
upstream, whose list stops at the four codes above). Azure SQL reports a
failover, a scale operation or throttling as a server error with its own
code: `40613`, `40197`, `40501`, `10928`, `10929`, `49918`, `49919` and
`49920`; a blocked table reports `1222`, whose text says `time out` and so
misses the `timeout` phrase. All were classed Fatal until 2026-12-22, and
because a Fatal failure lets the batch continue (the table above), a failover of seconds
would have moved every waiting message to the dead-letter queue. They say
nothing about the message, so they are retried. `18456` (login) stays Fatal
as the table says, matching upstream.

§7.4 **Server messages are sanitised before they are logged, evented or
dead-lettered.** SQL Server echoes parameter values into some messages;
those would carry a patient identifier into a dead-letter description.
Three patterns are replaced, case-insensitively: the parenthesised list
after `The duplicate key value is` becomes `(***)`; the quoted text after
`Truncated value:` becomes `'***'`; the quoted text after `converting [the]
[type] value` becomes `'***'`. Quotes may contain a doubled `''`.
Ambiguous boundaries and login refusals suppress the whole message.
Driver diagnostics for SQL execution and login retain the native code
where available and omit all free text. A delimiter inside an echoed
value cannot be distinguished reliably from the end of a field (audit F07,
spec/index §0.8, spec/12 §5.7). Classify failures before removing the text.

§7.5 **Only the MSH is ever logged** (Caldicott principle 3). The extractor
accepts ER7 (the first line starting `MSH`) or HL7 v2 XML (the `MSH` element,
at any depth, namespaced or not) and returns the MSH text, `MSH-10` and
`MSH-9`. Empty input, a body with no MSH and a malformed XML body return the
placeholders `[Empty message body]`, `[No MSH segment identified]` and
`[XML MSH extraction failed - structure malformed]`, with `UNKNOWN` ids.
The MSH text goes only to the audit events (which redact, `04-observability.md`
§2). Deviation from the Python: **tracing log lines carry the control id and
message type, never the MSH text.** Second deviation: upstream's regex salvage
of a closed `<MSH>..</MSH>` from XML that does not parse is **not** ported.
Malformed XML is invalid data, and a salvage would be a fallback for it
(`rust-checked-arithmetic` RCA-DECL-6, RCA-IN-6): it returns the placeholder, so
the control id and trigger are `UNKNOWN` and the message dead-letters on its
missing identifiers as §7.8 says. An `MSH` line with no character after the
name has no separator and is not an `MSH` (no `|` is assumed).

§7.6 **Configuration**, in addition to the shared variables
(`SERVICE_BUS_CONNECTION_STRING` / `SERVICE_BUS_NAMESPACE`,
`HEALTH_CHECK_HOST`, `HEALTH_CHECK_PORT`, `HL7_LOG_REDACTION_ENABLED`):

| Variable | Default | Meaning |
| --- | --- | --- |
| `INGRESS_TOPIC_NAME`, `INGRESS_SUBSCRIPTION_NAME` | — | **Required** |
| `INGRESS_SESSION_ID` | *(unset)* | Session; unset is a plain subscription receiver |
| `DB_SERVER`, `DB_PORT`, `DB_NAME` | `localhost`, `1433`, `DRS` (`Clinical_Results` for `trrr`) | The server as ODBC names one ([`12-message-store.md`](12-message-store.md) §5.11) |
| `DB_STORED_PROCEDURE` | `dbo.prQueueMessage`; `dbo.prQueueIdUpdate` for `queue_id_update`; `dbo.spUpdateIdentifier` for `update_identifier`; `dbo.spProcessIdUpdate` for `trrr` (both request types) | One to three `.`-separated identifiers (`[A-Za-z0-9_@#$]`). Anything else is a startup failure: the name is spliced into `EXEC` |
| `DB_USERNAME`, `DB_PASSWORD` | `sa`/`MSSQL_SA_PASSWORD` fallback | Both or neither |
| `DB_ENCRYPT`, `DB_TRUST_SERVER_CERTIFICATE` | `Yes`, `No` | `Yes`/`No` only |
| `DB_CONNECTION_TIMEOUT`, `DB_COMMAND_TIMEOUT` | `30`, `60` | Seconds, positive |
| `MANAGED_IDENTITY_CLIENT_ID` | *(unset)* | |
| `DB_PROCEDURE_TYPE` | `queue_message` | `queue_message`, `queue_id_update` (§7.8), `update_identifier` (§7.9) or `trrr` (§7.10), case-insensitive. **Anything else is a startup failure**; upstream treats it as `queue_message`, so a typo runs the wrong procedure and fails at the first message |
| `SOURCE_SYSTEM` | `328` | The authority an `A31` is taken to come from when neither the `SourceSystem` property nor `MSH-3.1` says (§7.8) |
| `DEFAULT_IS_PRIORITY` | `0` | Non-zero sets `@IsPriority` |
| `MAX_BATCH_SIZE` | `10` | Positive; zero is a startup failure (§2.3.1) |
| `WORKFLOW_ID`, `MICROSERVICE_ID`, `PEER_SERVICE` | `risp-to-wrrs`, `wrrs_stmsg_dbsender`, `WRRS`; for `trrr`, `lims-to-trrr`, `db_sender_trrr`, `TRRR` | |
| `HEALTH_BOARD`, `PEER_SERVICE` | `SHARED`, `WRRS` | |

`DB_ENCRYPT=Yes` (the default) makes TLS mandatory
(`12-message-store.md` §5.8): a server that will not encrypt, or whose
certificate does not verify, is a connection failure. `DB_TRUST_SERVER_CERTIFICATE=Yes`
skips verification and is off by default. With neither `DB_USERNAME` nor
`DB_PASSWORD` the sender uses its managed identity (`MANAGED_IDENTITY_CLIENT_ID`
selects a user-assigned one); `12-message-store.md` §5.4. The connection is
lazy and long-lived (§5.1).

§7.8 **Queue ID Update** (`DB_PROCEDURE_TYPE=queue_id_update`; upstream
`#455`, `handlers/queue_idupd_handler.py`). The same service, a second
procedure: instead of passing the message whole, it reads patient identifiers
out of an `A31` or `A40` and calls `dbo.prQueueIdUpdate` with six
parameters. The first deployment is LIMS → WRRS (`wrrs_idupd_dbsender`).
Implemented by `ids.rs` (reading), `idupdate.rs` (choosing the parameters) and
`SqlRunner::execute_id_update`.

| Trigger | `@Provider…` | `@Old…` | `@New…` |
| --- | --- | --- | --- |
| `A31` | the `PID-3` identifier whose authority is the **source system**, and that authority | `NULL`, `NULL` | the `PID-3` identifier with authority `NHS`, and `NHS` |
| `A40` | `NULL`, and the old authority | `MRG-1`'s identifier and authority | the `PID-3` identifier of the **same authority as `MRG-1`**, and that authority |
| any other | dead-letter `UnsupportedTriggerEvent` | | |

The **source system** of an `A31` is, in order: the Service Bus
`source_system` or `SourceSystem` property (trimmed, non-blank), `MSH-3.1`,
`SOURCE_SYSTEM`. The trigger is `MSH-9.2` (else `MSH-9.1`), read from ER7 or
HL7 v2 XML.

A `CX` is read in two layouts, because the estate produces both: standard
`ID^^^AUTH^TYPE` (authority is component 4) and compacted `ID^AUTH` or
`ID^AUTH^TYPE` (component 2). Only the first sub-component of an authority is
used (`NHS&x&y` is `NHS`); authorities compare case-insensitively; `PID-3` and
`MRG-1` are searched repetition by repetition, in order.

Dead letters, decided **before any database call**, each logged as
`MESSAGE_FAILED` (`Message rejected for {proc}: {reason} - {description}`):

| Reason | When | Description |
| --- | --- | --- |
| `UnsupportedTriggerEvent` | not `A31`/`A40` | `Trigger event {t} is not supported for Queue ID Update` |
| `MissingOldIdentifier` | `A40`, no `MRG-1` id | `Missing old identifier` |
| `MissingOldAssigningAuthority` | `A40`, no `MRG-1` authority | `Missing old assigning authority` |
| `MissingNewIdentifier` | `A40`, no `PID-3` id of that authority | `Missing new identifier` |
| `MissingLimsIdentifier` | `A31`, no id of the source system | `Missing identifier with authority {source}` |
| `MissingNhsIdentifier` | `A31`, no `NHS` id | `Missing NHS identifier` |
| `MultiplePatientGroups` | §7.8.3 | `{trigger} messages with more than one MRG or PID segment are not supported` |
| `IdentifierTooLong` | §7.8.1 | `The {field} is longer than {n} characters` |

**No description contains an identifier**: it names the authority or the
field, never the value (§7.5). A database failure is classified as §7.3 says,
unchanged.

§7.8.1 **A value wider than its column is refused.** The procedure's
parameters are `varchar(20)` (identifiers) and `varchar(10)` (authorities),
and **SQL Server does not reject a longer string: it truncates it silently
and the `INSERT` succeeds.** For a patient identifier that stores a different
identifier. Found by `tests/against_sql_server.rs` (which pins the server
behaviour); upstream has the same hole, since `pyodbc` binds the same way.
`plan` therefore returns `IdentifierTooLong` for any value over its column,
and the runner is never given one.

§7.8.2 **Deviations from upstream.** (a) An unknown `DB_PROCEDURE_TYPE` is a
startup failure (§7.6). (b) XML that does not parse yields no identifiers, so
the message dead-letters as missing one; upstream falls back to regular
expressions over the broken text. The producers here (`rest-server`,
`hl7-soap-server`) emit ER7. (c) §7.8.1. (d) §7.8.3.

§7.8.3 **A message about more than one patient is refused**, for `A31` and
`A40` alike: more than one `PID` or more than one `MRG` dead-letters as
`MultiplePatientGroups` before any database call. The reason is §7.9's: the
`MRG` is read from the first segment and `PID-3` is searched in every `PID`,
so two patients in one message can yield one patient's old identifier and
another's new one. This clause was missing until 2026-12-22, when an `A40`
whose first `PID` had no identifier of `MRG-1`'s authority was seen to plan
patient A's old identifier against patient B's new one. A two-patient `A31`
linked A's local identifier to B's NHS number the same way.

§7.9 **WCRS identifier update** (`DB_PROCEDURE_TYPE=update_identifier`;
upstream `#462`, `handlers/update_identifier_handler.py`). A third
procedure for the same service: an `ADT^A40` from CAV PMS becomes three
**string** parameters of `dbo.spUpdateIdentifier` (strings, so a leading zero
survives): `@OldIdentifier` (`MRG-1.1`), `@OldIdentifierAssigningAuthority`
(`MRG-1.4.1`, as it came) and `@NewIdentifier` (the `PID-3` identifier whose
authority matches `MRG-1.4.1`). Implemented by `idupdate::plan_update_identifier`,
`ids::count_segments` and `SqlRunner::execute_update_identifier`; it reads
identifiers the way §7.8 does.

Dead letters, before any database call: `UnsupportedTriggerEvent` (not
`A40`), **`MultiplePatientGroups`** (more than one `MRG` or `PID`),
`MissingOldIdentifier`, `MissingOldAssigningAuthority`, `MissingNewIdentifier`.
The multi-patient refusal (also §7.8.3) is the clause that matters: the `MRG` is read from
the first segment but `PID-3` is searched in every `PID`, so a message with
two patients could pair one patient's old identifier with another's new one
and merge the wrong people. Upstream added it in the same PR, after review.
XML that does not parse is invalid data and is **not** guessed at: upstream's
text-scan fallback in `count_segments` is not ported, because it would name a
fallback for malformed input (RCA-DECL-6). A broken body counts as none and the
identifier readers find nothing in it either, so it dead-letters as
`MissingOldIdentifier` (as §7.8 does) and a broken two-patient message is still
never delivered. **Not
checked:** the widths of `spUpdateIdentifier`'s parameters (§7.8.1 does for
`prQueueIdUpdate`); no WCRS database was available, so a value wider than its
column may be silently truncated. Find the widths before first deployment.

§7.9a **The local procedures of §7.9 and §7.10 fail on request** (upstream
`#528`). A new identifier of `MOCK_ERROR` raises SQL error 50001 and stores
nothing, which is `Fatal` (§7.3), so the message is dead-lettered. Any other value
is stored. Tests, against a real SQL Server: `mock_error_is_fatal_for_trrr_and_stores_nothing`
and `mock_error_is_fatal_for_wcrs_and_stores_nothing`.

§7.10 **TRRR identifier update** (`DB_PROCEDURE_TYPE=trrr`; upstream `#458`,
reworked by `#467`, `senders/db_sender_trrr`). Upstream shipped this as a
second image; here it is a fourth procedure of the same crate (the design of
§7: *the next database flow is another environment file, not another crate*).

§7.10.0 **It has a binary of its own, `db-sender-trrr`**, for the image
`dbsendertrrr` that the release deploys to seven containers
(`18-deployment.md` §6.4.1). It is `db-sender` with `trrr` as the default for
`DB_PROCEDURE_TYPE`; a value that is set still decides. The Python has no such
variable, so those containers do not set it, and plain `db-sender` in one of
them would take each JSON request for HL7 and call `dbo.prQueueMessage`. The
local stack runs this binary with no `DB_PROCEDURE_TYPE`. Test:
`the_trrr_binary_needs_no_setting_the_python_does_not_have`.

**Since `#467` this sender does no HL7.** The mapping from a LIMS message to
procedure parameters moved to `lims-trrr-mapper`
([`09-transformers.md`](09-transformers.md) §11), which publishes one JSON
request per message to a topic. One `db-sender` per health board (ABMU, ABHB,
BCU, CT, CAV, HD), each on its own **unfiltered** session subscription of that
topic, receives **every** request, so a board's failure blocks no other. The
request type is read from the body, never configured: only a merge carries
`OldIdentifier`. Implemented by `trrr.rs` (reading) and
`SqlRunner::execute_trrr`.

| Request | Fields (the call order) | Call |
| --- | --- | --- |
| `NHS_ID_UPDATE` | `LIMSIdentifier`, `NewIdentifier`, `NewIdentifierAssigningAuthority` | `dbo.spProcessIdUpdate @P1, @P2, @P3` |
| `MERGE` (has `OldIdentifier`) | `OldIdentifier`, `OldIdentifierAssigningAuthority`, `NewIdentifier`, `NewIdentifierAssigningAuthority` | `dbo.spProcessIdUpdate @P1, @P2, @P3, @P4` |

**One procedure.** `dbo.spProcessIdUpdate` serves both (the default
`DB_STORED_PROCEDURE` for `trrr`); `dbo.TRRRIDUpdate` and `dbo.TRRRIDMerge`
of `#458` are gone. `dbo.spProcessResult` is TRRR's *results* procedure, not
this one; the local mock created it by mistake and `sql/init-clinical-results-db.sql`
now drops it. `TRRR_MAPPING_TYPE` is no longer read by this service
(a leftover value is ignored, as any unknown variable is).

**The payload** must be a JSON object holding **exactly** the fields of its
request type, each a **string**. Blank strings are allowed (`spProcessIdUpdate`
accepts them: the source message did not map that value); a request with
**every** field blank is refused, since it carries nothing to process. Every
parameter must be **ASCII** and within the mock procedure's `VARCHAR` width
(`100` for `*Identifier`, `50` for `*AssigningAuthority`), matching §7.8.1's
rule so parameter binding cannot silently truncate an identifier; confirm
deployed TRRR column widths against production SQL before go-live. Both
request kinds appear in the log as `request_type`; the identifiers never do.

A body that is not a request is dead-lettered with reason **`InvalidPayload`**,
before any call, with one of these descriptions: `Payload is not valid JSON`,
`Payload must be a JSON object`, `Missing or invalid {type} fields: {names}`,
`Unexpected fields for {type}: {names, sorted}`, `All {type} fields are blank`,
`TRRR field {name} contains non-ASCII characters`,
`TRRR field {name} exceeds maximum length of {limit} characters`. They name
fields and **never a value**, because the values include the NHS number.
Database failures are §7.3's, unchanged.

**Logging without the body.** The body is the NHS number, so nothing of it is
logged or put in an event. The log line and the `MESSAGE_*` events carry the
mapper's two Service Bus properties instead, `MessageControlId` (`MSH-10`) and
`MessageType`, as `MessageControlId=…, MessageType=…`, or `UNKNOWN` for each
absent one. (Upstream does the same: `_request_log_info`.)

**Deviations.** Upstream defaults to `DB_SERVER=TES06SRVSQLNOD1`,
`DB_USERNAME=TRRR`, `DB_PASSWORD=trrr`. Those are not defaults here: a
credential in source is a defect, and with neither set the sender uses its
managed identity (§7.6). The local environment files name `sa` and take the
password from `.secrets`. A body that is not UTF-8 dead-letters as `InvalidEncoding`, as
elsewhere in §7; upstream raises out of the handler. **Not run:** nothing
here has met a TRRR or `Clinical_Results` database other than the local mock;
the compose flows (`lims-to-trrr`, `-update`, `-merge`) have not been brought
up.

§7.7 Tests: the Python's configuration, MSH-extractor and sanitiser cases;
the application cases against a fake procedure runner (success calls once
with the exact body; fatal dead-letters with the sanitised description and a
`MESSAGE_FAILED`; transient abandons with no `MESSAGE_FAILED`; unexpected
abandons; a body that is not UTF-8 dead-letters without a call; patient
data absent from every dead-letter description). The Python's "a failing
`MESSAGE_PROCESSED` still completes" case has no counterpart: the event
logger cannot fail here, and step 7 follows the commit; and §7.3's classification table.
**Run against SQL Edge**, behind the `sqlserver` feature
(`tests/against_sql_server.rs`): both procedures, the `NULL`s of §7.8, a fatal
refusal followed by a reconnect, and §7.8.1's truncation. The first of these
was the first time either path had met a real server.

---

## §8 REST sender (`rest-sender`)

Reference implementation: `Integration-Hub-Beta/senders/rest_sender/`
(upstream `#503`, `#506`, `#519`, `#535`), which was `senders/fhir_sender/`
before (`#441`, `#442`, `#448`). Implemented by `crates/rest-sender`, which was
`crates/fhir-sender`. One binary, with a delivery **profile** for each receiver:

| `REST_SENDER_PROFILE` | Flow | Delivers | Clauses |
| --- | --- | --- | --- |
| `fhir_async` (default) | WPAS → PROMS | the Bundle of [`16-proms-transformer.md`](16-proms-transformer.md) to Promptly | §8.1 to §8.6 |
| `cdr_hl7_b64` | WDS → CDR | an HL7 v2 message to the Care Data Repository | §8.9, over §8.3 to §8.5 |

§8.1 **Shape.** One session, on a queue or a topic subscription, in; one
delivery out per message. Like §7 it is **not** the §2 pipeline: no throttle, no
message-store write, no HL7 acknowledgement. §1.1 holds: a message is completed
only when the receiver said it has it. From Promptly that is a non-error
`OperationOutcome`.

The WPAS-Promptly IG's asynchronous pattern:

```
POST  {REST_ENDPOINT_URL}          Content-Type: application/fhir+json
  202 Accepted + status URL        (or 200 + OperationOutcome: done)
GET   {status URL}                 until processing ends
```

§8.1a **Promptly's own form.** Its staging service departs from the IG twice
(upstream `#506`), and both forms MUST be read:

- The status URL is `statusUrl` in the `202`'s JSON body when there is no
  `Content-Location` header.
- The status body may be a wrapper: `status`, `traceId`, `details.currentStage`
  and `details.operationOutcome`. In order: an `error` or `fatal` issue, or a
  `status` containing `FAIL`, is a rejection; `status` `VALIDATED` is
  **delivered**, whatever the stage, because the `INTEGRATION` stage that
  follows may never end; any stage but `COMPLETE` means poll again; `COMPLETE`
  with an `OperationOutcome` is delivered.

For immediate and wrapped outcomes, require resourceType OperationOutcome
and a nonempty issue array with a recognized severity and nonblank code on
each issue. A malformed outcome cannot establish success, even when the
wrapper says COMPLETE (audit F02). VALIDATED can omit the outcome.
A POST is accepted as soon as its 202 headers arrive. A missing, oversized
or incomplete body cannot undo acceptance. Use Content-Location if available,
otherwise apply §8.2a (audit F01).

§8.2 **Outcomes.** One class per failure, each with one Service Bus action.

| Result | Class | Action |
| --- | --- | --- |
| `200`, or `202` then `200`, with an `OperationOutcome` having no `error`/`fatal` issue | | complete |
| `202`, then `VALIDATED` or `COMPLETE` (§8.1a) | | complete |
| `400`, `404`, `409`, any other `4xx` | `Permanent` | **dead-letter**, reason `PromptlyRejected` |
| `200` with an `error` or `fatal` issue | `Permanent` | dead-letter, reason `PromptlyRejected` |
| `401`, with OAuth2: one retry with a fresh token | | |
| `401` otherwise, `403`, a token endpoint that rejects the client | `Authorization` | log `ALERT`, **abandon** (redrive after the credentials are fixed) |
| `429` | | wait `Retry-After` (capped by `REST_MAX_RETRY_AFTER_SECONDS`), else the backoff; counts as an attempt |
| `5xx`, network error, timeout | | exponential backoff from `REST_BACKOFF_SECONDS`, up to `REST_MAX_ATTEMPTS`; then `Transient`, **abandon** |
| a `200` to the `POST` that is neither form of §8.1a, or says it is still processing | `Transient` | abandon |
| **after a `202`**, any of: no status URL, or one on another origin; a poll that is `404`, `3xx`, `401`, `403`, or fails after its retries; a `200` that cannot be read; polling past `REST_POLL_TIMEOUT_SECONDS` | `Unconfirmed` | **dead-letter**, reason `PromptlyUnconfirmed` |
| body is not a `Bundle` of `type=message`, or not UTF-8 | | dead-letter without a request, reason `InvalidFhirBundle` |

A dead-letter description is at most 1000 characters; a detail taken from
an `OperationOutcome` is at most 500 (`severity/code` for each issue, joined
by `; `, allow-listed per §8.6).

§8.2a **A message Promptly accepted MUST NOT be sent again.** Promptly takes
every `POST` for a new message. Abandoning after a `202` means redelivery and a
second `POST`: upstream sent one referral eleven times on 2026-12-08 (`#519`).
This port was made from the version before that and would have done worse. It
did not read `statusUrl` (§8.1a), so against Promptly's staging form **every**
accepted message would have been abandoned and sent again until its delivery
count ran out. Found 2026-12-23 by reading upstream; never deployed.

The dead letter's description carries Promptly's `traceId` and the status URL
without its query, so an operator can ask Promptly before redriving it.
**Deviation from upstream:** a status URL on another origin, and a `3xx` to a
poll, are `Unconfirmed` here and `PromptlyRejected` there. Neither says that
Promptly refused the message, and "rejected" invites an operator to resend it.

§8.2b **Polls are at least `REST_POLL_INTERVAL_SECONDS` apart.** Promptly asks
for no more than one in ten seconds, so a `Retry-After` can lengthen the gap (to
`REST_MAX_RETRY_AFTER_SECONDS`) and never shorten it.

§8.3 **Authentication**, one mechanism per environment (`REST_AUTH_MODE`,
default `api_key`):

- `api_key`: `X-API-Key: {REST_API_KEY}`. A blank key is refused.
- `oauth2_jwt_bearer`: §8.3a.
- `oauth2`: client-credentials grant against `REST_OAUTH_TOKEN_URL` (`https`,
  or `http` where §8.4 (a) allows it), sent as a form (`grant_type`, `client_id`, `client_secret`,
  `scope`), `Authorization: Bearer`. The token is cached and refreshed 60
  seconds before `expires_in` (default 3600). A `400`, `401` or `403` from
  the token endpoint is an `Authorization` failure; any other non-`200`, an
  unreachable endpoint or an unreadable response is `Transient`. The
  response body is never echoed. `expires_in` may be a number or, as Apigee
  sends it, a string. **Deviation:** upstream takes the default for one that is
  neither; here the response is unreadable (`AGENTS.md`: invalid input is an
  error, never repaired).

§8.3a **A signed assertion** (`oauth2_jwt_bearer`), for the CDR's Apigee gateway
(RFC 7523). The token request's form has `grant_type=client_credentials`,
`client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer`
and `client_assertion`, a JWT signed with `RS512` and `REST_OAUTH_PRIVATE_KEY`:

- Header: `alg` and `typ`, and no `kid`.
- Claims: `iss` and `sub` are `REST_OAUTH_CONSUMER_KEY`; `aud` is the token URL;
  `iat` and `nbf` are now; `exp` is five minutes later; `jti` is a new UUID.

Each token request signs a new one. The token is refreshed
`REST_TOKEN_REFRESH_MARGIN_SECONDS` before it expires, and lasts
`REST_TOKEN_DEFAULT_TTL_SECONDS` when the gateway does not say. The key is an
unencrypted RSA PEM of 2048 to 8192 bits, PKCS#8 or PKCS#1, and may have its line
breaks written as `\n`. One that cannot be used is a **startup failure** that says
what is wanted and quotes nothing.

Credentials are never printed: they are `Secret`s and appear in no `Debug`
output.

§8.4 **Safeguards.** (a) The endpoint and the token URL MUST be `https`; plain
`http` only with `REST_ALLOW_INSECURE_HTTP=true` (exactly that word), for local mocks.
Neither may have a user name or password before the host: it was never sent, and until
2026-12-24 the endpoint's was written to the log at every start.
(b) Redirects are **never followed**: a `3xx` is a `Permanent` rejection.
(c) The status URL (`Content-Location`, absolute, scheme-relative,
path-absolute or relative) MUST have the endpoint's scheme and host and
port, because the credentials are sent to it; otherwise `Unconfirmed`
(`Status URL origin differs from the configured endpoint`) **before** any
request is made to it. A scheme's default port is the same origin whether
written or not (`https://h` and `https://h:443`); refusing that spelling
dead-lettered a Bundle that Promptly had accepted. (d) A response is read to at most 1 MiB. (e) Every
request is bounded by `REST_TIMEOUT_SECONDS`, shortened to what remains of
the polling deadline.

§8.5 **Per message**, in order:

```
1  decode the body as UTF-8 (invalid: dead-letter, reason InvalidFhirBundle)
2  MESSAGE_RECEIVED event
3  the body is a Bundle with type "message" (else dead-letter, MESSAGE_FAILED)
4  deliver (§8.2): POST, then poll
5  Complete:   messages_sent metric, MESSAGE_PROCESSED event, complete
   Permanent / Unconfirmed: MESSAGE_FAILED, dead-letter
   Authorization / Transient: MESSAGE_FAILED, abandon the message and the rest of the batch
```

§8.6 **No Bundle reaches a log or an event.** A message Bundle is a patient
record. Upstream passes the whole body to `MESSAGE_RECEIVED`,
`MESSAGE_PROCESSED` and `MESSAGE_FAILED`; this port records
`FHIR Bundle, {n} bytes (content not logged)` instead, which is a
deliberate deviation (`AGENTS.md`: patient data never reaches a log). The
`OperationOutcome` detail that §8.2 puts in `MESSAGE_FAILED` and in a dead
letter is restricted strictly to allow-listed FHIR `issue.severity` and
`issue.code` tokens (`unknown` for unrecognised tokens), and NEVER includes
`details.text`, `diagnostics`, non-`OperationOutcome` JSON, or raw response text.
The `X-Progress` header of a `202` is free text too and is never recorded
(deviation: upstream puts it in the polling timeout's message). Of the wrapper
of §8.1a, `message` is never recorded; `traceId` is, when it is 1 to 64 letters,
digits, `-` or `_`, and `status` when it is letters and `_`. Upstream `#520` logs
every issue's text, up to 8,000 characters; that is **not ported**, because the
text can quote the patient. The `traceId` is how to look it up instead.

§8.7 **Configuration.** Each `REST_` name but `REST_SENDER_PROFILE`,
`REST_OAUTH_CONSUMER_KEY`, `REST_OAUTH_PRIVATE_KEY` and the two `REST_TOKEN_`
ones is also read as `FHIR_`, its name before `#503`, when the `REST_` one is
not set. So an image can be changed before its settings are. A problem is
reported under the name that was set.

| Variable | Default | Meaning |
| --- | --- | --- |
| `REST_SENDER_PROFILE` | `fhir_async` | `fhir_async` or `cdr_hl7_b64` (case-insensitive); anything else is a startup failure |
| `REST_ENDPOINT_URL` | — | **Required.** The full URL to post to |
| `REST_AUTH_MODE` | `api_key` | `api_key`, `oauth2` or `oauth2_jwt_bearer` (case-insensitive); anything else is a startup failure |
| `REST_API_KEY` | — | Required for `api_key` |
| `REST_OAUTH_TOKEN_URL` | — | Required for `oauth2` and `oauth2_jwt_bearer` |
| `REST_OAUTH_CLIENT_ID`, `REST_OAUTH_CLIENT_SECRET`, `REST_OAUTH_SCOPE` | — | Required for `oauth2` |
| `REST_OAUTH_CONSUMER_KEY`, `REST_OAUTH_PRIVATE_KEY` | — | Required for `oauth2_jwt_bearer` (§8.3a) |
| `REST_TOKEN_DEFAULT_TTL_SECONDS` | `1800` | `oauth2_jwt_bearer`: a token's life when the gateway does not say; positive |
| `REST_TOKEN_REFRESH_MARGIN_SECONDS` | `120` | `oauth2_jwt_bearer`: how early a token is replaced; positive |
| `REST_TIMEOUT_SECONDS` | `30` | Per request; positive |
| `REST_MAX_ATTEMPTS` | `3` | Per request, for `429`/`5xx`/network; positive |
| `REST_BACKOFF_SECONDS` | `2` | First backoff; doubles each attempt |
| `REST_MAX_RETRY_AFTER_SECONDS` | `60` | Cap on a `Retry-After` wait |
| `REST_POLL_INTERVAL_SECONDS` | `10` | Shortest gap between polls (§8.2b) |
| `REST_POLL_TIMEOUT_SECONDS` | `120` | Longest wait for processing to finish |
| `REST_ALLOW_INSECURE_HTTP` | `false` | Local mocks only |
| `INGRESS_QUEUE_NAME`, or `INGRESS_TOPIC_NAME` with `INGRESS_SUBSCRIPTION_NAME` | — | **Required**, one or the other ([`02-configuration.md`](02-configuration.md) §6.1.1) |
| `INGRESS_SESSION_ID` | — | **Required.** The queue or subscription MUST be session-enabled: only a session receiver renews its lock (`03-message-bus.md` §5.1), and a status poll can outlast the queue's lock duration |
| `MAX_BATCH_SIZE` | `1` | Keep small: each message may poll for the full timeout, and a renewed lock is capped at five minutes |
| `SERVICE_BUS_CONNECTION_STRING`, `SERVICE_BUS_NAMESPACE` | | One of |
| `WORKFLOW_ID`, `MICROSERVICE_ID`, `HEALTH_BOARD`, `PEER_SERVICE` | — | **Required** |
| `HEALTH_CHECK_HOST`, `HEALTH_CHECK_PORT` | | As the other services |
| `LOG_LEVEL` | `ERROR` | As upstream; the local env file sets `INFO` |

Every problem is reported together (`02-configuration.md` §1.4). Numbers
that are unparseable, zero, negative or not finite are startup failures,
as upstream's `_read_positive_number`.

§8.8 **Tests.** The policy runs against a scripted transport and a clock
that advances when it sleeps, so no test waits: every row of §8.2; the
`Retry-After` cap and the backoff sequence (2 s, 4 s, none after the last
attempt); the 401 refresh happening once; the deadline both ways (`Processing
not complete` and `Polling deadline reached`); every origin variant of §8.4(c)
refused with no second request; the token form, its caching and its refresh
margin; secrets absent from `Debug`; the configuration table; the processor
dispositions; and the batch stopping at an abandon but not at a dead letter.
`tests/wire.rs` runs the real transport against a local socket: the headers
that arrive, a relative `Content-Location` resolved, a `302` left unfollowed,
and a refused connection ending `Transient`. **Not run here:** against
Promptly, or against a TLS peer. **Known, upstream:** the IG defines no
idempotency mechanism, so a retry after a `POST` whose answer was lost can
resubmit a Bundle; so can redelivery after a completion that failed to settle.
A polling timeout no longer can (§8.2a).

§8.9 **The CDR profile** (`cdr_hl7_b64`, upstream `#503`). The Care Data
Repository is a Google Cloud Healthcare HL7 v2 store behind NHS Wales' Apigee
gateway. It answers a message at once, so there is no polling.

§8.9.1 The body MUST start with `MSH|`; otherwise it is dead-lettered without a
request, reason `InvalidHl7Message`. Its bytes, unchanged, go in base64:

```
POST {REST_ENDPOINT_URL}           Content-Type: application/json
{"message": {"data": "<base64 of the ER7 text>"}}
```

§8.9.2 **Outcomes** are §8.2's classes and actions, and its retry policy is the
same loop:

| Result | Class | Action |
| --- | --- | --- |
| `200` or `201` with a non-blank `name` | | complete |
| `200` or `201` without one | `Transient` | abandon: a gateway can answer `200` with a page of its own, and only `name` says a message was stored |
| `401`, `403` | `Authorization` | as §8.2 |
| `429`, `5xx`, network error, timeout | | as §8.2 |
| any other status | `Permanent` | dead-letter, reason `CdrRejected` |

A message whose answer was lost is therefore sent again. What the CDR does with
the same message twice is not known here; `tasks.md` W5 asks.

§8.9.3 **Nothing the CDR says is repeated, except in shapes that cannot be a
sentence.** Its answer carries the message back (`data`, `patientIds`,
`schematizedData`), and `error.message` and `fault.faultstring` can quote the field
they refuse. What is recorded: `x-request-id`; `name`, when it has only the
characters of a resource name; `messageType`; `createTime`; and an error's
`error.status`, `error.code` or `fault.detail.errorcode`, when it is one word. The
audit events say `HL7 message, {n} bytes (content not logged)`, as §8.6.

§8.9.4 **Tests.** The envelope byte for byte; every row of §8.9.2; the shared
retry; what is and is not recorded; and an assertion checked with the public half
of its key. `crates/http-mock-receiver/tests/cdr_against_the_sender.rs` runs the
real client against the mock CDR ([`11-mock-receivers.md`](11-mock-receivers.md)
§3.11) over a socket: it signs an assertion, is given a token, and delivers a
message with it. Test keys are made when the test runs, so the repository holds
no private key. **Not run:** against the CDR or its gateway.
