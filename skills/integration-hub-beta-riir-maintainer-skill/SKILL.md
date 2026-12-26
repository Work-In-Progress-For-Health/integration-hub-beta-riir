---
name: integration-hub-beta-riir-maintainer-skill
description: Use when changing, reviewing, releasing or steering the Rust Integration Hub Beta — implementing or amending a spec clause, porting an upstream Python change, triaging an audit, upgrading dependencies or the toolchain, or deciding whether work is done. Encodes the repository's non-negotiable rules, the gate, and the judgement calls maintainers make.
---

# Maintaining Integration Hub Beta (Rust)

A Rust rewrite of a live NHS Wales clinical integration system. Its
failures are lost or duplicated clinical messages and patient data in logs,
so the rules below are not style.

## The rules

1. **`spec/` is the source of truth.** Code implements a clause; where they
   disagree the code is the defect. Change the spec only deliberately, and
   record why and the evidence. Cite clauses in rustdoc and test names as
   code spans (`§5.4`).
2. **Patient data never reaches a log**: not a log line, error, span, metric
   dimension or HTTP body. Errors carry a structural path and a reason. Reply
   text from a downstream system is allow-listed (ACK codes, FHIR
   `severity/code`), never echoed.
3. **Never acknowledge what was not delivered.** A failed forward returns no
   ACK; a failed batch abandons its unattempted tail; an undecodable body is
   refused, never treated as empty.
4. **External arithmetic never panics, wraps or invents a number**
   (`checked_*`, `try_from`; `spec/17` §2.4a).
5. **Run it, then say it works.** Every change passes `cargo xtask gate`,
   run exactly, not piped through `head`. Say plainly what was not run (the
   live tiers, real Azure).

## The gate and the tiers

```sh
cargo xtask gate                 # fmt-check, clippy, checked-arithmetic,
                                 # test-pauses, nextest, doctest, doc,
                                 # verify-dictionaries, verify-pipelines,
                                 # verify-containers, deny
cargo xtask gate --tier smoke    # static checks, clippy, --lib tests
cargo xtask gate --tier smoke --changed  # changed-crate smoke
cargo xtask gate --tier stack    # emulator + SQL Edge suites
cargo xtask gate --tier flows    # Compose profiles, one at a time
cargo xtask fmt                  # never `cargo fmt --all`
make ci-minimum-supported-rust-version   # MSRV (N-2) and N-1
```

Other tasks: `msrv`, `check-arithmetic`, `check-pauses`,
`verify-pipelines`, `build-dictionaries`, `stack`, `schedule`,
`install-hooks`.

## Judgement calls

- **A test that pins a known defect** (`spec/06` §9.4.1) fails when the
  dependency fixes it. Promote, do not weaken.
- **A fixed pause in a test** must be a loop, a paused clock, or annotated
  `pause-ok: <reason>` (`check-pauses`, `spec/17` §5.3.1).
- **Integration tests** are one `tests/main.rs` binary per crate
  (`spec/17` §4.3a); feature-gated live suites stay separate targets.
- **TLS** is built only on `ihb_tls::provider()` (`aws-lc-rs`, post-quantum
  hybrid first; `spec/17` §8.2a), never the process default.
- **Dependency majors** are taken one at a time and kept only if every
  golden test still matches the Python. The `hl7-2` family's majors change
  transform output and are held (`tasks.md`).
- **Upstream Python changes** are ported where a Rust counterpart exists and
  recorded in `docs/upstream-sync-2026-10.md`; a deliberate skip is
  recorded too.
- **An audit** becomes prioritised tasks in `tasks.md` (clinical risk
  first), each self-contained, and the audit file is then removed.
- **A deviation from the Python** goes in `plan.md` §9 and
  `docs/deviation-sign-off.md`; the Hub team signs it off, not us.

## Releasing

Every crate is `publish = false`: nothing goes to crates.io. Services ship
as container images built by `pipeline-ado/`. A version bump is
`[workspace.package] version` in `Cargo.toml`.

## Where things are

| Need | Read |
| --- | --- |
| Rules for any agent | `AGENTS.md`, `agents/` |
| What is done, what is next | `tasks.md` |
| Why the Rust differs | `plan.md` §9 |
| Crate map | `agents/workspace.md` |
| Tests and isolation | `agents/testing.md`, `spec/17` |
| Local CI | `spec/21-local-ci.md` |
