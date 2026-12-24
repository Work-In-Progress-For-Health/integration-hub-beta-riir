# 03 — Message bus

Azure Service Bus: clients, sessions, metadata, retry, and the message-store
protocol. Implemented by `crates/ihb-bus`.

Reference implementation:
`Integration-Hub-Beta/shared_libs/message_bus_lib/`.

---

## §1 Connection

§1.1 A client is built from exactly one of:

- a **connection string** (`SERVICE_BUS_CONNECTION_STRING`), or
- a **namespace** (`SERVICE_BUS_NAMESPACE`) plus the ambient Azure
  credential.

When both are configured, the connection string wins
(`connection_config.py :: is_using_connection_string`).

§1.2 The namespace form appends `.servicebus.windows.net` and authenticates
with the equivalent of `DefaultAzureCredential`: the container's managed identity,
through `IDENTITY_ENDPOINT` and `IDENTITY_HEADER`, and the user-assigned one that
`AZURE_CLIENT_ID` names when it is set. The other sources of
`DefaultAzureCredential` (a client secret, a workload identity, a developer's own
sign-in) are not read; use a connection string there. The identity needs the
Service Bus data roles, as it does for the Python.

§1.2.1 *Found 2026-12-24:* this path was specified and never written. A service
given only a namespace, which is how the deployed containers are configured, said
that Service Bus was not configured and stopped. Every test used a connection
string.

§1.2.2 **A token is renewed five minutes before it expires, and the time given to
the library MUST be in the future.** `azservicebus` asks for the next token *at*
the expiry it was told, when the broker may already have dropped the link, and
schedules nothing at all for a time that has passed. The endpoint may hand out a
token with little time left; that is asked about again after a minute, or at its
expiry if that is sooner. Container Apps gives the expiry as a time
(`expires_on`) and not as a duration.

§1.2.3 **A renewal that fails MUST be tried again while the last token works.** The
library logs one failure, never asks again, and the link dies at the expiry. So the
last token is given back, to be asked about a minute later, with a warning in the
log that carries no token. With no token left the failure is returned, and the
receive loop rebuilds (§1.4). Tests: `crates/ihb-bus/src/credential.rs`.

§1.2.4 **The TLS crypto provider MUST be chosen before the first connection.** The
library builds its TLS configuration from the process default, and two providers are
linked, so with none chosen it panics ([`12-message-store.md`](12-message-store.md)
§5.8.5 is the same fault elsewhere). *Found 2026-12-24:* every service did, on any
connection to Service Bus over TLS, with a connection string or without. The
emulator speaks plaintext, so no test had ever opened one. Test:
`crates/ihb-bus/tests/tls.rs`.

§1.2.5 **`SSL_CERT_FILE` does not reach this connection.** The library trusts the
Mozilla roots it was compiled with and takes no others. Azure's own certificates
are under those. A network that replaces them with its own, by inspecting TLS, will
see `UnknownIssuer` here and nowhere else.

§1.2.6 *Checked 2026-12-24* against the emulator behind a TLS proxy, with a stand-in
identity endpoint whose tokens last two minutes and one of whose answers was an
error: connected by namespace, and sent and received at 0, 75 and 150 seconds, across
two renewals. The emulator does not check a token, so **that Azure accepts one is
not proven here**; the cutover runbook has the step (§1.4).

§1.3 The AMQP connection MUST be configured with a **30-second keep-alive**.
Without it Azure silently drops idle connections and the next send fails
with a stale-link error (`servicebus_client_factory.py ::
AMQP_KEEP_ALIVE_INTERVAL`).

§1.4 A client MUST be able to rebuild its underlying connection. `ihb-bus`
exposes this as a recreate hook used by §5.3's stale-link recovery; a
failure to close the old connection MUST be logged at warn and MUST NOT
prevent the rebuild.

§1.4a **A rebuild takes every link in the process with it, so every sender
MUST notice.** A receive loop rebuilds the connection when its own link dies,
and the egress and message-store senders were opened on the connection it has
just closed. A `LiveSender` therefore remembers which connection its link
belongs to and opens a new link before the next send when that connection has
been replaced. Before this, the first send after a rebuild failed, and as §3.2.2a
records it was then retried on the same dead link until its attempts ran out,
for every message, until the container was restarted.

§1.4b A rebuild that cannot reconnect leaves the client with no connection.
That state is reported as a **closed connection**, which §3.2.2 answers with
another rebuild; it MUST NOT be reported as the deliberate close of §5.1.6,
which nothing may undo. Reopening the link does not rebuild when the failure is
permanent (§5.3.2): a new connection does not create a missing queue, and it
would drop every other link for nothing.

