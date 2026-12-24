# Ultra7 — test message sender

A developer tool that holds a named set of synthetic test messages and an
endpoint, and sends them over MLLP, REST or SOAP, optionally many times with
one field changing on each send. Implemented by `crates/ultra7`.

Reference implementation: `Integration-Hub-Beta/dev_tools/ultra7/` (a Tk
desktop GUI; last touched by upstream `2f86e4b`).

---

## §1 Scope

§1.1 Ultra7 is a **developer tool**. It is not built into any production
image, has no pipeline under `pipeline-ado/`, and is not in
`local/docker-compose.yml`. `cargo xtask verify-pipelines` MUST NOT require
one for it.

§1.2 Messages sent with it MUST be synthetic. Ultra7 applies no redaction,
because it exists to put a body on the wire, and it stores bodies in plain
JSON under the user's home directory. No fixture, doc example or sample in
this repository may be real patient data.

§1.3 **No telemetry, no `tracing`.** The crate emits nothing to a log sink.
A send result is printed on the invoking terminal only (§9.3). This is how
the "patient data never reaches a log" rule is kept for a tool whose
purpose is to show a body.

---

## §2 What is and is not ported

§2.1 **Ported** (all headless logic of the Python): the project data model
and its JSON file format (§3), the iteration field (§4), message format
detection and pretty-printing (§5), file export naming (§6), the three
senders (§7) and the repeat-send loop (§8).

§2.2 **Not ported: the Tk GUI.** The window, sidebar, editor pane with
highlighting and tracked iteration range, log panel, endpoint dialog,
iteration dialog, themes and `settings.json` (theme name only) have no
counterpart. A terminal binary (§9) replaces them; a project file is the
editing surface, and an iteration range is given as character offsets in it.
The Python tests for those widgets (`test_editor_pane`, `test_log_panel`,
`test_send_controls` widget parts, `test_themes`, `test_settings`) are
therefore not ported. The one non-widget behaviour in `send_controls`,
the repeat/delay clamping and the send loop, is §8.

§2.3 **Upstream sync, 26–27 Nov 2026 (`#471`, `#473`, `#481`).** Ported:
multiple iteration fields and the `nhs_number` mode (§4.4, §4.5), the MLLP
delivery modes (§7.2a, §8.5), blank-line stripping (§7.2), `is_configured`,
the header summary and the two REST presets (§7.6). **Not ported, no
counterpart in a headless tool:** the structure tree and HL7 dictionary,
find and replace, the diff viewer, the PII scrubber (`anonymise.py`), the
send preview and iteration-dialog previews (`+ Mark Field`, `Edit Field…`,
`Manage All…`, `Clear All`, `Preview Sends…`), the response inspector, live
batch statistics, the 15 themes and Preferences dialog (`#473`'s beach-ball
fix is a Tk dialog defect), Help and About, and keyboard shortcuts. The
built-in mock MLLP and HTTP receivers and the Test Connection button are also
not ported; `http-mock-receiver` and `hl7-mock-receiver` are this workspace's
mocks. So the two mock presets are omitted from §7.6.

§2.4 **Upstream sync, 24 Dec 2026 (`#489`, `#509`).** Ported: message
validation (§11), and the warning before sending, as `send --validate` (§11.6).
**Not ported, no counterpart:** the Validation Inspector window, the status pill
and highlighting. `#509` tidies Python that is not here.

---

## §3 Project files

§3.1 A project is one JSON file `<sanitised name>.json` in the projects
directory, default `~/.ultra7/projects/`. The format is the Python's
`Project.to_dict()` so that a project file works in both tools:
`name`, `endpoint`, `messages`, `repeat_count`, `delay_ms`.

§3.2 Reading is lenient and writing is complete, as the Python. Missing
`endpoint` fields default to: `kind` `mllp`, empty `host`/`url`/`soap_action`,
no `port`, no headers, `timeout_seconds` 5.0. A missing message `id` is
generated (8 hex characters of a v4 UUID), `enabled` defaults to `true`,
`iteration` to none. Iteration defaults: `mode` `increment`, `step` 1,
`pad_width` 0, empty `values`, `timestamp_format` `%Y%m%d%H%M%S`.

§3.3 `project_filename` replaces every character outside `A-Za-z0-9 _-` with
`_`, trims whitespace, and fails on an empty result. A name therefore cannot
contain a path separator.

§3.4 Saving is atomic: write `<file>.json.tmp`, then rename. Listing returns
names sorted alphabetically. Deleting a missing project is not an error.

