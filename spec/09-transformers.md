# 09 — Transformers

The transformer runtime, and the PHW, ChemoCare and PIMS mappings.
Implemented by `crates/ihb-transformer` and the three transformer crates.

Reference implementation:
`Integration-Hub-Beta/shared_libs/transformer_base_lib/`,
`Integration-Hub-Beta/hl7_{phw,chemo,pims}_transformer/`.

This is the largest body of business rules in the estate. §3–§5 are
mapping tables derived line by line from the Python mappers; they are the
normative statement of the rules, and the golden tests of
[`17-testing-and-quality.md`](17-testing-and-quality.md) §4 are the proof
the Rust agrees.

---

## §1 The runtime

`ihb-transformer` provides a `Transformer` trait and a `run` function.

```rust
pub trait Transformer {
    /// The name used in audit text and span names, e.g. "PHW".
    fn name(&self) -> &str;
    /// Transform one message. Returns the message to forward.
    fn transform(&mut self, message: &Message) -> Result<Message, TransformError>;
    /// Audit text for MESSAGE_RECEIVED. Default per §1.4.
    fn received_audit_text(&self) -> String { … }
    /// Audit text for MESSAGE_PROCESSED. Default per §1.5.
    fn processed_audit_text(&self, message: &Message) -> String { … }
}
```

§1.1 `run` wires: configuration
([`02-configuration.md`](02-configuration.md) §5), an egress queue sender, an
ingress queue receiver, a health-check listener, telemetry, and a receive
loop that runs until shutdown.

§1.2 The receive loop requests `MAX_BATCH_SIZE` messages per call and
processes them per-message
([`03-message-bus.md`](03-message-bus.md) §5.2).

§1.3 Per message (`message_processor.py :: process_message`):

```
1  decode the body as UTF-8
2  read the incoming application_properties
3  if present, log CorrelationId / WorkflowID / SourceSystem /
   MessageReceivedAt at info; if absent, log
   "No application_properties found on message" at warn
4  MESSAGE_RECEIVED event with the received audit text
5  parse the ER7
6  transform
7  send the transformed ER7 to the egress queue, carrying the
   INCOMING application_properties unchanged
8  MESSAGE_PROCESSED event with the processed audit text
9  return handled
```

§1.3.1 Step 7 is the mechanism by which the correlation id survives the hop.
The properties are forwarded **as received**, not rebuilt.

§1.3.2 The message id is not set on the outgoing message; only ingress sets
one.

§1.3.3 **A transformer may change the outgoing properties.** Step 7 sends
what `Transformer::egress_properties(incoming, transformed)` returns; the
default returns `incoming` unchanged, so §1.3.1 holds for every transformer
that does not override it (upstream `BaseTransformer.get_egress_properties`,
`04b30e7`). It receives the **transformed** message, so a transformer that
changes something a topic subscription filters on can correct the property
that carries it. It cannot fail: an override that cannot read what it needs
leaves the incoming value in place. Only PIMS overrides it (§5.11).

§1.4 Default received audit text:
`Message received for {name} transformation`

§1.5 Default processed audit text:
`{name} transformation applied for SENDING_APP: {MSH-3.1}`, with `UNKNOWN`
when `MSH-3.1` cannot be read.

§1.6 Failure handling:

| Failure | Log | `MESSAGE_FAILED` validation result | Result |
| --- | --- | --- | --- |
| Transform error | `Failed to transform {name} message: {e}` at error | `{name} transformation failed` | not handled |
| Anything else | `Unexpected error during message processing: {e}` at error | `Unexpected processing error` | not handled |

§1.6a **A refusal that depends on the message alone is dead-lettered at once.**
This includes invalid UTF-8 at step 1 (InvalidMessageEncoding). Carry on
with the next message per spec/index §0.9 (audit F06).
No redelivery can change it, and abandoning it holds back every message behind it
until its deliveries run out. The transformer says so with
`TransformError::DeadLetter`, which carries a reason and a description. The
runtime logs `Dead-lettering {name} message (reason={reason}): {description}`,
records `MESSAGE_FAILED` with `{name} transformation failed`, dead-letters the
message, and goes on to the next (`03-message-bus.md` §5.2.2 is about abandoned
messages). From upstream `#500`; as there, only WDS uses it (§7.3), and other
transform errors are still row 1.

§1.7 "Not handled" abandons the message and every message behind it in the
batch, per [`03-message-bus.md`](03-message-bus.md) §5.2.2.

---

## §2 Mapping conventions

The Python mappers build a new `hl7apy` message and copy into it. The Rust
does the same with `er7`/`hl7-2`, and these conventions define what the
Python's helpers mean.

§2.1 **`set_nested_field(src, dst, path)`** copies the value at `path` from
the source segment to the same path in the destination **only when the
source value is non-empty**. A missing or empty source leaves the
destination untouched. In the tables below this is written **`copy`**.

§2.2 **`copy_segment_fields_in_range(src, dst, prefix, a, b)`** copies
fields `a..=b` inclusive, repetition by repetition, preserving every
repetition including empty ones. Written **`copy range a..=b`**.

§2.2.1 **"Repetition by repetition" is a requirement, not a description of
an implementation.** A copy MUST address each repetition individually
(`PID-13[1]`, `PID-13[2]`, …). It MUST NOT read a field as one string and
write that string back.