§1.4c **Opening and closing a link are limited in time.** The SDK waits for ever
for the broker to answer an attach or a detach. Measured on the emulator on
2026-12-23: after one sender had been dropped without being closed, the connection
answered nothing more, and an open was still waiting after four minutes. A
connection that dies without a reset looks the same. The receive loop would stop
there, behind a green health check, and no counter of failures (§5.1.5a) would
ever move. An open is therefore given **120 seconds** and a close 10. Reaching
either limit is reported as a **closed connection**, which is rebuilt before the
next attempt. A sender MUST be kept as long as its connection.

The open limit MUST be well above 65 seconds and MUST NOT follow the caller's own
timeout. Asked for the next session of an idle queue, the broker takes 65 seconds
to answer `com.microsoft:timeout` whether the client's timeout is 5 seconds or 60
(measured the same day), and that is an ordinary answer (§5.1.5a). A first version
allowed BusWatch 25 seconds, and its emulator tests refused it. Tests:
`a_broker_that_never_answers_is_a_closed_connection_not_a_wait`,
`a_connection_that_will_not_close_a_receiver_is_rebuilt_before_the_next`, and on a
broker `a_connection_that_stops_answering_is_noticed_and_rebuilt`.

---

## §2 Clients

`ihb-bus` provides five client types, mirroring the Python factory:

| Client | Reads | Writes |
| --- | --- | --- |
| `QueueSender` | — | A queue, optionally under a session |
| `TopicSender` | — | A topic, optionally under a session |
| `QueueReceiver` | A queue, optionally a session | — |
| `SubscriptionReceiver` | A topic subscription, optionally a session | — |
| `MessageStore` | — | The message-store queue, as structured JSON |

§2.1 Every client is `Send + Sync` and cheap to clone or share. Sends are
serialised internally so a shared sender is safe from several tasks
(`message_sender_client.py` uses a `threading.Lock` for the same reason).

§2.2 `SubscriptionReceiver` MUST report its source as
`"{topic}/{subscription}"` wherever a receiver names its queue — in logs,
in metric dimensions, and in span attributes
(`subscription_receiver_client.py`).

§2.3 Every client MUST close cleanly on drop or on an explicit `close`, and
a close error MUST be logged rather than propagated.

---

## §3 Sending

### §3.1 Message shape

A sent message carries:

| Part | Source |
| --- | --- |
| body | The payload bytes, UTF-8 |
| `message_id` | `MSH-10` at ingress; unset elsewhere unless specified |
| `session_id` | The configured egress session, if any |
| `application_properties` | The tracking metadata of §4, plus W3C trace context |

§3.1.1 An empty `application_properties` map MUST be sent as absent, not as
an empty map.

### §3.2 Send retry

§3.2.1 A send is attempted at most **3 times**
(`message_sender_client.py :: MAX_SERVICE_BUS_RETRIES`).

§3.2.2 Classification of failures:

| Failure | Behaviour |
| --- | --- |
| Operation timeout | Retry, remembering the error |
| Message too large | **Fail immediately.** Never retried; it cannot succeed |
| Other Service Bus error | Retry, remembering the error |
| Stale AMQP link | Recreate the sender, then retry |
| Anything else | Propagate |

§3.2.2a **The stale-link row is matched on what the AMQP library says, not
only on what the Python SDK said.** Closing a real connection under a
`LiveSender` (2026-12-22) produced `Local error: ExpectImmediateDetach` and
`Local error: IllegalSessionState`; neither was recognised, so both were retried
on the link that had just died. `retry::classify` now also recognises the other
link, session and connection endings `fe2o3-amqp` renders (`IllegalState`,
`RemoteClosed`, `ConnectionForced`, a disposed scope), in both their `Debug`
and `Display` wording. Three conditions are carved out **first**, because the
broker reports them by closing the link while the connection is sound:
`session-cannot-be-locked`, `session-lock-lost` and `com.microsoft:timeout`.
Tests: `a_dead_link_as_the_amqp_library_words_it_is_rebuilt`,
`a_link_closed_over_a_session_does_not_cost_the_connection`
(`crates/ihb-bus/src/retry.rs`).

