# 06 — Validation and conversion

HL7 message validation, the per-flow schemas, and conversion between ER7 and
v2.xml. Implemented by `crates/ihb-validation`.

Reference implementation:
`Integration-Hub-Beta/shared_libs/hl7_validation/`.

This is the crate where the rewrite's central technical decision lives:
Python validated the v2.xml rendering of a message against an XSD with
`xmlschema`. Rust has no comparable XML Schema validator, so the XSDs are
compiled **offline** into `hl7-2` JSON dictionaries and validation becomes
`hl7-2`'s own schema-shape validation. §3 specifies that pipeline and §7
specifies the evidence required that it is equivalent.

---

## §1 What the crate provides

| Operation | Python counterpart |
| --- | --- |
| Parse ER7 into a navigable message | `parse_er7_message` |
| Convert ER7 → v2.xml, schema-unaware | `convert_er7_to_xml` |
| Convert ER7 → v2.xml against a flow schema | `convert_er7_to_xml_with_flow_schema` |
| Convert v2.xml → ER7 | `xml_to_er7` |
| Validate ER7 against a flow schema | `validate_er7_with_flow_schema` |
| Validate and convert, returning both | `validate_and_convert_er7_with_flow_schema` |
| Validate v2.xml against a flow schema | `validate_xml` |
| Validate against a standard HL7 release | `validate_er7_with_standard` |

§1.1 Each operation MUST also have a variant that takes an already-parsed
message, so a caller that has parsed once does not parse again. The Python
added these for the same reason and the ingress path depends on them.

---

## §2 Structure resolution

How the message's structure identifier is determined
(`validate.py :: _resolve_structure_info`).

§2.1 If `MSH-9.3` (message structure) is present and non-blank, it **is**
the structure identifier and no override is used.

§2.2 Otherwise, if `MSH-9.2` (trigger event) is present:

- with `MSH-9.1` (message code) present, the structure identifier is the
  trigger mapping's value for `(code, trigger)`, defaulting to
  `"{code}_{trigger}"`;
- with `MSH-9.1` absent, the structure identifier is the trigger alone.

In both cases the resolved identifier is recorded as an **override**, and
the XML conversion uses it as the root element name.

§2.3 If neither is present, the operation fails with
`"Unable to determine structure or trigger from ER7 message"`.

§2.4 The default trigger mapping is normative
(`validate.py :: _DEFAULT_TRIGGER_MAPPING`):

| Code | Trigger | Structure |
| --- | --- | --- |
| `ADT` | `A28` | `ADT_A05` |
| `ADT` | `A31` | `ADT_A05` |
| `ADT` | `A40` | `ADT_A39` |

§2.5 A caller MAY supply its own mapping, which replaces the default
entirely rather than extending it.

---

## §3 Flow schemas

### §3.1 The schema groups

`hl7_validation/resources/<group>/`. Each group is one flow's dialect,
carrying a `<release>_types.xsd`, `<release>_fields.xsd`,
`<release>_segments.xsd`, and one XSD per message structure.

| Group | HL7 release | Structures |
| --- | --- | --- |
| `phw` | 2.5 | `ADT_A05`, `ADT_A39` |
| `paris` | 2.5.1 | `ADT_A05`, `ADT_A39` |
| `chemo` | 2.4 | `ADT_A05`, `ADT_A39` |
| `pims` | 2.3.1 | `ADT_A01`, `ADT_A39`, `ADT_A40` |
| `mosaiq` | 2.5 | `ADT_A05`, `ADT_A39` |
| `wds` | 2.5 | `ADT_A05`, `ADT_A39` |

§3.1.1 There is no `mpi` group. `HL7_VALIDATION_FLOW=mpi` selects custom
field validation and routing properties only, and suppresses flow-schema
validation ([`01-architecture.md`](01-architecture.md) §2.2.1).

§3.1.2 Resolving a structure that the group has no schema for is an error
naming the group, the structure, and the available structures — matching the
Python's message so an operator's search still finds the answer:

```
No XSD mapping for flow 'phw' and trigger/structure 'ADT_A03'. Available: ADT_A05, ADT_A39
```

### §3.2 The dictionary pipeline

§3.2.1 The XSD files in
`Integration-Hub-Beta/shared_libs/hl7_validation/hl7_validation/resources/`
are copied into `crates/ihb-validation/schemas/<group>/` **unmodified**, and
are the input of record.

§3.2.2 `cargo xtask build-dictionaries` runs
`hl7-2-from-xsd-into-json-dictionary` over each group and writes
`crates/ihb-validation/dictionaries/<group>.json`.

§3.2.3 The generated dictionaries are **committed**, so a build needs no XSD
toolchain and a container image needs no generation step.

§3.2.4 `cargo xtask verify-dictionaries` regenerates into a temporary
directory and fails if the result differs from what is committed. This runs
in CI, so an XSD change that is not regenerated fails the build.

§3.2.5 Dictionaries are embedded in the binary with `include_str!` and
parsed once per group per dictionary type. Validation (`hl7-2`) and rendering
(`hl7-core`, since the 2026-12-29 renderer upgrade) use different Rust types
for the same committed JSON. Both caches share each parsed dictionary by
`Arc` for the process lifetime. Tests check the names and structure sets
agree for all six groups. Nothing reads a schema from disk at run time.

### §3.3 Validation

§3.3.1 A message is validated by parsing it with the group's dictionary in
**schema-shape** mode, so the dictionary decides required fields,
repeatability, and declared components, and then running `hl7-2`'s
validation.

§3.3.2 A diagnostic of severity `Error` makes the message invalid. Severity
`Warning` MUST NOT.

§3.3.2a **`ValueFormat` diagnostics MUST be excluded.** `hl7-2` checks that
a value matches its data type's format — that a `DTM` field parses as a
timestamp, that an `NM` field is numeric. The flow XSDs do not: every
primitive in them is declared `<xsd:restriction base="xsd:string"/>`, so
`xmlschema` never checked a value's shape and the Python's verdict never
depended on one. Including these diagnostics would reject messages the
Python accepts, in production, today. See §7.6 for the measurement.

§3.3.2b Every other `Kind` — `Header`, `StructureUnknown`,
`SegmentMissing`, `FieldUnknown`, `ComponentUnknown` — is honoured at
severity `Error`.

