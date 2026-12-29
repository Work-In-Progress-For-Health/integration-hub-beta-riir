# Deviation sign-off pack

Implements [`spec/18-deployment.md`](../spec/18-deployment.md) §7.2 step 1
and tracks the decisions still required for `tasks.md` P9.6.

Thirty-five places where the Rust knowingly differs from the Python, from
[`plan.md` §9](../plan.md#9-deliberate-deviations-from-the-python). §7.2
requires every deviation touching a container to be confirmed with the Hub
team **before that container is cut over**.

This document exists to make that confirmation possible: what the Python
does, what the Rust does instead, where to look, and what is actually being
decided. Every Python file and line reference below was checked against the
source in `Integration-Hub-Beta/` while this was written.

**Nothing here is signed off. Signing off is the Hub team's, not the
author's.** The Decision column is deliberately empty.

---

## Read this one first

**Deviation 8 may still be a live defect, whatever happens to the rewrite.** The
Python's XML → ER7 converter used to misplace HL7 components on the LIMS SOAP
flow. Its source was fixed on 2026-11-17 (`#459`). Two things need checking
whether or not any Rust is ever deployed: that the fix is **deployed**, and what to do about
messages converted before it.

**Deviation 21 needs an answer from each receiving system**, so ask it early.

---

## Summary

| # | Deviation | Containers affected | Kind |
|---|---|---|---|
| 8 | XML → ER7 moves components | `hl7-soap-server` (LIMS) | Python defect, fixed in source 2026-11-17 — **check it is deployed** |
| 1 | Pipelined MLLP frames each get a reply | `hl7-server`, `hl7-mock-receiver` | Fixes a Python defect |
| 2 | The last-resort NACK is framed | `hl7-mock-receiver` | Fixes a Python defect |
| 3 | Oversized frame closes the connection | `hl7-server`, `hl7-mock-receiver` | Behaviour change, bounded |
| 9 | Shutdown stops listening first | `hl7-server` | Fixes a message-loss window |
| 5 | Configuration validated once, at startup | all | Fails earlier and louder |
| 6 | Message-store inserts are chunked | `message-store-service` | Internal; contract unchanged |
| 7 | Blank optional variables are absent, uniformly | all | Consistency |
| 4 | No `AZURE_MONITOR_OWNER` handshake | all | Internal |
| 10 | Bad `Content-Length` gets a bare `400` | `hl7-soap-server` | Visible difference |
| 11 | BusWatch reports peeked messages as the count | `buswatch` | Visible difference |
| 12 | BusWatch broker timeouts are seconds | `buswatch` | Visible difference |
| 14 | `lims-trrr-mapper` refuses multi-patient `NHS_ID_UPDATE` | `lims-trrr-mapper` | Safety tightening |
| 13 | BusWatch uses the brand's blue | `buswatch` | Cosmetic |
| 15 | A message that names two patients is refused | the PHW, ChemoCare, PIMS and core-reference transformers; `db-sender` | Safety tightening |
| 16 | ChemoCare and PIMS forward every repeated segment | the ChemoCare and PIMS transformers | Fixes a Python defect |
| 17 | Audit and error text names the field, not its value | the PHW, PIMS and PROMs transformers | Safety tightening |
| 18 | PIMS refuses a message with no usable patient identifier | the PIMS transformer | Safety tightening |
| 19 | The TRRR mapper picks the superseded identifier only when it is certain | `lims-trrr-mapper` | Safety tightening |
| 20 | PROMs refuses a booking whose date or time cannot be read | the PROMs transformer | Safety tightening |
| 21 | An acknowledgement must be for the message that was sent | `hl7-sender` | Fixes a message-loss defect |
| 22 | A 200 that is not SOAP is not a delivery | `soap-sender` | Safety tightening |
| 23 | When the receive loop waits, and when it gives up | every queue consumer | Behaviour change, bounded |
| 24 | More database errors are retried | `db-sender`, `message-store-service`, `message-replay-job` | Behaviour change, bounded |
| 25 | Replay restores the receive time and source | `message-replay-job`, the senders, `message-store-service` | Fixes a Python defect |
| 26 | v2.xml conversion, deletion scope and refusals | `hl7-soap-server`, `hl7-rest-server`, `rest-server` | Safety tightening |
| 27 | Limits on what one connection can hold | `hl7-server`, `hl7-soap-server`, `hl7-rest-server`, `rest-server`, `hl7-mock-receiver` | Behaviour change, bounded |
| 28 | A listen address or batch size that cannot work stops startup | all | Fails earlier and louder |
| 29 | The dashboard reads each flow's queues from configuration | `dashboard` | Visible difference |
| 30 | A lookup CSV that ends inside a quoted field is refused | `lookup-service` | Safety tightening |
| 31 | BusWatch clears only the queues it lists | `buswatch` | Safety tightening |
| 32 | REST delivery and audit | `rest-sender` | Safety tightening |
| 33 | A lookup token is sent only over `https` | `hl7-pims-transformer`, `hl7-core-reference-transformer` | Fails earlier and louder |
| 34 | Replay does not send a delivered message again | `message-replay-job` | Fixes a Python defect |
| 35 | Telemetry goes through a collector, and names no message in a trace or metric | *(all)* | **Needs a collector before the first cutover** |

**Every container is covered.** Deviations 4, 5, 7, 28 and 35 apply to *all* of
them, so a container that no other row names still has those to fill in before
it is cut over.

---

## 8 — XML → ER7 moves components

**Status: fixed in the Python's source on 2026-11-17** (`#459`, commit
`741875f`), which now reads the position from the element's name as the Rust does.
Found on 2026-12-23 while checking this pack. Whether that version is deployed is
not known here. What follows describes the version before it.

