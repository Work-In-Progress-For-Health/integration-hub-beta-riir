# 21 — Local CI

How much of the gate runs on a developer's machine, how that run is
recorded, and where it must stop.

The evidence, the options considered and the options rejected are in
[`docs/local-ci-assessment.md`](../docs/local-ci-assessment.md). This file
holds only what the implementation MUST do. It extends
[`17-testing-and-quality.md`](17-testing-and-quality.md) §9 and does not
change what the gate *is*; it changes where it can run and how a run is
evidenced.

---

## §1 One definition of the gate

§1.1 There MUST be exactly one definition of the gate, and it MUST be code:
`cargo xtask gate`. Git hooks, a developer at a terminal, the hosted
workflow and any future runner all call it. None of them lists the steps.

§1.2 This replaces three hand-maintained lists that already disagree
(`17-testing-and-quality.md` §1, `.github/workflows/gate.yml`, `AGENTS.md`):
the first passes `--all-features` and omits `verify-pipelines`, the second
does the reverse, and the third differs from both. A list in prose or YAML
cannot be checked against the others; a task can.

§1.3 `cargo xtask gate` MUST run its steps in `17-testing-and-quality.md`
§1's order (cheapest first), MUST stop at the first failure by default, and
MUST accept `--keep-going` to report every failing step in one run.

§1.4 The task MUST use `cargo xtask fmt-check`, never `cargo fmt --all`
(`17-testing-and-quality.md` §1.0).

## §2 Tiers

§2.1 The gate has tiers, so a developer can run the cheap ones often and the
expensive ones when it matters:

| Tier | Name | Runs | Needs | Typical time |
| --- | --- | --- | --- | --- |
| 0 | `fast` | `fmt-check` | nothing | seconds |
| 0.5 | `smoke` | `fmt-check`, `check-arithmetic`, `check-pauses`, `clippy --all-targets --all-features -- -D warnings`, and `--lib` unit tests (`cargo nextest --profile smoke`, or `cargo test --lib` when `IHB_NEXTEST=0`) | a toolchain | seconds |
| 1 | `gate` | §1's steps (the tests under `cargo nextest`, §2.4), `cargo xtask check-arithmetic` (`spec/17` §2.4a), `cargo xtask check-pauses` (`spec/17` §5.3.1), `cargo doc`, `verify-dictionaries`, `verify-pipelines`, `cargo deny`; MSRV `check` when `Cargo.toml`, `Cargo.lock` or `rust-toolchain.toml` changed since the merge base | a toolchain | minutes |
| 2 | `stack` | the `emulator` and `sqlserver` feature tests (`17-testing-and-quality.md` §9.2) | Podman; `cargo xtask stack up` | ~5 min |
| 3 | `flows` | each `ihb-e2e` flow, **one Compose profile at a time** | Podman | ~4 min per flow, cold |

`--changed [BASE]` narrows tier `smoke` (`cargo xtask gate --tier smoke --changed [BASE]`)
to crates affected by changes relative to `BASE` (or the working tree plus
merge-base/`HEAD~1` when `BASE` is omitted), skipping Cargo work for docs-only
edits and escalating to the full workspace on `xtask` or shared manifest,
toolchain, or config edits; see
[`spec/tests/optimizations/index.md`](tests/optimizations/index.md).

Times are measurements from 2026-11-04 on an M4 Max under load, not
requirements.

§2.2 Tier 3 MUST run profiles sequentially. The Service Bus emulator has a
hard connection quota (`14-buswatch.md` §6.1); several profiles at once
exhaust it and the broker then refuses new connections with an error that
names none of this.

§2.3 Tier 1 MUST NOT depend on tier 2 or 3. A machine without Podman can
still run the gate; the record (§3) says which tiers ran, so a missing tier
is visible rather than silently green.

§2.4 Tier 1's `test` step MUST run under `cargo nextest run --workspace`,
and a separate `doctest` step MUST run `cargo test --workspace --doc`,
because nextest does not run doctests. `cargo test` runs one test binary at
a time; on 2026-11-23 it took about 133 s of wall time for 35 s of CPU where
nextest took about 47 s for the same 2,044 tests. The tests are unchanged and
none is skipped. `cargo-nextest` is a prerequisite of the gate
(`cargo install cargo-nextest --locked`); without it the `test` step fails
with cargo's own "no such command" message.