§3.2.3 If all attempts are exhausted, the last remembered error is returned.
**A send that never succeeded MUST NOT return without one.** The Python forgot
timeouts, so three in a row returned normally: the caller acknowledged the
message, and it was lost (upstream `#498`, 2026-12-08). `LiveSender::send` never
did that, since its only `Ok` is a confirmed send; this section used to describe
the Python's behaviour as if it were wanted. The wait between attempts that
`#498` also adds is already in the SDK's own retry (0.8 s, growing).

### §3.3 Batch sending

§3.3.1 `send_batch` adds messages to a batch one at a time. When a message
would exceed the batch size limit, the current batch is flushed and a new
one started with that message.

§3.3.2 A single message that does not fit an *empty* batch is an
unrecoverable error naming the destination, and MUST NOT be retried.

§3.3.3 `send_batch` returns the total number of messages sent.

---

## §4 Tracking metadata

The `application_properties` keys are a cross-service contract. Their exact
spelling is normative (`metadata_utils.py`).

| Key | Value |
| --- | --- |
| `CorrelationId` | UUID v4, minted at ingress, propagated unchanged |
| `MessageReceivedAt` | RFC 3339, UTC, minted at ingress |
| `SourceSystem` | `MSH-3` of the received message, or `""` |
| `WorkflowID` | `WORKFLOW_ID`. Note the capitalisation: `ID`, not `Id` |
| `traceparent`, `tracestate` | W3C trace context |

MPI-outbound routing properties, added by `hl7-server` when
`HL7_VALIDATION_FLOW` is `mpi` (`custom_message_properties.py`):

| Key | Value |
| --- | --- |
| `MessageType` | `MSH-9.2` |
| `UpdateSources` | Pipe-wrapped `PID-2` assigning authority codes |
| `AssigningAuthorities` | Pipe-wrapped `PID-3` assigning authority codes |
| `DateDeath` | `PID-29.1`, normalised (§4.1a) |
| `ReasonDeath` | `PID-30`, normalised (§4.1a) |

Standard routing properties, added by `hl7-server` for **every** flow except
`mosaiq` (`build_routing_properties`, upstream `d9cc216`); `mpi` and `wds`
then add the MPI table above on top, and `mosaiq` carries only the first two
rows (`07-hl7-server.md` §6.2):

| Key | Value |
| --- | --- |
| `SendingApplication` | `MSH-3` |
| `TriggerEvent` | `MSH-9.2` |
| `MessageType` | `MSH-9.2` |
| `UpdateSources` | Pipe-wrapped `PID-2` assigning authority codes |
| `AssigningAuthorities` | Pipe-wrapped `PID-3` assigning authority codes |

RISP (`hl7-rest-server`, `19-rest-servers.md` §7.2) adds `MessageType` and
`MessageStructure` instead.

§4.1 **Pipe wrapping.** A non-empty list of codes renders as
`"|" + join("|") + "|"`; an empty list renders as `""`. The leading and
trailing pipes exist so a SQL `LIKE '%|108|%'` cannot match inside `|1088|`.
This MUST be reproduced exactly, including the empty-list case.

§4.1a **A death that is null or withdrawn is no death.** `DateDeath` and
`ReasonDeath` are trimmed, and an HL7 null (`""`) becomes empty; so does a
`DateDeath` of `RESURREC` in any case, which records a death entered in error.
Subscription filters test these for a value, so before upstream `#525`
(2026-12-17) a living patient's message could match as a death.
`ihb_fields::date_of_death` and `reason_of_death`, used by `hl7-server` and
`hl7-rest-server`.

§4.2 **Reading metadata.** Values arrive as AMQP-typed values. A reader MUST
decode `bytes` as UTF-8 and stringify textual, symbol, char, UUID and timestamp
values (`decode_properties`). A property whose value is an integer, float, bool,
decimal, non-UTF-8 binary or null MUST be **excluded** from the carrier handed to
the trace-context extractor, because it is not a valid propagation header and the
W3C propagator will fail on it
(`message_receiver_client.py :: _invoke_with_trace_context`). For BusWatch's
non-destructive peek (§5.4a), all non-null application properties MUST be
stringified so operators can inspect numeric and boolean flags alongside strings.

§4.3 **Missing metadata.** When a log line reports metadata, an absent value
renders as the literal `N/A` (`metadata_utils.py :: NA`). When a correlation
id is passed to the event logger, `N/A` MUST become absent rather than being
logged as the string `N/A`
(`metadata_utils.py :: correlation_id_for_logger`).

---

## §5 Receiving

### §5.1 Mode

§5.1.1 All receives are **peek-lock**. A message is completed only after its
processing succeeded.