The reason is `hl7-2`'s escaping, which is correct and therefore dangerous
here. `Message::set` escapes what it is given, so a `~` in a value survives
as `\R\` — right, because a tilde inside a component is data. But it means
writing `"555-1111~555-2222"` back into `PID-13` produces **one** repetition
containing a literal tilde rather than **two** repetitions, and the message
reaches MPI with one nonsense phone number instead of two real ones.

Measured, not assumed:

```
source PID-13 repetitions      ["555-1111", "555-2222"]
set("PID-13", "555-1111~555-2222")   renders  555-1111\R\555-2222   ✗
set("PID-13[1]", …) then [2]         renders  555-1111~555-2222     ✓
```

`ihb-fields::copy` does this, and carries the test that pins it. Any mapper
that writes a repeating field by another route MUST have its own test
asserting on the **rendered** message, since the in-memory tree is not where
the loss shows up.

§2.2.2 ~~**Open question — an all-empty repeating field.**~~ **Settled by
the golden tests of §6.6.** The answer is that a field is copied
**structurally**, and a repetition count is preserved whether or not the
repetitions carry anything.

The question was what happens to a field that is present but whose every
repetition is empty — `PID-3` of `~` — given that the range-copy documents
itself as preserving "all repetitions … (including empty)" while the
single-field copy skips an empty source.

Three findings came out of running the real messages through both
implementations, and each is now a primitive in `ihb-fields`:

§2.2.2a **A whole field is copied by cloning its parsed structure, never by
writing its value back.** §2.2.1 states this for the repetition separator.
It is the same defect for `^` and `&`, and repetition-by-repetition copying
does **not** fix those, because the component separators live *inside* each
repetition. Reading `8888888^^^252^PI` and writing it through `set` yields
`8888888\S\\S\\S\252\S\PI` — one component, every separator escaped —
and MPI receives an identifier that is one long nonsense string. Measured
against the ChemoCare and PHW corpora, where it affected every message.
`ihb_fields::copy` clones `er7::Field` and writes no text at all.

§2.2.2b **An empty trailing repetition is kept.** The Python's mappers add a
destination repetition per source repetition unconditionally, so a field
ending in `~` keeps it. A copy that declines to write empty values never
creates the repetition, and the rendered field is one `~` short. Three of
the nine ChemoCare fixtures differ on exactly this. `ihb_fields::ensure_repetitions`
is the remedy, and a repetition count is information: `PID-13` with four
repetitions, the fourth blank, says something different from one with three.

§2.2.2c **Trailing empty components within a repetition are dropped.** The
Python's `hl7apy` does this on the way out, so `^^W00000^` renders as
`^^W00000` and `^^` renders as empty. HL7 states that trailing component
delimiters are not significant, so nothing is lost, but the golden
comparison is byte for byte. `ihb_fields::trim_trailing_separators` applies
it, and only a transformer calls it — an ingress server forwards its input
untouched (`spec/07-hl7-server.md` §9.8) and must not normalise anything.

§2.2.2d **HL7's explicit null survives a copy.** `hl7-2` decodes `""` to the
empty string, correctly — decoded, it *is* empty — so a copy that asks only
for the value drops it, and "clear the value you hold" becomes "I am saying
nothing about this". PIMS sends `""` in `PID-5.3` on every message.
`ihb_fields::copy` checks the parsed structure and calls `set_null`.
Since the 2026-12-29 upgrade to `hl7-2` 0.7.3, writing two quotes with
`set` explicitly encodes literal data. PHW §3.6 and PIMS §5.3.3 must
use `set_null` for a deletion in `PID-29.1`. In PHW an escaped pair
of quotes remains data. The corresponding XML rule is in
[`06-validation.md`](06-validation.md) §8.4.2.

§2.2.2e **A component is copied structurally too.** §2.2.2a's reason holds one
level down: reading `ANN&X` from `PID-5.2` and writing it through `set` yields
`ANN\T\X`, one subcomponent holding a literal ampersand, where the Python kept
`ANN&X`. A copy from a component to a component, or from a repetition to a
repetition (`MSH-12[1]`), therefore carries the parsed structure across. A copy
into a **deeper** position (§5.3's `PID-11.1` to `PID-11.1.1`) still escapes,
because there is no level left for the separator to divide. Found by audit,
2026-12-22.

§2.2.2f **The output is written in `|^~\&`, whatever the sender declared.** A
copy from a message with other delimiters MUST re-encode: a character that was
data under the sender's set and is a delimiter under ours is escaped, and an
escape sequence is rewritten with our escape character. Copying the raw text
instead moved field boundaries: from a sender declaring `$%~\&`, a surname
holding a literal `|` became two fields of `PID`. When the two sets are the
same, which is every message in the corpus, nothing is rewritten. Found by
audit, 2026-12-22.

§2.2.3 **Every occurrence of a repeating segment is copied**, in source order
within its name. The Python's ChemoCare and PIMS mappers read one segment per
name, so a second `OBX`, `AL1`, `DG1` or `NK1` was dropped with no error and no
log line, and MPI received a record with one allergy where the sender had sent
two. This is a **deviation**, taken because the loss is silent.
`IN1`, `IN2` and `IN3` form a repeating group, so they keep their source order
among themselves: an `IN2` belongs to the `IN1` before it.

§2.2.4 **More than one patient is refused.** A message with more than one `PID`
or more than one `MRG` fails the transform in PHW, ChemoCare, PIMS and the core
reference transformer (within the scope of §8.1), with

```
Multiple patient groups are not supported
```

the text §11.6 already uses. The mappings address *the* `PID`, so a second one
was dropped (PHW, ChemoCare, PIMS) or forwarded untranslated (core reference)
while its `MRG` could still go out, which in an `A40` attaches one patient's
superseded identifier to another patient. The text carries no value. WDS (§7) and the LIMS
classifier (§10) forward the message whole, lose nothing, and do not refuse.
HL7 permits a repeating `PATIENT` group in `ADT_A39`; splitting one into
several messages would be a new behaviour for the Hub team to specify. Found by
audit, 2026-12-22.

§2.3 **`get_hl7_field_value(seg, path)`** reads a value, returning `""` for
anything missing. Written **`read`**.

§2.3a **Positions are 1-based; 0 is nothing.** A path naming field, component or
subcomponent `0` (`PID-0`, `PID-5.0`) reads as empty and writes nowhere, as any
other unusable path does, instead of underflowing `index - 1`
(`rust-checked-arithmetic` RCA-LEN-1). `ihb-fields` denies
`arithmetic_side_effects`, `as_conversions`, `indexing_slicing`, `string_slice`,
`integer_division` and `unreachable`.

§2.4 A destination path written as a literal in the tables is **set
unconditionally**.

§2.5 A new message is created at HL7 version **2.5** unless a row says
otherwise. `MSH-12.1` is set to `2.5` explicitly where the Python does so.

§2.6 The Rust MUST NOT reproduce `hl7apy`'s incidental behaviours: value
rewriting for `NM` and `SI` types (which the Python has a patch for, in
`field_utils_lib/hl7apy_fidelity.py`, that nothing installs: §5.10.1a), or auto-population of `MSH-7` on a
new message. `er7` does not rewrite values, and nothing is auto-populated;
where the Python relies on auto-population the table says so explicitly.

---

## §3 PHW → MPI

`hl7_phw_transformer/`. The lightest transformer: it copies the message and
normalises two timestamps.

Segment order in the output: `MSH`, `EVN`, `PID`, then every other segment
in source order.

### §3.1 `MSH`

| Destination | Source | Rule |
| --- | --- | --- |
| `MSH-3` … `MSH-6` | same | copy range 3..=6 |
| `MSH-7.1` | `MSH-7.1` | **transformed** per §3.4 |
| `MSH-8` … `MSH-21` | same | copy range 8..=21 |
| `MSH-12[0]` | `MSH-12[0]` | copy, first repetition, failures ignored |

§3.1.1 `MSH-7` is excluded from the copy ranges and handled explicitly, so
the new message's auto-populated timestamp is not overwritten when the
source omits one. In Rust nothing is auto-populated, so an absent `MSH-7`
leaves `MSH-7` absent.

§3.1.2 When `MSH-7.1` is present, the transformation of §3.4 is applied and
the pair `(original, transformed)` is recorded for the audit text of §3.5.

### §3.2 `EVN`

| Destination | Source | Rule |
| --- | --- | --- |
| `EVN` | `EVN` | copy, whole segment |

### §3.3 `PID`

Present only when the source has a `PID` segment.

| Destination | Source | Rule |
| --- | --- | --- |
| `PID-1` … `PID-28` | same | copy range 1..=28 |
| `PID-29.1` | `PID-29.1` | **transformed** per §3.6 |
| `PID-30` … `PID-39` | same | copy range 30..=39 |

### §3.4 Date/time normalisation

`datetime_transformer.py`.

1. If the value already parses as `%Y%m%d%H%M%S`, return it unchanged.
2. Otherwise parse it as `%Y-%m-%d %H:%M:%S` and re-format as
   `%Y%m%d%H%M%S`.
3. If neither parses, the transform **fails** — this is the `ValueError`
   the Python raises, and it surfaces as §1.6's transform error. The text is
   `time data in MSH-7.1 does not match format '%Y-%m-%d %H:%M:%S'`: it names
   the field and not the value the Python quotes (§3.5.2).

### §3.5 Audit text

`phw_transformer.py :: get_processed_audit_text`. When either
transformation ran, the processed audit text is
`HL7 transformations applied: {details}` where `{details}` joins with
`"; "`:

- `DateTime transformed (MSH-7.1 {changed|unchanged})`
- `Date of death transformed (PID-29.1 {changed|unchanged})`

`unchanged` means the rule ran and the value was already in the form MPI
takes. When neither ran, the default of §1.5 is used.

§3.5.1 The Python stores these on the transformer instance between
`transform_message` and `get_processed_audit_text`. The Rust MUST return
them from `transform` instead, so the runtime is not carrying per-message
state on a shared object.

§3.5.2 **The text names the field and never the value.** This is a
**deviation**: the Python writes `transformed from {a} to {b}`, with both
values. The text goes to the event log and the event store, and
[`index.md`](index.md) §0.8 lets no field value reach either; `PID-29` is a
patient's date of death, and it was written on every message that carried one,
changed or not. The type that carries the outcome holds no value, so a later
change of wording cannot bring one back. A saved search on `HL7
transformations applied`, `DateTime transformed` or `Date of death
transformed` still matches. Found by audit, 2026-12-22.

### §3.6 Date of death

`date_of_death_transformer.py`. Applied to `PID-29.1` when non-blank.

| Input | Output |
| --- | --- |
| Blank or whitespace | `""` |
| `RESURREC`, case-insensitive, after trimming | `""` (two literal double-quote characters — HL7's "explicit null") |
| Anything else | The input, trimmed |

---

## §4 ChemoCare → MPI

`hl7_chemo_transformer/`. Rebuilds the message from scratch, mapping named
fields only.

Order: `MSH`, `EVN`, `PID`, `PD1`, `NK1`, then the non-specific segments of
§4.6.

### §4.1 `MSH`

| Destination | Source | Rule |
| --- | --- | --- |
| `MSH-1` | `MSH-1` | set |
| `MSH-2` | `MSH-2` | set |
| `MSH-3.1` | `MSH-3.1` | copy |
| `MSH-4.1` | `MSH-4.1` | copy |
| `MSH-5.1` | `MSH-5.1` | copy |
| `MSH-6.1` | `MSH-6.1` | copy |
| `MSH-7.1` | `MSH-7.1` | copy |
| `MSH-8` | `MSH-8` | copy |
| `MSH-9.1` | `MSH-9.1` | copy |
| `MSH-9.2` | `MSH-9.2` | copy |
| `MSH-9.3` | — | literal `ADT_A05` |
| `MSH-10` | `MSH-10` | set |
| `MSH-11` | `MSH-11` | set |
| `MSH-12.1` | — | literal `2.5` |
| `MSH-13` … `MSH-21` | same | copy range 13..=21 |

### §4.2 `EVN`

| Destination | Source | Rule |
| --- | --- | --- |
| `EVN` | `EVN` | copy, whole segment |

### §4.3 `PID`

Skipped entirely when the source has no `PID`.

| Destination | Source | Rule |
| --- | --- | --- |
| `PID-1` | `PID-1` | copy |
| `PID-3[1].4.1` | — | literal `NHS` |
| `PID-3[1].5` | — | literal `NH` |
| `PID-3[1].1` | §4.3.1 `pid2` | set when `pid2` non-empty |
| `PID-3[2].4.1` | §4.3.1 `msh3` | set |
| `PID-3[2].5` | — | literal `PI` |
| `PID-3[2].1` | §4.3.2 | set when both `pid2` and a health-board code resolve |
| `PID-5.1.1` | `PID-5.1.1` | copy |
| `PID-5.2` … `PID-5.8` | same | copy, each |
| `PID-5.9.1` | `PID-5.9.1` | copy |
| `PID-5.10`, `PID-5.11` | same | copy |
| `PID-6.1.1` | `PID-6.1.1` | copy |
| `PID-7`, `PID-8` | same | copy |
| `PID-9.1.1` | `PID-9.1.1` | copy |
| `PID-10.1` | `PID-10.1` | copy |
| `PID-11.1.1` | `PID-11.1.1` | copy |
| `PID-11.2` … `PID-11.5`, `PID-11.7`, `PID-11.8` | same | copy, each |
| `PID-13[n].1`, `.2`, `.4` | `PID-13[n]` same | copy, **every repetition** |
| `PID-14.1`, `PID-14.2` | same | copy |
| `PID-17.1` | `PID-17.1` | copy |
| `PID-22.1` | `PID-22.1` | copy |
| `PID-29.1` | `PID-29.1` | copy |
| `PID-32` | `PID-32` | copy |

§4.3.1 Two derived values:

- `pid2` = `PID-2.1`, falling back to the whole of `PID-2` when `PID-2.1` is
  empty.
- `msh3` = `MSH-3.1`, falling back to the whole of `MSH-3` when `MSH-3.1` is
  empty.

§4.3.2 **Health-board prefixing.** `PID-3[2].1` is set to
`{health_board}{pid2}` where `health_board` comes from this table
(`pid_mapper.py :: HEALTH_BOARD_MAPPING`):

| `msh3` | Prefix |
| --- | --- |
| `224` | `VCC` |
| `212` | `BCUCC` |
| `192` | `SWWCC` |
| `245` | `SEWCC` |

An `msh3` outside the table leaves `PID-3[2].1` **unset**. This is
deliberate: an unrecognised health board must not produce a fabricated
identifier.

§4.3.3 Both `PID-3` repetitions are created unconditionally, with their
authority and type codes, even when no identifier value is available.

### §4.4 `PD1`

Skipped when the source has no `PD1`.

| Destination | Source | Rule |
| --- | --- | --- |
| `PD1-3.1`, `.3`, `.4`, `.5`, `.7`, `.9` | same | copy, each |
| `PD1-3.6.1` | `PD1-3.6.1` | copy |
| `PD1-3.8.1` | `PD1-3.8.1` | copy |
| `PD1-4.1`, `.3`, `.4`, `.6` | same | copy, each |
| `PD1-4.2.1` | `PD1-4.2.1` | copy |

### §4.5 `NK1`

Skipped when the source has no `NK1`. Applied to **every** `NK1`, each onto
its own segment (§2.2.3).

| Destination | Source | Rule |
| --- | --- | --- |
| `NK1-2.2`, `NK1-2.7` | same | copy |
| `NK1-2.1.1` | `NK1-2.1.1` | copy |
| `NK1-3.1` | `NK1-3.1` | copy |
| `NK1-4.2`, `NK1-4.7` | same | copy |
| `NK1-4.1.1` | `NK1-4.1.1` | copy |
| `NK1-5.1` | `NK1-5.1` | copy |

### §4.6 Non-specific segments

Every occurrence is copied verbatim when present (§2.2.3), in this order:

```
PV1  PV2  OBX  AL1  DG1  PR1  GT1  IN1  IN2  IN3
```

§4.6.1 A failure copying one of these MUST be logged at warn as
`Error copying segment {name}: {error}` and MUST NOT fail the transform —
the required mapping has already completed. `{error}` is structural and
carries no value; since §2.2.2a the copy itself has nothing that can fail
except a missing place in the output.

---

## §5 PIMS → MPI

`hl7_pims_transformer/`. The most opinionated mapping: it rewrites routing
identifiers, normalises trigger events, and strips timezones.

§5.0 **Reparse flat.** The source message is re-parsed with group detection
**off** before mapping. Some PIMS structures (notably `ADT_A39`, used for
the A40 merge trigger) nest `PID`/`PD1`/`MRG`/`PV1` inside a repeating
`PATIENT` group, and every mapper below addresses segments directly.

Order: `MSH`, `EVN`, `PID`, `PD1`, `PV1`, `MRG`, then §5.7.

### §5.1 `MSH`

| Destination | Source | Rule |
| --- | --- | --- |
| `MSH-1` | `MSH-1` | set |
| `MSH-2` | `MSH-2` | set |
| `MSH-3.1` | — | literal `103` |
| `MSH-4.1` | — | literal `103` |
| `MSH-5.1` | — | literal `200` |
| `MSH-6.1` | — | literal `200` |
| `MSH-7.1` | `MSH-7.1` | **timezone-stripped** per §5.6 |
| `MSH-8` | `MSH-8` | copy |
| `MSH-9.1` | — | literal `ADT` |
| `MSH-9.2`, `MSH-9.3` | `MSH-9.2` | **normalised** per §5.1.1 |
| `MSH-10` | `MSH-10` | set |
| `MSH-11` | `MSH-11` | set |
| `MSH-12.1` | — | literal `2.5` |
| `MSH-13` | `MSH-13` | copy |
| `MSH-17` | — | literal `GBR` |
| `MSH-19.1` | — | literal `EN` |

§5.1.1 **Trigger normalisation.** The source `MSH-9.2`, trimmed and
upper-cased, maps as:

| Source trigger | `MSH-9.2` | `MSH-9.3` |
| --- | --- | --- |
| `A04`, `A28` | `A28` | `ADT_A05` |
| `A08`, `A31` | `A31` | `ADT_A05` |
| anything else, including absent | `A40` | `ADT_A39` |

The catch-all is deliberate: PIMS sends `A40` for merges and nothing else
reaches this transformer.

### §5.2 `EVN`

| Destination | Source | Rule |
| --- | --- | --- |
| `EVN-1` | `EVN-1` | copy |
| `EVN-2.1` | `EVN-2.1` | timezone-stripped per §5.6, when non-empty |
| `EVN-6.1` | `EVN-6.1` | timezone-stripped per §5.6, when non-empty |

An explicit null in `EVN-2.1` or `EVN-6.1` is kept (§5.6.2).

### §5.3 `PID`

Skipped when the source has no `PID`.

| Destination | Source | Rule |
| --- | --- | --- |
| `PID-3[1]` | `PID-3[0]` | §5.3.1 |
| `PID-3[2]` | `PID-3[1]` | §5.3.2 |
| `PID-5.1.1` | `PID-5.1.1` | copy |
| `PID-5.2` … `PID-5.5` | same | copy, each |
| `PID-7.1` | `PID-7.1` | timezone-stripped per §5.6, when non-empty; an explicit null is kept (§5.6.2) |
| `PID-8` | `PID-8` | copy |
| `PID-11.1.1` | `PID-11.1` | set — the whole field, because `SAD` does not exist in HL7 2.3.1 |
| `PID-11.2` … `PID-11.5` | same | copy, each |
| `PID-13[n].1` | `PID-13[n].1` | copy, **every repetition** |
| `PID-14.1` | `PID-14.1` | copy |
| `PID-29.1` | `PID-29.1` | §5.3.3 |

§5.3.1 The **first** source `PID-3` repetition is mapped only when its
`CX.1` is non-empty **and** its `CX.5` is `NI` (case-insensitive). It
produces a repetition with `CX.1` = the source `CX.1`, `CX.4.1` = `NHS`,
`CX.5` = `NH`.

§5.3.2 The **second** source `PID-3` repetition is mapped only when its
`CX.1` is non-empty **and** its `CX.5` is `PI`, compared case-insensitively
after trimming — the same rule as §5.3.1, and the same in the Python, which
applies `.strip().upper()` to both. `CX.1` is trimmed before it is written.
It produces a repetition with `CX.1` = the source `CX.1`, `CX.4.1` = `103`,
`CX.5` = `PI`.

§5.3.2a **The mapped repetitions are packed from the first position.** They
are written in order — first mapped identifier into `PID-3[1]`, second into
`PID-3[2]` — not into the position they came from. A message whose first
source repetition fails its guard therefore has its **second** identifier
land in `PID-3[1]`.

That is the Python's behaviour (`add_field` appends) and it is load-bearing:
MPI reads `PID-3[1]`, and leaving an empty repetition there would put the
patient's only identifier somewhere MPI does not look. The `a08` fixture in
`pims_messages.py` is exactly this case — its first repetition has an empty
`CX.1` — which is why it is in the corpus.

§5.3.2b **A message with no usable identifier is refused.** When neither
§5.3.1 nor §5.3.2 maps a repetition, the transform fails with

```
could not map PID-3: no usable identifier: expected an NI in the first repetition or a PI in the second
```

This is a **deviation**: the Python forwards the message with `PID-3` empty,
so MPI is asked to create or update a patient it cannot identify. It happens
when `PID-3` is absent, when both values are blank or the explicit null, and
when the repetitions arrive the other way round (`PI` then `NI`), because each
guard looks at one position. Whether to accept the reversed order is for the
Hub team: it would change which identifiers MPI receives. The text carries no
value. Found by audit, 2026-12-22.

§5.3.3 Death date: when `PID-29.1` has **more than 6 characters**, it is
timezone-stripped per §5.6; otherwise it is set to `""` — HL7's explicit
null, two literal double-quote characters. Note the comparison is on length,
not on validity, and it is applied unconditionally, so a message with no
`PID-29` still gets an explicit null.

### §5.4 `PD1`

Skipped when the source has no `PD1`. Applied **only** for `A04` and `A08`
source triggers (§5.8).

| Destination | Source | Rule |
| --- | --- | --- |
| `PD1-4.1` | `PD1-4.1` | copy |
| `PD1-3.3` | `PD1-4[1].1` | set, only when the source `PD1-4` has more than one repetition |

### §5.5 `PV1`

Applied only for `A04` and `A08` source triggers.

| Destination | Source | Rule |
| --- | --- | --- |
| `PV1-2` | — | literal `N` |

### §5.6 Timezone stripping

`utils/remove_timezone_from_datetime.py`.

1. Blank or whitespace input returns `""`.
2. Take everything before the first `+`, then trim.
3. The result MUST be all digits and MUST be exactly 8 or 14 characters.
   Anything else **fails** the transform with

   ```
   Invalid datetime format after timezone removal in {path}. Expected format: YYYYMMDD (8 digits) or YYYYMMDDHHMMSS (14 digits)
   ```

   `{path}` is the field, for example `PID-7.1`. This is a **deviation**: the
   Python quotes the value there. §1.6 writes the text to the log and to the
   `MESSAGE_FAILED` event, [`index.md`](index.md) §0.8 lets no field value
   reach either, and one of these fields is a date of birth. The opening
   words, which support teams search for, are the same. Found by audit,
   2026-12-22.

§5.6.1 Only `+` offsets are handled. A `-` offset is not stripped and will
fail step 3. This matches the Python and the PIMS feed, which only ever
sends `+`.

§5.6.2 **An explicit null is copied as a null** in `MSH-7.1`, `EVN-2.1`,
`EVN-6.1` and `PID-7.1`. It decodes to the empty string (§2.2.2d), so "when
non-empty" dropped it, and "clear the date of birth you hold" reached MPI as
"nothing to say". `PID-29.1` has its own rule (§5.3.3). Found by audit,
2026-12-22.

### §5.7 `MRG`

Skipped when the source has no `MRG`. Applied **only** when the source
`MSH-9.2` is exactly `A40`.

| Destination | Source | Rule |
| --- | --- | --- |
| `MRG-1.1` | `MRG-1.1` | copy |
| `MRG-1.4.1` | — | literal `103` |
| `MRG-1.5` | — | literal `PI` |

### §5.8 Non-specific segments

Every occurrence is copied verbatim when present (§2.2.3), in this order — note `PV1` is **absent** from
this list, unlike ChemoCare, because §5.5 owns it:

```
PV2  OBX  AL1  DG1  PR1  GT1  IN1  IN2  IN3
```

Failures are logged at warn and ignored, as §4.6.1.

### §5.9 Trigger predicate

`is_a04_or_a08_trigger_event` reads the source `MSH-9.2` and returns true
for exactly `A04` and `A08`. An unreadable `MSH-9.2` returns false. This is
a **case-sensitive** comparison on the raw value, unlike §5.1.1 which
upper-cases first; the difference is preserved.

### §5.10 Reference-data enrichment

Reference implementation: `hl7_pims_transformer/clients/reference_data_client.py`
and `mappers/pid_mapper.py` (`c1d2a74`, `04b30e7`).

Four `PID` fields carry source codes the eMPI does not accept, so each is
replaced by the code the `pims_to_mpi_codes` table of the lookup service
([`20-lookup-service.md`](20-lookup-service.md)) holds for it. The table's key
is the pair `code_type`, `pims_code`.

| Target | Source | `code_type` | Target code must match |
| --- | --- | --- | --- |
| `PID-8` | `PID-8` | `gender` | `^[A-Za-z0-9]{1,3}$` |
| `PID-16.1` | `PID-16.1` | `marital-status` | `^[A-Za-z0-9]{1,4}$` |
| `PID-22.1` | `PID-22.1` | `ethnic-group` | `^[A-Za-z0-9]{1,4}$` |
| `PID-32` | `PID-3[n].2` of the repetition whose `CX.5` is `NI` (trimmed, case-insensitive; the first such) | `nhs-status` | `^[0-9]{1,2}$` |

§5.10.1 A field is enriched only when its source, trimmed, is neither empty
nor the HL7 null (`""`). Otherwise the target is left unset, except that
`PID-8` is copied from the source by §5.3 first and stays as the copy.

§5.10.1a **The NHS status is looked up without leading zeros.** PIMS sends `01`,
`03`, `06`; the table is keyed `1`, `3`, `6`, because `hl7apy` types `CX.2` as
a number in HL7 2.3.1 and the Python therefore asks for `3`
(`docs/REFERENCE_DATA_LOOKUP_API_PROMPT.md` in the Python states it as the
contract). A code that is all digits loses its leading zeros, keeping one digit;
any other code is looked up as it came. This changes the lookup key only: a
`PID-3` or an XML document keeps the text that arrived. Found on 2026-12-23 by
running the Python's mapper beside this one. Before that this port asked for
`03`, which is a `404`, so **every PIMS message with a padded status would have
been retried and then dead-lettered** (§5.10.3); every test used `3`. Test:
`a_padded_nhs_status_is_looked_up_without_its_zeros`. See
[`docs/upstream/hl7apy-fidelity-not-installed.md`](../docs/upstream/hl7apy-fidelity-not-installed.md).

§5.10.2 **A blank target code means "leave the field unset".** The lookup
returns `""` for it and the pattern is not applied to `""`. For `PID-16.1`,
`PID-22.1` and `PID-32` nothing is written. For `PID-8` the empty value **is
written**, because §5.3 has already copied the untranslated PIMS code and
skipping the write would send it to the eMPI. (`c1d2a74`'s fix in
`04b30e7`: gender `I` maps to `U`, but a deliberately blank gender row must
clear the copy.)

§5.10.3 **A lookup that fails fails the transform**, so §1.7 holds the
message and everything behind it on the session. The error is a
`TransformError::Field` at the `PID` field, whose text names the **dataset**
and the failure and carries **neither the source code nor the target code**
(deviation: upstream interpolates both; the source of `PID-16`/`PID-22` is
free text from a clinical message, `index.md` §0.8). These are the failures:

1. the base URL is unset (`LOOKUP_SERVICE_URL`);
2. the request fails, or every retry does;
3. `404` with `key_not_found`: no mapping;
4. any other status but `200`, or no token to ask with;
5. a body that is not JSON, or has no string `value`;
6. a non-blank target code that does not match the pattern above.

§5.10.4 **The request** is
`GET {base}/api/v1/lookup/pims_to_mpi_codes?key.code_type=<code_type>&key.pims_code=<code>`,
made by the client of [`20-lookup-service.md`](20-lookup-service.md) §13, whose §13.2
gives the variables, the older `REFERENCE_DATA_API_` names among them. The `value`
is trimmed.

§5.10.4a **Signing in.** The lookup service takes a bearer token or Easy Auth and
nothing else (`20-lookup-service.md` §12), so where its authentication is on this
transformer needs `LOOKUP_SERVICE_AUDIENCE` and an identity with the `Lookup.Reader`
role. Until upstream `#518` it could only send `X-API-Key`, which was a gap in both
(`docs/upstream/pims-lookup-auth-mismatch.md`).

