# Local Testing and CI Optimization Specification

Status: Active (`upstream-sync-2026-10`)
Scope: `/Users/jph/github/dhcw-digital-health-and-care-wales/integration-hub-beta-riir`

This document specifies the local testing, `--tier smoke`, `--changed`, clean-room wrapper sanitization, and pre-push deduplication optimizations added to `cargo xtask gate`, complementary to [spec/21-local-ci.md](../../21-local-ci.md).

## 1. Problem Statement and Baseline

Before these optimizations, `pre-push` ran the full Tier 1 `cargo xtask gate` (`11` sequential steps, including `cargo clippy --workspace --all-targets -- -D warnings`, all `99` test binaries under `cargo nextest`, `cargo test --workspace --doc`, `cargo doc`, dictionary/pipeline verification, `cargo deny`, and conditional MSRV checks) even for a single-crate edit or a documentation change.

Measured baseline on unmodified base commit `35c4f8d` (clean-room, no `kache`/`sccache` wrapper):

| Command | Scope | Real (s) | User (s) | Sys (s) |
| --- | --- | --- | --- | --- |
| `cargo xtask fmt-check` | Workspace formatting | 3.45 | 1.81 | 0.75 |
| `cargo clippy --workspace --all-targets -- -D warnings` | Workspace lints (cold/standalone) | 17.66 | 66.88 | 24.89 |
| `cargo nextest run --workspace --lib` | `1,492` library unit tests | 3.18 | 8.83 | 5.93 |
| `cargo nextest run --workspace` | `2,250` tests across `99` binaries | 26.70 | 162.16 | 48.31 |
| `cargo xtask gate` | Full Tier 1 gate (`11` steps) | 82.50 | 237.68 | 101.49 |

Step breakdown observed during full Tier 1 `cargo xtask gate`:

- `fmt-check`: `3.4s`
- `clippy`: `9.1s`
- `checked-arithmetic`: `0.2s`
- `test-pauses`: `0.2s`
- `test` (`cargo nextest run --workspace`): `20.4s`
- `doctest`: `15.7s`
- `doc`: `6.8s`
- `verify-dictionaries`: `0.3s`
- `verify-pipelines`: `0.1s`
- `deny`: `1.2s`
- `msrv`: `24.1s`

Running only library unit tests (`--lib`) takes `3.18s` real (`8.83s` user) vs `26.70s` real (`162.16s` user) for all `99` test binaries and `82.50s` real (`237.68s` user) for the full Tier 1 gate.

## 2. Design Principles and Constraints

1. **Single gate definition (`spec/21-local-ci.md` §1.1):** `.github/workflows/gate.yml` continues to invoke `cargo xtask gate` unchanged (`the_workflow_only_calls_the_task`). All local fast-path logic lives inside `xtask`.
2. **Hooks only call `cargo xtask` (`spec/21-local-ci.md` §7.1):** `.githooks/pre-commit` calls `exec cargo xtask gate --tier fast` and `.githooks/pre-push` calls `exec cargo xtask gate --pre-push`, preserving `the_hooks_only_call_the_task`.
3. **No weakened guards:** `-D warnings`, workspace `overflow-checks = true`, checked-arithmetic lints, `test-pauses`, and `retries = 0` in `.config/nextest.toml` remain intact.
4. **Zero new runtime dependencies in `xtask`:** Change-impact graph classification uses existing `serde_json` + `cargo metadata --offline --no-deps`; `Cargo.lock` and `xtask/Cargo.toml` remain untouched.

## 3. Mechanisms

### 3.1 Tier `smoke` (Tier 0.5)

`cargo xtask gate --tier smoke` runs fast, fail-fast static checks followed by library unit tests only:

1. `fmt-check`
2. `checked-arithmetic`
3. `test-pauses`
4. `clippy` (`--all-targets -- -D warnings`)
5. `test-smoke` (`cargo nextest run --profile smoke --lib`, or `cargo test --lib` when `IHB_NEXTEST=0` or `cargo-nextest` is absent)

Unlike full `gate` (Tier 1), `smoke` skips integration/binary tests, doctests, `cargo doc`, `cargo deny`, dictionary/pipeline verifiers, and MSRV builds, deferring them to Tier 1 `cargo xtask gate` and hosted GitHub Actions CI.

### 3.2 Change-Impact Classification (`--changed [BASE]`)

`cargo xtask gate --tier smoke --changed [BASE]` inspects changed files relative to `[BASE]` (or staged, unstaged, untracked, and merge-base/`HEAD~1` changes when `[BASE]` is omitted) and resolves affected crates across the `40`-crate workspace using `cargo metadata --offline --no-deps` reverse dependencies:

