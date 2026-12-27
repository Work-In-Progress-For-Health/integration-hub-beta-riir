//! `cargo xtask gate`: the one definition of the gate.
//!
//! Implements `spec/21-local-ci.md` §1 and §2 and `spec/tests/optimizations/index.md`.
//! Git hooks, a developer at a terminal and the hosted workflow all call this;
//! none of them lists the steps (§1.1). The step list is data ([`steps`]) so
//! a test can hold the workflow to it (§9.1).
//!
//! ```text
//! cargo xtask gate                       # tier 1, stop at the first failure
//! cargo xtask gate --tier fast           # tier 0: formatting only
//! cargo xtask gate --tier smoke          # tier 0.5: fmt, arithmetic, pauses, clippy, --lib tests
//! cargo xtask gate --tier smoke --changed [BASE]  # scoped to changed crates (0 Cargo for docs)
//! cargo xtask gate --pre-push            # deduplicated pre-push check (IHB_PRE_PUSH_MODE)
//! cargo xtask gate --keep-going          # report every failing step
//! cargo xtask gate --tier stack          # tier 2: needs the bus stack running
//! cargo xtask gate --tier flows          # tier 3: Compose profiles, one at a time
//! cargo xtask gate --tier msrv           # only the MSRV build, always
//! ```
//!
//! `RUSTFLAGS=-D warnings` is deliberately **not** set here: changing it
//! rebuilds the whole workspace, which a developer would pay on every run.
//! The hosted workflow sets it in its environment (`spec/17` §1).

mod impact;
mod record;

use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

/// The files whose change can move the real MSRV (`spec/21` §2.1, tier 1).
const TOOLCHAIN_INPUTS: &[&str] = &["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"];

/// A tier (`spec/21` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    /// Tier 0: `fmt-check`.
    Fast,
    /// Tier 0.5: cheap-first workspace or changed-crate smoke gate (`--lib` tests).
    Smoke,
    /// Tier 1: the gate proper. Needs only a toolchain.
    Gate,
    /// Tier 2: the `emulator` and `sqlserver` feature tests.
    Stack,
    /// Tier 3: each end-to-end flow, one Compose profile at a time.
    Flows,
    /// Only the MSRV build, whether or not the inputs changed. For the
    /// hosted `msrv` job, which has installed the toolchain itself.
    Msrv,
}

impl Tier {
    /// Parse `--tier`'s value.
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "fast" => Self::Fast,
            "smoke" => Self::Smoke,
            "gate" => Self::Gate,
            "stack" => Self::Stack,
            "flows" => Self::Flows,
            "msrv" => Self::Msrv,
            other => bail!("unknown tier {other:?}; one of fast, smoke, gate, stack, flows, msrv"),
        })
    }
}

/// One step: a name for the log and the command that is it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    /// What the log calls it.
    pub(crate) name: &'static str,
    /// The program and its arguments.
    pub(crate) command: Vec<String>,
    /// Extra environment for this step only.
    pub(crate) env: Vec<(&'static str, String)>,
}

/// A step that is `cargo` with these arguments.
fn cargo(name: &'static str, args: &[&str]) -> Step {
    let mut command = vec!["cargo".to_string()];
    command.extend(args.iter().map(ToString::to_string));
    Step {
        name,
        command,
        env: vec![],
    }
}

/// Whether `cargo-nextest` should be used for `--tier smoke` (`IHB_NEXTEST=0` opts out).
fn use_nextest() -> bool {
    if std::env::var_os("IHB_NEXTEST").as_deref() == Some(OsStr::new("0")) {
        return false;
    }
    let mut cmd = Command::new("cargo");
    cmd.args(["nextest", "--version"]);
    apply_clean_room(&mut cmd);
    cmd.output().is_ok_and(|out| out.status.success())
}

/// Options selecting optional verifier steps for [`smoke_steps`].
#[derive(Debug, Clone, Copy, Default)]
struct SmokeVerifiers {
    /// Run `cargo xtask verify-dictionaries`.
    dictionaries: bool,
    /// Run `cargo xtask verify-pipelines`.
    pipelines: bool,
    /// Run `cargo xtask verify-containers`.
    containers: bool,
}

/// Build the step list for Tier 0.5 (`smoke`), optionally narrowed by [`impact::Scope`].
fn smoke_steps(scope: &impact::Scope, verifiers: SmokeVerifiers, nextest: bool) -> Vec<Step> {
    let mut plan = Vec::new();
    match scope {
        impact::Scope::None => {}
        impact::Scope::Workspace => {
            plan.push(cargo("fmt-check", &["xtask", "fmt-check"]));
            plan.push(cargo("checked-arithmetic", &["xtask", "check-arithmetic"]));
            plan.push(cargo("test-pauses", &["xtask", "check-pauses"]));
            plan.push(cargo(
                "clippy",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--all-features",
                    "--",
                    "-D",
                    "warnings",
                ],
            ));
            let test_args: Vec<&str> = if nextest {
                vec![
                    "nextest",
                    "run",
                    "--profile",
                    "smoke",
                    "--workspace",
                    "--lib",
                ]
            } else {
                vec!["test", "--workspace", "--lib"]
            };
            plan.push(cargo("test-smoke", &test_args));
        }
        impact::Scope::Packages(packages) => {
            plan.push(cargo("fmt-check", &["xtask", "fmt-check"]));
            plan.push(cargo("checked-arithmetic", &["xtask", "check-arithmetic"]));
            plan.push(cargo("test-pauses", &["xtask", "check-pauses"]));

            let mut clippy_cmd = vec!["cargo".to_string(), "clippy".to_string()];
            for pkg in packages {
                clippy_cmd.push("-p".to_string());
                clippy_cmd.push(pkg.clone());
            }
            clippy_cmd.extend(
                ["--all-targets", "--all-features", "--", "-D", "warnings"]
                    .iter()
                    .map(ToString::to_string),
            );
            plan.push(Step {
                name: "clippy",
                command: clippy_cmd,
                env: vec![],
            });

            let mut test_cmd = vec!["cargo".to_string()];
            if nextest {
                test_cmd.extend(
                    ["nextest", "run", "--profile", "smoke"]
                        .iter()
                        .map(ToString::to_string),
                );
            } else {
                test_cmd.push("test".to_string());
            }
            for pkg in packages {
                test_cmd.push("-p".to_string());
                test_cmd.push(pkg.clone());
            }
            test_cmd.push("--lib".to_string());
            plan.push(Step {
                name: "test-smoke",
                command: test_cmd,
                env: vec![],
            });
        }
    }
    if verifiers.dictionaries {
        plan.push(cargo(
            "verify-dictionaries",
            &["xtask", "verify-dictionaries"],
        ));
    }
    if verifiers.pipelines {
        plan.push(cargo("verify-pipelines", &["xtask", "verify-pipelines"]));
    }
    if verifiers.containers {
        plan.push(cargo("verify-containers", &["xtask", "verify-containers"]));
    }
    plan
}