**Python, before `#459`.** `shared_libs/hl7_validation/hl7_validation/convert.py`
`_extract_text_from_element`, lines 496–513, builds a component list from
an element's **non-empty** children:

```python
for child in elem:
    child_text = _extract_text_from_element(child)
    if child_text:
        append(child_text)
...
return "^".join(children_texts)
```

Position therefore comes from order among the survivors, so dropping one
empty component shifts every component after it left.

**Measured**, on `local/sample_messages/lims-to-mpi.sample.xml`:

```
source   PID|1||B0000010612^^^328^PI||…|||Welsh Parliament^Cardiff Bay^CARDIFF^^CF99 1SN
Python   PID|1||B0000010612^328^PI||…|||Welsh Parliament^Cardiff Bay^CARDIFF^CF99 1SN
Rust     PID|1||B0000010612^^^328^PI||…|||Welsh Parliament^Cardiff Bay^CARDIFF^^CF99 1SN
```

The identifier's assigning authority (`PID-3.4`) arrives at MPI in
`PID-3.2`. The postcode lands in the wrong address component.

**Rust.** Reads the component's position from the element's name, so an
absent component leaves a gap. Byte-identical to the source ER7.

On 2026-12-29 both Rust and the Python checkout at `ac16e83` reproduced the
committed ER7 for all 12 documents in `crates/ihb-validation/tests/corpus`
that have an entry in `python-er7.json`. The comparison covers the LIMS
sample and eleven other documents. See item 26 for cases outside that set.

**What is being decided.** Whether the fixed Python is deployed, and what to do
about the identifiers MPI received in the wrong place before it was. If it is
deployed, this is no longer a difference between the two.

Evidence: [`spec/06-validation.md`](../spec/06-validation.md) §5.9.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 1 — Pipelined MLLP frames each get a reply

**Python.** Reads until the buffer *ends* with `<FS><CR>`. Two frames
arriving in one TCP read are treated as one message and answered once, so
the sender is still waiting for a second ACK that never comes.