§5.10.5 Retries, the time allowed and the blocking of the worker are
`20-lookup-service.md` §13.5.

### §5.11 Egress properties

§5.11.1 PIMS overrides §1.3.3: the outgoing properties are the incoming ones
with `MessageType` set to the **transformed** `MSH-9.2` (`A28`, `A31` or
`A40`). The incoming `MessageType` is the source trigger (`A04`/`A08`), and
the transformed topic's subscriptions filter on the normalised one
(§5.1.1). Every other incoming property is carried through, and the incoming
map is not modified. With no incoming properties the result is
`{MessageType: ...}` alone.

### §5.12 Topics

§5.12.1 The PIMS flow is on topics end to end in Compose (`04b30e7`): the
server publishes `local-inthub-pims-hl7-input`; the transformer reads it
through `local-inthub-pims-transformer-sub`, publishes
`local-inthub-pims-hl7-transformed` (session `pims-to-mpi`); and a dedicated
`hl7-sender` reads that through `local-inthub-pims-mpi-sender-sub`. The
transformer's topic ingress and egress are `02-configuration.md` §5.2's; no
code is specific to PIMS. The server's `pims` flow gets the standard routing
set (`07-hl7-server.md` §6.2), whose `MessageType` is the source `MSH-9.2`,
which is all upstream's `build_pims_properties` adds, so nothing in
`hl7-server` changes.