---

## §4 Iteration field

§4.1 An iteration spec names a range of a message's content by **character**
offsets (`start` inclusive, `end` exclusive) and a mode. Offsets are
characters, not bytes, as the Python's, so a project file means the same in
both tools.

§4.2 `apply_iteration(content, spec, index)` (`index` 0-based) returns
`Result<String, IterationError>`. **It refuses; it does not send the message as
it was.** The error is `RangeOutOfBounds` when the range is not
`0 <= start < end <= len` (a stale range in a hand-edited project file),
`NotAnInteger`, `ValueOutOfRange` or `NoValues`, below. In a run (§8.2) the
message is a **failed send** with that text, counted in `Summary::failed`, and
**nothing is sent**: a message that is not the one the project describes is not
a test of it. (The Python sent the content unchanged; that was a fallback for
invalid input, `rust-checked-arithmetic` RCA-DECL-6 and RCA-IN-2, and is
replaced.) Otherwise it replaces the range:

- `increment`: parse the original as an integer (surrounding whitespace
  allowed); not an integer is `NotAnInteger`. The value is
  `base + step * index`, **checked in `i128`**: a result that does not fit is
  `ValueOutOfRange`, never saturated. A non-negative value is zero-padded to
  `pad_width`, or to the original's length when `pad_width` is 0; a negative
  value is not padded.
- `list`: `values[index % len]`; an empty list is `NoValues`.
- `timestamp`: the current local time rendered with `timestamp_format`, a
  `strftime` subset (§4.3).

§4.3 The `strftime` subset is `%Y %y %m %d %H %M %S %f %j %%`; any other
`%x` is copied verbatim. `%f` is microseconds, six digits. Local time falls
back to UTC when the offset cannot be determined.

---

§4.4 **NHS number mode** (`mode` `nhs_number`) replaces the range with a
fresh synthetic number: `999` and six random digits, then the Modulus 11 check
digit (weights 10 to 2, `11 - total % 11`; 11 is 0; 10 rejects that body and
draws another). The number is spaced `999 123 4567` when the original text
in the range contains a space. A source that yields no valid body in 1,000
tries is an error, not a loop. The digits come from the operating system's
random source, through v4 UUIDs.

§4.5 **Several fields.** A message has `iterations`, a list of specs, and
`iteration`, always the first by `start` (a file the older tool reads). A file
with only `iteration` is one spec. A send applies every spec, last range first,
so offsets before it do not move. **Deviation:** ranges that overlap are
refused (`the iteration range is outside the message`); the Python applies
them in turn to text the earlier replacement changed.

---

## §5 Format detection and pretty-printing

§5.1 `detect_format`: empty or blank is `hl7`; content starting `{` or `[`
that parses as JSON is `json`; content starting `<` that parses as XML is
`xml`; everything else is `hl7`.

§5.2 `pretty_print` re-indents `json` and `xml` with two spaces and fails
with a message for `hl7`, or for content that does not parse. Blank lines are
dropped from XML output.

§5.3 **Deviation.** JSON object keys come out in sorted order, not source
order, because `serde_json` is built without `preserve_order`
(`spec/serde-json-float-roundtrip-arbitrary-precision/index.md`). Numbers
round-trip exactly. XML comments and processing instructions are kept;
the XML declaration is not re-emitted.

---

## §6 Export

§6.1 Extension by format: `.hl7`, `.xml`, `.json`.

§6.2 `sanitize_filename` replaces characters outside `A-Za-z0-9 _-` with `_`,
trims, and falls back to `message` when empty. `unique_filename` returns
`stem+ext`, or `stem (2)+ext`, `stem (3)+ext` ... when already used.

---

## §7 Senders

§7.1 A send never panics and never returns an `Err` for a transport failure:
every outcome is a `SendResult { ok, latency_ms, response_summary, error }`.

§7.2 **MLLP.** Host and port are required (`Host and port are required`).
Segment separators `\r\n` and `\n` are normalised to `\r` before framing
(`0x0B` body `0x1C` `0x0D`). The reply is read until the end block, EOF or the
timeout. An empty reply is the failure `No ACK received (connection closed)`.
`MSA-1` is read from the first `MSA|` segment; `AA` and `CA` succeed, any
other code fails with `NAK: <code>`, and a reply with no `MSA-1` succeeds.