- **Docs/non-build paths (`docs-only` scope, `Scope::None`):** Pure edits to `spec/`, `docs/`, `agents/`, `skills/`, `llms.txt`, `llms.json`, `tasks.md`, `plan.md`, `README.md`, `Makefile`, etc. run `0` Cargo compile/test steps because no Cargo build or test reads them.
- **Crate edits (`crates` scope, `Scope::Packages`):** Edits inside `crates/<name>/...` select `<name>` plus all transitive reverse-dependent workspace crates via `-p <crate>...` on `clippy` and `test-smoke`, plus `verify-dictionaries` when `ihb-validation` changes and `verify-pipelines` when a crate's `Cargo.toml` / `src/main.rs` or `pipeline-ado/` changes.
- **Targeted fixture and hook edits:** `.github/workflows/gate.yml` or `.githooks/*` select `xtask`; `docker/*` selects `xtask`; each part of `local/` selects the crates that read it (`LOCAL_READERS` in `xtask/src/gate/impact.rs`, which a test holds to the sources), and any other `local/` file, such as an `.env`, selects `ihb-e2e` (each plus transitive reverse dependents).
- **Workspace/root triggers (`workspace` scope, `Scope::Workspace`):** Edits to `xtask/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `clippy.toml`, `deny.toml`, `.config/nextest.toml`, or `.cargo/` escalate to full workspace checks plus `verify-dictionaries` and `verify-pipelines`.

### 3.3 Clean-Room Compiler-Cache Wrapper Sanitization

In `xtask/src/gate.rs`, spawned `cargo` commands clear ambient `RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, and `CARGO_BUILD_RUSTC_WRAPPER`, and strip wrapper shim directories (such as `kache` / `sccache`) from `PATH`, preventing compiler-wrapper IPC or cache contention during clean local gate runs. Set `IHB_KEEP_CACHE=1` to preserve an ambient wrapper when intentionally benchmarking cached rebuilds.

### 3.4 Nextest Profiles (`.config/nextest.toml`)

`.config/nextest.toml` preserves `[test-groups.shared-sql-server]` (`max-threads = 1`) and `binary(against_sql_server)` serialization while adding explicit profiles:

- `[profile.default]` & `[profile.ci]`: `retries = 0`, `fail-fast = false`, `slow-timeout = { period = "60s" }`.
- `[profile.smoke]`: `retries = 0`, `fail-fast = true`, `status-level = "fail"`, `final-status-level = "slow"`, `slow-timeout = { period = "60s" }`, plus `[[profile.smoke.overrides]]` keeping `binary(against_sql_server)` serialized under `shared-sql-server`.

### 3.5 Pre-Push Mode and Stamp Deduplication

`.githooks/pre-push` calls `exec cargo xtask gate --pre-push`, controlled by environment variables:

- `IHB_PRE_PUSH_MODE=smoke|gate|off` (default `smoke`): selects `--tier smoke` scoped to what the push publishes plus uncommitted files ([spec/21](../../21-local-ci.md) §7.2.1), full Tier 1 `gate`, or skip (`off`).
- `IHB_PRE_PUSH_NO_CACHE=1`: bypasses stamp deduplication and forces re-execution.

A fingerprint computed via `git hash-object --stdin` over `mode`, `HEAD`, `IHB_KEEP_CACHE`, `IHB_NEXTEST`, `git status --porcelain`, and `git diff HEAD` is stored in `target/gate/pre-push.stamp` (overridable via `IHB_PRE_PUSH_STAMP`). Repeated pushes on identical tree state print a cache hit and exit `0` immediately.

### 3.6 Convenience Targets (`Makefile`)

Root `Makefile` exposes:

- `make smoke`: `cargo xtask gate --tier smoke`
- `make test-changed`: `cargo xtask gate --tier smoke --changed`
- `make gate`: `cargo xtask gate`
- `make install-hooks`: `cargo xtask install-hooks`

## 4. Measured Optimization Results

Post-implementation `/usr/bin/time -p` measurements (clean-room, `IHB_KEEP_CACHE` unset):

| Check | Scope / Notes | Real (s) | User (s) | Sys (s) |
| --- | --- | --- | --- | --- |
| `cargo xtask gate --tier smoke` | Full workspace smoke (`nextest --profile smoke --workspace --lib`, `1,492` tests) | 7.60 | 10.39 | 6.32 |
| `env IHB_NEXTEST=0 cargo xtask gate --tier smoke` | Full workspace smoke (`cargo test --workspace --lib` fallback) | 8.02 | 4.30 | 1.92 |
| `cargo xtask gate --tier smoke --changed` | Changed-scope smoke (`14` changed files incl. `xtask/` -> workspace + verifiers) | 6.54 | 10.38 | 6.58 |
| `cargo xtask gate --pre-push` (2nd run, unchanged tree) | Stamp deduplication hit (`target/gate/pre-push.stamp`) | 0.13 | 0.05 | 0.04 |
| `cargo xtask gate` | Full Tier 1 gate (`11` steps, warm workspace build) | 30.81 | 38.65 | 19.65 |

## 5. What Is Deferred and Not Tested Locally

- **Hosted CI only / full gate:** Integration binaries (beyond `--lib` during `smoke`), doctests, `cargo doc`, `cargo deny`, dictionary/pipeline verification, and MSRV builds are deferred during `--tier smoke` / default `--pre-push`, and verified by full `cargo xtask gate` locally or in GitHub Actions (`.github/workflows/gate.yml`).
- **Not run in local unit/smoke optimization checks:** Tier 2 `stack` (`emulator` and `sqlserver` Podman Compose suites) and Tier 3 `flows` (`ihb-e2e` Compose profiles) were not executed locally during this optimization pass.