**Rust.** The listener decodes and answers each frame separately.
Already true of the repository's own `hl7_mock_receiver_rust`.

**What is being decided.** Whether any sending system depends on receiving
one ACK for two frames. Nothing observed does.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 2 — The last-resort NACK is framed

**Python.** `hl7_mock_receiver/hl7_mock_receiver/error_handler.py` — the
success path returns `nack_message.to_mllp()` (line 22), and the fallback
returns a bare string (line 24):

```python
return "MSH|^~\\&|||||||NACK||P|2.5|||AL\rMSA|AE|UNKNOWN|Error processing message\r"
```

No `<VT>` … `<FS><CR>`. A peer waiting for the trailer waits until its own
timeout.

**Rust.** Every reply is framed, including this one.

**What is being decided.** Nothing controversial; recorded because it
changes what a peer sees on the error path.

> Path note: `plan.md` §9 cites this as
> `hl7_mock_receiver/error_handler.py`. The file is one level deeper, at
> `hl7_mock_receiver/hl7_mock_receiver/error_handler.py`.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 3 — An oversized frame closes the connection

**Python.** Keeps buffering. `MAX_MESSAGE_SIZE_BYTES` exists
(`hl7_server/hl7_server/app_config.py`, default 1 MB) but a frame that
never terminates grows the buffer.

**Rust.** Bounded by the same variable and the same default; exceeding it
closes the connection.

**What is being decided.** That a sender transmitting an over-large
message gets a closed connection rather than a slow one. The limit and its
default are unchanged.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 9 — Shutdown stops listening before it closes the sender

**Python.** [`spec/07-hl7-server.md`](../spec/07-hl7-server.md) §8.2
records the order: Service Bus sender, message store client, health check,
MLLP listener, then join. Taken literally that contradicts §8.3 — closing
the sender while the listener still accepts opens a window where a message
can be received and cannot be forwarded.

**Rust.** Stops accepting first, drains in flight, then closes the sender
and health check. The order of the last two is unchanged.

**What is being decided.** Confirmation that "accepted but not forwarded"
is the outcome to avoid — §5.3 calls it the one failure this system must
never produce. Nothing outside the process can observe the difference
except by not losing a message.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 5 — Configuration is validated once, at startup, completely

**Python.** Reads some settings lazily; a bad value surfaces minutes later
on the first message that needs it.

**Rust.** Parses the whole configuration before binding a socket, and exits
non-zero listing **every** problem at once.

**What is being decided.** That a misconfigured container should fail to
start rather than start and fail later. This changes what a bad deploy
looks like: a container that will not come up, instead of one that is
healthy until traffic arrives.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 6 — Message-store inserts are chunked

**Python.** `message_store_service/message_store_service/db_client.py`
uses `fast_executemany` with no bound on batch size.

**Rust.** TDS has a parameter limit, so batches are split at it. The
transaction boundary stays **per batch**, so the abandon-on-failure
contract is unchanged.

**What is being decided.** Nothing externally visible. Recorded because the
number of round trips changes.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 7 — Blank optional variables are absent, uniformly

**Python.** Does this in `_read_env` but not `_read_int_env`, which would
call `int("")` and raise.

**Rust.** Everywhere, for every type. `FOO=` means unset.

**What is being decided.** That a templated container definition whose
source was empty is treated as "not configured" rather than as a bad value.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 4 — No `AZURE_MONITOR_OWNER` handshake

**Python.** Three libraries can each call `configure_azure_monitor`;
`AZURE_MONITOR_OWNER` arbitrates which one wins
(`shared_libs/event_logger_lib/event_logger_lib/event_logger.py`, line 74).

**Rust.** Telemetry initialises once, from one place. The variable is
accepted and ignored, so leaving it set breaks nothing.

**What is being decided.** Nothing operationally visible.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 10 — An unparseable `Content-Length` gets a bare `400`

**Python.** [`spec/08-hl7-soap-server.md`](../spec/08-hl7-soap-server.md)
§2 pairs the condition with a `400` and the fault string
`Invalid Content-Length header.`