§7.2a **MLLP delivery mode.** `Endpoint.mllp_mode` is `per_message`
(default; also what an absent or unknown value means), `stream` or
`pipelined`. `stream` holds one TCP connection for a run and waits for each
ACK before the next frame. `pipelined` writes every frame back to back, then
reads every ACK in order. A reply frame ends at the first `0x1C 0x0D`, or at a
`0x1C` followed by anything (a receiver may omit the CR); a `0x1C` that is the
last byte so far waits for more. Leading CR and LF before a frame are dropped,
and bytes after a frame are kept for the next. Both modes apply only to MLLP.
`hl7-server` accepts several frames on one socket until EOF or its idle
timeout.

§7.3 **REST.** A URL is required (`URL is required`) and its scheme MUST be
`http` or `https` (`Unsupported URL scheme: <s>`). The body is POSTed with
`Content-Type` `application/hl7-v2`, `application/xml` or
`application/json` by format, unless the endpoint's headers set one.
Success is a 2xx status (`HTTP <status>: <body>`); another status is
`HTTP <code>` with the body as the summary.

§7.4 **SOAP.** As §7.3, with the body wrapped in a SOAP 1.1 envelope unless
the first 200 characters already contain `Envelope`, `Content-Type`
`text/xml; charset=utf-8`, and `SOAPAction` set from the endpoint when
non-empty. Endpoint headers win over the defaults.

§7.4a **A damaged chunked reply is a malformed reply.** A bad size line, a
chunk that runs past the data, a missing CRLF after a chunk, or no terminating
zero chunk makes the send fail with `Malformed HTTP response`. The Python read
as far as the damage and showed that; it is not read leniently now (RCA-IN-6).
A chunk size is read off the network and never added to.

§7.5 **Deviation: no `https`.** The Python uses `urllib`; this crate speaks
HTTP/1.1 over a plain `std` socket so a developer tool does not pull a TLS
stack and HTTP client into the build graph. An `https://` URL passes §7.3's
scheme check and then fails with `https is not supported by this build; use
an http:// endpoint or a local proxy`. Redirects are not followed.

§7.6 **Configured endpoint and presets.** `is_configured` is true for MLLP
with a non-blank host and a port of 1 or more, and for REST and SOAP with a
URL whose scheme is `http` or `https` in any case, followed by something. The
URL is never lower-cased. The summary line is `MLLP[ (Stream)| (Pipelined)] ·
host:port`, `REST · url`, `SOAP · url`, or `No endpoint configured`. The
presets, listed by `ultra7 presets`, are the five MLLP flows (`:2575`,
`:2577`, `:2578`, `:2579`, `:2583`), `RISP → WRRS` at
`http://127.0.0.1:8085/hl7MessageReceiver` and `WPAS → PROMS` at
`http://127.0.0.1:8084/ingest`, matching `local/docker-compose.yml`.

---

## §8 Sending a project

§8.1 `repeat_count` is clamped to at least 1 and `delay_ms` to at least 0.
A batch send sends every **enabled** message, in order, `repeat_count`
times; with none enabled nothing is sent and the outcome is
`No enabled messages to send`.

§8.2 Message `m` on repeat `r` (0-based) is sent with its iteration applied at
index `r`. The announce line is `Sending <name> [<r+1>/<n>] to <destination>`;
destination is `<host> on port <port>` for MLLP, and the URL's host (with
` on port <p>` only when the URL names one) otherwise.

§8.3 Selected-once sends the named messages once each, ignoring repeat,
delay and the enabled flag, at index 0. Naming none is `No message
selected`; naming one that is not in the project is an error.

§8.4 Cancellation is checked before each send. The delay is slept after every
send when non-zero.

§8.5 **Streamed runs.** For an MLLP endpoint whose mode is not
`per_message`, the loop of §8.1 to §8.4 runs over one connection (§7.2a). It
announces `Opening persistent MLLP stream to <destination>` and `Streaming
<label> on persistent connection to <destination>` per send, and `Closed MLLP
stream to <destination>`. Pipelined prepares every send first, announces
`Pipelining <n> MLLP frame(s) on 1 stream to <destination>`, and ends with
`Closed pipelined MLLP stream to <destination>`; a connect or write failure
there is one failed result labelled with the first send. Delay applies in
`stream` only. Cancellation is checked before each send and each ACK read.

---

## §9 Command line

§9.1 `ultra7 [--dir DIR] <command>`; `DIR` defaults to §3.1's. Commands:
`projects`; `presets`;
`send PROJECT [--repeat N] [--delay-ms N] [--only NAME]... [--validate]`;
`validate FILE [--profile P]`; `validate --project PROJECT [--profile P]` (§11);
`export PROJECT OUT_DIR`; `detect FILE`; `format FILE`.