§5.1.2 The maximum wait for a receive is **60 seconds**
(`MAX_WAIT_TIME_SECONDS`). An empty result is not an error. For a **session**
receiver, `receive` caps each wait at **15 seconds** (`SESSION_RECEIVE_WAIT`)
because `LiveReceiver` shares one mutex between `receive` and the background
session-lock renewer (§5.1.3): a 60-second idle wait would otherwise starve the
renewer past a 60-second broker lock expiry.

§5.1.2c **`receive` returns soon after the first message, not after a full
batch.** The SDK's receive ends when it has the number of messages asked for or
when its whole wait has passed, so a service asking for 100 held a lone message
for the full 15 or 60 seconds, on every quiet flow and at every hop. For the
message store, whose queue has no session to renew, the first message of a
trickle could use up its own 60-second lock before the batch was even inserted.
`LiveReceiver::receive` therefore asks twice: for **one** message with the full
wait, then for the rest with **500 ms** (`BATCH_LINGER`). A backlog still fills
the batch; a trickle is processed half a second after it arrives.

This is not the cancellation §5.5 forbids: both receives run to their own
timeout, and what the second one's credit brings in after it ends stays buffered
on the link for the next receive. A batch may be smaller than the queue, so a
caller MUST NOT read a short batch as an empty queue. `receive_within` is
unchanged. If the second receive fails, the first message is still returned: it
is locked and can be processed. Confirmed on the emulator on 2026-12-23: a message
sent every 0 to 2 seconds was returned in about 510 ms each time
(`a_lone_message_is_returned_without_waiting_for_a_full_batch`,
`crates/ihb-bus/tests/emulator.rs`).

**After an abandon, open a new receiver.** The second receive ends by telling the
broker to drain the link. On the emulator, a message abandoned straight after that
missed the whole next window on the same receiver, 60 seconds, and arrived in the
one after. On a new receiver it arrived at once, in order, with its count raised.
The receive loop always opens a new one (§5.4.6). The cause was not established,
nor whether Azure does the same.

§5.1.2d **Checked arithmetic** (`rust-checked-arithmetic`; the crate denies
`arithmetic_side_effects`, `as_conversions`, `indexing_slicing`, `string_slice`,
`integer_division` and `unreachable`). A settlement token that cannot be
advanced (2^64) is **refused**, never reused: a reused token would settle the
wrong in-flight message. A count of messages sent that cannot be represented is
a send error, not a wrong number. Two declared holds: the lock-renewal failure
count holds at `MAX_CONSECUTIVE_FAILURES`, which is exact because reaching it
ends renewal, and a redelivery count that cannot go higher stays where it is.

§5.1.2a A caller MAY receive with a **shorter** wait, and an interactive one
MUST: sixty seconds costs a receive loop nothing when the queue is empty and
costs an HTTP response everything
([`14-buswatch.md`](14-buswatch.md) §3.3.1). The shorter wait is passed to
the operation. It MUST NOT be imposed by wrapping the receive in a
cancellation — see §5.5.

§5.1.2b The same applies one layer down, to the per-attempt timeout of the
client itself. A caller that expects empty answers configures it at
connection time.

§5.1.3 A session receiver MUST have automatic lock renewal enabled, with a
renewal duration of **300 seconds** (`LOCK_RENEWAL_DURATION_SECONDS`), and a
renewal interval short enough that, together with `SESSION_RECEIVE_WAIT` (§5.1.2),
renewal acquires the receiver mutex inside every broker lock period even when
the session is idle.

The 300 seconds are **one batch's**, not the receiver's. The Python makes a new
`AutoLockRenewer` for every receive call; one renewer kept for the life of a
receiver is told where each batch begins and ends (`LockRenewer::begin_batch`,
`end_batch`) and holds an idle session without limit. Measured before that
(2026-12-22, paused clock): 600 one-second batches ended renewal at 300 seconds
with the lock last renewed at 281, so a receiver that was working perfectly lost
its session every five minutes. Tests:
`many_short_batches_never_exhaust_the_budget_of_one`,
`an_idle_session_is_held_for_as_long_as_it_is_idle`,
`a_long_batch_after_short_ones_still_gives_up_the_session`
(`crates/ihb-bus/src/renew.rs`).

§5.1.3a **A service that opens a session receiver and does not renew is
broken after one lock expiry, silently.** The failure is not a crash: every
later `receive` returns `IllegalSessionState`, the loop logs and backs off,
and the service processes nothing for the rest of its life — while its
health check stays green, because the health listener knows nothing about
the bus.