**Rust.** `hyper` rejects the request as a protocol violation and answers
`400` with an empty body before any handler runs. The status matches; the
envelope does not. RFC 9112 §6.3 requires such a message to be rejected,
and the protocol layer is where that belongs. The application-level check
remains for any value `hyper` admits.

**What is being decided.** Whether any client parses that fault body. A
client that only checks the status is unaffected.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 11 — BusWatch reports the messages it peeked as the queue count

**Python.** `buswatch/buswatch/servicebus_reader.py :: get_queue_runtime`
returns `None` for every count in emulator mode, so the reference page
shows no counts at all.

**Rust.** Reports a lower bound — the messages actually peeked. Dead-letter
counts stay absent, because reaching a dead-letter sub-queue costs a second
receiver per queue against §6.1's connection quota.

**What is being decided.** That "at least N" is more useful than "unknown".
The number is a lower bound and must not be read as a queue depth.

Evidence: [`spec/14-buswatch.md`](../spec/14-buswatch.md) §4.3.1–§4.3.2.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 12 — BusWatch's broker timeouts are seconds, not the estate's minute

**Python.** `MAX_WAIT` is 60 seconds.

**Rust.** Seconds. An empty queue is BusWatch's normal case — clearing an
already-clear queue, asking an idle queue for its next session — and a
60-second wait costs a page everything. The shorter wait is passed to the
operation rather than imposed by wrapping it in a cancel: cancelling a
receive loses messages the broker has already handed over, and cancelling a
session acceptance can leave the session locked, which would let a
read-only developer tool block the service it is watching.

**What is being decided.** A developer-tool timeout only. No service uses
these values.

Evidence: [`spec/03-message-bus.md`](../spec/03-message-bus.md) §5.1.2a–b,
[`spec/14-buswatch.md`](../spec/14-buswatch.md) §3.3.1–§3.3.2.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 13 — BusWatch uses the brand's blue

**Python.** `buswatch/buswatch/templates/message_detail.html` sets
`--nhs-blue: #2C3E72`.

**Rust.** [`spec/14-buswatch.md`](../spec/14-buswatch.md) §7.2 gives NHS
Wales Blue as `#325083`, and the specification is normative here. The two
pages will not match.

**What is being decided.** Which value is right. Flagged rather than
silently reconciled — if `#2C3E72` is the correct brand value then the
specification is wrong and should be corrected.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 14 — `lims-trrr-mapper` refuses multi-patient groups in `NHS_ID_UPDATE` too

**Python.** Rejects >1 `PID`/`MRG` segment only on `MERGE`; flattens all `PID-3`
occurrences across segments on `NHS_ID_UPDATE`.

**Rust.** Refuses `pid_segments > 1 || mrg_segments > 1` with `Multiple patient
groups are not supported` on both `MERGE` and `NHS_ID_UPDATE`, and scopes XML
`PID.3` strictly under `<PID>`, so a malformed multi-patient message cannot
associate one patient's LIMS identifier with another patient's NHS number.

**What is being decided.** Whether any upstream multi-`PID` `A31`/`A40` expects
association mapping instead of dead-lettering.

Evidence: [`spec/09-transformers.md`](../spec/09-transformers.md) §11.3, §11.6.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 15 — A message that names two patients is refused

**Python.** Reads the first `PID` and `MRG` of a multi-patient `A31`/`A40`, or
mixes fields of both.

**Rust.** Refuses more than one `PID` or `MRG`. The transformers abandon the
message, so it is retried and then dead-lettered; `db-sender` dead-letters it
at once. As deviation 14, in five more places.

**What is being decided.** Whether any source sends several patients in one
message on purpose and, if so, whether it should be split instead.

Evidence: [`spec/09-transformers.md`](../spec/09-transformers.md) §2.2.3, [`spec/10-senders.md`](../spec/10-senders.md) §7.8.3.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 16 — ChemoCare and PIMS forward every repeated segment