§9.2 Exit status is 0 on success; 1 when any send failed, a message has a
validation error, or a command failed; 2 on a usage error.

§9.3 Each send prints one line, `<label> OK|ERROR <latency>ms <detail>`,
on stdout (§1.3).

---

## §10 Tests

§10.1 Every Python test is ported by behaviour, in files named for the
Python module (`tests/models.rs`, `iteration.rs`, `detect.rs`,
`export_storage.rs`, `senders.rs`, and `features.rs` for the November 2026 sync), with Rust-only cases added for
`§3.2` (a Python-written file loads), `§4.1` (character offsets), `§5.3`,
`§7.5` and header injection. Ported: `test_models`, `test_iteration`, `test_detect`, `test_pretty_print`,
`test_export`, `test_storage` and `test_senders` (the last against in-process
`std` servers on `127.0.0.1:0`, no external service). Each cites the clause
it protects.

---

## §11 Validating a message

Upstream `#489`. Implemented by `src/validate/`, tested by `tests/validation.rs`.

§11.1 `ultra7 validate FILE` checks one file, and `--project PROJECT` checks every
message of a project, disabled ones too, since they can be sent by name. A file's
format is taken from its first character, not from `detect` (§5.1): JSON that does
not parse is reported as broken JSON, not as HL7 with no `MSH`.

§11.2 **Profiles.** `auto`, `standard` (the release `MSH-12` declares), the flow
schemas `phw`, `paris`, `chemo`, `pims`, `mosaiq` and `wds`, `risp`, `fhir` and
`proms`. A profile that cannot apply to the message is an error: a check that was
not made must not look like one that passed.

§11.2.1 `auto` takes the profile the project's endpoint suggests, by the ports and
paths of the local stack, if it suits the message, and otherwise goes by the
content. A test reads each local server's env file and compares its port and
`HL7_VALIDATION_FLOW` with this table, so CAV PMS (2585, the PHW schemas) and WDS
(2582), which upstream does not have, are in it.

§11.3 An **error** is something the Hub would refuse, or that makes the message
unreadable or wrong about its patient. A **warning** may still be accepted. A
message with only warnings is valid.

§11.4 **What is checked.** By content: HL7 v2; JSON with a `messageContent` string,
which is opened; FHIR as JSON or XML; the WPAS event request; HL7 v2.xml, and a
SOAP envelope with either kind of HL7 in it, which are opened too. Anything else
is only parsed.

§11.4.1 *HL7:* the header fields a receiver needs, segment codes, the segments the
message type needs, dates, and NHS numbers in `PID-3` and `PID-19`. Dates are
checked against the calendar: `20260230` is not one. **Deviation:** a malformed
`MSH-7` is a warning; upstream's error would refuse PHW's own messages, which the
Hub accepts ([`06-validation.md`](06-validation.md) §3.3.2a).

§11.4.2 *Flow profiles* call `ihb-validation` as `hl7-server` does, so the tool
gives the server's answer. That validator stops at its first problem.
**Deviation:** a structure the flow has no schema for is an error, not a warning,
because the server refuses it. *RISP:* the rules of
[`19-rest-servers.md`](19-rest-servers.md) §5.3 and the schemas of §6.4. The rules
are written out here, since `hl7-rest-server` would bring a web server and a
message bus with it, and a test compares the two over 126 headers.

§11.4.3 *FHIR R4 and R4B:* resource types, Bundle type and entries, `MessageHeader`
first in a message Bundle, `urn:uuid:` references that resolve, the few required
fields of the resources the Hub sends, dates and NHS numbers. JSON and XML are
read into one form and share the rules. This is **not** conformance to a FHIR
profile, and a Bundle that passes can still be refused.

§11.4.4 *WPAS:* the event code, a patient identifier and name, dates, and the NHS
number. The event codes are the ones `xml-fhir-proms-transformer` knows, and a
test compares them.

§11.5 **A finding quotes nothing from the message.** It gives the line, the field
and what is wrong. **Deviation:** upstream shows the NHS number, date or name. A
report is what gets pasted into a ticket, and §1.2 cannot be enforced.

§11.6 `send --validate` checks the messages it is about to send, as stored (before
§4's iteration), against the endpoint. If one has an error it prints the reports
and sends **nothing**, with exit status 1. Off by default, as upstream, because
sending a malformed message is a legitimate test.