---

## §6 Tests

§6.1 Unit: every row of §3, §4 and §5, driven from a minimal message that
isolates the field under test.

§6.2 Unit: §3.4, §3.6 and §5.6, including every failure case and the exact
error text.

§6.3 Unit: §4.3.2's health-board table, including the unmapped case leaving
the field unset.

§6.4 Unit: §5.1.1's trigger table, including the catch-all.

§6.5 Unit: §5.3.1 and §5.3.2's guard conditions — right `CX.5`, wrong
`CX.5`, empty `CX.1`, missing repetition.

§6.6 Golden: every message in `hl7_chemo_transformer/tests/chemo_messages.py`
and `hl7_pims_transformer/tests/pims_messages.py`, plus each flow's file in
`local/sample_messages/`, transformed and compared byte for byte against the
Python's output.

§6.6a Unit: every row of §5.10 and §5.11: a blank target leaves the field
unset and clears `PID-8`'s copy, each failure of §5.10.3, the request URL and
encoding of §5.10.4, the retry and status handling of §5.10.5 against a local
listener, and `MessageType` on the way out.

§6.6b **The audit text of §3.5 is not compared byte for byte**, because
§3.5.2 deviates. The corpus keeps the Python's captured text; the test asserts
that the same transformations are reported for the same fields with the same
verdict, and that neither value appears.