/// The steps of a tier, in order (`spec/21` §1.3: cheapest first).
///
/// The MSRV build is **not** here for [`Tier::Gate`]: whether it runs
/// depends on the working tree. Only the stack tier reads Cargo metadata.
/// [`run`] adds it.
fn steps(tier: Tier, msrv_version: &str) -> Result<Vec<Step>> {
    Ok(match tier {
        Tier::Fast => vec![cargo("fmt-check", &["xtask", "fmt-check"])],
        Tier::Smoke => smoke_steps(&impact::Scope::Workspace, SmokeVerifiers::default(), true),
        Tier::Gate => {
            let mut doc = cargo("doc", &["doc", "--workspace", "--no-deps"]);
            doc.env.push(("RUSTDOCFLAGS", "-D warnings".to_string()));
            vec![
                cargo("fmt-check", &["xtask", "fmt-check"]),
                // With `--all-features`, unlike the tests: the tests behind a
                // feature need services to run and none to be compiled, and
                // one that no longer compiles was found only by tier 2
                // (`spec/21` §2.3).
                cargo(
                    "clippy",
                    &[
                        "clippy",
                        "--workspace",
                        "--all-targets",
                        "--all-features",
                        "--",
                        "-D",
                        "warnings",
                    ],
                ),
                // The calls the checked-arithmetic rule bans and Clippy cannot
                // see (`spec/17` §2.4, RCA-ENF-5): cheap, so before the tests.
                cargo("checked-arithmetic", &["xtask", "check-arithmetic"]),
                // A test waits on state, not a guess (`spec/17` §5.3.1).
                cargo("test-pauses", &["xtask", "check-pauses"]),
                // `cargo nextest` runs the tests of every binary in parallel;
                // `cargo test` runs one binary at a time and was about three
                // times slower for the same tests. It does not run doctests,
                // so those are their own step. Needs `cargo install
                // cargo-nextest` (`spec/21` §2.4).
                cargo("test", &["nextest", "run", "--workspace"]),
                cargo("doctest", &["test", "--workspace", "--doc"]),
                doc,
                cargo("verify-dictionaries", &["xtask", "verify-dictionaries"]),
                cargo("verify-pipelines", &["xtask", "verify-pipelines"]),
                cargo("verify-containers", &["xtask", "verify-containers"]),
                cargo("deny", &["deny", "check"]),
            ]
        }
        Tier::Stack => {
            let result = Command::new("cargo")
                .args(["metadata", "--format-version=1", "--no-deps", "--locked"])
                .current_dir(crate::workspace_root()?)
                .output()?;
            if !result.status.success() {
                bail!(
                    "cannot discover live tests: {}",
                    String::from_utf8_lossy(&result.stderr)
                );
            }
            live_tests(&serde_json::from_slice(&result.stdout)?)?
        }
        Tier::Flows => vec![cargo(
            "compose flows",
            // One at a time (`spec/21` §2.2): the emulator's connection
            // quota is exhausted by several profiles at once.
            &[
                "test",
                "-p",
                "ihb-e2e",
                "--features",
                "compose",
                "--",
                "--test-threads=1",
            ],
        )],
        Tier::Msrv => vec![msrv_step(msrv_version)],
    })
}

/// Discover every package that opts into a stack service (spec/21 §8.1.2).
/// Let Cargo select tests, including gated modules and required-features.
/// The in-process chain keeps its own step to avoid broker interference.
fn live_tests(metadata: &serde_json::Value) -> Result<Vec<Step>> {
    let mut services = cargo("emulator-backed tests", &["test", "--tests"]);
    let mut chain = cargo("in-process chain", &["test", "--tests"]);
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .context("missing Cargo packages")?;
    for package in packages {
        let name = package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .context("missing package name")?;
        let features = package
            .get("features")
            .and_then(serde_json::Value::as_object)
            .context("missing package features")?;
        let selected: Vec<_> = ["emulator", "sqlserver"]
            .into_iter()
            .filter(|feature| features.contains_key(*feature))
            .map(|feature| format!("{name}/{feature}"))
            .collect();
        if !selected.is_empty() {
            let step = if name == "ihb-e2e" {
                &mut chain
            } else {
                &mut services
            };
            step.command.extend([
                "-p".into(),
                name.into(),
                "--features".into(),
                selected.join(","),
            ]);
        }
    }
    if [&services, &chain]
        .iter()
        .any(|step| !step.command.iter().any(|arg| arg == "-p"))
    {
        bail!("missing stack tests or in-process chain in Cargo metadata");
    }
    Ok(vec![services, chain])
}