This was the state of `ihb-transformer` and `ihb-sender` until it was found
by running the local stack: `ihb-bus` had `renew_session_lock` and its
emulator tests exercised it, but neither main loop called it. Every unit
test uses the fake bus of §7.1, and the end-to-end test completes long
before a lock expires, so nothing else could have caught it.

§5.1.4 The lock renewer MUST be shut down **before** the receiver is
closed, waiting for any in-flight renewal to finish. Closing it afterwards
races the receiver's own teardown and surfaces as
`'NoneType' object has no attribute 'create_receiver_link'`. This ordering
is normative; the Python carries a nine-line comment explaining why, and the
reason survives the port.

### §5.2 Dispositions

Two processing modes, matching `receive_messages` and
`receive_messages_batch`:

**Per-message.** Messages are processed one at a time in order.

§5.1.5 **A lost session MUST reopen the receiver, not retry it.**

Renewal is bounded. When it gives up — a long batch, a broker hiccup, a
container the host paused — the broker drops the session, and every
subsequent receive on that receiver fails **forever**:

```text
WARN  a batch has held its session for 300s; giving up renewal
ERROR receive failed: Session has dropped
ERROR receive failed: Local error: IllegalSessionState   (for the rest of the process's life)
```

Observed in `phw-hl7-transformer` running in Compose. The container stayed
**healthy** throughout: the health check answers, the process is alive, and
nothing is processed ever again. That is the same failure shape as §5.1.3,
which is why it is written down beside it.

`BusError::is_session_lost` distinguishes this from an ordinary transient
receive failure, and the transformer and sender main loops act on it: stop
the renewer, close the dead receiver, accept the session afresh, carry on.