§6.6c Unit: §2.2.2e, §2.2.2f, §2.2.3 (including `IN1`/`IN2` order), §2.2.4 in
each transformer that refuses, §5.3.2b and §5.6.2; and, per
[`index.md`](index.md) §0.8.4, that no date reaches the text of §3.4, §3.5 or
§5.6.

§6.7 Integration: the runtime of §1, asserting that the outgoing message
carries the incoming application properties unchanged (§1.3.1), and that a
transform failure abandons rather than completes (§1.7).

---

## §7 WDS → WIS (`hl7-wds-transformer`)

Reference implementation:
`Integration-Hub-Beta/transformers/hl7_wds_transformer/` (upstream, after
`9e797ac`). Implemented by `crates/hl7-wds-transformer`.

§7.1 The transformer is a **filter**, not a mapping. `MSH-9.2` of the
**flat** re-parse (§5.0's reason applies: group detection hides `MSH-9`
components from some structures) is trimmed and compared **case-sensitively**
with `A28` and `A31`.

§7.2 A message whose trigger is one of those two is returned **unchanged**:
the output is the re-parsed message's ER7. It stays ER7 because the
downstream `soap-sender` (`envelope_format = wis`) converts ER7 to v2 XML
and wraps it; converting here too would do the conversion twice.