§3.3.2c **`SegmentUnknown` and `StructureMismatch` count as errors even
though `hl7-2` reports them as warnings.** Its reasoning is right for a
bundled release: an unrecognised segment is usually a local extension, not a
malformed message. It is wrong for a flow dictionary, which was compiled
from an XSD that **enumerates exactly what that sender may send** — so a
segment the XSD does not list is a schema violation, not an extension.

Measured: appending `ZZZ|1|nonsense` to any sample message produces
`StructureMismatch` at warning severity, detailed as "the message also
carries local Z-segments, which no structure describes". The Python rejects
that message. Accepting it would mean forwarding to MPI something production
currently bounces.

§3.3.3 The error text MUST carry the structural path of the offending node
and the reason, and **MUST NOT carry any field value**. Python has an entire
function for this (`validate.py :: _format_schema_validation_error`) because
`xmlschema`'s own error string embeds the whole instance document, PII and
all. `ValidationError` has a `path: String` and a `reason: String` and no
field meant to hold a value, and §8.2a governs the names that go into them.

§3.3.4 Rendered form, matching the Python's shape:

```
{reason} (path: {path})
```

§3.3.5 **An incoming v2.xml document selects one flow schema.** The root's
local name selects it. Resolve the converted message's `MSH-9` under §2
and require that same structure before applying the flow dictionary.
Report a disagreement as `the message structure does not match the XML root
(path: MSH-9)`. Never quote either input in that diagnostic.

On 2026-12-29 both SOAP endpoints accepted the LIMS `ADT_A05` sample
with only its root renamed to `ADT_A39`. The PHW group has both schemas.
The endpoints checked that the declared schema existed, then used the
other one to validate the message. Python at `ac16e83` validated the
sample against the declared schema and rejected the renamed document.
The dictionary route checks agreement explicitly because conversion to ER7
discards the root name. An omitted `MSH-9.3` still permits the mappings in §2.4.

---

## §4 Conversion, ER7 → v2.xml

Delegated to `hl7-2-from-er7-into-xml`. The following are additional
requirements this workspace places on the result.

§4.1 The namespace is `urn:hl7-org:v2xml`. The root element is the structure
identifier from §2.

§4.2 A field's components are emitted as typed child elements named for the
field's HL7 data type (`CX.1`, `XPN.1`, `FN.1`, …), resolving through base
types where a type inherits.

§4.3 Repetitions separated by `~` are emitted as repeated field elements —
but **only where the schema allows repetition** (`maxOccurs` greater than 1
or unbounded). Where it does not, the raw value including the `~` is emitted
as a single element.

§4.4 `MSH.2` never repeats, whatever the schema says: it holds the encoding
characters, of which `~` is one.

§4.5 A field that is required by the schema and absent from the message MUST
be emitted as an empty element, repeated to its minimum occurrence, so the
document satisfies the schema's sequence.

§4.6 **Required-segment insertion.** Two segments are synthesised when the
structure requires them and the message omits them
(`convert.py :: insert_missing_required_segments`):

- **`EVN`** is inserted after `MSH`/`SFT`, with `EVN-2` set to the value of
  `MSH-7`.
- **`PV1`** is inserted at its position in the structure's sequence, with
  `PV1-2` set to the literal `U`.

§4.6.1 Insertion happens at the point the first segment that sorts *after*
the missing one is emitted, so ordering is preserved.

§4.6.4 **What this means, stated plainly.** A message that arrives without
an event segment is **accepted**, with its event time invented from the
message header. That is an editorial act on clinical data, performed
silently, on every flow whose structure requires `EVN`. It is what
production does today, so the Rust does the same rather than start rejecting
a class of message mid-cutover — but whether it *should* is a question for
the Hub team, and it is recorded here so it is asked rather than inherited.

§4.6.5 **The repair does not work for every structure, and that is
reproduced.** The Python appends the synthesised segment to the document
root while walking the message, and by the time it reaches the first segment
that is not `MSH`/`SFT`/`EVN` it has already appended that segment's
enclosing group. So where the structure puts the segment after `EVN` inside
a **group**, the synthesised `EVN` lands after the group and the message is
rejected anyway:

```
Unexpected child with tag ADT_A39.PIDPD1MRGPV1 at position 2.
Tag EVN expected.
```

| Flow, structure | What follows `EVN` | Repair works? |
| --- | --- | --- |
| `phw` `ADT_A05` | `PID`, a top-level segment | yes |
| `chemo` `ADT_A05` | `PID`, a top-level segment | yes |
| `pims` `ADT_A39` | the `PIDPD1MRGPV1` group | **no** |
| `phw` `ADT_A39` | the `PATIENT` group | **no** |

For validation the Rust supplies the segment only when the structure's
next item is a top-level segment. For the audit XML of a rejected grouped
message, it reproduces the Python's placement after the first patient
group. The misplaced event is never fed back into the dictionary check.
Moving the event before the group would start **accepting** PIMS messages that
production rejects today and forwarding them to MPI with a fabricated event
time — a change to clinical data flow, in the riskier direction, made as a
side effect of a rewrite. It belongs with §4.6.4 as one question for the Hub
team.

§4.7 Segments are grouped into the structure's groups where the structure
defines them, and emitted flat where it does not. A grammar mismatch in a
rejected `ADT_A39` or `ADT_A40` must not flatten the patient group. A `PID`
opens a group, the next `PID` opens another and a segment outside the
group's declared members ends it. This follows the Python's
`_update_group_context` and the PIMS captures with a missing `EVN` or a
trailing unknown segment (§7.3).