§2.5 By default, `cargo xtask gate` runs cargo in a clean-room environment:
`RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, `CARGO_BUILD_RUSTC_WRAPPER` and
compiler-cache wrapper shim directories (such as `kache` and `sccache`) on
`PATH` are stripped so ambient wrappers do not interfere with timings or
locking. Set `IHB_KEEP_CACHE=1` to keep an ambient wrapper active.

§2.5.1 **rustup's `cargo` MUST come first on that `PATH`**, when it is
installed. Removing a shim can uncover another `cargo`: Homebrew's ignores
`rust-toolchain.toml`, so the gate silently used a compiler nobody pinned, and
it rejects `+1.98`, so the MSRV step failed with `no such command`. It also has
no `llvm-tools`, which broke `make test-coverage`; the scripts in `bin/` follow
the same rule. Found on 2026-12-22. The record (§3.1) names the compiler found
on this `PATH`, not on the caller's.

## §3 The evidence of a run

§3.1 Every run of tier 1 or above MUST write
`target/gate/<commit-sha>.json` containing at least: the commit sha; whether
the working tree was clean (a dirty tree MUST be recorded as dirty and MUST
NOT be posted as a status); each tier attempted with its result and duration;
the toolchain and MSRV versions; the host OS and architecture; and the time.

§3.2 The file MUST contain no message content, no connection string and no
secret. The `sqlserver` tier reads `MSSQL_SA_PASSWORD`; it MUST NOT be
echoed into the record or the log.

§3.3 `cargo xtask gate --post` MAY publish the result as a GitHub commit
status named `local/<tier>` (`gh api repos/{owner}/{repo}/statuses/{sha}`).
It MUST refuse when the tree is dirty, when the commit is not the one
checked out, or when the tier failed.

§3.4 **A local status is self-attested.** Anyone holding a token can post
one. It is therefore evidence for a small trusted team and MUST NOT be the
only control on a release branch: the hosted `gate` job stays required until
the local record has a history that justifies relaxing it, and that decision
is a deliberate change to this clause, not a drift.

## §4 What stays hosted

§4.1 **A release artifact MUST NOT be built on a developer machine.** Images
that reach the Azure Container Apps estate are built by the Azure DevOps
pipelines (`18-deployment.md` §6) in a clean, attributable environment.
Local CI replaces the *gate*, not the *release*.

§4.2 Local CI does not change `pipeline-ado/` or `cargo xtask
verify-pipelines`.

§4.3 Hosted workflows SHOULD run on pull requests and pushes to the default
branch, not on every push to every branch, once the local record exists: the
local gate has already run on the commit the developer is pushing.

§4.4 A third-party action MUST be pinned to a commit, with its version in a
comment. A tag can be moved to different code by whoever controls it. Workflows
MUST ask for `contents: read` only, and MUST NOT leave the checkout credential
behind. `.github/dependabot.yml` proposes the updates.

## §5 Self-hosted runners

§5.1 A self-hosted runner MUST NOT be registered against a repository that
accepts pull requests from forks, which includes every public repository. A
workflow run from a fork executes the contributor's code on the runner's
machine.

§5.2 Where a self-hosted runner is used on a private repository it SHOULD be
ephemeral, and it MUST NOT hold credentials beyond the job's own.

§5.3 A design MUST NOT depend on self-hosted runner minutes being free: the
announced $0.002 per minute charge was postponed, not withdrawn, and has no
new date.

## §6 The container runtime

§6.1 The stack helpers MUST wait on a real connection, never on a port
(`17-testing-and-quality.md` §9.2.1e).

§6.2 A helper that starts Compose MUST NOT assume `podman compose` works. On
the machine this was written on it fails because `podman machine list`
reports an unknown machine state; the standalone `podman-compose` works.
The helper MUST detect which is usable, and say which it used.

§6.3 `podman-compose` rewrites a single-argument `["CMD", "<path>"]`
healthcheck to `CMD-SHELL`. The images are distroless and have no shell, so
every service then reports unhealthy. A helper that waits on container
health under `podman-compose` MUST wait on a connection instead (§6.1) or
the healthcheck MUST be written so it survives the rewrite.

§6.4 `cargo xtask stack up|down|status` is that helper (P10.5). `up` tries
`podman compose` then `podman-compose`, prints which it used, starts only
`sb-emulator` and `sqledge`, and waits until the database answers a TDS
pre-login and the broker echoes the AMQP header (§6.1: a protocol answer,
never a port or a health state; §6.3 is why not the latter). `down` is best
effort. Tier 2 refuses to start unless both answer, with the command to run.
Verified on 2026-11-17: `up` in 31 s on the machine where `podman compose`
works; tier 2 then passed against it (781 s, including the `buswatch`
emulator tests that flaked on the hosted runner). **Not verified:** the
`podman-compose` fallback, because `podman compose` works here (the helper
and its choice are unit-tested; the machine of §6.2 is not this one).

§6.4a **A broker that answers has not finished starting.** The emulator speaks AMQP
first and then makes its queues and topics, in the order of its configuration. *Seen
2026-12-24:* a test run straight after `up` was told that a topic near the end of
the file "could not be found". So `up` also waits for the emulator's own line,
`Emulator Service is Successfully Up`.

## §7 Hooks

§7.1 `cargo xtask install-hooks` MUST set `core.hooksPath` to a committed
directory (`.githooks/`) whose scripts only call `cargo xtask`, and MUST
print what it changed. It MUST NOT modify global git configuration.

§7.2 The pre-commit hook runs tier 0 (`--tier fast`). The pre-push hook
invokes `cargo xtask gate --pre-push`, which defaults to `--tier smoke --changed`
(`IHB_PRE_PUSH_MODE=smoke|gate|off`) and deduplicates unchanged tree pushes
via a `git hash-object --stdin` fingerprint stored in
`target/gate/pre-push.stamp` (overridable via `IHB_PRE_PUSH_STAMP`;
`IHB_PRE_PUSH_NO_CACHE=1` disables the stamp cache).

§7.2.1 **The pre-push scope is what the push publishes**: every file changed since
the merge base with the branch's upstream (or `origin/main` for a new branch),
together with any uncommitted file. With no base to compare with, it is the
whole workspace. It MUST NOT be the uncommitted files alone, which is what
`--changed` means to a developer iterating: on 2026-12-22 a commit that did not
parse passed the hook, and was stamped as passed, because an untracked `.md` file
was present. The checks build the working tree, so with uncommitted changes the
hook says that it does not prove the commits pass alone.

§7.3 `git push --no-verify` remains available. The consequence is that no
`local/gate` status exists for that commit (§3), which is visible, rather than
the hook pretending to be a barrier it is not.

## §8 Defects this specification records

§8.1 **The hosted `emulator-backed` job had never passed** (fixed 2026-11-17,
hosted run 43984183339; see `tasks.md` P10.1). In every run
inspected on 2026-11-04 (five of the repository's ten) it fails at
`Start the local stack`: `podman compose` finds no Podman socket on the
runner (`unix:///run/user/1001/podman/podman.sock`). The emulator tier has
therefore had no hosted coverage. The fix is to start the user socket
(`systemctl --user enable --now podman.socket`) or to use the Docker Compose
that ships on the runner; either MUST be proven by a hosted run before this
clause is closed.