/// `cargo +<msrv> check --workspace --all-targets` (`spec/17` §1.4).
fn msrv_step(version: &str) -> Step {
    let mut step = cargo("msrv", &["check", "--workspace", "--all-targets"]);
    step.command.insert(1, format!("+{version}"));
    step
}

/// Do these changed files move the MSRV (`spec/21` §2.1)?
#[must_use]
fn msrv_needed(changed: &[String]) -> bool {
    changed
        .iter()
        .any(|file| TOOLCHAIN_INPUTS.contains(&file.as_str()))
}

/// Scope filter requested via `--changed [BASE]`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChangedFilter {
    /// Run the tier's full workspace step list.
    None,
    /// Infer changed files from working tree / merge-base.
    Auto,
    /// Diff explicitly against the named git revision.
    Base(String),
    /// Everything a push would publish, plus uncommitted files (`spec/21` §7.2.1).
    Push,
}

/// Top-level action for `cargo xtask gate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Execute the selected tier.
    Run,
    /// Execute the selected tier and post its status (`--post`).
    RunAndPost,
    /// Post from an existing record without running anything (`--post-only`).
    PostOnly,
    /// Run the deduplicated pre-push hook workflow (`--pre-push`).
    PrePush,
}

/// Parsed command line.
#[derive(Debug, PartialEq, Eq)]
struct Options {
    /// Which tier.
    tier: Tier,
    /// Report every failing step rather than stopping at the first.
    keep_going: bool,
    /// Narrow `smoke` checks to changed files (`--changed [BASE]`).
    changed: ChangedFilter,
    /// Which action to perform.
    action: Action,
}

/// Parse `gate`'s arguments.
fn parse(args: &[String]) -> Result<Options> {
    let mut tier = Tier::Gate;
    let mut keep_going = false;
    let mut changed = ChangedFilter::None;
    let (mut pre_push, mut post, mut post_only) = (false, false, false);
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if let Some(base) = arg.strip_prefix("--changed=") {
            changed = ChangedFilter::Base(base.to_string());
            continue;
        }
        match arg.as_str() {
            "--keep-going" => keep_going = true,
            "--changed" => {
                let next_base = iter
                    .peek()
                    .and_then(|next| (!next.starts_with('-')).then(|| (*next).clone()));
                if let Some(base) = next_base {
                    iter.next();
                    changed = ChangedFilter::Base(base);
                } else {
                    changed = ChangedFilter::Auto;
                }
            }
            "--pre-push" => pre_push = true,
            "--post" => post = true,
            "--post-only" => post_only = true,
            "--tier" => {
                let value = iter.next().ok_or_else(|| anyhow!("--tier needs a value"))?;
                tier = Tier::parse(value)?;
            }
            other => bail!(
                "unknown argument {other:?}; usage: gate [--tier T] [--changed [BASE]] [--pre-push] [--keep-going] [--post | --post-only]"
            ),
        }
    }
    let action = if pre_push {
        Action::PrePush
    } else if post_only {
        Action::PostOnly
    } else if post {
        Action::RunAndPost
    } else {
        Action::Run
    };
    Ok(Options {
        tier,
        keep_going,
        changed,
        action,
    })
}

/// The files changed since the merge base with `origin/main`, or `None`
/// when that cannot be worked out (a shallow clone, no remote).
fn changed_since_merge_base() -> Option<Vec<String>> {
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git").args(args).output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let base = git(&["merge-base", "HEAD", "origin/main"])?;
    let diff = git(&["diff", "--name-only", &base])?;
    Some(diff.lines().map(ToString::to_string).collect())
}

/// Is the toolchain installed? (`rustup toolchain list` names it.)
fn toolchain_installed(version: &str) -> bool {
    Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .is_ok_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.starts_with(version))
        })
}

/// What happened to one step.
#[derive(Debug)]
struct Outcome {
    /// The step's name.
    name: &'static str,
    /// `Some(true)` passed, `Some(false)` failed, `None` skipped.
    passed: Option<bool>,
    /// How long it took.
    took: Duration,
}

/// Return `true` when `value` names a compiler-cache wrapper (`kache` or `sccache`).
fn is_wrapper_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("kache") || lower.contains("sccache")
}

/// Remove compiler-cache wrapper entries from a `PATH`-formatted string.
fn clean_path_value(raw_path: &OsStr) -> Result<std::ffi::OsString> {
    let kept: Vec<PathBuf> = std::env::split_paths(raw_path)
        .filter(|dir| !is_wrapper_value(&dir.to_string_lossy()))
        .collect();
    std::env::join_paths(kept).context("joining cleaned PATH")
}

/// The directory rustup installs its `cargo` proxy into, if it is there.
fn rustup_bin() -> Option<PathBuf> {
    let home = std::env::var_os("CARGO_HOME").map_or_else(
        || std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")),
        |home| Some(PathBuf::from(home)),
    )?;
    let bin = home.join("bin");
    (bin.join("rustup").is_file() && bin.join("cargo").is_file()).then_some(bin)
}

/// Put `first` at the front of a `PATH`-formatted string.
fn prefer_dir(raw_path: &OsStr, first: &Path) -> Result<std::ffi::OsString> {
    let rest = std::env::split_paths(raw_path).filter(|dir| dir != first);
    std::env::join_paths(std::iter::once(first.to_path_buf()).chain(rest))
        .context("putting rustup first on PATH")
}