**Python.** Copies one segment of each name, so a second `NK1`, `OBX` or
insurance group is lost without a warning.

**Rust.** Forwards all of them in the source's order.

**What is being decided.** That MPI accepts the segments it has not been
receiving.

Evidence: [`spec/09-transformers.md`](../spec/09-transformers.md) §2.2.4, §4.5, §5.8.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 17 — Audit and error text names the field, not its value

**Python.** Writes the date it changed or could not read, and quotes parts of
a payload it refused.

**Rust.** Names the field, for example `DateTime transformed (MSH-7.1
changed)`. The same code reads a date of birth.

**What is being decided.** Whether any support procedure or alert matches on
the old text.

Evidence: [`spec/09-transformers.md`](../spec/09-transformers.md) §3.5.2, §5.6.2, [`spec/16-proms-transformer.md`](../spec/16-proms-transformer.md) §2.3.1.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 18 — PIMS refuses a message with no usable patient identifier

**Python.** Forwards it with `PID-3` empty.

**Rust.** Refuses it. That includes a `PID-3` whose `PI` comes before its
`NI`.

**What is being decided.** Whether PIMS can send `PI` before `NI`. If it can,
this must be changed before cutover.

Evidence: [`spec/09-transformers.md`](../spec/09-transformers.md) §5.3.2b.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 19 — The TRRR mapper picks the superseded identifier only when it is certain

**Python.** Takes the first repetition of `MRG-1`, whoever issued it.

**Rust.** Takes the one the sending LIMS issued and refuses an ambiguous one,
an explicit null, and an old identifier equal to the new one.

**What is being decided.** That the superseded identifier is always the
sending LIMS's own.

Evidence: [`spec/09-transformers.md`](../spec/09-transformers.md) §11.3.1–3.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 20 — PROMs refuses a booking whose date or time cannot be read

**Python.** Sends the appointment without the time it could not read, and
guesses at some run-together values (`202608220915` is read as 09:01:05).

**Rust.** Refuses a booked appointment with an unreadable date or time, and
does not read the ambiguous forms. One with no time supplied is still sent, as
in the Python. Cancellations are no longer part of this: since upstream `#534`
both refuse one without a readable date and time.

**What is being decided.** Whether a booking with no time supplied should be
sent at all.

Evidence: [`spec/16-proms-transformer.md`](../spec/16-proms-transformer.md) §6.1.1a–b, §6.6.1–2.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 21 — An acknowledgement must be for the message that was sent

**Python.** Takes the next frame on the connection as the reply, so a late or
repeated ACK is credited to the next message.

**Rust.** Refuses embedded MLLP frame boundaries before sending. Compares
`MSA-2` with the message's `MSH-10` and accepts a blank `MSA-2`. Extra bytes
after the first reply, including bytes already read, cause a reconnect.
`ACK_TIMEOUT_SECONDS` limits the whole attempt.

**What is being decided.** **Check every receiver before cutover.** One that
shortens or rewrites `MSH-10` in `MSA-2` would have every message retried and
then dead-lettered.

Evidence: [`spec/10-senders.md`](../spec/10-senders.md) §3.3.1, §3.8, §3.9.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 22 — A 200 that is not SOAP is not a delivery

**Python.** Accepts any 200 or 202 without a fault, such as a proxy's sign-in
page.

**Rust.** Retries a body that is not a SOAP envelope. An empty body, and a
`Status` of `AA` or `CA`, are still accepted.

**What is being decided.** That no endpoint answers success in plain text or
JSON.

Evidence: [`spec/10-senders.md`](../spec/10-senders.md) §4.4.1b.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 23 — When the receive loop waits, and when it gives up

**Python.** Waits after any dead letter; sleeps a flat 60 s when another
receiver holds the session; retries every other error for ever, reporting
itself unhealthy after three permanent ones.

