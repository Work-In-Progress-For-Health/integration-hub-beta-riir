# PromsLens — what the PROMs transformer did

A developer tool for the PROMs flow. It turns a FHIR Bundle back into the WPAS
XML it came from, compares a Bundle with a message, and shows which XML field
feeds which FHIR field. Implemented by `crates/promslens`.

Reference implementation: `Integration-Hub-Beta/dev_tools/promslens/`, upstream
`#511`, a Tk desktop app.

---

## §1 Scope

§1.1 A **developer tool**: no image, no pipeline, not in Compose.
`cargo xtask verify-pipelines` MUST NOT require one for it.

§1.2 **Ported:** reversing, comparing, transforming, the round trip and the drift
test. **Not ported, no counterpart in a terminal:** the window, its themes and
settings, the lines drawn between the panes, the help pages and the `.exe`.

§1.3 **Patient data.** A Bundle from a dead-letter queue is real patient data, and
this tool is what a person opens it with. So it writes no file, has no telemetry
and no `tracing` subscriber, and its errors and notes quote nothing. `reverse` and
`transform` print a message, which is their purpose. The other commands print
paths and field names only, unless given `--values`: a report is what gets pasted
into a ticket.

---

## §2 Reading a Bundle

§2.1 A Bundle is accepted as JSON, as a JSON string holding it, or as the escaped
text a log viewer gives. JSON that is not a Bundle is an error, as is text that is
not JSON; the error gives the line and column.

§2.2 **Paths do not depend on position.** An entry is named by its type
(`Patient.birthDate`), and an item of a list by the entry it refers to, or by the
end of its `system` and its `use`: `Patient.telecom[phone/home].value`. So one missing entry or
identifier is one difference, and does not shift the rest. The referring GP is
`Practitioner(referrer)`; a second item of one name has `#2`. The order of the
entries is compared once, as `Bundle.entry`; the order of named items is not.

§2.3 A UUID that names an entry is replaced by that entry's name, because the
transformer makes new ones each time. One that names none is shown as such, so a
broken reference is still a difference.

---

## §3 Reversing

§3.1 Each FHIR value goes back to the WPAS field that
[`16-proms-transformer.md`](16-proms-transformer.md) §6 takes it from. Two
different values for one field cannot come from one message; the first is kept and
a note says so.

§3.2 The output is a `PromsEventRequest` with the fields in sections.

§3.3 **What the Bundle does not say is noted, not guessed.**

| Field | Rule |
| --- | --- |
| `eventCode` | WPAS's own code where the header has it. Otherwise the one event whose clinical resource the transformer would write this way. If none, left out. **Deviation:** upstream writes the FHIR code in capitals (`APPOINTMENT`), which is not a WPAS event |
| `system_id` | The end of the default source endpoint. A deployment may replace that address ([`16`](16-proms-transformer.md) §5.2), so then the board's name, then an identifier system only it uses. Upstream takes the end of any address |
| `hbCode` | The ODS code; WPAS often sends a placeholder |
| first and middle name, building and street | Joined by the transformer, so split at the first space or comma |
| `gender` | `M`, `F`, `O` or `U`; WPAS may have sent a digit |
| `DOD` | `UNKNOWN` when the Bundle says only that the patient has died |
| `CONFIRM_APPT` | Not from an IG Bundle, whose `accepted` is fixed |

§3.4 **The pathway of later events.** Every event after the referral names it in
`basedOn` ([`16`](16-proms-transformer.md) §6.4.1), and that is `<pathway>`.
Upstream's tool does not read it. *Evidence, 2026-12-24:* over the 16 Bundles of
the transformer's own messages, upstream's `reverse_mapper.py` at `9411113` and
this one give the same fields, but for `<pathway>` in `SURGERY`, `INPATIENT`,
`TOCOMEIN`, `DISCHARGE` and `CANCELLED`, which upstream loses.

---

## §4 Which field feeds which

§4.1 The tool runs `xml-fhir-proms-transformer` itself.

§4.2 **Found by experiment.** The message is transformed once whole and once
without each field, and the paths that change are that field's. A field the
message cannot do without is given another value instead. The event code has no
such value, and *decides* the Bundle. A field that changes nothing is **not
used** in this message. **Deviation:** upstream keeps a table of the
transformer's field names and aliases, and a test for when it goes out of date.
Here there is no table, and an alias that lost to another one is seen to be
unused.

§4.3 `fields` prints this for an XML message, or for a Bundle by way of §3, and
then the paths no single field changes: fixed values, and references.

---

## §5 Comparing

§5.1 The XML is transformed and the two Bundles are compared path by path.

§5.2 The source and destination addresses are settings of a deployment, so they
are taken from the Bundle and are not differences. A source address of the default
form ends with the board and is still compared.

§5.3 Each difference names the XML field behind it. Of several, those that change
the least: the board changes nearly everything. When the XML has no such field,
the name comes from the reversed Bundle.

§5.4 `verify` compares a Bundle with its own reversal. No difference means §3 lost
nothing the transformer uses.

---

## §6 Commands

§6.1 `reverse BUNDLE`; `transform XML`; `fields FILE [--values]`;
`compare BUNDLE XML [--values]`; `verify BUNDLE [--values]`. A file of `-` is
standard input, so a message need not be saved to be looked at:
`pbpaste | promslens reverse -`. Notes go to standard error.

§6.2 Exit status is 0 when there is no difference, 1 for a difference or an error,
and 2 for a wrong command line.

---

## §7 Tests

§7.1 `tests/drift.rs` takes every message the transformer is tested with there and
back, and fails when the transformer changes and §3 does not follow.

§7.2 `tests/reversing.rs` has a test for each rule of §2 to §5, and
`tests/binary.rs` runs the command, and checks that no value is shown without
`--values`.
