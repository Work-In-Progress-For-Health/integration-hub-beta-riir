# 14 — BusWatch

A queue inspector for local development: peek at what is sitting on the
Service Bus, look at one message in detail, and clear a queue. Implemented
by `crates/buswatch`.

Reference implementation: `Integration-Hub-Beta/buswatch/`.

---

## §1 Scope

§1.1 BusWatch is a **developer tool**. It peeks; it does not consume. The
only mutation it offers is clearing a queue, which is a local-emulator
operation.

§1.2 It MUST NOT be deployed into an environment holding real patient data.
Its whole purpose is displaying message bodies, and it applies no redaction.
This is stated here so the decision is explicit rather than assumed.

---

## §2 Configuration

Per [`02-configuration.md`](02-configuration.md) §9.1. Note the variable
name: `SERVICEBUS_CONNECTION_STRING`, without the underscore the rest of the
estate uses. It is preserved so an existing `buswatch.env` keeps working.

§2.1 The default connection string points at
`Endpoint=sb://localhost;…;UseDevelopmentEmulator=true;`, which is right for
a host-run process and wrong inside Compose, where it is overridden to
`sb://sb-emulator`.

§2.2 When `BUSWATCH_QUEUE_NAMES` is blank, queue names are **discovered**
from `local/ServiceBusEmulatorConfig.json`. Discovery reads
`UserConfig.Namespaces[].Queues[].Name`.

§2.2.1 **Topic subscriptions are browsable** (upstream `45751ba`). Discovery
also reads `UserConfig.Namespaces[].Topics[].Subscriptions[].Name`, and each
subscription is listed beside the queues under the entity name
**`topic:subscription`** — a colon, because the name is a path segment in
`/messages/{queue}/{sequence}` and `/queues/{queue}/clear`, where the
`topic/subscription` spelling of `03-message-bus.md` §2.2 would be two
segments. A name containing a colon with text on both sides is a
subscription; any other name is a queue. A subscription with
`Properties.RequiresSession: true` is session-enabled and is read as §4.4
says for queues. Peeking a subscription reads its active messages and does
not consume them (§4.3). *Clearing* a subscription deletes messages the
topic's other subscribers do not share, and is offered exactly as it is for
a queue. The names are discovered only when `BUSWATCH_QUEUE_NAMES` is blank;
when it is set, a subscription is named in it as `topic:subscription`.

§2.3 The Python also reads a `config.ini` beside the package as a fallback.
The Rust does not: environment variables and the discovery of §2.2 are the
only sources.

§2.4 **A `HOST` that is not an IP address is a startup failure**, naming the
variable, as in `lookup-service`. It used to fall back to loopback without a
word, on the ground that loopback is the safe direction. Safe, and invisible:
`HOST=0.0.0.O` started cleanly on `127.0.0.1:8000` (audit, 2026-12-22), which
in a container is a page nobody can reach and a log that says it is
listening. `localhost` is accepted and means `127.0.0.1`, because that is what
the fallback made of it and a developer may have it set.

---

## §3 Pages

| Method | Path | Behaviour |
| --- | --- | --- |
| `GET` | `/` | Queue snapshots (§4) |
| `GET` | `/messages/{queue}/{sequence}` | One message in detail (§5) |
| `POST` | `/queues/{queue}/clear` | Clear a queue, then redirect to `/` |
| `GET` | `/static/*` | Bundled assets |

§3.1 `/` accepts `refresh_queue={name}` to refresh one queue, and
`refresh_all=true` to refresh every queue.

§3.2 Queue snapshots are **cached** per queue. A page render serves the
cache for every queue, refreshing only those missing from it plus any
explicitly requested. This is what keeps the page responsive against an
emulator that answers slowly.

§3.3 Refreshes across queues run concurrently, bounded by
`BUSWATCH_MAX_PARALLEL_QUEUE_FETCHES`. The bound is not a politeness: §6.1's connection
quota is exactly what an unbounded fan-out exhausts, turning a slow page
into a page of quota errors.

§3.3.1 Broker operations here MUST use a **short** timeout, not the
`MAX_WAIT` of [`03-message-bus.md`](03-message-bus.md) §5.1. A minute is
right for a receive loop, which loses nothing by waiting for a message that
is not there. It is wrong for a page: a developer is waiting on the HTTP
response, and an empty queue is the normal case — clearing a queue that is
already clear, or asking an idle queue for its next session.

