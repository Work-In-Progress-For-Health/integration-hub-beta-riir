# 12 — Message store service

Drains the message-store queue into Azure SQL. Implemented by
`crates/message-store-service` over `crates/ihb-sql`.

Reference implementation: `Integration-Hub-Beta/message_store_service/`.

---

## §1 Responsibility

Every message that crosses the Hub is persisted, so that it can be
inspected, audited, and replayed. This service is the only writer of
`monitoring.Message`.

§1.1 It receives **batches** from a non-session queue and inserts them in
one transaction. Batch semantics are all-or-nothing: either every record in
the batch is committed, or none is and the whole batch is abandoned.

---

## §2 The table

```sql
monitoring.Message (
    Id                   -- identity, assigned by the database
    ReceivedAt           -- datetime2, from the event's MessageReceivedAt
    StoredAt             -- datetime2, UTC now at insert time
    CorrelationId        -- the Hub correlation id
    SourceSystem         -- MSH-3 of the original message
    ProcessingComponent  -- the producing component's MICROSERVICE_ID
    TargetSystem         -- nullable
    RawPayload           -- the ER7, in full and unredacted
    XmlPayload           -- nullable, the v2.xml rendering
    SessionId            -- the producing component's Service Bus session
)
```

§2.1 The insert statement is parameterised, exactly:

```sql
INSERT INTO monitoring.Message (
    ReceivedAt, StoredAt, CorrelationId, SourceSystem,
    ProcessingComponent, TargetSystem, RawPayload, XmlPayload, SessionId
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
```

§2.2 `StoredAt` is computed **once per batch**, not per row, so a batch
shares an insert timestamp.

§2.3 `RawPayload` holds the message in full. This is the one place patient
data is stored deliberately; see [`index.md`](index.md) §0.8.2.

---

## §3 Building a record

`message_record_builder.py`.

§3.1 The body is parsed as the JSON document of
[`03-message-bus.md`](03-message-bus.md) §6.

§3.2 A body that is not valid JSON is an error:
`Invalid JSON in message body`, logged with a backtrace.

§3.3 These keys are **required**; a missing one is an error
`Missing required field: {key}`, logged with the correlation id or `UNKNOWN`:

```
MessageReceivedAt  CorrelationId  SourceSystem  ProcessingComponent
RawPayload         SessionId
```

§3.4 `TargetSystem` and `XmlPayload` are optional and become SQL nulls when
absent.

§3.5 `MessageReceivedAt` is parsed as ISO-8601. A value that does not parse
is an error `Invalid received_at timestamp: {value!r}` — note that the
*value* appears in this message. It is a timestamp, not patient data, so
this is permitted; nothing else from the document may appear in an error.

§3.6 A failure building **any** record fails the whole batch (§4.2).

---

## §4 The loop

§4.1 Receive `MAX_BATCH_SIZE` messages, build records for all of them,
insert them in one transaction, and complete every message.

§4.2 On any failure — a malformed document, a database error — the batch is
logged at error with
`Failed to process batch of {n} message(s): {e}`, a `MESSAGE_FAILED` event
is emitted with content `Batch of {n} message(s)`, error details
`Batch processing failed: {e}` and validation result `Batch insert failed`,
and **every message in the batch is abandoned**.

§4.2.1 The event content is the literal string `Batch of {n} message(s)`,
never the batch's payloads.

§4.3 A single poison document therefore blocks its batch until Service Bus
dead-letters it at `MaxDeliveryCount`. This is the Python's behaviour. It
is a known weakness — one bad document costs 10 retries of up to 99 good
ones — and is recorded here rather than fixed, because changing it changes
the failure semantics operators are used to. Revisit with the Hub team.

§4.4 The `WorkflowID` used by this service's event logger is the literal
`message_store`, not an environment variable.

---

## §5 Database access

`ihb-sql`, shared with [`13-message-replay.md`](13-message-replay.md).

§5.1 **One lazily-opened, long-lived connection**, reused across batches.

§5.2 On any database error the connection is closed and discarded, so the
next call reconnects transparently. A rollback is attempted first, and a
rollback failure is logged at warn rather than masking the original error.

§5.3 The transaction is explicit: autocommit off, commit on success,
rollback on failure. The rollback matters — without it, an abandoned batch
could be re-delivered and re-inserted, producing duplicates.

§5.4 **Authentication.**

| `SQL_USERNAME` | `MSSQL_SA_PASSWORD` | Mode |
| --- | --- | --- |
| set | set | Password |
| unset | unset | Managed identity |
| exactly one set | | **Startup failure**, naming the missing one |

§5.4.1 Managed identity: an access token for
`https://database.windows.net` is obtained from the ambient credential —
or from the user-assigned identity named by `MANAGED_IDENTITY_CLIENT_ID` —
and presented to the server as an AAD token. This replaces the Python's
`Authentication=ActiveDirectoryMsi` ODBC parameter.