**Rust.** Waits only after a message that was not delivered; retries a held
session at 5 s, doubling to 60 s; exits non-zero after six failures to open
the queue (about two and a quarter minutes) or three permanent errors, so the
platform restarts it. A batch may be smaller than the queue. The shared
sender and transformer runtimes dead-letter invalid UTF-8 immediately as
`InvalidMessageEncoding` and process the next message.

**What is being decided.** That a restart is wanted when a queue is missing or
access is denied, and that operators monitor `InvalidMessageEncoding` in
the dead-letter queue. In both versions an outage of more than about
36 minutes dead-letters the messages waiting behind the failing one.

Evidence: [`spec/03-message-bus.md`](../spec/03-message-bus.md) §5.1.5a, §5.3, §5.4,
[`spec/09`](../spec/09-transformers.md) §1.6a, [`spec/10`](../spec/10-senders.md) §2.1.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 24 — More database errors are retried

**Python.** Retries a short list of SQL error numbers.

**Rust.** Also retries the ones Azure SQL uses for a failover, throttling and
a lock timeout, and limits the time to connect.

**What is being decided.** Nothing clinical: a message that was dead-lettered
during a failover is now delivered after it.

Evidence: [`spec/10-senders.md`](../spec/10-senders.md) §7.3b, [`spec/12-message-store.md`](../spec/12-message-store.md) §5.9.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 25 — Replay restores the receive time and source

**Python.** Replays without them, and the store then holds `N/A`.

**Rust.** Sends `MessageReceivedAt` and `SourceSystem` too. A store event
holds a blank for an unknown value, never `N/A`, and is not sent without a
receive time; the message is still delivered.

**What is being decided.** That nothing reads the literal `N/A`.

Evidence: [`spec/13-message-replay.md`](../spec/13-message-replay.md) §4.1.3, [`spec/10-senders.md`](../spec/10-senders.md) §2.5.1.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 26 — v2.xml that cannot be converted exactly is refused

**Python.** Skips an element whose name has no position, keeps the first of two
in one position, and drops the elements beside text, all without a warning.

**Rust.** Refuses them, and content after the SOAP envelope. Errors name only
recognised HL7 codes. ACKs echo header values as they were sent.
When either SOAP endpoint refuses an assigning authority read from PID, the
403 fault names `PID.3/CX.4/HD.1` and omits its value. The diagnostic for
an authority read from MSH is unchanged.

Python's generic SOAP adapter selects the first descendant named `Body`.
Both Rust endpoints read one direct `Body` child of the envelope. They
ignore a nested header entry with that name and refuse multiple direct bodies.

For flow validation, Rust requires the XML root and the structure resolved
from `MSH-9` to agree. Python checks the document against the root's XSD.
Both reject the LIMS sample with only its root changed from `ADT_A05` to
`ADT_A39`. The Rust check also applies when both grammars could accept
the segments.

**Additional cases checked on 2026-12-29.** These are synthetic inputs to
`hl7_validation.convert.xml_to_er7` at `ac16e83` and the Rust converter,
using the usual separators. The table shows the affected portion of ER7.

| XML input | Python | Rust |
|---|---|---|
| Only `XPN.1` carries `""` in `PID.5` | `""` clears the whole field | `""^` clears the first component |
| Only `FN.1` carries `""` in `XPN.1` | `""` clears the whole field | `""&` clears the first subcomponent |
| Field text `a\F\b` | `a\F\b` | `a\F\b` |
| Field text `a\|b` | `a\|b` spans two fields | `a\F\b` stays in one field |
| `<NK1/>` | `NK1\|` | `NK1\|` |
| Only an empty `NK1.2` in `NK1` | `NK1\|\|` | `NK1\|` |
| Second `<MSH/>` | Emits another `MSH\|` | Refuses the message |