§7.3 Any other trigger, including an empty one, is a transform error whose
text is, byte for byte,

```
WDS transformer: unsupported trigger event '{trigger}'. Allowed: A28, A31.
```

The message is dead-lettered under §1.6a, reason **`UnsupportedTriggerEvent`**.
Until upstream `#500` (2026-12-08) both versions abandoned it, so it was tried
until its deliveries ran out while the session waited, and the text ended
"Message will be dead-lettered." The trigger is a code, not patient data, and is
the one value this transformer ever puts in a message.

§7.4 Name `WDS` (audit text, §1.4 and §1.5). Configuration is
[`02-configuration.md`](02-configuration.md) §5 and nothing else.

§7.5 Tests: the Python's three cases (A28 and A31 pass, A08 is dead-lettered
with the trigger in the text) plus the empty trigger, a lower-case
`a28` (rejected: §7.1 is case-sensitive), and output equal to the re-parsed
input.

---

## §8 Core reference (`hl7-core-reference-transformer`)

Reference implementation:
`Integration-Hub-Beta/transformers/hl7_core_reference_transformer/`
(RISP → MPI). Implemented by `crates/hl7-core-reference-transformer`, over
`crates/wrds-service` (§9).

§8.1 **Scope filter.** `MSH-9.2` (trimmed) in `{A28, A31, A40}` is mapped;
anything else is returned **unchanged** and WRDS is not called. This is
defence in depth: the ingress queue is expected to carry nothing else.

§8.2 **Six fields, and only six, may change.** Everything else in the
message passes through byte for byte.

| Type string | Path | Replaced |
| --- | --- | --- |
| `Sex` | `PID-8` | the whole field |
| `Title` | `PID-5.5` | `XPN.5` only |
| `Language` | `PID-15.1` | `CE.1` only |
| `Marital Status` | `PID-16.1` | `CE.1` only |
| `Religion` | `PID-17.1` | `CE.1` only |
| `Ethnicity` | `PID-22.1` | `CE.1` only |

§8.3 **`PID` is located in the flat re-parse** (§5.0). A merge trigger
(`A40`) uses `ADT_A39`, which nests `PID` in a `PATIENT` group; the Python's
`.pid` shortcut silently returned an empty proxy for it, and every field read
as empty. Reading the flat message cannot make that mistake. A message with
no `PID` is returned unchanged with a warning; it is not an error. A message
in §8.1's scope with more than one patient is refused before WRDS is called
(§2.2.4): forwarding the second `PID` untranslated is what §8.6 forbids.

§8.4 **Empty rules.** A source field that is empty, or is the HL7 explicit
null (`""`), is left exactly as it is and takes no part in the lookup. A
field that *is* looked up but has no matching row, or whose `ToCode` is
empty, is **replaced with the empty value**.

§8.5 **One lookup per message.** If no field qualifies under §8.4, WRDS is
not called. Otherwise exactly one `GetResultSet` (§9) is made, filtered on
`FromSystem = MSH-3.1` and `ToSystem = MSH-5.1`, retrieving `FromCode`,
`type` and `ToCode`, `ExactMatch` true, against `WRDS_LOOKUP_TABLE_NAME`.
Each field is then translated from the rows already fetched.

§8.5a **Codes from the lookup service** (`CODE_TRANSLATION_SOURCE=lookup`, upstream
`#530`). Each field that qualifies under §8.4 is one request to the client of
[`20-lookup-service.md`](20-lookup-service.md) §13, for `LOOKUP_TABLE_NAME` with the
positional key `(reference type, code)`. The table is for one pair of systems, so
§8.5's `FromSystem` and `ToSystem` are not used. `key_not_found` clears the field, and
so does a row whose value is blank, as §8.4 does for WRDS. **Every other failure is
§8.6's, a missing table included:** a mistyped table name would otherwise clear the
fields of every message.

§8.6 **A lookup failure is a transform error** (§1.6, row 1): the message is
abandoned and retried. A message is never forwarded with codes that were
meant to be translated and were not. The error text names the failure class
(timeout, HTTP status, fault, unparseable), never a field value.

§8.7 **Configuration**, in addition to
[`02-configuration.md`](02-configuration.md) §5:

| Variable | Type | Default | Meaning |
| --- | --- | --- | --- |
| `CODE_TRANSLATION_SOURCE` | `wrds` or `lookup` | `wrds` | Where codes come from, in any case. Only the chosen one's variables are read |
| `LOOKUP_TABLE_NAME` | string | — | **Required** for `lookup` |
| `LOOKUP_SERVICE_URL` | url | — | **Required** for `lookup`. The client's other variables are in `20-lookup-service.md` §13.2 |
| `WRDS_ENDPOINT_URL` | url | — | **Required** for `wrds`. The SOAP POST endpoint. |
| `WRDS_TIMEOUT_SECONDS` | u64 | `30` | Whole-request timeout; positive. |
| `WRDS_CLIENT_CERT_PATH` | path | *(unset)* | One PEM file holding the client certificate chain and its private key, for mTLS. |
| `WRDS_LOOKUP_TABLE_NAME` | string | `FioranoCodeTranslation` | |
| `WRDS_LOCAL_FIXTURE_PATH` | path | *(unset)* | §9.6. Local testing only. |

§8.7a **One transformer, several flows.** These change the mapping for one
deployment. Unset, or blank, each leaves RISP → MPI as §8.1 to §8.5 describe it:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SUPPORTED_TRIGGER_EVENTS` | `A28,A31,A40` | The triggers of §8.1 |
| `SUPPORTED_REFERENCE_TYPES` | all six | The rows of §8.2 to translate, by type string, in any case. The others keep the values they came with. An unknown name is a startup failure |
| `WRDS_FROM_SYSTEM` | `MSH-3.1` | `FromSystem` of §8.5 |
| `WRDS_TO_SYSTEM` | `MSH-5.1` | `ToSystem` of §8.5 |
| `TARGET_RECEIVING_APP` | *(unchanged)* | Written to `MSH-5.1` |
| `TARGET_RECEIVING_FACILITY` | *(unchanged)* | Written to `MSH-6.1` |

The two targets are written after the lookup, which reads `MSH-5.1`, and to every
message in scope, including one with no `PID` or nothing to translate. WDS → CDR
sets `A28,A31`; `Sex,Title`; systems `129` and `100`; and `370` for both targets. Upstream `#523` and the flow settings before it.

§8.8 Name `CoreReference`. Tests: the Python's mapper and transformer cases
(all six translated; unrelated fields untouched; one lookup with the right
filters; all-empty skips the call; explicit null untouched; no row clears the
field; no `PID` unchanged; out-of-scope passes through), plus a merge trigger
whose `PID` is nested (§8.3), and a WRDS failure abandoning the message. For §8.5a,
`tests/lookup.rs` runs WDS → CDR against the real `lookup-service` over a socket: codes
translated, an unknown and a blank one cleared, a missing table and an unreachable
service refused.

---

## §9 `wrds-service`