§4.7.1 Preserve the explicit null `""` at its original level. A blank
position is absent and a pair of quote characters sent as data stays
escaped (`\X2222\` with the default delimiters). See §8.4.2.

§4.8 Conversion without a schema (`convert_er7_to_xml`) still resolves the
structure per §2 and still names components by type, but performs no
required-field padding, no repetition gating, and no segment insertion.

---

## §5 Conversion, v2.xml → ER7

Delegated to `hl7-2-from-xml-into-er7`. Additional requirements:

§5.1 Group elements are flattened; grouped and flat input MUST produce the
same ER7.

§5.2 A field element's text is its value; an element with children joins
their texts with `^`, recursively.

§5.2.1 An explicit null applies at the level of the element that carries
it (§4.7.1). With the usual delimiters, `""` clears the field, `""^`
clears its first component and `""&` clears the first subcomponent of that
component. Preserve the distinguishing separator even when §5.8.2 removes
all the other children. On 2026-12-29 the test
`a_deletion_stays_at_the_level_named_in_xml` showed that 0.7.2 widened a
deletion of `XPN.1` to all of `PID.5`. Version 0.11.1 preserves the scope.

§5.3 Repeated field elements join with `~`.

§5.4 Positions come from the number after the element name's last `.`. An
element that names no position is refused (§5.10). The Python skipped it, so
what it carried was lost and the message was acknowledged.

§5.5 `MSH` is written from field 2 onwards, since `MSH-1` is the separator
itself; every other segment is written from field 1.

§5.6 A segment with no numbered field elements renders as `"{TAG}|"`
with the usual field separator. Use the separator from the header. Keep
the segment in order even when §5.8 removes every field in it. On
2026-12-29 the SOAP endpoint accepted a second empty `MSH` because padding
removal discarded the segment before §5.10.6 could check it. The tests
`an_empty_second_header_is_refused_before_storage_or_delivery` and
`xml_keeps_empty_segments_but_refuses_a_second_header` cover both HTTP
responses and the outgoing queues.

§5.7 Segments join with `\r`, with no trailing terminator.

### §5.8 Two normalisations before conversion

Of the two original LIMS workarounds, only empty-element removal remains
in `ihb-validation::convert::xml_to_er7`. It preserves leaf text.

§5.8.1 ~~**Namespace prefixes are stripped.**~~ **Fixed upstream in
`hl7-2-from-xml-into-er7` 0.6. The workaround is removed.**

0.5 read an element's name verbatim, so a document whose elements were
prefixed — `<ns0:MSH>` — yielded `MissingMsh` and was rejected outright.
`local/sample_messages/lims-to-mpi.sample.xml` uses `ns0:`, so **every LIMS
message would have been rejected**; this module rewrote every tag to cope.
As measured against 0.5:

| Input | 0.5 | 0.6 |
| --- | --- | --- |
| `xmlns="urn:hl7-org:v2xml"` (default namespace) | reads | reads |
| `<ns0:MSH>` | **`MissingMsh`** | reads |
| `<hl7:MSH>` | **`MissingMsh`** | reads |
| no namespace | reads | reads |

0.6 matches on local name, which is what §5.8.1 asked for. `strip_namespace_prefixes`
and its tag rewriter are deleted.

§5.8.1a A prefixed document converting correctly is now a **requirement**,
not an observation, and `convert::tests::a_namespace_prefixed_document_needs_no_help`
tests it directly. The dependency is on a repository under active
development, pinned to an exact published version, so an upstream
regression arrives only on a deliberate version bump — but it would take
the whole LIMS flow down silently if it did. Deleting the workaround without leaving a test behind would have
traded a known problem for an unmonitored one.

§5.8.2 **Drop empty fields and their empty parts.** Earlier converters rendered an empty
element as HL7's explicit null, `""`. These were the results that required
the workaround:

| Input | Renders as | Correct? |
| --- | --- | --- |
| `<HD.2/>` | `""` | **no** — "nothing here" became "delete this" |
| `<HD.2></HD.2>` | `""` | **no** |
| `<HD.2>""</HD.2>` | `""` | yes |
| element absent | *(nothing)* | yes |

A schema-shaped document writes every declared position, so nearly all of
them are empty. Version 0.7.2 distinguishes empty text from an explicit
null. Removing padding still matters because empty repetitions and trailing
positions must be absent from the ER7 of §5.9.

§5.8.3 Dropping empty elements is **safe**, and this is the load-bearing
detail: the converter takes each component's position from its **element
name**, not from its order among its siblings. `HD.3` lands in component 3
whether or not `HD.2` is present. §5.9 is the same fact seen from the other
side.

§5.8.4 The drop runs to a fixed point within each field. A container whose
children were all empty becomes empty only *because* they were removed,
and nesting in these documents goes three deep. Stop at the segment (§5.6).

The complete document must pass §5.10.5 before padding is removed. On
2026-12-29 `padding_cannot_hide_a_second_root_or_malformed_markup` showed
that removing tags first silently discarded a second empty root. A single
walk over the parsed children, descendants first, reaches the fixed point.
Mixed text and an `escape` element carrying its value in an attribute must
reach §5.10's checks.

### §5.9 Finding — the Python's conversion moves components

**Status: a defect in the Python, fixed at source on 2026-11-17. Ask the Hub team
whether the fix is deployed.**

The Python's `xml_to_er7` builds a component list by joining an element's
**non-empty** children with `^` (`convert.py ::
_extract_text_from_element`). Position therefore comes from order among the
surviving children, so dropping an empty one shifts everything after it.

Measured on `local/sample_messages/lims-to-mpi.sample.xml`, whose source ER7
is known exactly because `_gen_sample.py` generated it:

```
source        PID|1||B0000010612^^^328^PI||…|||Welsh Parliament^Cardiff Bay^CARDIFF^^CF99 1SN
              PD1|||^^UNK|UNK

Python        PID|1||B0000010612^328^PI||…|||Welsh Parliament^Cardiff Bay^CARDIFF^CF99 1SN
              PD1|||UNK|UNK

Rust          PID|1||B0000010612^^^328^PI||…|||Welsh Parliament^Cardiff Bay^CARDIFF^^CF99 1SN
              PD1|||^^UNK|UNK        ← byte-identical to the source
```

What that means in clinical terms:

| Value | Belongs in | Python puts it in |
| --- | --- | --- |
| `328`, the assigning authority | `PID-3.4.1` | `PID-3.2` |
| `PI`, the identifier type | `PID-3.5` | `PID-3.3` |
| `CF99 1SN`, the postcode | `PID-11.5` | `PID-11.4` (the county) |
| `UNK`, the practice | `PD1-3.3` | `PD1-3.1` |

So MPI receives, for every LIMS message, a patient identifier whose
assigning authority is in the wrong component and an address whose postcode
is in the county field.

**This is not a rewrite decision.** It is a live data-quality question about
the LIMS → MPI flow as it runs today, and it goes to the Hub team with the
evidence above. The Rust does the right thing; the tests in
`crates/ihb-validation/tests/soap_payload.rs` pin every row of that table so
it cannot regress.

**Upstream has since fixed this**, on 2026-11-17 (`#459`, commit `741875f`): its
`_component_position` reads the number from the element's name. **Measured on
2026-12-23**, against the Python at `3d2aaeb`: for the sample above and the eleven
valid documents of the corpus, the ER7 the two produce is **identical, byte for
byte**. The Python's output is committed as
`crates/ihb-validation/tests/corpus/python-er7.json` and compared by
`every_document_becomes_the_er7_the_python_makes_of_it`.

§5.9.1 §7.3's "canonically equal to the Python's output" therefore applies to the
XML → ER7 direction too, and more strictly: equal text. Until `#459` it did not,
because reproducing the Python would have meant knowingly sending MPI a misfiled
identifier. The deviation recorded in
[`plan.md` §9](../plan.md#9-deliberate-deviations-from-the-python) remains only
for as long as a deployed Python predates that fix.

§5.9.2 The 30 verdicts were run again the same day and are unchanged. One value
in the Python's XML is not: `CX.2` of the PIMS sample is `6` where the message and
the committed capture have `06`. `hl7apy` renders a 2.3.1 `CX.2` as a number, and
the patch that stops it is not installed
([`docs/upstream/hl7apy-fidelity-not-installed.md`](../docs/upstream/hl7apy-fidelity-not-installed.md)).
The capture is **not** replaced: `06` is what the sender wrote and what this port
stores. Why the August capture has it was not established; a run with the patch
installed would give it.

### §5.10 A document is converted exactly or refused

The converter never fails on an element it cannot place. Measured on 0.7.2
before this section existed: `<CX.4x>328</CX.4x>` moved the assigning authority
to component 2; `<PID.3b>` put a patient identifier in PID-4;
`<NHSNumber>` was taken as the next field; the second of two `<CX.1>` was
dropped; text beside child elements was dropped. Each was then validated,
forwarded and acknowledged. `index.md` requires invalid input to be an error
and never repaired, so `ihb-validation::xml_shape` checks the document, after
the empty elements of §5.8.2 are gone, and refuses it as
`ValidationError::Xml` unless every rule below holds.

§5.10.1 A child of the root or of a group is a group (its name has a `.`) or a
segment (its name is shaped like a segment code, §8.2a).

§5.10.2 A child of a segment is named `{segment}.{n}`. A child of a field or of
a component is named `{parent element}.{n}` or `{data type}.{n}`, and all the
data-type names among one element's children are the same. `n` is decimal, 1 to
10,000, with no sign and no leading zero.

§5.10.3 A field MAY repeat (§5.3). A component or subcomponent position MUST NOT.

§5.10.4 Text other than white space appears only in an element with no element
children, and only at or below a field. Below a subcomponent there is at most
its first part, whose text is then the subcomponent's: v2.xml nests deeper than
ER7 can (`XAD.12`, `DR.1`, `TS.1`, in every LIMS address), and the converter
dropped the date there. Any other part there is refused.

§5.10.5 Nothing but comments and processing instructions follows the root.

§5.10.6 The header is the first segment and the only one. Its first field is one
character and its second at most five, none of them a letter, a digit, white
space or the field separator. The converter writes both out unescaped, so
anything else there would become fields or segments nobody checked.

§5.10.7 Preserve complete ER7 escape sequences in XML text as written.
Refuse any sequence containing a delimiter or a line ending, including
the command character. For example, `\Za|b\` would add a field, as would
`\.br\` where the field separator is a dot. Encode literal delimiters and
an unmatched escape character as data using the message's own separators.

On 2026-12-29 both 0.11.0 and 0.11.1 read `a\F\b` as literal backslashes,
producing `a\E\F\E\b`. SOAP senders may already have encoded those values.
The Hub therefore applies this rule to each affected value at its original
position and repetition before rendering the reconstructed message.

§5.10.8 The positions a document asks for, counting every one up to the highest
named, total at most 500,000. The converter fills the gaps, so a small document
could otherwise ask for gigabytes.

§5.10.9 What is **not** refused: a field number past the last one the flow
defines (`PID.99`), which is converted to that position and is a warning in
§3.3.2 as it is for ER7; and white space around a value, which is kept.

Tests: `crates/ihb-validation/src/xml_shape.rs`; every sample message and every
conforming corpus case is converted to XML and back in
`crates/ihb-validation/tests/xml_shape.rs`.

---

## §6 Standard-release validation

`standard_validate.py`.

§6.1 The supported releases are exactly `2.4`, `2.5`, `2.5.1`, `2.6`. Any
other value fails with

```
Unsupported HL7 version '{version}'. Supported versions: 2.4, 2.5, 2.5.1, 2.6
```

§6.2 When validating an already-parsed message, a mismatch between the
message's own version and the requested version fails with

```
Message version {actual} does not match requested version {requested}
```

§6.2a **Reading a header and enforcing the release are separate steps.**
On 2026-12-29 the upgrade from `hl7-2` 0.3.3 to 0.7.3 exposed a change
in the library's parser. It now refuses absent or unreadable `MSH-12.1`
before the Hub can apply [the configured check](07-hl7-server.md#31-version)
or build the parsed NACK of §4.3.1 there. The Hub retains the old
dictionary selection in these two cases. Use the flow dictionary when
specified and otherwise use the 2.5 dictionary to navigate the fields.
Preserve all header fields and delimiters, including an absent or
unrecognised version. The selected dictionary never supplies a value
for the comparison or the forwarded message. A missing MSH or unusable
delimiters still fail parsing.

§6.3 A validation failure renders as

```
Standard HL7 v{version} validation failed: {reason}
```

§6.4 A parse failure renders as `Unable to parse ER7 message: {reason}`. The
prefix is the literal `Unable to parse ER7 message` and is matched by tests
in the Python; it is preserved.

---

## §7 Equivalence evidence

This section is what makes §3's substitution acceptable, and it is a
blocking requirement on Phase 2.

§7.1 A **differential corpus** is assembled from every message fixture in
the Python test suite: `hl7_validation/tests/test_{phw,paris,chemo,pims,
mosaiq,wds}.py`, `hl7_chemo_transformer/tests/chemo_messages.py`,
`hl7_pims_transformer/tests/pims_messages.py`, and
`Integration-Hub-Beta/local/sample_messages/`.

§7.2 For every message in the corpus, the Rust MUST produce the **same
verdict** (valid / invalid) as the Python, for its flow. A disagreement is a
blocking defect and MUST be triaged before any service depends on this
crate.

§7.3 For every message in the corpus that the Python converts to v2.xml, the
Rust MUST produce **XML-canonically equal** output: same elements, same
order, same text. Attribute-level and whitespace differences are not
material; element order is.

§7.4 The corpus round-trips: ER7 → v2.xml → ER7 MUST return the original
message, modulo the required-segment insertion of §4.6 and the trailing
empty fields the Python also drops. The Python has this test
(`test_convert_no_data_loss.py`) and it is ported.

§7.5 The corpus fixtures are committed under
`crates/ihb-validation/tests/corpus/` with the Python's output alongside as
the golden file, so the comparison does not require a Python runtime in CI.

### §7.5a Differential result — Phase 2

**30 of 30 cases agree.**

Six sample messages from `Integration-Hub-Beta/local/sample_messages/`, each
in five variants — as sent, and with `MSH`, `EVN` or `PID` removed, and with
an unknown `Z`-segment appended. Verdicts and XML captured from the Python
once, committed as `crates/ihb-validation/tests/corpus/python-verdicts.json`,
and compared by `crates/ihb-validation/tests/differential.rs`.

Reaching agreement took three adjustments, each triaged rather than papered
over:

| Disagreement | Cases | Resolution |
| --- | --- | --- |
| Rust rejected messages with no `EVN`; Python accepted them | 5 | §4.6's required-segment repair was specified but unimplemented. Implemented. |
| Rust accepted a `pims` message with no `EVN`; Python rejected it | 1 | §4.6.5 — the Python's repair misplaces the segment for grouped structures. Reproduced deliberately. |
| Rust accepted messages carrying a `Z`-segment; Python rejected them | 6 | §3.3.2c — `StructureMismatch` counts as an error against a flow schema. |

The corpus also asserts, for every case: the same resolved structure (§2),
v2.xml in the right namespace with the right root (§4.1), and that **no
rendered error contains any value taken from the message's own `PID` or
`PD1` segments** ([`index.md`](index.md) §0.8.4).

### §7.6 Phase 0 probe result

Recorded here because §3.3.2a's exclusion rests on it.

**Method.** The six schema groups were converted with
`hl7-2-from-xsd-into-json-dictionary`. Twelve cases — each of the six
messages in `Integration-Hub-Beta/local/sample_messages/` as-is, and each
with its `PID` segment removed — were put through
`validate_er7_with_flow_schema` in the Python and through `hl7-2` in
schema-shape mode in Rust.

**Result.** 12 of 12 verdicts agree. Every as-is message is valid in both;
every `PID`-less message is invalid in both, the Rust reporting
`SegmentMissing` and the Python reporting the same absence as an incomplete
`ADT_A05` content model.

**The one adjustment.** Before the §3.3.2a exclusion, Rust additionally
rejected the PHW sample on two `ValueFormat` diagnostics:

```
MSH[1]-7[1].1: "2025-05-05 23:23:32" is not a valid DTM value
PD1[1]-3[1].3: "W00000" is not a valid NM value
```

Both are real observations about the data and both are outside what the
XSDs express. The first is the very value the PHW transformer exists to
normalise ([`09-transformers.md`](09-transformers.md) §3.4) — rejecting it
at ingress would break the PHW flow entirely. Excluding `ValueFormat` is
therefore not a concession; it is the correct reading of what the Python
validated.

**Also confirmed.** The generated dictionaries are byte-identical, in their
`types`, `segments` and `structures`, to the `dictionary.json` files already
committed in the Python's `resources/` directories. The two toolchains
agree.

This probe covered structural verdicts only. The later XML comparison
is recorded in §8.4.3. The round-trip checks are in
`crates/ihb-validation/tests/xml_shape.rs`.

---

## §8 Errors

§8.1 One error type, `ValidationError`, with variants:

| Variant | When |
| --- | --- |
| `Parse` | The ER7 could not be parsed |
| `Structure` | §2.3 — no structure and no trigger |
| `NoSchema` | §3.1.2 — the group has no schema for this structure |
| `Schema` | §3.3 — a schema diagnostic, carrying `path` and `reason` |
| `UnsupportedVersion` | §6.1 |
| `VersionMismatch` | §6.2 |
| `Xml` | The v2.xml could not be read |

§8.2 No variant may hold a message payload or a field value. There MUST be a
test that pushes a payload containing a known marker through every failure
path and asserts the marker never appears in the rendered error.

§8.2a **A name from the message is quoted only when it has the shape of the
code it should be.** A segment tag, a message structure and an HL7 version are
not patient data, but each is text the sender wrote, and the text is only a
code when the message is well-formed. A line of a wrapped address has a
"segment tag" too: until 2026-12 a message whose fifth line was a name and an
NHS number was refused with that line in the error, which goes into the NACK,
the HTTP body, the event and the log. So an error names:

| What | Only if shaped like |
| --- | --- |
| a segment tag | an upper-case letter, then two upper-case letters or digits |
| a structure or trigger | `XXX`, or `XXX_YY` or `XXX_YYY`, upper-case letters and digits |
| a version | one to four groups of one or two digits, joined by dots |

Anything else is rendered as `unrecognised`. An error about XML that is not
well-formed carries the kind of fault and a byte offset, never a tag name.
Implemented by `ihb-validation::codes`. Test:
`an_error_never_quotes_text_that_is_not_a_code`
(`crates/ihb-validation/tests/errors.rs`).

§8.3 A `ValidationResult` type carries the outcome and the generated XML
together, so a caller that needs both does not convert twice
(`validation_result.py :: ValidationResult`):

| Field | Notes |
| --- | --- |
| `xml_string` | The v2.xml rendering, present even when invalid |
| `structure_id` | §2 |
| `message_type` | `MSH-9.1` |
| `trigger_event` | `MSH-9.2` |
| `message_control_id` | `MSH-10` |
| `is_valid` | |
| `error_message` | Present when invalid |

### §8.4 The stored XML differs from the Python's, and how

Measured by `hl7-server/tests/golden.rs`, which runs each flow's sample
message through the whole server and compares the resulting `XmlPayload`
against the XML the Python produced for the same message (§7's corpus).

§8.4.0 **Serialisation differs and always will.** Neither form is more
correct and none of it changes meaning:

| | Python (`xmlschema`) | Rust (`hl7-2-from-er7-into-xml`) |
| --- | --- | --- |
| Declaration | none | `<?xml version="1.0" encoding="UTF-8"?>` |
| Namespace | `ns0:` prefix on every element | default `xmlns=` |
| Whitespace | none | indented, one element per line |

A consumer that string-matches the stored column on `<ns0:PID.3>` would stop
finding it. Nothing in this workspace does, but the dashboard and any ad-hoc
SQL are outside it, so this is flagged rather than assumed harmless.

§8.4.1 **`MSH-9.3` is populated where the Python left it empty.** Five of
the six original samples agree element for element. ChemoCare's `MSH-9` is
`ADT^A28`, with no structure component: the Rust writes the resolved
structure (`ADT_A05`) into `MSH-9.3` before converting, because the
converter names the root element from `MSH-9` and would otherwise emit
`<ADT_A28>`, a root no schema knows. The Python named the root separately
and left the component empty.

The audit record therefore shows a component the source system did not
send. The **forwarded** message is unaffected — this server sends the raw
ER7 — but a reader of `XmlPayload` should know it is a rendering, not a
transcript.

§8.4.2 **Explicit nulls must survive rendering.** The PIMS sample carries
`""` in `PID-5.3`, meaning “delete this value”. An empty element would
mean no change. On 2026-12-29, upgrading `hl7-2-from-er7-into-xml` from
0.7.2 to 0.13.1 restored the Python's `<XPN.3>""</XPN.3>`. The forwarded
ER7 remains byte-identical. The old exception has been removed.

§8.4.3 **Compare the exact difference set.** On 2026-12-29 the golden test
compared all 24 captured XML documents using their original ER7 inputs.
It checks the v2.xml namespace, nesting, element order and decoded leaf
text, including spaces. Twenty agree completely. In the four ChemoCare
variants only §8.4.1 differs. The six cases without an MSH have no XML.

The separate end-to-end test sends the six current local samples. Five
have a comparable schema capture. The local PIMS fixture changed its
status from `06` to `1` in `9df2515`, so only that test expects a
`CX.2` difference there. The original still renders as `06` (§5.9.2).
The schema-free MPI deployment has its own store check. A new difference
or a missing expected difference fails the comparison.

---

## §9 Real XSD validation, through two engines

Implemented by `crates/ihb-validation/src/xsd.rs`.

§3.2 exists because there was no mature XML Schema validator in Rust when
this rewrite began. There now are two — `xsd-schema` and `uppsala` — and
this section specifies using **both**, comparing them, and reporting when
they disagree.

### §9.1 Why two

One young crate deciding whether a clinical message is well-formed is a
single point of failure with no way to notice it has failed. Two independent
implementations give a cheap, continuous check: agreement is evidence, and
**disagreement is information that MUST be surfaced rather than resolved
silently**.

§9.1.1 The verdict is the primary engine's. The cross-check's verdict is
recorded alongside it, and `Report::engines_agreed` reports whether they
matched.

§9.1.2 A disagreement MUST NOT be averaged, voted on, or quietly resolved in
favour of whichever is more convenient. It is reported. The REST file
validator logs the two verdicts alone. Test
`only_disagreements_are_logged_and_the_primary_always_decides` exercises
both directions and checks that the secondary finding stays private.

### §9.2 The engines

| Role | Crate | Status |
| --- | --- | --- |
| Primary | `xsd-schema` | Agrees with the Python on 24 of 24 (§9.3) |
| Cross-check | `uppsala` | Agrees since 0.12; 0.9 was defective on these schemas (§9.4) |

### §9.3 Differential result — `xsd-schema`

**24 of 24 validatable corpus cases agree with the Python's `xmlschema`**,
including the `xs:include` chains and the padded documents. The six
remaining cases are those where the Python raised before producing XML, so
there is nothing to compare.

This is a stronger result than §3.2's dictionary route can claim, because it
is the *same kind* of validation the Python performs rather than an
equivalent one.

### §9.4 Finding — `uppsala` misresolves an unprefixed type reference

**Status: fixed in `uppsala` 0.12** (found 2026-12-10, when the workspace
moved from 0.9 and the §9.4.1 test failed as designed). It was a defect in
0.9.0, reported upstream as <https://github.com/kushaldas/uppsala/issues/39>.
The cross-check is now promoted: a conforming message must pass both engines
(`the_uppsala_id_defect_is_fixed_and_the_engines_agree`). The history below is
kept because it explains why the test exists.

An earlier draft of this section claimed it had been reported before it
had, while `tasks.md` P2.17 tracked the reporting as outstanding — the two
disagreed for some time. It is now true, and the issue number is here so
the claim can be checked rather than taken on trust. The working copy of
the report is
[`docs/upstream/uppsala-id-type-resolution.md`](../docs/upstream/uppsala-id-type-resolution.md).

An unprefixed `base="ID"` in a schema whose default namespace is its target
namespace must resolve to **that schema's** `ID`, not to the built-in
`xs:ID`. `uppsala` resolves it to the built-in.

The HL7 v2.xml schemas define exactly such a type:

```xml
<xsd:schema xmlns="urn:hl7-org:v2xml" targetNamespace="urn:hl7-org:v2xml">
    <xsd:simpleType name="ID"><xsd:restriction base="xsd:string"/></xsd:simpleType>
    <xsd:complexType name="HD.3.CONTENT">
        <xsd:simpleContent><xsd:extension base="ID"/></xsd:simpleContent>
    </xsd:complexType>
```

So every `HD.3` — and every other field of HL7 type `ID` — is checked
against XML's `NCName` rules, which an unconstrained string need not satisfy.
Empty values, values with spaces, and values starting with a digit are all
rejected. `252` is a sending application.

Minimal reproduction, fifteen lines, no HL7 involved: a schema with a local
`ID` type; `<root></root>`, `<root>252</root>` and `<root>a b</root>` are all
valid and all three are rejected.

Effect on the corpus: 11 of 24 cases wrongly invalid, **including every
`as-is` sample message**.

§9.4.1 `ihb-validation` pinned this with a test that asserted the
disagreement, so that the fix would fail it and force a decision. It did, on
`uppsala` 0.12, and the decision was to promote: the test now asserts that
both engines accept the conforming message.

### §9.5 Cost

Measured, release build, PHW `ADT_A05`:

| | |
| --- | --- |
| `SchemaValidator::new` alone | 10.2 ms |
| Construct per document, then validate | 10.2 ms |
| **Reuse one validator** | **3.6 µs** |

§9.5.1 The compiled validator MUST be cached, not merely the schema set.
Constructing one per document is roughly 2,800× slower and would cap an
ingress at about five messages a second.

§9.5.2 The cache MUST be **thread-local**. `xsd_schema::SchemaSet` holds
`RefCell`s: it is `Send` but not `Sync`, so it cannot be shared across
threads at all. A global behind a mutex would serialise every validation in
the process. Thirteen schemas and a bounded worker pool make per-thread
copies bounded and cheap.

§9.5.3 Steady-state throughput, from `cargo bench -p ihb-validation`:

| Route | Per message |
| --- | --- |
| Dictionary, end to end (§3.2) | 68 µs |
| `xsd-schema` alone | 95 µs |
| `uppsala` alone | 113 µs |
| Both engines, compared | 207 µs |

All four are fast enough for an ingress path. Cost is not what decides
between them.

### §9.6 What must be true before this replaces §3.2

This module is a cross-check today, not the ingest path. Before it could
take over:

1. ~~§9.4 fixed, so the cross-check is meaningful rather than noise.~~
   **Done** (2026-12-10) — `uppsala` 0.12.
2. The XSDs available as **files** in the container image. Both engines
   resolve `xs:include` by path, unlike the dictionaries of §3.2.5 which are
   embedded in the binary.
3. ~~The differential of §7 re-run against the XSD route with **all** cases
   agreeing, including the `error` cases §9.3 currently skips.~~ **Done**
   (2026-12-28). `both_xsd_engines_match_the_python_on_every_case` checks
   both engines on all 24 Rust-rendered documents independently of the
   dictionary verdict. All six messages missing MSH fail before conversion,
   matching the Python's `error` cases. No input is skipped.
4. A decision, with the Hub team, on the three behaviours §3.2's route
   reproduces deliberately: §3.3.2a, §3.3.2c and §4.6.5. Real XSD validation
   would change all three, and each is a change in which messages reach MPI.
5. ~~**§9.7 resolved.** Promotion would put untrusted XML in front of a
   parser with two open denial-of-service advisories.~~ **Done**
   (2026-08-22) — `xsd-schema` 0.1.4 brings `quick-xml` 0.41.0 and both
   advisories are closed.

### §9.7 Finding — `xsd-schema` pinned a vulnerable `quick-xml`

**Status: closed (2026-08-22).** `xsd-schema` 0.1.4 depends on `quick-xml`
0.41.0, which carries the fixes.

`xsd-schema` 0.1.3 depended on `quick-xml` 0.31.0, which carries
RUSTSEC-2026-0194 (quadratic run time checking a start tag for duplicate
attribute names) and RUSTSEC-2026-0195 (unbounded namespace-declaration
allocation in `NsReader`). Both are denial of service on **untrusted XML**,
and both needed `quick-xml >= 0.41`. At the time 0.1.3 was `xsd-schema`'s
latest release, so there was no upgrade path from here.

§9.7.1 **Nothing was exposed while it was open.** `quick-xml` enters the
graph through `xsd-schema` alone; the SOAP ingress
([`08-hl7-soap-server.md`](08-hl7-soap-server.md)) and the ER7/XML
conversions of §5 use their own parsers. The only documents reaching it were
those `er7_to_xml_for_flow` generates, and the generator emits a fixed
element structure carrying one namespace declaration and no other
attributes — so neither the duplicate-attribute nor the `xmlns`-flood shape
could be reached through it, whatever the ER7 said.

§9.7.2 **Resolution.** The workspace moved to `xsd-schema` 0.1.4, which
depends on `quick-xml` 0.41.0. `cargo tree -i quick-xml --workspace` shows
one version reached by one path, and `cargo deny check advisories` passes
with **no ignore for either advisory** — both entries were removed from
`deny.toml` rather than left in place, so a regression fails the gate
instead of being silently covered by an ignore nobody re-reads.

§9.7.3 **This clears one of §9.6's five preconditions, not §9.6 itself.**
Items 1, 3 and 5 are resolved. Items 2 and 4 remain open. Item 4 — a decision on
three behaviours whose change alters which messages reach MPI — is still
the Hub team's to make. `xsd::validate` remains a **cross-check**, not the
ingest path.

---

## §10 XSD-structure validation and the trigger/structure table

Upstream `c17b134` and `15a751f` (Sep 2026). The Python gained
`shared_libs/hl7_message_processor`, a second validation path that does not
go through `hl7_validation`'s per-flow dictionaries: it resolves a standard
HL7 XSD from `(version, structure)`, parses that XSD into a **grammar**, and
checks the message's segment sequence against it. Implemented by
`crates/ihb-validation::{trigger_map, grammar, resolver}`.

§10.0 **Scope.** The grammar, the matcher, the resolver and the
trigger/structure table are ported. The Python's hl7apy-based conversion
(`converter.py`, `escaping.py`) is **not**: `ihb-validation` already converts
through `hl7-2-from-er7-into-xml` (§4), and re-porting a second converter
would give two that can disagree. See §10.7 for the hl7apy-native validation
that `c17b134` added, which is also not ported.

### §10.1 The trigger/structure table

§10.1.1 `trigger_map::STRUCTURE_TRIGGERS` carries the team-supplied
structure → trigger-events table, transcribed unchanged from
`trigger_structure_map.py`: 193 structures, and the message code is the
prefix of the structure name before the first `_`.

§10.1.2 `resolve_structure_from_trigger(code, trigger)` strips surrounding
whitespace from both arguments and returns the structure, or `None`. It is
**version-agnostic**: the same answer whatever `MSH-12.1` says.

§10.1.3 Where two structures claim one `(code, trigger)` pair the **first
in table order wins**. The table has no such collision today, and a test
fails if one is introduced, so the rule never has to be relied on.

§10.1.4 The table has two upstream corrections that MUST be preserved:
`BRP_O30` (letter O, not the digit zero) and `ORR_O02` (not `ORR_R02`).

§10.1.5 **Relationship to §2.4.** §2.4's three-row mapping is the
*flow-schema* override and is unchanged. §10.1 is the broader table for the
standard-release path; the two are separate and neither extends the other.

### §10.2 Grammar

§10.2.1 A structure XSD parses to a recursive tree: a `Group` has a name,
`min`/`max` occurrences and child items; a `Segment` has a name and
occurrences. `max` is a count or *unbounded*.

§10.2.2 **Group or segment is decided by the name**: a name containing `.`
is a group, anything else is a segment (HL7 segment codes never contain a
dot).

§10.2.3 Two XSD shapes are accepted:

- **Modular** — the file includes a `*_segments.xsd`. Each group is a
  top-level `complexType` named `<GROUP>.CONTENT` whose `sequence` holds
  `element ref=` entries. The root is `<STRUCTURE>.CONTENT`.
- **Self-contained** — no such include. The root is the top-level
  `element name=<STRUCTURE>`; children are `element name=` entries, and one
  with no `type` and a dotted name is a group whose own inline
  `complexType/sequence` is walked.

§10.2.4 Occurrence defaults: `minOccurs` absent is 1; `maxOccurs` absent is
1; `unbounded` is unbounded; a `maxOccurs` that is not an integer is 1
(the Python's `except ValueError`). The root group is always 1..1.

§10.2.5 A self-contained schema with no top-level element of the requested
name yields an **empty** root group, not an error. (Python behaviour; the
matcher then rejects any message with segments.)

### §10.3 Matcher

§10.3.1 The matcher consumes the message's segment tags in order against the
grammar, greedily and recursively, so nesting depth is unbounded.

§10.3.2 For a segment item: take the next tag if it equals the name, and
keep taking while `max` allows repetition. For a group item: attempt the
group's children at the current position; the attempt counts only if it
succeeded **and consumed at least one segment**, and repeats while `max`
allows. An item matched zero times with `min >= 1` fails the whole match.

§10.3.3 The match is all-or-nothing: it fails if a required item is
missing **or segments remain once the grammar is exhausted**. There is no
best-effort fallback.

§10.3.4 The matcher is greedy and does not backtrack. A message the grammar
admits only by backtracking is rejected; this is the Python's behaviour and
is kept, so the two accept the same messages.

§10.3.4a **Checked arithmetic** (`rust-checked-arithmetic`): the crate denies
`arithmetic_side_effects`, `as_conversions`, `indexing_slicing`, `string_slice`,
`integer_division` and `unreachable`. The matcher advances `pos` with
`checked_add` and tracks "matched anything" as a flag, not a counter; the
repair's insertion point is the number of segments up to the last one that
precedes it, counted from the end. The one deliberate `panic` stays: a
committed dictionary that does not parse is unrecoverable (§2.3 of
`17-testing-and-quality.md`).

§10.3.5 A failure MUST name the structure and the **segment position and
tag** at which matching stopped, never a field value. The tag is a
three-character segment code, not patient data; one that is not shaped like a
segment code is rendered as §8.2a says.

### §10.4 Schema resolver

§10.4.1 `version` is normalised by trimming and replacing `.` with `_`
(`2.5.1` → `2_5_1`).

§10.4.2 Two trees are indexed by directory scan, not by a formatted path,
because they name files differently: standard `<ver>/<ver>_<STRUCT>.xsd`
and custom `<ver>/<STRUCT>_<ver>.xsd`. Files whose structure part is
`fields`, `segments` or `types` are not structures.

§10.4.3 The custom index is consulted first, then the standard one. A
custom schema is not an override tier; it is the signal that the standard
one is not usable for that structure.

§10.4.4 No match is an error naming the version, its normalised form, the
structure and both directories. There is no fallback.

### §10.5 The `2_5_1` custom schemas (`15a751f`)

§10.5.1 `15a751f` moved the two self-contained schemas
`OMG_O19_2_5_1.xsd` and `ORU_R01_2_5_1.xsd` from per-structure directories
into a `2_5_1` directory in `hl7_validation/resources/`. They are copied
unmodified to `crates/ihb-validation/schemas/2_5_1/`.

§10.5.2 They are **not** a `Flow`. `Flow` (§3.1) is a per-sender dialect with
a compiled dictionary; these are release-and-structure schemas used through
§10.2. `cargo xtask build-dictionaries` enumerates its own group list and
does not read this directory, so adding it changes no dictionary and
`verify-dictionaries` is unaffected.

§10.5.3 They exercise the self-contained shape of §10.2.3 with nesting four
groups deep (`OMG_O19.SPECIMEN` → `OMG_O19.CONTAINER`), which the modular
flow schemas do not, and are the grammar tests' golden inputs.

### §10.6 Error text

§10.6.1 Nothing in §10 reads a field value. The grammar and matcher see only
segment tags, and an error renders those through §8.2a.

### §10.7 Not ported: hl7apy-native validation (`c17b134`)

§10.7.1 `c17b134` added `validate_hl7_message`, which runs hl7apy's own
reference-driven validator over the ER7 and raises on error-level findings
(`Missing required child ADT_A05.EVN`). Its inputs are hl7apy's embedded
HL7 reference tables; no Rust crate carries those, and `hl7-2`'s
standard-release validation (§6) is the equivalent already in this
workspace.

§10.7.2 The behaviours that matter to this workspace are nonetheless
recorded here so a later port has the contract:

- error-level findings are raised, joined with `\n`, and carry only element
  names and cardinality, never values;
- warning-level findings (e.g. a table-value check) embed the raw value, so
  they are logged but never put in the raised error — and the caller-supplied
  `on_warning` callback receives them raw by explicit upstream decision (the
  caller owns redaction). **Here that callback would be a PII risk and MUST
  NOT be ported as written**: a warning crosses a boundary only after it has
  been reduced to path and reason (§3.3.3);
- a message that cannot be parsed at all is logged and **not** raised
  (hl7apy's own text embeds the offending value);
- the default level is *tolerant*; the temporary report file is always
  removed.

§10.7.3 The other half of `c17b134` — `log_message_failed` gaining a
user-facing reason string, and `event_logger_lib` redaction — belongs to the
rest-server and logging crates, not this one.

---

## §11 Additions for the REST servers

[`19-rest-servers.md`](19-rest-servers.md) needs two things from this
crate that §3 to §10 did not offer. Both are thin: none changes an
existing behaviour.

§11.1 `xsd::validate_file(xml, path)` — §9's two-engine validation against an
**arbitrary XSD file** rather than a `Flow`'s. `rest-server`'s `xsd` validator
(`VALIDATOR_TYPE=xsd`) names a partner schema by path. Same verdict rule as
`xsd::validate` (the primary engine decides), same sanitised findings (§3.3.3).
An unreadable path is a `ValidationError::Schema`, not a panic.

§11.2 `resolver::custom_schema(version, structure)` — the two `2_5_1` custom
schemas of §10.5 as `&'static str`, compiled in with `include_str!`. The
resolver of §10.4 scans directories, which is right for a developer's tree and
wrong for a container where `schemas/` is not present at run time (§9.6).
`None` for any other `(version, structure)`.