§3.3.2 The timeout MUST be configured on the operation rather than imposed
by wrapping it in a cancellation. Cancelling a receive loses messages the
broker has already handed over
([`03-message-bus.md`](03-message-bus.md) §5.5), and cancelling a session
acceptance can leave the session locked — a developer tool must not be able
to block the service it is watching.

§3.3.3 **Known limit: an idle session queue still takes about 65 seconds.** The
broker decides how long to look for a session, and no client timeout shortens it
(measured on the emulator on 2026-12-23,
[`03-message-bus.md`](03-message-bus.md) §1.4c). §3.3.1's short timeout applies to
receiving and to the last pass of a clear, not to asking for the next session. The
cancellation that would shorten it is the one §3.3.2 forbids.

§3.4 A clear operation produces a one-shot feedback message, consumed by the
next render and then discarded — a flash message.

§3.5 A clear MUST also drop that queue's cached snapshot. Without it the
page after a clear shows the messages that were just deleted while the flash
says they are gone, and one of the two is wrong.

§3.6 **Only a listed queue can be cleared.** A name that is neither in
`BUSWATCH_QUEUE_NAMES` nor discovered (§2.2) is a `404`, and the broker is not
asked. The page offers a button for the listed queues only, so any other name
was typed or forged, and a clear cannot be undone.

§3.7 **A request that changes something is refused, `403`, when a browser says
another site sent it.** For any method but `GET`, `HEAD` and `OPTIONS`:

1. `Sec-Fetch-Site`, when present, must be `same-origin` or `none`. A page
   cannot set or forge this header.
2. Otherwise `Origin`, when present, must name the host and port of `Host`.
   `null` names nothing and is refused.
3. A request with neither is allowed: every current browser sends at least one
   on a cross-site `POST`, so this is `curl` or a script, which had no
   browser to be tricked through.

BusWatch has no login, so being reachable is being authorised, and any page a
developer has open can reach `localhost`. Found by audit on 2026-12-22: a
form post with another site's `Origin` emptied a queue that was not even
listed. Not covered: a hostile name that resolves to the developer's own
machine (DNS rebinding) is same-origin to the browser. §1.2 is what bounds
that, together with the loopback default.

---

## §4 Snapshots

§4.1 Each queue snapshot carries: the queue name, its active and
dead-letter message counts, up to `BUSWATCH_PEEK_COUNT` message summaries,
and the time it was taken.

§4.2 A message summary carries its sequence number, enqueued time, message
id, session id, size, and a short preview of the body.

§4.3 Bodies come from a **peek**, which does not lock or consume. This is
the whole of §1.1: a BusWatch that consumed would take messages away from
the service that was about to process them, and a developer looking at why a
message had not arrived would be the reason it never did.

§4.3.1 Counts are the number of messages peeked, which is a lower bound when
the peek fills `BUSWATCH_PEEK_COUNT`. The management API would give exact
ones, and there is no Rust client for it here. Neither is there one in the
reference implementation: `servicebus_reader.py :: get_queue_runtime`
returns `None` for every count in emulator mode, so the Python page shows no
counts at all. A lower bound answers "is anything on this queue"; `None`
does not.

§4.3.2 `dead_letter_count` is therefore always absent. Reaching a
dead-letter sub-queue needs a second receiver per queue, and §6.1's
connection quota is the reason not to open one speculatively.

§4.4 A **session-enabled** queue cannot be read with a plain receiver: the
broker refuses one outright, with a reason naming sessions. Seven of the
nine queues in the local stack require a session
([`01-architecture.md`](01-architecture.md) §4.1), so a BusWatch that could
not read them would be a BusWatch that showed two queues.

§4.4.1 Which queues those are is discovered from
`local/ServiceBusEmulatorConfig.json`, reading
`UserConfig.Namespaces[].Queues[].Properties.RequiresSession`. A plain
receiver that is refused for a session reason MUST fall back to a session
one anyway: the configuration file is not present in every deployment, and
the broker's answer is the authority.

§4.4.2 A session receiver holds **one session at a time**, so what a peek of
a session-enabled queue returns is one session's messages, not the queue's.
This is a limitation of the broker rather than of BusWatch, and it is stated
here so a reader does not take a short list for an empty queue.

§4.4.3 Clearing a session-enabled queue accepts sessions until there is no
next one. The failure to accept is the **success** condition, not an
error.

---

## §5 Detail

§5.1 A message is located by scanning from the start of the queue for its
sequence number, up to `BUSWATCH_DETAIL_SEARCH_LIMIT` messages.

§5.2 Not found within the limit is a 404 that says so, naming the limit, so
the reader knows to raise it rather than concluding the message is gone.