§8.1.1 **Getting past the socket exposed two more faults**, found by pushing
and reading the next failure rather than by guessing, on 2026-11-04:

1. The job then died with `No space left on device`: the stack's images and
   an all-features build of the workspace outgrow a standard runner's disk.
   The job now removes the large preinstalled toolchains it does not use.
2. `cargo test --workspace --all-features` also enables `ihb-e2e`'s `compose`
   feature, whose tests each tear down and bring up a whole Compose profile.
   Run in parallel, or beside the stack the job already started, they race
   each other's `compose down`. They are tier 3 (§2.2) and are excluded from
   the parallel emulator tier; the in-process chain
   (`cargo test -p ihb-e2e --features emulator`) runs on its own.

Every other suite ran green on the runner in that run: the `ihb-bus`
emulator tests (70 s), the SQL Server tests and the rest. That is the first
time the emulator tier has had a hosted record.

§8.1.2 **Tier 2 runs the live tests and nothing else** (2026-12-24). It was
`cargo test --workspace --all-features`, which ran again every test tier 1 had
just run. It now names the six crates that have live tests, and
`the_stack_tier_runs_every_live_test` reads the crates and fails when one is not
named. Tier 1's Clippy has `--all-features`, so a live test that no longer
compiles is found in tier 1; before, only tier 2 compiled them. On an M4 Max
the tier took 320 s, was 532 s, with the same 54 live tests.
The dashboard's `cosmos` tests are in no tier: they need a third service, and
are run by hand (`15-dashboard.md` §5.6.5).