Reference implementation: `Integration-Hub-Beta/shared_libs/wrds_service/`.
Implemented by `crates/wrds-service`, a library with no binary.

§9.1 A client for the WRDS (Welsh Reference Data Service) `GetResultSet`
SOAP 1.1 operation. It is unrelated to `soap-sender`.

§9.2 **Request.** `POST` to the endpoint with
`Content-Type: text/xml; charset=utf-8`, no `SOAPAction`, a body of
`soap:Envelope/soap:Body/GetResultSetRequest` in
`http://www.wales.nhs.uk/namespaces/MessageRelease2`, holding one
`AttributeValuePair` per filter, a `LookupTable`, one `AttributeToRetrieve`
per requested name, and `ExactMatch` as `1` or `0`. Every name and namespace
sits in `http://www.wales.nhs.uk/nrds`. Text is escaped for `&`, `<` and `>`.

§9.3 **Response.** Any status other than `200` is an error. The body is
parsed with a reader that **refuses a DTD** (no entity expansion, no
external reference; the Python used `defusedxml`). A SOAP `Fault` is an
error carrying its `faultstring`. Otherwise each `Row` of
`GetResultSetResponse` becomes one map from `Attribute/Name` to `Value`
(empty when absent); a pair with no name is skipped.

§9.3.1 **A non-`200` status is never parsed**, so a SOAP fault returned with
status `500` surfaces as the HTTP-status error, not as a fault. This is the
Python's behaviour (`wrds_service.py`: the status check raises
`WRDSServiceError("... returned HTTP n")` before the body is read, and the
fault branch is reachable only from a `200`). Verified against upstream
2026-11-04; `wrds-service` matches, and a change here would be a deviation.

§9.4 **Translation is client-side.** `to_code(rows, from_code, type)` returns
the `ToCode` of the **first** row whose `FromCode` equals `from_code` and
whose `type` equals `type`, comparing attribute **names** case-insensitively
(WRDS returns the requested `type` back as `Type`) and values exactly. No
match, or an empty `ToCode`, is the empty string.

§9.5 **Errors** are one type with a class (timeout, connection, HTTP status,
fault, malformed, fixture). None carries a value from a request or a row.
HTTPS uses the workspace trust roots (`ihb-tls`) and, when a client
certificate is configured, presents it. Plain `http` is allowed, for tests.

§9.6 **Fixture mode.** With a fixture path set, `get_result_set` reads that
file as a response body (§9.3) and makes no network call; the filters are
not applied. An unreadable file is an error.

§9.7 Tests: the Python's service tests (envelope contents, escaping, row
parsing, fault, non-200, timeout, DTD refused, case-insensitive `to_code`,
fixture mode), plus a round trip against a local listener.

---

## §10 LIMS WRRS classifier (`hl7-lims-wrrs-transformer`)

Reference implementation:
`Integration-Hub-Beta/transformers/hl7_lims_wrrs_transformer/` (upstream
`#418`, `#429`, `#431`, after `9e797ac`). Implemented by
`crates/hl7-lims-wrrs-transformer`.

