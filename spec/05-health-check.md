# 05 — Health check

A TCP listener that accepts a connection and immediately closes it. That is
the whole contract. Implemented by `crates/ihb-health`.

Reference implementation:
`Integration-Hub-Beta/shared_libs/health_check_lib/health_check_server.py`.

---

## §1 Purpose

Azure Container Apps probes a container by opening a TCP connection. A
successful connect means the process is alive and its runtime is scheduling
work. Nothing is written and nothing is read: an HTTP probe would require
every background worker to carry an HTTP stack for no gain.

§1.1 The listener MUST accept a connection and close it without writing.

§1.2 The listener MUST NOT read from the connection. A probe that never
writes must not be kept waiting.

---

## §2 Configuration

| Variable | Default |
| --- | --- |
| `HEALTH_CHECK_HOST` | `127.0.0.1` |
| `HEALTH_CHECK_PORT` | `9000` |

§2.1 An absent value MUST resolve to the default rather than disabling the
listener — the Python passes `None` and the constructor substitutes the
default (`host if host is not None else "127.0.0.1"`).

§2.2 In a container the host is `0.0.0.0`; `127.0.0.1` is the default only
because it is the safe one for a laptop.

§2.3 `SO_REUSEADDR` MUST be set, so a restart does not fail on a socket in
`TIME_WAIT`.

§2.4 **`rest-server` is the exception to §2.1.** It answers HTTP `/health`
itself, so its TCP listener starts only when `HEALTH_CHECK_HOST` or
`HEALTH_CHECK_PORT` is set; either one enables it and the other takes its
default. A blank value (`HEALTH_CHECK_PORT=""`, as a Compose file leaves it)
is *not set*: it neither fails the parse nor enables the listener. Upstream
`#472` (`57cbc17`) made the same change. Tests:
`the_tcp_health_check_is_off_unless_asked_for`,
`either_health_variable_turns_the_tcp_health_check_on`
(`crates/rest-server/src/config.rs`). The reader treats blank as absent for
every service (`env-reader`'s `raw`), so the empty-port crash upstream fixed
cannot happen elsewhere here.

---

## §3 Lifecycle

§3.1 `start` binds, listens with a backlog of at least 1, and begins
accepting on a background task. It MUST return as soon as the socket is
bound, so a caller that starts the health check before its main loop
reports healthy immediately.

§3.2 A bind failure MUST be reported to the caller, not swallowed. A
container that cannot bind its health check will be killed by the platform,
and it should say why.

§3.3 `stop` closes the listener and waits for the accept task to finish,
with a timeout of 1 second. A close failure is logged at warn.

§3.4 An accept error MUST end the accept loop rather than spinning.

§3.4.1 **Not ported from upstream `#472`.** The Python now keeps its accept
loop alive across transient errors (`ECONNABORTED`, `EMFILE`), sets the
listen backlog to 16, and makes `start`/`stop` idempotent. This clause (§3.4)
is kept as it is: the listener is the published `tcp-health-check` crate,
which cannot be changed from this workspace, `tokio`'s listener already
sets a backlog above 1, `stop` consumes the handle so it cannot be called
twice, and a loop that ends is an unhealthy container, the outcome the
platform expects. Raise it against that crate if a probe is seen to die on a
transient accept error.

§3.5 The type MUST implement a scope-based shutdown (a guard, or `Drop`) so
a service cannot forget to stop it.

§3.6 **A service closes its health check when it cannot recover.** After
three consecutive permanent receive failures (§5.3.2 of
[`03-message-bus.md`](03-message-bus.md)) every receive loop stops the
health check and exits non-zero, so the platform restarts it rather than
leaving a container healthy that processes nothing. This is upstream's
`mark_unhealthy`; here the process exits too, which the Python could not do
from a worker thread. The same happens when a receiver cannot be opened
(§5.1.5a of [`03-message-bus.md`](03-message-bus.md)).

§3.7 **The health check starts before the ingress receiver is opened.** Opening
is retried, and a session another replica holds is waited for without limit, so
a listener that waited for the receiver would have the platform kill a standby
replica for standing by. The egress and store senders are opened first: those
are configuration, and a wrong name still stops the service before it reports
healthy. This is the Python's order too, whose receivers are opened per receive.

---

## §4 Tests

§4.1 A started listener accepts a TCP connection and the peer sees EOF.

§4.2 Nothing is written to the connection.

§4.3 `stop` makes subsequent connections fail.

§4.4 Binding an already-bound port reports an error rather than panicking.

§4.5 Start, stop and start again on the same port succeeds (§2.3).
