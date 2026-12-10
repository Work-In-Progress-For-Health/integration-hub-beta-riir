# Faster test automation

2026-12-07 · Baseline `3400b14`

**Start with the real-broker tests.** One PHW message takes four minutes to cross the test harness because four receives each ask the broker for more messages than the fixture sends. On the same local emulator, the original test passed in **240.11 s**. A trial that requested one message at each hop passed in **0.32, 0.11 and 0.11 s**. It exercised the MLLP sockets, broker settlement, ACK, correlation ID, transformed message and store event on every run. This is the first change I would ship. [PHW test](../../../crates/ihb-e2e/tests/phw_to_mpi.rs#L135)

## Where the time goes

Two GitHub Actions runs on November 29 show the emulator job on the critical path. Times below are elapsed seconds. The indented detail in the test step comes from libtest's per-binary summaries and excludes compilation. [Run 46285910436](https://github.com/Work-In-Progress-For-Health/integration-hub-beta-riir/actions/runs/46285910436) · [Run 46303727809](https://github.com/Work-In-Progress-For-Health/integration-hub-beta-riir/actions/runs/46303727809)

| Hosted measurement | Earlier run | Later run |
| --- | ---: | ---: |
| Free runner disk space | 74 | 148 |
| Start stack and wait for readiness | 56 | 42 |
| Execute tier 2, including builds | 903 | 757 |
| ↳ Bus emulator binary, 8 tests | 361.68 | 361.58 |
| ↳ PHW chain, 1 test | 241.09 | 241.05 |
| ↳ BusWatch emulator binary, 7 tests | 70.44 | 70.36 |
| Stop stack | 21 | 20 |

The later hosted tier 1 gate failed after 62 s because `cargo-nextest` was missing. **Install a pinned prebuilt runner alongside cargo-deny** and record the first complete run before using GitHub tier 1 times as a baseline. Azure DevOps already installs nextest, but compiles it with `cargo install cargo-nextest --locked`. On disposable agents, benchmark installing the same prebuilt version there. The template also points its registry cache at `$(Pipeline.Workspace)/.cargo` while installing Rust under the user's home. Check the effective Cargo paths and cache restore logs before attributing a saving to that cache. [GitHub gate](../../../.github/workflows/gate.yml#L52) · [Azure template](../../../pipeline-ado/templates/code-quality-template.yml#L68)

## 1. Stop waiting for spare messages

The PHW test asks for 10 messages before and after transformation and 50 at each of its two observation queues. The pinned AMQP client keeps receiving until it fills the request or its receive window expires. The workspace default is 60 s. Four nearly empty batches account for the four-minute result on both GitHub and the local machine. An expected message can still take the full window to arrive when the requested count is one. [PHW receive sites](../../../crates/ihb-e2e/tests/phw_to_mpi.rs#L298) · [Receiver implementation](../../../crates/ihb-bus/src/live.rs#L792)

The trial changed those four limits to one, generated a fresh synthetic message marker per run, and let the observer scan until an elapsed deadline. The current marker is constant despite the comment promising a per-run identity. For adoption, use the remaining deadline as the SDK's inner receive window and keep each test's queues or sessions isolated. Exercise a repeat run with older events ahead of the expected event and a missing-event case. Both should identify the correct run and the latter must fail within the deadline. Cancelling an outer timeout around a receive can lose track of deliveries already handed to the client. [Marker and fixture](../../../crates/ihb-e2e/tests/phw_to_mpi.rs#L205) · [Receive contract, §5.5](../../../spec/03-message-bus.md)

**The eight-test bus binary passed in 25.05 and 25.17 s in a second local trial.** The abandon/redeliver case makes two oversized receives under the plain-queue mutex. The batch and empty-queue cases also hold that mutex while waiting for an empty drain. I changed the single-delivery fixture receives from 10 to one and used a two-second SDK receive window for the drain and empty-result assertion. Both runs exercised the original 25-message batch assertion, queue mutex, real 25-second session-renewal interval and settlement checks. BusWatch already uses a two-second window for its own empty probes. [Bus fixtures](../../../crates/ihb-bus/tests/emulator.rs#L168) · [BusWatch timeouts](../../../crates/buswatch/src/live.rs#L52)

On the same reused broker, the unmodified binary finished in 270.18 s with seven passes and an `IllegalSessionState` error during the final receive in the empty-queue case. The second 25-second trial passed immediately afterward. The successful unmodified baselines are the two hosted runs at 361.6 s. Repeat both variants on the hosted runner and instrument the failed receiver operation before drawing conclusions about reliability. For single-message probes on shared queues, match a per-run message ID under a deadline so stale traffic cannot satisfy an assertion.

## 2. Run the slow socket tests first in tier 1

The silent-port readiness test finished last on each of three default runs. It occupies a worker for about three seconds while the other workers have finished. I gave that test, the FHIR sender integration binary and two retry-timeout cases nextest priority 100 in a temporary copy of the existing configuration. The SQL test group was preserved. All six runs passed **2,127 tests across 124 binaries** with zero skipped. [Readiness test](../../../xtask/src/stack.rs) · [FHIR integration tests](../../../crates/http-mock-receiver/tests/fhir_against_the_sender.rs#L70) · [Existing configuration](../../../.config/nextest.toml)

| Warm local measurement, three runs each | Default | Priority trial |
| --- | ---: | ---: |
| Test execution, individual runs | 19.31, 14.22, 17.26 s | 21.17, 9.74, 8.30 s |
| Median test execution | 17.26 s | 9.74 s |
| Median whole command | 18.68 s | 11.18 s |

Run order was priority, default, default, priority, priority, default on one 16-logical-CPU Mac using nextest 0.9.149 and the same warm target. The readiness test moved from last place to completion positions 97, 482 and 796. The slowest run was also a priority run. Pilot the change on the hosted runner and compare the median and slow tail under its worker count before budgeting the 7.5 s local median difference. Reproduce with `cargo nextest run --workspace` and the following addition to a copy of the default config passed via `--config-file`.

```toml
[[profile.default.overrides]]
filter = "test(=stack::tests::an_open_port_that_says_nothing_is_not_ready) | binary(=fhir_against_the_sender) | test(=a_timeout_retries_exactly_once_then_fails) | test(=silence_times_out_after_exactly_one_retry)"
priority = 100
```

## 3. Batch the formatting check at the start of the gate

The formatter starts Cargo 40 times on this working tree. Three alternating comparisons of its inner loop took **4.42 s median** for separate invocations and **0.51 s median** for one `cargo fmt` invocation with 40 explicit `-p <member>` arguments and a final `-- --check`. Both found the same five unformatted files. This saves about **3.9 s** on a warm check and benefits the fast tier as well as the full gate. [Formatter](../../../xtask/src/main.rs#L409)

Keep the manifest-versus-member-list check and explicit package scope. Update §1.0 deliberately because it currently specifies one invocation per member. Check a clean tree, a newly added member, and multiple dirty packages before rollout. If package-by-package failure summaries are required, rerun individual checks on failure only. The measured failure-path saving would then apply only when the batched diagnostics suffice. [Formatting contract](../../../spec/17-testing-and-quality.md#L49)

## 4. Run the live inventory once

Tier 2 starts with `cargo test --workspace --all-features --exclude ihb-e2e`. I compared nextest's inventories for that package set with and without `--all-features`. All 2,127 ordinary cases appear in both. The all-feature build adds exactly **42 cases in six binaries**, and the first command below independently selects those same 42 using Cargo. The separate PHW target supplies the 43rd live test. Narrowing the live step would also avoid repeating tier 1 doctests. Its wall-time benefit still needs measurement. [Gate commands](../../../xtask/src/gate.rs#L128) · [Tier definitions](../../../spec/21-local-ci.md#L40)

```sh
cargo test --workspace --all-features --exclude ihb-e2e \
  --test emulator --test against_sql_server -- --list
cargo test -p ihb-e2e --features emulator --test phw_to_mpi -- --list
```

Turn the inventory comparison into a drift check, so a differently named live target cannot disappear. Account for ordinary tests or doctests that change behaviour under an added feature and keep all-feature compile coverage. Preserve the separate PHW run and libtest's shared-process locks. The repository records a concrete shared-queue failure under nextest, and tier 3 requires sequential Compose profiles because of the emulator's connection quota. [Test isolation, §9.2.1f](../../../spec/17-testing-and-quality.md#L488) · [Flow isolation, §2.2](../../../spec/21-local-ci.md#L48)

## Build and runner costs to measure next

- **Fresh targets.** A clean macOS arm64 checkout with a fresh target, shared compiler cache and rustc 1.100.0 spent 203.62 s in Clippy, 136.76 s building and running nextest, 27.95 s in doctests and 15.05 s generating docs. Total gate time was 395.66 s. All those phases passed before dependency policy failed. The audited Rust source matches the recorded checkout at `28533a5`. Capture build time, execution time and cache hits separately on the Linux runner. The warm nextest improvements above cover only a small part of a fresh build. [Gate record format](../../../spec/21-local-ci.md) · [Dependency-policy result](2026-12-07.md)
- **Disk cleanup.** Deleting preinstalled toolchains took 74–148 s before the broker could start. Measure peak disk use for the narrowed tier on a fresh runner, then try reclaiming only enough space to meet the measured requirement. Keep the initial and final free-space readings and verify a cold-cache run. The workflow records a prior out-of-space failure. [Runner cleanup](../../../.github/workflows/gate.yml#L109)

For rollout, time the two broker binaries separately first, then compare the entire hosted emulator step with the same cache state. Record case counts, failures and retries alongside time. Run the full tier with a fresh broker and again with a reused broker to catch stale messages or held locks. The complete SQL tier, Compose profiles and Azure DevOps pipelines were outside the local timing trials.

The broker trials used a disposable checkout and a private local Service Bus emulator backed by SQL Edge. All timings for individual broker binaries exclude compilation. The final `cargo xtask gate` on the shared working tree stopped at existing formatting differences in `ihb-transformer`, `hl7-phw-transformer`, `hl7-rest-server`, `rest-server` and `integration-hub-tester`.