/// Apply clean-room wrapper sanitization (`spec/21` §2.5) unless `IHB_KEEP_CACHE=1`.
// Called by sibling submodule `gate::impact` while `gate` remains private to `main`.
#[allow(clippy::redundant_pub_crate)]
pub(super) fn apply_clean_room(command: &mut Command) {
    if std::env::var_os("IHB_KEEP_CACHE").as_deref() == Some(OsStr::new("1")) {
        return;
    }
    if let Some(raw_path) = std::env::var_os("PATH")
        && let Ok(cleaned) = clean_path_value(&raw_path)
    {
        // Removing a shim can uncover a `cargo` that is not rustup's, such as
        // Homebrew's. That one ignores `rust-toolchain.toml` and rejects
        // `+1.98` (`spec/21` §2.5.1), so rustup's goes first.
        let path = rustup_bin()
            .and_then(|bin| prefer_dir(&cleaned, &bin).ok())
            .unwrap_or(cleaned);
        command.env("PATH", path);
    }
    command
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .env("RUSTDOC", "rustdoc")
        .env("HOST_CC", "cc")
        .env("HOST_CXX", "c++");
    for (key, value) in std::env::vars() {
        let is_runner = key == "CC_KNOWN_WRAPPER_CUSTOM"
            || (key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER"));
        if is_runner && is_wrapper_value(&value) {
            command.env_remove(&key);
        }
    }
}

/// Run one step, inheriting stdio so the output is the tool's own.
fn execute(step: &Step) -> Outcome {
    println!("\n==> {}: {}", step.name, step.command.join(" "));
    let started = Instant::now();
    let mut words = step.command.iter();
    let mut command = Command::new(words.next().map_or("true", String::as_str));
    command.args(words);
    apply_clean_room(&mut command);
    for (key, value) in &step.env {
        command.env(key, value);
    }
    let passed = command.status().is_ok_and(|status| status.success());
    Outcome {
        name: step.name,
        passed: Some(passed),
        took: started.elapsed(),
    }
}

/// Selected mode for `cargo xtask gate --pre-push`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrePushMode {
    /// Skip all checks (`IHB_PRE_PUSH_MODE=off`).
    Off,
    /// Run change-scoped smoke checks (`IHB_PRE_PUSH_MODE=smoke`, default).
    Smoke,
    /// Run full Tier 1 gate (`IHB_PRE_PUSH_MODE=gate`).
    Gate,
}

impl PrePushMode {
    /// Parse `IHB_PRE_PUSH_MODE`.
    fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.unwrap_or("smoke") {
            "off" => Ok(Self::Off),
            "smoke" => Ok(Self::Smoke),
            "gate" => Ok(Self::Gate),
            other => bail!("unknown IHB_PRE_PUSH_MODE {other:?}; use smoke, gate, or off"),
        }
    }

    /// Canonical string included in the pre-push stamp fingerprint.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Smoke => "smoke",
            Self::Gate => "gate",
        }
    }
}

/// Default location of the pre-push deduplication stamp file.
fn pre_push_stamp_path(root: &Path) -> PathBuf {
    std::env::var_os("IHB_PRE_PUSH_STAMP").map_or_else(
        || root.join("target").join("gate").join("pre-push.stamp"),
        PathBuf::from,
    )
}

/// Compute a deterministic SHA via `git hash-object --stdin` for the pre-push fingerprint.
fn pre_push_fingerprint(root: &Path, mode: PrePushMode) -> Result<Option<String>> {
    let git_out = |args: &[&str]| -> Result<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .with_context(|| format!("running git {}", args.join(" ")))?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };

    let head = git_out(&["rev-parse", "HEAD"])?;
    if !git_out(&["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Ok(None);
    }
    let base = impact::push_base(root).unwrap_or_else(|| "workspace".to_string());
    let keep_cache =
        usize::from(std::env::var_os("IHB_KEEP_CACHE").as_deref() == Some(OsStr::new("1")));
    let nextest_off =
        usize::from(std::env::var_os("IHB_NEXTEST").as_deref() == Some(OsStr::new("0")));

    let payload = format!(
        "mode={}\nhead={}\nbase={base}\nkeep_cache={keep_cache}\nnextest_off={nextest_off}\n",
        mode.as_str(),
        head.trim()
    );

    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("spawning git hash-object --stdin")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes())?;
    }
    let hashed = child
        .wait_with_output()
        .context("reading git hash-object")?;
    if !hashed.status.success() {
        bail!("git hash-object --stdin failed");
    }
    Ok(Some(format!(
        "{}|{}|{}",
        head.trim(),
        mode.as_str(),
        String::from_utf8_lossy(&hashed.stdout).trim()
    )))
}

/// Check if an existing stamp matches `fingerprint`.
fn stamp_matches(stamp_path: &Path, fingerprint: &str) -> bool {
    std::fs::read_to_string(stamp_path).is_ok_and(|stored| stored.trim() == fingerprint)
}

/// Persist `fingerprint` cleanly (creating parent directories if needed).
fn write_stamp(stamp_path: &Path, fingerprint: &str) -> Result<()> {
    if let Some(parent) = stamp_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(stamp_path, format!("{fingerprint}\n"))
        .with_context(|| format!("writing {}", stamp_path.display()))
}