§5.3 The detail view shows the full body, every application property, and
the broker properties.

§5.4 When the body is an ER7 message it is rendered segment by segment; when
it is the message-store JSON of
[`03-message-bus.md`](03-message-bus.md) §6 it is pretty-printed. Neither
rendering may fail the page: an unrecognised body is shown raw.

---

## §6 Errors

§6.1 The local emulator has a hard connection quota. An error whose text
contains `connectionsquotaexceeded` or `resource-limit-exceeded` MUST be
surfaced with an actionable hint rather than a stack trace — the Python
detects exactly these two substrings, and the hint is the difference between
a five-minute and a fifty-minute debugging session.

§6.2 A failure to reach one queue MUST NOT fail the page. That queue shows
an error and the rest render.

---

## §7 Implementation notes

§7.1 `axum` for routing, `askama` for templates ported from
`buswatch/buswatch/templates/`, and the bundled static assets copied across
unchanged.

§7.2 The DHCW brand applies: NHS Wales Blue `#325083`, DHCW Blue `#12A3C9`,
DHCW Navy `#1B294A`, DHCW Yellow `#F8CA4D`, and the Rubik typeface.

§7.2.1 These values are normative and they differ from the Python's, whose
stylesheet sets `--nhs-blue: #2C3E72`. The brand's value is the one used
here. Flagged rather than silently corrected, because the two pages will not
match.

§7.2.3 **A page loads nothing from another host.** Rubik is served by BusWatch,
with its licence, as the dashboard does ([`15-dashboard.md`](15-dashboard.md)
§2.5.2). Until 2026-12-24 each page asked Google for it, so the tool that shows
unredacted messages told a third party who was using it and when.

§7.2.2 §1.2's warning appears **on the page**, not only in this document.
Somebody has to be able to learn that BusWatch applies no redaction without
reading a specification.

§7.5 **UI aligned with the dashboard** (upstream `45751ba`). BusWatch shares
the dashboard's shell and behaviour so the two tools feel like one:

- **Light and dark themes.** The palette is defined as variables; dark values
  apply when the viewer's system prefers dark, and a header control overrides
  that (remembered in the browser, and the page renders correctly if storage
  is unavailable).
- **A refresh bar** on the queue index: when the page was last updated, a
  *Refresh now* control that re-reads every queue and swaps the page's
  content **in place** (no navigation, so scroll position and the theme
  survive), and an *Auto refresh* option (off by default, every 30 s) with a
  countdown. Off by default because each refresh opens a link per queue
  against §6.1's connection quota; the cached view (§3.2) is never
  auto-refreshed into a broker call the developer did not ask for.
- The bar works without JavaScript as plain links (`?refresh_all=true`).

*Deviation:* upstream vendors Bootstrap, Bootstrap Icons and the Inter
typeface (about 1 MB of third-party files). They are not vendored: the
existing stylesheet already carries the brand (§7.2), the controls here are
a handful of buttons, and every file added to the binary is one more thing to
review in `deny.toml`'s terms. The dashboard's own look is reproduced with the
shared variables, not with its framework.

§7.4 Message bodies are attacker-influenced: an HL7 field arrives from an
upstream clinical system, and BusWatch renders it on a page a developer is
logged into. Every rendered value MUST be escaped. This is the one security
obligation a tool that "only" displays things still carries.

§7.3 AMQP resources are closed on shutdown.

---

## §8 Tests

§8.1.1 Unit: §2.2.1's subscription discovery and entity-name splitting,
against the real `ServiceBusEmulatorConfig.json`, including a name that has a
colon at either end (a queue).

§8.1.2 Integration: the refresh bar and theme control render on the index, the
script is served, and every value on the page is still escaped (§7.4).

§8.1 Unit: §2.2's discovery, against the real
`ServiceBusEmulatorConfig.json`.

§8.2 Unit: §6.1's error classification, both substrings and a negative case.

§8.3 Unit: §5.4's body rendering for ER7, for store JSON, and for an
unrecognised body.

§8.4 Integration: every route renders with a fake reader, including the
empty-queue and unreachable-queue cases.

§8.4.1 Integration: §3.6 and §3.7, both header rules, both directions, and
that a refused clear leaves the queue as it was.

§8.5 The templates compile: `askama` makes this a build-time guarantee, so
there is no runtime template test to write.

§8.6 Integration, against the emulator: a peek does not consume (§4.3), a
session-enabled queue is readable (§4.4), and a clear really empties a
queue (§3). None of the three is reachable with a fake, and the first is the
one that would do real harm if it were wrong.