§5.4.1a **The identity endpoint is asked for the resource without a trailing
slash**, that is, the scope with `/.default` taken off, as Azure's SDKs do and so as
the Python does. The endpoint copies what it is asked for into the token's audience,
and Service Bus, Key Vault and an application's own `api://` name are compared
exactly. Until 2026-12-24 the slash was left on. The lookup client was the one most
exposed: `api://app/` is no application. Test:
`a_resource_is_a_scope_without_its_default_or_the_slash_before_it`.

§5.4.2 The token MUST be refreshed before expiry; a connection rebuilt per
§5.2 acquires a fresh one. `ihb-identity` caches it per scope and treats it as
expired five minutes early, and the cache lives as long as the connection
object, so a reconnect reuses a live token and never presents a dead one.

§5.4.2a **The lifetime is read from `expires_on` when there is no `expires_in`.**
Container Apps sends only the first ([Microsoft's
example](https://learn.microsoft.com/azure/container-apps/managed-identity)), and the
cache reads only the second, so until 2026-12-24 no token was ever kept in Azure:
every login, dashboard query and lookup asked the endpoint for another. Test:
`a_token_as_container_apps_gives_it_is_kept`.

§5.4.3 **The identity endpoint is plain HTTP on loopback, and nothing else is
accepted.** `IDENTITY_ENDPOINT` is `http://localhost:<port>/...` on App Service
and Container Apps. The request carries `IDENTITY_HEADER`, a secret, and the
response carries a bearer token, so `ihb-identity` refuses any host that is not
`localhost`, `127.0.0.1` or `::1`, and any `https` URL, rather than send either
over a network. It does not use IMDS (`169.254.169.254`), which hangs rather
than fails off Azure; without `IDENTITY_ENDPOINT` it fails at once, naming the
variable. An error status is reported by its code only, because an error body
can echo the request.

§5.4.4 **A failure to obtain a token is transient in `db-sender`**: the
endpoint can be briefly down at start-up, and the message is abandoned for
redelivery rather than dead-lettered for a fault that is not in it.

§5.5 `SQL_ENCRYPT` and `SQL_TRUST_SERVER_CERTIFICATE` map to the TDS
encryption mode and certificate-trust setting. `Yes`/`No`, case-insensitive.

§5.6 **Parameter chunking.** SQL Server allows at most 2100 parameters per
request, and a parameterised statement does not get all of them: `tiberius`
sends it as a call of `sp_executesql`, whose `stmt` and `params` arguments
count too (`Client::rpc_params`, 0.13). A caller may therefore bind **2098**.
With 9 parameters per row, a batch is split at **233 rows** (2097 parameters)
per statement, all statements sharing one transaction. `MAX_BATCH_SIZE` of
100 never reaches this, but the limit MUST be enforced rather than assumed
([`plan.md` §9.6](../plan.md#9-deliberate-deviations-from-the-python)).

§5.7 A connection string, a username, or a password MUST NOT appear in any
log line or error, at any level.

### §5.8 Encryption to SQL

**Status: implemented (P6.6).** Managed identity is §5.8.7.

§5.8.1 **TLS is `rustls` 0.23 with the compiled-in Mozilla roots.**
`tiberius` is built with `rustls` and `rustls-webpki-roots`, and the
connection calls `Config::trust_webpki_roots()`. The runtime image is
distroless and has no system trust store
([`18-deployment.md`](18-deployment.md) §4.4), and
[`17-testing-and-quality.md`](17-testing-and-quality.md) §8.2 forbids
`native-tls` and so openssl.

§5.8.2 **`SQL_ENCRYPT=Yes` (the default) means TLS or no connection.** It
maps to `EncryptionLevel::Required`: a server that will not encrypt, or whose
certificate does not verify, is a connection failure. It is never a
downgrade to plaintext, because this connection carries `RawPayload` — every
message crossing the Hub, in full and unredacted (§2.3).
`SQL_ENCRYPT=No` maps to `NotSupported` and is for a local container only.

§5.8.3 **`SQL_TRUST_SERVER_CERTIFICATE=Yes` skips verification** and is the
operator's explicit choice, off by default. It is what the local SQL Edge
container needs, because its certificate is self-signed.

§5.8.4 **History.** `tiberius` 0.12.3 pinned `rustls` 0.21 and so
`rustls-webpki` 0.101, which carried three unfixed advisories
(RUSTSEC-2026-0098, -0099, -0104) with no patched release on that line. The
build therefore carried no TLS backend and `SQL_ENCRYPT=Yes` was a startup
failure. `tiberius` 0.13.0 (2026-09-24) moved to `rustls` 0.23 and
`rustls-webpki` 0.103.17, which is past the fix (>= 0.103.12), so `cargo deny`
passes with no ignore.

§5.8.5 **Behaviour that 0.13 changed.** `command_timeout` defaults to 30 s and
`handshake_timeout` to 15 s. `db-sender` sets the former to `None`, because
its own `DB_COMMAND_TIMEOUT` (`10-senders.md` §7.3) is the authority.

§5.8.6 Tests: `ihb-sql` and `db-sender` run their SQL Server suites with
`Encrypt=Yes` and the certificate trusted, which proves the TLS path against
a real server; `an_untrusted_certificate_is_refused_and_never_downgraded`
proves verification is real.

§5.8.7 **Managed identity (§5.4.1) is implemented in `ihb-identity`**, shared by
`ihb-sql` and `db-sender`, and unit-tested against a fake identity endpoint.
**It has not been proven against Azure SQL**: SQL Edge cannot validate an Entra
token, so the first real run is the first deployment to Azure. Do that in a
non-production environment first.

§5.9 **Opening a connection is bounded.** The TCP connection, name resolution
included, may take 15 seconds (`ihb_sql::connection::CONNECT_TIMEOUT`);
`tiberius` bounds the handshake after it at 15 seconds and each statement at 30
(§5.8.5). A timeout is an ordinary connection failure (§5.2). Until 2026-12-22
the operating system's own limit applied to the first step, which can exceed
two minutes and so outlast the lock of every message in the batch. `db-sender`
has its own `DB_CONNECTION_TIMEOUT` ([`10-senders.md`](10-senders.md) §7.6).

### §5.10 Redirects

§5.10.1 **A redirect at login MUST be followed.** The address of an Azure SQL
server is a gateway. By default it sends a client that is itself inside Azure to
the node that holds the database, at another host and a port from 11000 to 11999
([connection policy](https://learn.microsoft.com/azure/azure-sql/database/connectivity-connection-policy)).
The Python's ODBC driver follows by itself. `tiberius` returns `Error::Routing` and
leaves it to the caller, and **no caller did** until 2026-12-24: the message store,
the replay job and `db-sender` would each have failed at every login in Azure. SQL
Edge never redirects, so no test showed it. All three now open their connection
with `ihb_sql::login::login`.

§5.10.2 One redirect is followed and a second is an error. The certificate is
checked against the name of the node, and every setting for encryption and trust
stays as it was. The next connection starts at the gateway again, because a
database moves between nodes.

§5.10.3 A node that cannot be reached is reported with its host and port, and the
range of ports to allow: a firewall that knows only 1433 is the usual cause.

§5.10.4 Tests: `crates/ihb-sql/tests/redirect.rs`, with a stand-in for the gateway,
and `a_redirect_reaches_the_database_behind_it` through it to SQL Edge. The real
gateway has not been tried ([cutover runbook](../docs/cutover-runbook.md) §1.4).

### §5.11 The server's name

`SQL_SERVER` and `DB_SERVER` MUST be read as ODBC reads them,
`[tcp:]host[\instance][,port]`, because the Python hands them to the driver as they
are. [Microsoft's own example](https://learn.microsoft.com/sql/connect/odbc/configure-connections)
is `tcp:<server>,1433`, and the Python has no setting for another port, so a comma is
the only way its message store can be given one. Until 2026-12-24 the whole value was
taken for a host name: with that form, the message store, the replay job and
`db-sender` would each have started, and then failed at every connection.

- A port in the name and a different one in `SQL_PORT` or `DB_PORT` is a startup failure.
- An instance needs a port in `SQL_SERVER`. ODBC would ask the SQL Browser service for
  one, which is not done here. `DB_SERVER` needs none, because the Python always adds
  `DB_PORT`, or 1433, itself, and a port makes the instance irrelevant.
- `np:`, `lpc:`, `.` and `(local)` are startup failures: none can mean another machine
  over TCP.
- The message names the variable and never shows the value, since a whole connection
  string pasted there has a password in it.

Tests: `a_server_is_named_as_odbc_names_one`,
`a_server_that_cannot_be_reached_as_named_is_refused_and_not_shown` and, against SQL
Edge, `a_server_named_as_azure_names_it_is_reached`.

---

## §6 Tests

§6.1 Unit: §3's builder, for a valid document, each missing required key,
invalid JSON, and an unparseable timestamp.

§6.2 Unit: §3.4's optional fields becoming nulls.

§6.3 Unit: §5.6's chunking arithmetic, at 232, 233 and 234 rows.

§6.4 Unit: §5.4's authentication-mode selection, including the mismatch
failure.

§6.5 Integration, against a real SQL Server in a Podman container: a batch is inserted
and committed; a failing insert rolls back and leaves no rows; a discarded
connection is transparently reopened on the next call.

§6.6 Integration: a poison document abandons its whole batch and the good
messages are re-delivered (§4.2).

§6.7 A test asserting no credential appears in any captured log output
(§5.7).