/// Run the deduplicated pre-push gate (`spec/21` §7.2).
fn run_pre_push(keep_going: bool, msrv_version: &str) -> Result<()> {
    let raw_mode = std::env::var("IHB_PRE_PUSH_MODE").ok();
    let mode = PrePushMode::parse(raw_mode.as_deref())?;
    if mode == PrePushMode::Off {
        println!("pre-push: skipped (IHB_PRE_PUSH_MODE=off)");
        return Ok(());
    }
    let root = crate::workspace_root()?;
    let stamp_path = pre_push_stamp_path(&root);
    let no_cache = std::env::var_os("IHB_PRE_PUSH_NO_CACHE").as_deref() == Some(OsStr::new("1"));
    let fingerprint = pre_push_fingerprint(&root, mode)?;
    if !no_cache
        && let Some(fingerprint) = &fingerprint
        && stamp_matches(&stamp_path, fingerprint)
    {
        println!(
            "pre-push: cached ({}) for {}; skipping duplicate run.",
            mode.as_str(),
            fingerprint.split('|').next().unwrap_or("HEAD")
        );
        return Ok(());
    }

    let options = match mode {
        PrePushMode::Off => return Ok(()),
        PrePushMode::Smoke => Options {
            tier: Tier::Smoke,
            keep_going,
            changed: ChangedFilter::Push,
            action: Action::Run,
        },
        PrePushMode::Gate => Options {
            tier: Tier::Gate,
            keep_going,
            changed: ChangedFilter::None,
            action: Action::Run,
        },
    };
    if !head_and_clean()?.1 {
        // The checks build the working tree. Say so: a commit that relies on
        // an uncommitted edit passes here and fails for everyone else.
        println!(
            "pre-push: the working tree has uncommitted changes; they are checked together \
             with the commits, so this does not prove the commits pass alone"
        );
    }
    run_with_options(&options, msrv_version)?;
    if let Some(before) = fingerprint
        && pre_push_fingerprint(&root, mode)?.as_ref() == Some(&before)
    {
        write_stamp(&stamp_path, &before)?;
    }
    Ok(())
}

/// `cargo xtask gate`.
///
/// # Errors
///
/// A bad argument, or any step failing (all of them, with `--keep-going`).
// `unreachable_pub` and `redundant_pub_crate` contradict each other for an
// item a binary's private module exposes to `main`; `pub(crate)` is the
// honest one.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse(args)?;
    let msrv_version = crate::declared_msrv()?;
    match options.action {
        Action::PostOnly => post_existing(options.tier),
        Action::PrePush => run_pre_push(options.keep_going, &msrv_version),
        Action::Run | Action::RunAndPost => run_with_options(&options, &msrv_version),
    }
}

/// Execute `options` after parsing and pre-push resolution.
fn run_with_options(options: &Options, msrv_version: &str) -> Result<()> {
    let started = Instant::now();
    let mut plan = if options.tier == Tier::Smoke && options.changed != ChangedFilter::None {
        let root = crate::workspace_root()?;
        let changed = match &options.changed {
            ChangedFilter::Base(base) => impact::collect_changed_paths(&root, Some(base))?,
            ChangedFilter::Auto | ChangedFilter::None => {
                impact::collect_changed_paths(&root, None)?
            }
            // No base to compare with: `Cargo.toml` selects everything.
            ChangedFilter::Push => {
                impact::collect_push_paths(&root)?.unwrap_or_else(|| vec!["Cargo.toml".to_string()])
            }
        };
        let graph = impact::WorkspaceGraph::from_workspace(&root)?;
        let impact = impact::classify_paths(&changed, &graph);
        let scope_label = match &impact.rust_scope {
            impact::Scope::None => "none (docs/non-Cargo only)".to_string(),
            impact::Scope::Workspace => "workspace (all workspace members)".to_string(),
            impact::Scope::Packages(pkgs) => pkgs.join(", "),
        };
        println!(
            "smoke (--changed): {} file(s); rust scope: {scope_label}",
            impact.changed_files.len()
        );
        let verifiers = SmokeVerifiers {
            dictionaries: impact.verify_dictionaries,
            pipelines: impact.verify_pipelines,
            containers: impact.verify_containers,
        };
        let steps_list = smoke_steps(&impact.rust_scope, verifiers, use_nextest());
        if steps_list.is_empty() {
            println!("smoke (--changed): no Cargo or verifier steps needed; exiting cleanly.");
            return Ok(());
        }
        steps_list
    } else if options.tier == Tier::Smoke {
        smoke_steps(
            &impact::Scope::Workspace,
            SmokeVerifiers::default(),
            use_nextest(),
        )
    } else {
        steps(options.tier, msrv_version)?
    };
    let mut outcomes: Vec<Outcome> = Vec::new();

    // Tier 1 adds the MSRV build only when something that can move it
    // changed (`spec/21` §2.1), and says so either way: a step that did
    // not run must be visible (§2.3), not silently green.
    if options.tier == Tier::Gate {
        match changed_since_merge_base() {
            Some(changed) if !msrv_needed(&changed) => {
                println!("MSRV build skipped: no toolchain input changed since the merge base");
                outcomes.push(skipped("msrv"));
            }
            changed => {
                if toolchain_installed(msrv_version) {
                    plan.push(msrv_step(msrv_version));
                } else {
                    let why = if changed.is_some() {
                        "changed"
                    } else {
                        "unknown"
                    };
                    println!(
                        "MSRV build SKIPPED: toolchain inputs {why}, but toolchain \
                         {msrv_version} is not installed (rustup toolchain install \
                         {msrv_version}); the hosted msrv job still covers it"
                    );
                    outcomes.push(skipped("msrv"));
                }
            }
        }
    }

    if options.tier == Tier::Stack {
        require_stack()?;
    }

    for step in &plan {
        let outcome = execute(step);
        let failed = outcome.passed == Some(false);
        outcomes.push(outcome);
        if failed && !options.keep_going {
            break;
        }
    }

    report(&outcomes);
    let failed: Vec<&str> = outcomes
        .iter()
        .filter(|outcome| outcome.passed == Some(false))
        .map(|outcome| outcome.name)
        .collect();

    // `spec/21` §3.1 — tier 1 and above leave a record, failures included.
    if !matches!(options.tier, Tier::Fast | Tier::Smoke) {
        write_record(options.tier, &outcomes, started.elapsed(), msrv_version)?;
    }

    if !failed.is_empty() {
        return Err(anyhow!("the gate failed at: {}", failed.join(", ")));
    }
    if options.action == Action::RunAndPost {
        post_existing(options.tier)?;
    }
    Ok(())
}