§5.1.5a **Opening a receiver is retried, and only then given up.** This holds
at start-up and on every reopen. The wait starts at 5 seconds and doubles to a
ceiling of 60 (the Python's sleep after `SessionCannotBeLockedError`):

| Why it would not open | Give up |
| --- | --- |
| Another receiver holds the session (§8.1.3) | Never. The lock comes free, and until it does another replica is doing the work |
| No session has work, for a service that takes any session | Never. That is an idle queue |
| A permanent failure (§5.3.2) | At the 3rd in a row |
| Anything else | At the 6th in a row, about 135 seconds; the connection is rebuilt before each new attempt |

Giving up means the process exits **non-zero**. A container that cannot reach
its own ingress should be restarted by its orchestrator, not left running and
idle while reporting healthy. Before 2026-12-22 the first refusal ended the
process, which §8.1.3 already forbade: a session lock outlives the receiver that
held it, so every reconnect could be a container restart.

§5.1.5c A receiver that worked and then lost its session or link is reopened at
once. One that fails without ever having worked is waited for (§5.4), because
reopening it at once is a hot loop.

§5.1.5d A service that takes **any** session (`INGRESS_ACCEPT_ANY_SESSION`)
gives a session up at the first receive that finds it empty, and accepts the
next one with work. The Python does this at every receive. §5.1.3 holds an idle
session for as long as the receiver is open, which is right for a configured
session and would leave every other session waiting for ever here. Once a session has been read, the wait for more from it is **1 second**
(`DRAINED_SESSION_WAIT`, upstream `#505`), not §5.1.2's 15, because every other
session is waiting too. Test:
`a_drained_session_is_let_go_when_any_will_do` (`crates/ihb-bus/src/worker.rs`).

§5.1.5b Matching on the broker's message text is unpleasant and is done
anyway: the AMQP layer surfaces these as opaque strings. The alternative —
treating them as ordinary transient failures — is the defect above.

§5.1.6 **No resurrection after `LiveBus::close`.** Once [`LiveBus::close`] has
begun, the underlying client is marked permanently closed so subsequent
`rebuild`, `sender`, `queue_receiver`, `session_receiver`, or sender-recreation
calls fail with a connection-closed error rather than opening fresh AMQP links.

§5.2.1 On success, the message is completed and the next is processed.

§5.2.2 On failure — a handler returning "not handled", or a panic caught at
the boundary — the failing message **and every message after it in the
batch** are abandoned, and the batch is reported as failed. The messages
behind it are not attempted, because §6.2 of
[`01-architecture.md`](01-architecture.md) requires in-order delivery within
a session.

**Batch.** All received messages are handed to the handler together.

§5.2.3 On success, every message is completed. On failure, every message is
abandoned.

§5.2.4 **A settlement that fails stops the batch, and the receiver is
replaced.** The broker was not told what became of that message, so it will
deliver it again, and nothing behind it may go first (§5.2.2). The messages
behind it are abandoned, the loop backs off (§5.4) and opens a new receiver,
after rebuilding the connection when that is what died (§1.4). Settlements
already decided are still sent while the link works: one failed completion in a
stored batch of a hundred does not make the other ninety-nine untrue. Before
2026-12-22 the failure was logged and the loop carried on under a lock it might
no longer hold, so every later message in the batch was delivered twice.

§5.2.5 A dead-letter reason and description are cut to **4,096 characters** each,
the most Service Bus takes. A longer one would be refused, and the message
redelivered instead.

### §5.4a Peeking

§5.4a.1 A **peek** reads messages without locking or consuming them. It is
how an inspector reads a queue without taking messages away from the service
that was about to process them ([`14-buswatch.md`](14-buswatch.md) §1.1).

§5.4a.2 A peeked message carries no lock token and cannot be settled. This
is a type-level distinction rather than a documented one: there must be no
way to accidentally complete something that was only looked at.

§5.4a.3 A peek of a **session-enabled** queue needs a session receiver, and
so returns one session's messages rather than the queue's
([`14-buswatch.md`](14-buswatch.md) §4.4.2).

### §5.5 A receive must run to its own timeout

§5.5.1 A caller MUST NOT wrap `receive` in a shorter timeout of its own.

`LiveReceiver::receive` blocks until a message arrives or its own window
(`ihb_runtime::backoff::MAX_WAIT`) expires. Establishing the AMQP link on a
cold queue can take longer than a few seconds, and a `tokio::time::timeout`
around it **cancels the in-flight receive** rather than observing it. The
next attempt starts a new one, which is cancelled in turn, so a queue with
messages waiting on it reports empty indefinitely.

§5.5.2 This is not hypothetical: it cost an afternoon during the end-to-end
work of `tasks.md` P5.7. Two queues that had messages on them read as empty
through fifteen consecutive two-second attempts, and the same receive
returned four messages the moment the window was widened.

§5.5.3 A caller that needs to give up early should bound the **number of
receives**, not the duration of one. `ihb-e2e`'s `receive_until` is the
worked example.

---

### §5.3 Failure handling in the receive loop

| Condition | Behaviour |
| --- | --- |
| Session cannot be locked | Log at warn, wait per §5.1.5a (5 s, doubling to 60 s), open again; never give up |
| Session or link lost after good service | Log at warn, reopen at once (§5.1.5c) |
| Transient Service Bus error | Log at error, close the receiver, wait per §5.4, open again |
| Stale AMQP link, session or connection (§3.2.2a) | As the row that applies, and recreate the client before opening |
| Any other error | As a transient error |

§5.3.1 The receive loop MUST NOT propagate errors to its caller. It absorbs
them and tries again, and reports only how it ended: stopped, or unable to go
on (`worker::Finished`).

§5.3.3 **There is one receive loop**, `ihb_bus::worker::run`. A service
supplies a `Handler`, which says how each message is to be settled, and nothing
else. All seven services that receive use it: the shared transformer and sender
runtimes, `db-sender`, `rest-sender`, the WRRS classifier, the TRRR mapper and
`message-store-service`. Each used to carry its own copy and the copies had
drifted: the middle four never rebuilt a dead connection, the last never
reopened a receiver at all, and none of the seven waited after a batch it could
not deliver. The loop reaches the broker through two small traits (`Source`,
`Receiver`), so lost locks, dead connections and shutdowns are tested on a
paused clock (`crates/ihb-bus/src/worker.rs`), and `FakeBus::source` lets a
service test its own handler inside the real loop.

§5.3.2 A receive that fails with an authentication or authorisation error, a
missing entity, or a disabled entity is **permanent**
(`BusError::is_permanent`). A loop counts consecutive permanent failures
(`PermanentFailures`); a good receive clears the count, a transient failure
leaves it. At **3** the loop logs at error, stops the health check and exits
with failure (`05-health-check.md` §3.6); below 3 it backs off per §5.4 as
usual. From upstream `#472` (`FATAL_ERROR_THRESHOLD = 3`). Shutdown already
interrupts a backoff sleep (`Watcher::sleep`), which is the rest of that
change's worker-lifecycle half. The entity conditions are recognised as
Service Bus words them on the wire (`AmqpError(NotFound)`,
`com.microsoft:entity-disabled`, "The messaging entity … could not be found")
as well as by the Python exception names, and from a failed **open** as well as a
failed receive: until 2026-12-22 only the Python names matched, so a deleted
queue was retried for ever behind a green health check. Tests:
`a_missing_or_disabled_entity_as_service_bus_words_it_is_permanent`,
`a_permanent_failure_is_recognised`,
`three_permanent_failures_in_a_row_trip_the_tracker_and_a_success_clears_it`
(`crates/ihb-bus/src/error.rs`).

### §5.4 Backoff

§5.4.1 Initial delay **5 seconds**; doubled after each failure; capped at
**900 seconds** (15 minutes).

The wait is the delay in force **when** the failure happens, so the first is 5
seconds; the delay is raised afterwards. The loops used to raise it first and
waited 10.

§5.4.2 Any successful batch resets the delay to 5 seconds and the attempt
counter to zero. Successful means that every message was completed or
dead-lettered. A receive that works but brings nothing resets a wait the
**broker** caused, and leaves a wait an **undelivered message** caused: that
message is only not back yet.

§5.4.3 While waiting, the loop sleeps in slices of at most
`MAX_WAIT_TIME_SECONDS` so shutdown stays responsive; if the retry time has
not arrived when the slice ends, the loop returns without receiving.

§5.4.4 Each scheduled retry emits the gauge metric `retry_delay_seconds`
with dimensions `queue` and `attempt`, in addition to the standard
dimensions of [`04-observability.md`](04-observability.md) §3.2.

§5.4.5 When a retry window elapses and the queue returns nothing, the loop
MUST log at info that the message may not yet be re-available, naming the
queue, the attempt number, and how long ago the retry was due. This is the
single most useful line for diagnosing a stalled flow and MUST be preserved. It
is logged once for each retry, not at every empty receive after it.

§5.4.6 **A batch with an abandoned message in it is a failure, and MUST be
followed by the wait.** This is what makes the schedule matter: the broker makes
an abandoned message available again at once. Measured on the shared sender loop
with the destination down (2026-12-22, fake broker, paused clock): five messages
were delivered fifty times and **all dead-lettered in no elapsed time**, because
any successful receive had reset the back-off. A destination restarting for a
minute emptied its queue into the dead-letter queue. With the wait, the ten
deliveries of `MaxDeliveryCount` last about 36 minutes.

The receiver is **closed** for the wait, as in the Python, which opens one for
each receive. That releases the session to another replica, and drops whatever
the link had buffered, which would otherwise be handed over ahead of the
messages just abandoned. Tests:
`an_undelivered_batch_is_retried_on_the_back_off_schedule`,
`a_clean_batch_starts_the_schedule_again`,
`a_shutdown_during_a_back_off_ends_the_loop_at_once`
(`crates/ihb-bus/src/worker.rs`),
`an_undelivered_batch_is_delivered_in_order_once_the_destination_is_back`
(`crates/ihb-sender/src/main_loop.rs`).

§5.4.7 **Known limit.** The messages behind a failing one are abandoned with it,
and each abandon uses one of **their** deliveries too. An outage that outlasts
the ten deliveries therefore dead-letters the whole batch, not only its first
message. The Python does the same. Receiving one message at a time while backing
off would confine it to the first; that is the Hub team's decision.

---

## §6 Message store protocol

The message-store queue carries JSON, not HL7. The document shape is a
contract between every producer and `message-store-service`
(`message_store_client.py :: send_to_store`).

```json
{
  "MessageReceivedAt": "2026-08-20T09:15:00.123456+00:00",
  "CorrelationId": "3f6d…",
  "SourceSystem": "252",
  "ProcessingComponent": "phw_hl7_server",
  "TargetSystem": "MPI",
  "RawPayload": "MSH|^~\\&|…",
  "XmlPayload": "<ADT_A05 xmlns=\"urn:hl7-org:v2xml\">…</ADT_A05>",
  "SessionId": "phw-to-mpi"
}
```

§6.1 Keys are `PascalCase` exactly as shown. `XmlPayload` and
`TargetSystem` are nullable; every other key is required and a consumer MUST
reject a document missing one.

§6.2 `ProcessingComponent` is the producer's `MICROSERVICE_ID`.
`TargetSystem` defaults to the producer's `PEER_SERVICE` when not given
explicitly.

§6.3 `SessionId` is the *producer's* session, recorded so replay can restore
the message onto the right session.

§6.4 When the store is disabled (§2.1.2 of
[`02-configuration.md`](02-configuration.md)), `send_to_store` MUST be a
no-op that logs at debug with the correlation id, and MUST NOT construct a
document.

§6.5 A send failure MUST be logged at error and re-raised by `ihb-bus`;
callers decide whether it is fatal. Per §3.3 of
[`01-architecture.md`](01-architecture.md), ingress and egress callers
swallow it.

---

## §7 Testing requirements

§7.1 `ihb-bus` MUST expose a **fake bus** behind the same traits as the real
clients, in a `testing` feature, so every downstream crate's integration
tests run with no emulator.

§7.2 The following MUST have tests that do not need a broker: metadata
encoding and decoding (§4), pipe wrapping (§4.1), store document shape
(§6), send-retry classification (§3.2.2), batch splitting (§3.3), backoff
schedule (§5.4.1–§5.4.2), and the per-message abandon-the-rest rule
(§5.2.2).

§7.3 The following MUST have tests against the local Service Bus emulator,
run behind a feature flag and skipped when the emulator is absent: session
send and receive, topic and subscription, lock renewal over a processing
window longer than the lock duration, and reconnection after the broker
drops the link.

---

## §8 Phase 0 probe result

`azservicebus` 0.25.1, against
`mcr.microsoft.com/azure-messaging/servicebus-emulator:latest` under Podman,
using this workspace's own `local/ServiceBusEmulatorConfig.json`.

**Result: 7 of 7 capabilities present.**

| Capability | Result |
| --- | --- |
| Session send and receive | Round-tripped on `local-inthub-phw-transformer-ingress`, session `phw-to-mpi`, `message_id` preserved |
| `application_properties` | Three properties round-tripped, values readable as strings |
| Topic and subscription | Published to `mpihl7input`, received on `mpihl7input-test-subscription` under its session |
| Abandon raises `delivery_count` | `Some(1)` then `Some(2)` — §2.2 of [`10-senders.md`](10-senders.md) can rely on it |
| Batch send | 50 messages in one batch, 50 received back |
| Lock renewal | `renew_session_lock` and `renew_message_lock` both work; lock moved to 59 s ahead |
| Dead-letter sub-queue | Dead-lettered, then read back through `SubQueue::DeadLetter` |

### §8.1 Three findings, each with a consequence for `ihb-bus`

§8.1.1 **`UseDevelopmentEmulator` is ignored.** `azservicebus` does not
parse that connection-string flag at all; it dials TLS on 5671 regardless,
so a connection string that works for the Python fails here with a bare
`Connection refused`. The emulator speaks plaintext AMQP on 5672.

The way in is the crate's `unsecured` feature and its
`WithCustomRetryPolicy::<_>::unsecured()` builder. `ihb-bus` MUST therefore:

- depend on `azservicebus` with `default-features = false` and features
  `["rustls", "unsecured"]` — `rustls` because
  [`17-testing-and-quality.md`](17-testing-and-quality.md) §8.2 forbids
  `openssl`, and `unsecured` for the emulator;
- detect `UseDevelopmentEmulator=true` in the connection string **itself**
  and select the unsecured builder when it is present;
- **never** select the unsecured builder otherwise. A plaintext connection
  to a real namespace would put clinical messages on the wire unencrypted,
  so this MUST be driven by the emulator flag alone and MUST have a test
  asserting a production-shaped connection string selects TLS.

§8.1.2 **There is no `AutoLockRenewer`.** The Python's
`azure.servicebus.AutoLockRenewer` has no counterpart: renewal is manual,
through `renew_session_lock` and `renew_message_lock`. §5.1.3's automatic
renewal is therefore something `ihb-bus` implements — a task alongside the
receive loop that renews at an interval shorter than the lock duration and
stops before the receiver is disposed.

§5.1.4's ordering requirement survives the change and gets easier to honour:
with renewal as our own task, "shut the renewer down before closing the
receiver" is a `JoinHandle` to await rather than a library's internal race.

§8.1.3 **A session lock is not released the instant `dispose` returns.**
Accepting the same session again immediately fails with
`com.microsoft:session-cannot-be-locked`. This is not a defect in the crate
or the emulator — it is how session ownership works — but it is a real
behaviour on every reconnect, so `ihb-bus`'s §5.3 stale-session recovery MUST
treat `session-cannot-be-locked` as retryable with backoff rather than
fatal, which §5.3 already requires. The probe needed 20 attempts at 500 ms to
make its own reuse reliable.

### §8.2 Not measured

Reconnection after the broker drops the link. The emulator gives no
convenient way to sever a connection mid-flight; that case is covered by
§5.3's stale-session recovery and is tested in `ihb-bus` by faulting the
transport rather than the broker.