§8.2 The three gate lists of §1.2 disagree. **Closed** (2026-11-17):
`gate.yml` calls `cargo xtask gate`, `AGENTS.md` and
`17-testing-and-quality.md` §1 point here, and `xtask`'s
`the_workflow_only_calls_the_task` fails if the workflow lists a step again.
The hosted `emulator` job still does its own environment setup (disk,
Podman's API service, the secret, the stack and its waits); that is the
runner, not the gate, and §6's helpers are not yet written (P10.x).

§8.3 One hosted `gate` run (24 August 2026) ran for 21,616 seconds before it
was cancelled. A hosted job SHOULD have a `timeout-minutes` well under the
default, so a hang costs minutes rather than six hours.

§8.4 **The Azure DevOps gate could not start.** Its Rust install step appended
to `$GITHUB_PATH` under `set -u`. Azure DevOps does not set that variable, and an
unset one ends the shell whatever `|| true` says. Found on 2026-12-22 by running
the lines in Bash, and removed: the `##vso[task.prependpath]` line beside it is the
Azure one. **Not verified** in a hosted Azure DevOps run. Its optional emulator
step now calls `cargo xtask stack up` and tier 2 (§6), like the hosted workflow.

## §9 Tests

§9.1 `cargo xtask gate` MUST have a test that its step list equals the list
`gate.yml` would run, so §1.2's drift cannot return. (If the workflow only
calls the task, this is the test that it does.)

§9.2 The record of §3 MUST be tested for: dirty tree refused for posting;
no secret in the file; a failing tier recorded as failing.

## §10 The nightly run

§10.1 `cargo xtask schedule install` writes a launchd user agent
(`~/Library/LaunchAgents/com.dhcw.integration-hub-riir.nightly.plist`) that
runs `cargo xtask schedule run` daily at 02:30 local time, at low priority.
`print` shows the plist without installing, `status` says whether it is
loaded, and `remove` unloads and deletes it. Installing is the user's act:
nothing else in this repository installs it, and it is **not installed** on the
machine this was written on (removed at the user's request, 2026-11-17).

§10.2 The plist names the repository and a login shell, and **no secret**.
The job reads `local/.secrets` itself and passes it only to its child
processes (`MSSQL_SA_PASSWORD`, §3.2).

§10.3 **The job yields.** It skips, and says why in the log, when the working
tree is dirty, when another scheduled run holds the lock, or when the commit's
record already shows tiers 2 and 3 passed on a clean tree. It never posts a
commit status and never pushes.

§10.4 **Order.** Tier 2 (`stack`) after `stack up`, then `stack down`, then
tier 3 (`flows`), so the Service Bus emulator's connection quota is never
shared between them (§2.2). The stack is brought down even when tier 2 failed.
Each tier writes its entry into the commit's record (§3), so a failure is
visible in `target/gate/<sha>.json`, and the job exits non-zero.

§10.5 The log is `~/Library/Logs/integration-hub-riir-nightly.log`.

§10.6 Tests: the plist's content and escaping, the secrets parser, the
skip decision, and the lock's stale-holder handling. **The launchd
registration and the 02:30 firing are not unit-testable; they were checked by
`status` after install and by the first nightly log.**

## §11 A self-hosted Azure DevOps agent

§11.1 `docker/ado-agent/` builds an **ephemeral** agent image: each container
registers, runs one job (`run.sh --once`) and exits, so the next job starts
clean. It is run with `podman run --rm`; `docker/ado-agent/README.md` has the
commands. No secret is in the image or the repository: the organisation URL,
the pool and a PAT scoped to *Agent Pools (read, manage)* arrive in the
environment, and the agent drops the PAT before the job starts (§5.2).

§11.2 **Check before registering it.** (a) **Architecture:** the image is built
for `AGENT_ARCH=arm64` or `x64`, and must match the machine and the
architecture the pipelines' images are deployed on. This machine is `arm64`. (b)
**The pool:** every pipeline here already uses `UKS-DHCW-IH-DEV-ADOManagedPool`,
which looks like a *Managed DevOps Pool*, billed as Azure compute rather than
as hosted-agent minutes. If so, a self-hosted agent saves less than P10.8
assumed, and that must be confirmed with the Hub team first. (c) **The plan:**
the free tier is one self-hosted parallel job (§5.3 says not to depend on that
staying free).

§11.3 The image carries Rust and the build tools, so it runs the `CodeQuality`
stage. It does **not** run the `docker-build-push` stages: those need a
container engine inside the agent, i.e. a socket mounted into a container that
runs pipeline code. That is a privilege decision for the Hub team.

§11.4 **Status: deferred (2026-11-17).** The image builds on `arm64` and refuses to start without its
three variables, and the agent binary runs (`--version`). **It has not been
registered against an organisation and has run no job**, because that needs a
PAT and a pool that only the Hub team can issue.