/// The commit checked out, and whether the tree is clean.
fn head_and_clean() -> Result<(String, bool)> {
    let git = |args: &[&str]| -> Result<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(crate::workspace_root()?)
            .output()
            .context("running git")?;
        if !output.status.success() {
            bail!("git {} failed", args.join(" "));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    Ok((
        git(&["rev-parse", "HEAD"])?,
        git(&["status", "--porcelain"])?.is_empty(),
    ))
}

/// Write this run's tier into the commit's record (`spec/21` §3.1).
fn write_record(
    tier: Tier,
    outcomes: &[Outcome],
    took: Duration,
    msrv_version: &str,
) -> Result<()> {
    let root = crate::workspace_root()?;
    let (commit, clean) = head_and_clean()?;
    if !clean {
        println!("working tree is dirty: the record says so and no status can be posted from it");
    }
    // The compiler the steps used, not whichever is first on this PATH.
    let mut rustc = Command::new("rustc");
    rustc.arg("--version").current_dir(&root);
    apply_clean_room(&mut rustc);
    let toolchain = rustc.output().map_or_else(
        |_| "unknown".to_string(),
        |output| String::from_utf8_lossy(&output.stdout).trim().to_string(),
    );
    let entry = record::entry(tier, clean, outcomes, took);
    let doc = record::merge(
        record::read(&root, &commit),
        &commit,
        entry,
        &toolchain,
        msrv_version,
    );
    let path = record::write(&root, &commit, &doc)?;
    println!("record: {}", path.display());
    Ok(())
}

/// Post `local/<tier>` from the existing record, if §3.3 allows.
fn post_existing(tier: Tier) -> Result<()> {
    let root = crate::workspace_root()?;
    let (head, clean_now) = head_and_clean()?;
    let record = record::read(&root, &head);
    if let Some(why) = record::refusal(record.as_ref(), tier, &head, clean_now) {
        bail!("not posting local/{}: {why}", tier.name());
    }
    let entry = record
        .as_ref()
        .and_then(|doc| doc.get("tiers")?.get(tier.name()))
        .unwrap_or(&serde_json::Value::Null);
    record::post(tier, &head, entry)
}

/// A skipped step's outcome.
const fn skipped(name: &'static str) -> Outcome {
    Outcome {
        name,
        passed: None,
        took: Duration::ZERO,
    }
}

/// Print the summary table.
fn report(outcomes: &[Outcome]) {
    println!("\n---- gate summary ----");
    for outcome in outcomes {
        let verdict = match outcome.passed {
            Some(true) => "ok",
            Some(false) => "FAILED",
            None => "skipped",
        };
        println!(
            "{verdict:>8}  {:<22} {:>6.1}s",
            outcome.name,
            outcome.took.as_secs_f64()
        );
    }
}

/// Tier 2 needs the broker and the database answering, and a password for
/// the latter; say so up front instead of failing 70 seconds into a test.
///
/// "Answering" is a protocol reply, not an open port
/// (`spec/21` §6.1; see `stack`).
fn require_stack() -> Result<()> {
    let (amqp, tds) = crate::stack::both_ready();
    for (what, ready) in [
        ("Service Bus emulator (AMQP)", amqp),
        ("SQL Edge (TDS)", tds),
    ] {
        if !ready {
            bail!(
                "the {what} is not answering. `cargo xtask stack up` starts both \
                 and waits until they do (an open port is not a broker that answers, \
                 spec/17 §9.2.1e)"
            );
        }
    }
    if std::env::var_os("MSSQL_SA_PASSWORD").is_none() {
        bail!(
            "MSSQL_SA_PASSWORD is not set; the sqlserver tests need it \
             (`set -a; . local/.secrets; set +a`). It is never echoed (spec/21 §3.2)."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(tier: Tier) -> Vec<&'static str> {
        steps(tier, "1.98")
            .unwrap()
            .iter()
            .map(|step| step.name)
            .collect()
    }

    #[test]
    fn the_gate_tier_runs_the_cheap_steps_first() {
        // spec/21 §1.3.
        assert_eq!(
            names(Tier::Gate),
            [
                "fmt-check",
                "clippy",
                "checked-arithmetic",
                "test-pauses",
                "test",
                "doctest",
                "doc",
                "verify-dictionaries",
                "verify-pipelines",
                "verify-containers",
                "deny"
            ]
        );
    }

    #[test]
    fn tier_zero_is_formatting_alone() {
        assert_eq!(names(Tier::Fast), ["fmt-check"]);
    }

    #[test]
    fn formatting_is_the_xtask_task_never_cargo_fmt_all() {
        // spec/21 §1.4, spec/17 §1.0.
        for tier in [Tier::Fast, Tier::Gate] {
            let first = &steps(tier, "1.98").unwrap()[0];
            assert_eq!(first.command, ["cargo", "xtask", "fmt-check"]);
        }
    }

    #[test]
    fn the_doc_step_denies_warnings_for_itself_only() {
        let plan = steps(Tier::Gate, "1.98").unwrap();
        let doc = plan.iter().find(|step| step.name == "doc").unwrap();
        assert_eq!(doc.env, [("RUSTDOCFLAGS", "-D warnings".to_string())]);
        assert!(
            plan.iter()
                .filter(|s| s.name != "doc")
                .all(|s| s.env.is_empty())
        );
    }

    #[test]
    fn tier_one_needs_neither_podman_nor_the_stack() {
        // spec/21 §2.3: Clippy compiles the live tests; nothing runs them.
        for step in steps(Tier::Gate, "1.98").unwrap() {
            let joined = step.command.join(" ");
            assert_eq!(
                joined.contains("all-features"),
                step.name == "clippy",
                "{joined}"
            );
            assert!(!joined.contains("compose"), "{joined}");
            assert!(!joined.contains("podman"), "{joined}");
        }
    }

    #[test]
    fn the_flows_run_one_at_a_time() {
        // spec/21 §2.2.
        let flows = &steps(Tier::Flows, "1.98").unwrap()[0];
        assert!(flows.command.contains(&"--test-threads=1".to_string()));
    }

    #[test]
    fn the_stack_tier_leaves_the_compose_tests_to_tier_three() {
        // spec/21 §8.1.1.
        let joined: Vec<String> = steps(Tier::Stack, "1.98")
            .unwrap()
            .iter()
            .map(|step| step.command.join(" "))
            .collect();
        assert!(!joined[0].contains("ihb-e2e"), "{joined:?}");
        assert!(!joined[1].contains("compose"), "{joined:?}");
    }

    /// The code of every source file under `dir`, without its unit tests.
    fn code_under(dir: &Path, into: &mut String) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                code_under(&path, into);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                into.push_str(text.split("#[cfg(test)]\nmod ").next().unwrap_or_default());
            }
        }
    }

    #[test]
    fn every_setting_in_the_specification_is_read() {
        // `spec/02-configuration.md` §1.9. An operator who sets one that is
        // not read is told nothing, and it does nothing.
        //
        // Read by a dependency, which `ihb-tls` has a test of its own for.
        const ELSEWHERE: [&str; 1] = ["SSL_CERT_FILE"];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut code = String::new();
        for entry in std::fs::read_dir(root.join("crates")).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                code_under(&src, &mut code);
            }
        }

        let spec = std::fs::read_to_string(root.join("spec/02-configuration.md")).unwrap();
        let mut settings = 0;
        let mut unread = Vec::new();
        for row in spec.lines() {
            let Some((name, rest)) = row.strip_prefix("| `").and_then(|row| row.split_once('`'))
            else {
                continue;
            };
            let is_setting = name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !is_setting {
                continue;
            }
            settings += 1;
            let read = code.contains(&format!("\"{name}\"")) || ELSEWHERE.contains(&name);
            if !read && !rest.contains("Accepted and ignored") {
                unread.push(name);
            }
        }
        assert!(settings > 150, "only {settings} settings were found");
        assert!(unread.is_empty(), "documented and never read: {unread:?}");
    }

    #[test]
    fn the_stack_tier_runs_every_live_test() {
        // spec/21 §8.1.2. No file name or source spelling is required.
        let packages = serde_json::json!({"packages": [
            {"name":"new-service","features":{"sqlserver":[], "emulator":[]}},
            {"name":"ihb-e2e","features":{"emulator":[], "compose":[]}},
            {"name":"dashboard","features":{"cosmos":[]}}
        ]});
        let plan = live_tests(&packages).unwrap();
        assert_eq!(
            plan[0].command.join(" "),
            "cargo test --tests -p new-service --features new-service/emulator,new-service/sqlserver"
        );
        assert_eq!(
            plan[1].command.join(" "),
            "cargo test --tests -p ihb-e2e --features ihb-e2e/emulator"
        );
        assert!(live_tests(&serde_json::json!({"packages":[]})).is_err());
    }

    #[test]
    fn the_msrv_step_names_the_declared_toolchain() {
        let step = &steps(Tier::Msrv, "1.98").unwrap()[0];
        assert_eq!(
            step.command,
            ["cargo", "+1.98", "check", "--workspace", "--all-targets"]
        );
    }

    #[test]
    fn only_a_toolchain_input_triggers_the_msrv_build() {
        let files =
            |names: &[&str]| -> Vec<String> { names.iter().map(ToString::to_string).collect() };
        assert!(msrv_needed(&files(&["README.md", "Cargo.lock"])));
        assert!(msrv_needed(&files(&["rust-toolchain.toml"])));
        assert!(msrv_needed(&files(&["Cargo.toml"])));
        // A crate's own manifest is not a toolchain input: it cannot move
        // the workspace's floor without the lock changing too.
        assert!(!msrv_needed(&files(&[
            "crates/db-sender/Cargo.toml",
            "spec/21-local-ci.md"
        ])));
    }

    #[test]
    fn the_command_line_is_parsed() {
        let args =
            |list: &[&str]| -> Vec<String> { list.iter().map(ToString::to_string).collect() };
        assert_eq!(
            parse(&args(&[])).unwrap(),
            Options {
                tier: Tier::Gate,
                keep_going: false,
                changed: ChangedFilter::None,
                action: Action::Run,
            }
        );
        assert_eq!(
            parse(&args(&["--tier", "smoke", "--changed"])).unwrap(),
            Options {
                tier: Tier::Smoke,
                keep_going: false,
                changed: ChangedFilter::Auto,
                action: Action::Run,
            }
        );
        assert_eq!(
            parse(&args(&["--tier", "smoke", "--changed", "origin/main"])).unwrap(),
            Options {
                tier: Tier::Smoke,
                keep_going: false,
                changed: ChangedFilter::Base("origin/main".to_string()),
                action: Action::Run,
            }
        );
        assert_eq!(
            parse(&args(&["--tier", "stack", "--keep-going"])).unwrap(),
            Options {
                tier: Tier::Stack,
                keep_going: true,
                changed: ChangedFilter::None,
                action: Action::Run,
            }
        );
        assert_eq!(
            parse(&args(&["--pre-push"])).unwrap(),
            Options {
                tier: Tier::Gate,
                keep_going: false,
                changed: ChangedFilter::None,
                action: Action::PrePush,
            }
        );
        assert!(parse(&args(&["--tier", "nope"])).is_err());
        assert!(parse(&args(&["--tier"])).is_err());
        assert!(parse(&args(&["--wat"])).is_err());
    }

    #[test]
    fn smoke_tier_runs_cheap_checks_then_lib_tests() {
        let plan = smoke_steps(&impact::Scope::Workspace, SmokeVerifiers::default(), true);
        let names_list: Vec<&str> = plan.iter().map(|s| s.name).collect();
        assert_eq!(
            names_list,
            [
                "fmt-check",
                "checked-arithmetic",
                "test-pauses",
                "clippy",
                "test-smoke"
            ]
        );
        let test_step = plan.last().unwrap();
        assert_eq!(
            test_step.command,
            [
                "cargo",
                "nextest",
                "run",
                "--profile",
                "smoke",
                "--workspace",
                "--lib"
            ]
        );
        let fallback = smoke_steps(
            &impact::Scope::Packages(vec!["buswatch".into()]),
            SmokeVerifiers::default(),
            false,
        );
        assert_eq!(
            fallback.last().unwrap().command,
            ["cargo", "test", "-p", "buswatch", "--lib"]
        );
    }

    #[test]
    fn clean_room_path_strips_wrapper_directories() {
        let raw = OsStr::new(
            "/usr/bin:/Users/test/.local/lib/kache/shims:/Users/test/.cache/sccache/bin:/bin",
        );
        let cleaned = clean_path_value(raw).unwrap();
        assert_eq!(cleaned, OsStr::new("/usr/bin:/bin"));
    }

    #[test]
    fn rustup_comes_before_any_other_cargo() {
        // `spec/21` §2.5.1.
        let raw = OsStr::new("/opt/homebrew/bin:/Users/test/.cargo/bin:/bin");
        assert_eq!(
            prefer_dir(raw, Path::new("/Users/test/.cargo/bin")).unwrap(),
            OsStr::new("/Users/test/.cargo/bin:/opt/homebrew/bin:/bin")
        );
    }

    #[test]
    fn the_build_image_uses_the_pinned_toolchain() {
        // `spec/18` §2.5.1 and `spec/containerization-with-podman/index.md`:
        // the images are compiled by the compiler the gate ran.
        let root = crate::workspace_root().unwrap();
        let pinned = std::fs::read_to_string(root.join("rust-toolchain.toml")).unwrap();
        let channel = pinned
            .lines()
            .find_map(|line| line.strip_prefix("channel = "))
            .unwrap()
            .trim_matches('"')
            .to_string();
        let containerfile = std::fs::read_to_string(root.join("Containerfile")).unwrap();
        assert!(
            containerfile.contains(&format!("ARG RUST_VERSION={channel}")),
            "Containerfile does not build with {channel}"
        );
    }

    #[test]
    fn the_image_listens_where_the_platform_can_reach_it() {
        // `spec/18-deployment.md` §2.8, §2.8.1.
        let root = crate::workspace_root().unwrap();
        let containerfile = std::fs::read_to_string(root.join("Containerfile")).unwrap();
        for setting in ["ENV HEALTH_CHECK_HOST=0.0.0.0", "ENV HOST=0.0.0.0"] {
            assert!(
                containerfile.lines().any(|line| line == setting),
                "{setting}"
            );
        }
    }

    #[test]
    fn untracked_source_cannot_reuse_a_stamp() {
        // spec/21 §7.2.1. The path stays the same while its content changes.
        let root = std::env::temp_dir().join(format!("ihb-untracked-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "test",
            ],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let fingerprint = || pre_push_fingerprint(&root, PrePushMode::Smoke).unwrap();
        assert!(fingerprint().is_some());
        for source in ["fn main() {}", "invalid"] {
            std::fs::write(root.join("added.rs"), source).unwrap();
            assert_eq!(fingerprint(), None);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pre_push_stamp_matches_and_invalidates_cleanly() {
        let dir = std::env::temp_dir().join(format!("ihb-stamp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let stamp = dir.join("pre-push.stamp");
        assert!(!stamp_matches(&stamp, "abc|smoke|deadbeef"));
        write_stamp(&stamp, "abc|smoke|deadbeef").unwrap();
        assert!(stamp_matches(&stamp, "abc|smoke|deadbeef"));
        assert!(!stamp_matches(&stamp, "abc|gate|deadbeef"));
        assert!(!stamp_matches(&stamp, "def|smoke|deadbeef"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `spec/21` §9.1 — the workflow does not carry its own list.
    ///
    /// Every `cargo` invocation in `gate.yml` MUST be `cargo xtask gate ...`,
    /// `cargo xtask msrv` (which only reads the declared version so the
    /// msrv job can install it), or `cargo xtask stack` (the container runtime
    /// helper, `spec/21` §6). Anything else is a second list, which is
    /// the drift `spec/21` §1.2 records.
    #[test]
    fn the_workflow_only_calls_the_task() {
        let path = crate::workspace_root()
            .unwrap()
            .join(".github/workflows/gate.yml");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut offenders = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            let command = trimmed
                .trim_start_matches("- ")
                .strip_prefix("run: ")
                .unwrap_or(trimmed);
            if command.starts_with("cargo ")
                && !command.starts_with("cargo xtask gate")
                && !command.starts_with("cargo xtask msrv")
                && !command.starts_with("cargo xtask stack")
            {
                offenders.push(command.to_string());
            }
        }
        assert_eq!(
            offenders,
            Vec::<String>::new(),
            "gate.yml lists steps of its own (spec/21 §1.1)"
        );
    }
}