The SOAP endpoint returns 400 for the second header. The HL7 REST endpoint
returns 500 with an `AE` negative acknowledgement. Neither sends a store
or delivery message. These are HTTP tests with a local test bus. The Python
column covers the converter alone, independently of endpoint checks.

**What is being decided.** Confirm that senders use the expected v2.xml
names and that receivers interpret the component and subcomponent deletions
as intended. Check that support can investigate a PID refusal by field path.

Evidence includes [spec/06](../spec/06-validation.md) §3.3.5, §5.2.1, §5.6,
§5.8, §5.10 and §8.2a, [spec/08](../spec/08-hl7-soap-server.md) §3.1, §3.9
and §5.4–§5.5, and [spec/19](../spec/19-rest-servers.md) §2.2, §9.4.4,
§9.5.1 and §11.1a.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 27 — Limits on what one connection can hold

**Python.** Closes an MLLP connection that is silent for
`MLLP_TIMEOUT_SECONDS`, and limits neither a whole frame nor the number of
connections.

**Rust.** 512 connections; 300 s for one MLLP frame or HTTP body; 30 s for
HTTP headers and an idle connection; 20 s to finish at shutdown. The
platform's termination grace period must be longer than 20 s.

`hl7-server` reserves one maximum-sized frame per active reader from
64 MiB shared across connections. At the 1 MiB default, 64 frames can
be in progress. Above 64 MiB, one frame can proceed. Other readers wait
within the frame deadline.

**What is being decided.** Check peak simultaneous connections and frames
against the deployed size limit and each sender's ACK timeout.

Evidence: [`spec/07-hl7-server.md`](../spec/07-hl7-server.md) §2.8, §8.4, [`spec/08-hl7-soap-server.md`](../spec/08-hl7-soap-server.md) §2.4, [`spec/19-rest-servers.md`](../spec/19-rest-servers.md) §1.4.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 28 — A listen address or batch size that cannot work stops startup

**Python.** `MAX_BATCH_SIZE=0` starts and receives nothing.

**Rust.** Receivers refuse a `MAX_BATCH_SIZE` outside 1 to 4,294,967,295.
Check `HOST` and `HEALTH_CHECK_HOST` against the service's allowed listen
addresses. Some services require an IP address even for loopback.

**What is being decided.** Nothing, if the deployed values are valid. Check
them before cutover.

Evidence: [`spec/02-configuration.md`](../spec/02-configuration.md) §2.2, §5, [`spec/10-senders.md`](../spec/10-senders.md) §2.3.1.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 29 — The dashboard reads each flow's queues from configuration

**Python.** Finds a flow's queues by discovery. A partial Log Analytics answer
reads as no rows.

**Rust.** Takes them from `DASHBOARD_FLOW_QUEUES`; a flow with none reads
Unknown, and so does a partial Log Analytics answer or an unusable threshold.
Exception text is masked. The Python's lease in Cosmos, which stops two
replicas sending the same alarm e-mail, was missing here until 2026-12-24 and is
now the same.

**What is being decided.** The list of flows (`DASHBOARD_FLOWS`) and the queue map for each environment.

Evidence: [`spec/15-dashboard.md`](../spec/15-dashboard.md) §3.4, §5.9, §7.4.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 30 — A lookup CSV that ends inside a quoted field is refused

**Python.** Loads it, with the rest of the file inside one value.

**Rust.** Refuses the file and names the line where the quote opens.

**What is being decided.** Nothing, unless a file loaded today has this fault.

Evidence: [`spec/20-lookup-service.md`](../spec/20-lookup-service.md) §6.1a.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 31 — BusWatch clears only the queues it lists

**Python.** Clears any queue it is given the name of.

**Rust.** Clears only a configured one. A developer tool; no service uses it.

**What is being decided.** Nothing clinical.

Evidence: [`spec/14-buswatch.md`](../spec/14-buswatch.md) §3.6.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 32 — REST delivery and audit