§10.1 **It classifies; it does not transform.** An inbound LIMS `A31`/`A40`
is published **unchanged** once for every rule it satisfies, to a topic
whose subscriptions filter on the application property `MappingType`. It is
therefore *not* a [`Transformer`](#1-the-runtime): §1 is strictly one message
in and one message out, and this service is one in and N out. It runs the shared
receive loop ([`03`](03-message-bus.md) §5) with its own handler, and reuses the
configuration of
[`02-configuration.md`](02-configuration.md) §5 (topic ingress, topic
egress).

§10.2 **Rules.** The trigger event is `MSH-9.2` (trimmed), **not** `MSH-9.3`.

| `MappingType` (default) | Rule |
| --- | --- |
| `LIMS_NHS_ID_UPDATE` | `MSH-9.2` is `A31` or `A40`, and **one** `PID` has `PID-3` identifiers whose assigning authority is both `NHS` and `328` (§10.3) |
| `ADT_A40` | `MSH-9.2 = A40`. `MRG` is not required here; a missing one is the mapping stage's to refuse |

Rules are evaluated in that order and the result keeps it, so an `A40` with
both authorities yields `[LIMS_NHS_ID_UPDATE, ADT_A40]`. An empty result is
an unsupported message (§10.5).

§10.3 **Authority codes.** Every `PID` segment is considered, wherever it
sits (`ADT_A39` nests it in a patient group). Both authorities must appear
within the **same** `PID`: `NHS` on one patient and `328` on the other does
not satisfy the rule. Within a `PID`, each `PID-3` repetition contributes
the first subcomponent of every component **after the first** (`CX.1` is
the identifier, never an authority, so an identifier value of `328` does not
count). Components rather than `CX.4` alone, because the REST ingress
publishes `xml_to_er7` output, which drops empty components:
`1^^^NHS^NH` arrives as `1^NHS^NH`. Matching is exact, never a substring.
The accepted trade-off of the compacted layout is that an `NHS` or `328`
sitting in another `CX` component (type, facility) is also accepted.

§10.4 **Output.** Per matching rule, one message:

- body: the inbound body, byte for byte;
- session: `EGRESS_SESSION_ID`;
- application properties: **every inbound property**, then `MappingType`,
  `ProcessingId` (a new UUID per path) and `OriginalMessageId` (the inbound
  Service Bus `message_id`, else `MSH-10`);
- Service Bus `message_id`: `{OriginalMessageId}-{MappingType}`. Used only
  for duplicate detection. Two paths of one message must not share an id, or
  the broker drops the second.

§10.5 **Dead letters.** The message is dead-lettered (not abandoned: it
can never succeed, and retrying burns the delivery count) and the batch
continues:

| Case | Reason | Description |
| --- | --- | --- |
| Body not valid UTF-8, or not parseable as ER7 | `Invalid HL7 message` | message id and correlation id, no payload |
| No rule matched | `Unsupported message type` | trigger event, message id, correlation id |

Both also raise `MESSAGE_FAILED`. The trigger event is a code, not patient
data; no other message content appears in a description or a log line.

§10.6 **Partial failure.** Each path is sent independently, so a failed
send does not stop the others. If **any** path failed, the inbound message is
abandoned (with everything behind it, §1.7) and redelivered. Because §10.4's
ids are deterministic, a path already published is dropped on redelivery,
**provided the classified topic has duplicate detection on**. The local
emulator caps its history window at `PT5M` (`#431`: a longer window crashed
the emulator on start-up).

§10.7 **Configuration**: [`02-configuration.md`](02-configuration.md) §5,
with a topic ingress and `EGRESS_TOPIC_NAME` **both required**, plus

| Variable | Default | Meaning |
| --- | --- | --- |
| `MAPPING_TYPE_NHS_ID_UPDATE` | `LIMS_NHS_ID_UPDATE` | Must match the subscription filter |
| `MAPPING_TYPE_A40` | `ADT_A40` | Must match the subscription filter |

Blank is the default. Equal values are a startup failure. `MAX_BATCH_SIZE`
defaults to **1** here (the Python's `config.ini`), not 100: each inbound
message may fan out to several sends, and one message per receive keeps a
partial failure's blast radius to one message.

§10.8 Tests: every classifier case of the Python (`A31` both authorities;
`A40` both rules in order; `A40` without NHS; `A40` with no `MRG`; `A31`
missing either authority; `A04` with both; no `PID`; authorities split
across patient groups; custom `MappingType` values), the compacted
`xml_to_er7` layout for each, an identifier value of `328` or `NHS` under
another authority, one repetition per authority; the processor cases
(single path, two paths with distinct `ProcessingId` and ids, inbound
properties preserved, `MSH-10` fallback, unsupported, unparseable, invalid
UTF-8, one failed path not stopping the other and the message being
abandoned, a retry reusing the same ids); the configuration cases.

---

## §11 LIMS TRRR mapper (`lims-trrr-mapper`)

Reference implementation: `Integration-Hub-Beta/transformers/lims_trrr_mapper/`
(upstream `#467`; the mapping itself is `#458`'s `identifier_mapper.py`, moved
here from `db_sender_trrr`). Implemented by `crates/lims-trrr-mapper`.

§11.1 **It maps once, so the senders need not.** A LIMS `A31`/`A40` is read
from a filtered subscription on the LIMS topic and mapped to the parameters of
one TRRR stored procedure, which are published as **JSON** to the TRRR mapped
topic. The per-board `db-sender` instances
([`10-senders.md`](10-senders.md) §7.10) read that topic and only execute the
procedure; before `#467` each ran the HL7 mapping itself, once per board.
Like §10 it is not the §1 runtime (the body is replaced, not transformed
field by field); it runs the shared receive loop with its own handler, and
borrows the shared configuration.

§11.2 **Configuration**: [`02-configuration.md`](02-configuration.md) §5,
with a topic ingress and `EGRESS_TOPIC_NAME` **both required**, and

| Variable | Default | Meaning |
| --- | --- | --- |
| `TRRR_MAPPING_TYPE` | **none: required** | `NHS_ID_UPDATE` or `MERGE`, case-insensitive. Each deployment of this image is one or the other, and silently picking one would publish the wrong request type; anything else is a startup failure |
| `EGRESS_SESSION_ID` | **none: required** | The senders' subscriptions are session-enabled and every sender locks this exact value; a missing or different one would leave the requests stuck. Locally `lims-trrr-mapped` |
| `MAX_BATCH_SIZE` | `10` | Upstream's `or 10`; not the shared 100 |

Two instances run, because an `A40` is mapped by **both**: the NHS-ID mapper
(subscription filter `MessageType IN ('A31','A40') AND SourceSystem = '328'`)
and the merge mapper (`MessageType = 'A40'`). `WORKFLOW_ID`, `MICROSERVICE_ID`,
`HEALTH_BOARD` and `PEER_SERVICE` default to `lims-to-trrr`, `lims_trrr_mapper`,
`SHARED` and `TRRR`, as upstream's do. They were required here until 2026-12-24
(`02` §5.0).

§11.3 **The mapping** (`mapping.rs`; unchanged from `#458`, so this clause is
`10-senders.md` §7.10 as it stood, moved). A pure function from a message to
one request, or to a refusal.

| `TRRR_MAPPING_TYPE` | Accepts | Fields published |
| --- | --- | --- |
| `NHS_ID_UPDATE` | `A31`, `A40` | `LIMSIdentifier`, `NewIdentifier`, `NewIdentifierAssigningAuthority` (`NHS`) |
| `MERGE` | `A40` | `OldIdentifier`, `OldIdentifierAssigningAuthority`, `NewIdentifier`, `NewIdentifierAssigningAuthority` |

For `NHS_ID_UPDATE` the LIMS identifier is the `PID-3` repetition whose
authority is **`328`** for an `A31`, and **`MSH-3.1`** for an `A40` (so one
mapping serves several sending systems); the NHS number is the repetition with
authority `NHS`. `MERGE` pairs `MRG-1` with the `PID-3` of the same authority.
(§11.3.1 and §11.3.2 settle a repeating `MRG-1` and an unchanged identifier.)
An authority is `CX.4.1` only (never the compacted `ID^AUTH` layout of
`10` §7.8), authorities compare **exactly** (not case-insensitively), and an
identifier is **never trimmed**, so a leading zero or a padded value arrives
unchanged. ER7 and HL7 v2 XML are both read; in XML `PID.3` is scoped to
`<PID>`. Both `NHS_ID_UPDATE` and `MERGE` refuse messages with more than one
`PID` or `MRG` segment. An `A40` with no `NHS` identifier is refused by
`NHS_ID_UPDATE` and still merged.

§11.3.1 **A repeating `MRG-1`.** Repetitions with no identifier are ignored.
One that remains is the superseded identifier, whatever its authority. With
several, it is the one whose authority is the sending LIMS, `MSH-3.1` (the
rule `NHS_ID_UPDATE` already uses for an `A40`); when none is, or when several
are and their identifiers differ, the message is refused with `Ambiguous old
identifier`. This is a **deviation**: upstream takes the first repetition. An
`MRG-1` of an NHS number followed by the LIMS number was published as a merge
of the NHS number into itself, and the LIMS record it was sent to merge was
left alone with nothing logged.

§11.3.2 **A merge of an identifier into itself is refused** with `Old and new
identifiers are the same`, compared after trimming, because SQL Server's
`=` ignores trailing blanks. It asks the board to supersede the
patient's only live identifier. Also a **deviation**.

§11.3.3 **HL7's explicit null is a missing identifier.** `""` in `CX.1` or
`CX.4.1`, of `PID-3` or `MRG-1`, in ER7 or in XML, counts as blank.
It was published as an identifier whose text is two quote characters.
§11.3.1 to §11.3.3 were found by audit, 2026-12-22.

§11.4 **Logging.** Only the `MSH` is read for logging (`msh.rs`, the
extractor of `10` §7.5): a `PID` never reaches a log line or an event.

§11.5 **Output.** One message per input: the JSON object of §11.3 as the body,
the egress session of §11.2, and **no Service Bus `message_id`** (unlike §10.4:
an `A40` is mapped by two mappers into one topic, and a shared id would let
duplicate detection drop the second request; upstream has reused the inbound id
since `#488`, for tracing, and this does not: the correlation id already traces
it). The inbound
application properties (correlation id, trace context) are forwarded, then
`MessageControlId` (`MSH-10`) is set and `MessageType` is set **only if the
inbound had none** (an `A40` stays `A40`), so a sender can log a request
without its body. The inbound message is completed only after the publish.

§11.6 **Failures.** A message that cannot be mapped can never succeed on
redelivery, so it is **dead-lettered** with reason **`MappingFailed`**, the
description being one of `Empty message body`, `Malformed XML message`,
`Unsupported trigger event: {MSH-9.2 or UNKNOWN}`, `Multiple patient groups are not supported`, `Missing old identifier`, `Ambiguous old identifier`,
`Old and new identifiers are the same`, `Missing old assigning authority`, `Missing new identifier`, `Missing sending LIMS
authority`, `Missing LIMS identifier`, `Missing NHS identifier` (none contains
an identifier). A body that is not UTF-8 is dead-lettered as `InvalidEncoding`
(upstream raises `UnicodeDecodeError` out of the handler). A **failed
publish abandons** the message, and everything behind it in the batch (§1.7),
for redelivery: publishing is the only side effect, so a retry is safe, and a
message whose request was not published is never completed.

§11.8 **CAV PMS merges** (upstream `#488`, `578a829`). The same image with
`TRRR_MAPPING_TYPE=MERGE` on a subscription of the PMS topic filtered to `A40`
from `140`, publishing to a topic of its own that one `db-sender` reads. Local
profile `cav-pms-to-trrr`. No code differs. Upstream deploys it to dev only.

§11.7 Tests: every mapping case of `#458` (kept, moved with the code), the
JSON field names and count for both types (the contract with
`10` §7.10), the processor cases (published into the session with the
forwarded and added properties and no message id; merge carries
`OldIdentifier`; `MessageType` filled only when absent; unmappable
dead-lettered with nothing published; failed publish abandons; invalid UTF-8;
a dead letter not stopping the batch), the configuration cases (no default
mapping type, session required). **Not run** against a broker.