**Python.** Its audit events carry the whole Bundle or HL7 message. Its log lines
and dead letters for Promptly carry the text of each `OperationOutcome` issue.

**Where the implementations agree.** Since `#535` (`da4d287`), a 404 while
polling after a 202 means the outcome is unknown in both implementations.
A 404 on the initial POST is a rejection. Check the deployed revision before
interpreting an older `PromptlyRejected` dead letter as evidence that a
resubmission is safe.

**Rust.** The events carry the size. A refusal is described by its codes, with
Promptly's `traceId` or the CDR's `x-request-id` to look the rest up by. A status
URL on another host is `PromptlyUnconfirmed`, not `PromptlyRejected`. A token
answer with a malformed `expires_in` is refused.
An unreadable `202` body still counts as acceptance. The sender polls a
usable status header or dead-letters as `PromptlyUnconfirmed`. It observes
the minimum interval on every poll retry. A malformed outcome cannot
confirm delivery. Promptly's `VALIDATED` status may omit the outcome.

**What is being decided.** Whether the people who look into refusals can get the
text from Promptly or the CDR. Confirm that operators check unconfirmed
deliveries with Promptly before redriving them.

Evidence: [`spec/10-senders.md`](../spec/10-senders.md) §8.1a, §8.2a–b, §8.3, §8.6, §8.9.3.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 33 — A lookup token is sent only over `https`

**Python.** Sends the Entra token to whatever `LOOKUP_SERVICE_URL` names.

**Rust.** With `LOOKUP_SERVICE_AUDIENCE` set and an `http` URL, does not start.

**What is being decided.** Nothing, if the deployed URL is the `https` one that the
Hub's own runbook uses.

Evidence: [`spec/20-lookup-service.md`](../spec/20-lookup-service.md) §13.3.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 34 — Replay does not send a delivered message again

**Python.** When part of a page fails, sends the whole page again, and then marks
all of it `Failed` for the next run to send. Two jobs on one replay batch both send
its messages.

**Rust.** Marks what was delivered `Loaded`, and retries or fails only the rest. A
second job on the same batch exits 1 and says another is running. A timed-out send
can still be delivered twice, and is still logged as such.

**What is being decided.** That nobody runs two jobs on one batch on purpose. The
job's database user needs to run `sp_getapplock`, which SQL Server allows everyone
unless it has been taken away.

Evidence: [`spec/13-message-replay.md`](../spec/13-message-replay.md) §3.1.1, §5.4, §6.1.1.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## 35 — Telemetry goes through a collector, and names no message in a trace or metric

**Python.** Sends audit events, metrics and traces to Application Insights
directly, given its connection string. Traces and the NACK metrics name the message
id, which can be `MSH-10`. Every log line and exception goes there too. The trace of
a message begins at the first service that takes it from a queue.

**Rust.** Sends them to an OpenTelemetry collector, named by
`OTEL_EXPORTER_OTLP_ENDPOINT`, which sends them on. **Without a collector the
dashboard shows nothing for a Rust service and its silence alarms go off.** Traces
and metrics do not name the message id, which can hold an NHS number; the audit
events do, as in the Python. Other log lines and exceptions stay in the container's
log, so the dashboard's Exceptions page is empty for a Rust service. Audit events are
sent whatever `LOG_LEVEL` is. The trace begins at the server that receives the
message.

**What is being decided.** Who runs the collector (a sidecar for each container is
enough) and with which identity: it must exist **before the first cutover**. Whether
anyone relies on the Exceptions page. And that no saved query looks for
`messaging.message_id`, or for `message_id` on a metric.

Evidence: [`spec/04-observability.md`](../spec/04-observability.md) §3.4, §4.7, §6.3.5,
§6.6.

| Confirmed by | Date | Decision |
|---|---|---|
| | | |

---

## Recording the outcome

A container may be cut over once every row touching it is filled in. The
mapping is the Summary table above; `docs/cutover-runbook.md` §2 step 1 is
where it is checked.
