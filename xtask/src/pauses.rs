//! `cargo xtask check-pauses`: a fixed pause in test code must wait on state.
//!
//! Implements `spec/17-testing-and-quality.md` §5.3.1. A test waits on what it
//! observes, never on a guess about elapsed time, so a `sleep` in test code is
//! allowed in exactly three shapes: inside a loop (the body of a poll loop that
//! re-reads the state each turn); inside a test whose attribute says
//! `start_paused` (a virtual clock, `spec/17` §5.2); or on a line, or within
//! three lines below a comment, carrying `pause-ok: <reason>` (the pause is
//! the thing under test).
//!
//! Test code is every file under a crate's `tests/`, and the part of a `src/`
//! file after its first `#[cfg(test)]` line (test modules sit at the end of
//! their file here, as in `arithmetic.rs`). Production code is not read: a
//! backoff in `src/` is the product, not a test wait. Comment lines are
//! skipped, so the rule can be quoted in prose.
//!
//! The loop test is a heuristic on indentation: walk up through the lines
//! that enclose the pause, and accept if any enclosing block opens with
//! `loop`, `for` or `while`. It does not check that the loop has a deadline;
//! that is a review question.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The annotation that excuses a pause, followed by the reason.
const ANNOTATION: &str = "pause-ok:";

/// How many lines above a pause its annotation may sit.
const ANNOTATION_REACH: usize = 3;

/// How many lines above a `fn` its attributes may sit.
const ATTRIBUTE_REACH: usize = 3;

/// One fixed pause that is neither in a loop nor annotated.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Violation {
    /// 1-based line number.
    line: usize,
    /// The line, trimmed.
    text: String,
}

/// Leading whitespace of a line, in characters.
fn indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// Whether a block header opens a loop, with or without a label.
fn opens_loop(trimmed: &str) -> bool {
    let unlabelled = trimmed
        .split_once(": ")
        .filter(|(label, _)| label.starts_with('\''))
        .map_or(trimmed, |(_, rest)| rest);
    ["loop ", "loop{", "for ", "while "]
        .iter()
        .any(|head| unlabelled.starts_with(head))
}

/// The lines above `lines[index]`, nearest first. `take` rather than a slice,
/// so a bad index is an empty walk, not a panic.
fn above<'a>(lines: &'a [&'a str], index: usize) -> impl Iterator<Item = &'a &'a str> {
    lines.iter().take(index).rev()
}

/// Whether some block enclosing `lines[index]` is a loop.
fn inside_loop(lines: &[&str], index: usize) -> bool {
    let Some(own) = lines.get(index) else {
        return false;
    };
    let mut depth = indent(own);
    for line in above(lines, index) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let here = indent(line);
        if here < depth {
            if opens_loop(trimmed) {
                return true;
            }
            depth = here;
        }
    }
    false
}

/// Whether the function enclosing `lines[index]` is declared with a paused
/// clock: `start_paused` in the attribute lines just above its `fn`.
fn on_paused_clock(lines: &[&str], index: usize) -> bool {
    // Distance up from the pause to the nearest `fn` line, 0 being the line
    // directly above the pause.
    let Some(distance) = above(lines, index).position(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("fn ") || trimmed.starts_with("async fn ")
    }) else {
        return false;
    };
    // Skip the lines between the pause and the `fn`, and the `fn` itself.
    above(lines, index)
        .skip(crate::counting::next(distance))
        .take(ATTRIBUTE_REACH)
        .any(|line| line.contains("start_paused"))
}

/// Whether the pause on `lines[index]` carries an annotation: on its own line
/// or on the `ANNOTATION_REACH` lines above.
fn annotated(lines: &[&str], index: usize) -> bool {
    lines
        .iter()
        .take(crate::counting::next(index))
        .rev()
        .take(crate::counting::next(ANNOTATION_REACH))
        .any(|line| line.contains(ANNOTATION))
}

/// The unexcused pauses in `source`, from line `first` (0-based) on.
fn violations(source: &str, first: usize) -> Vec<Violation> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate().skip(first) {
        let trimmed = line.trim();
        // `fn sleep(` declares a fake's method; it is not a pause.
        if trimmed.starts_with("//") || !trimmed.contains("sleep(") || trimmed.contains("fn sleep(")
        {
            continue;
        }
        if inside_loop(&lines, index) || on_paused_clock(&lines, index) || annotated(&lines, index)
        {
            continue;
        }
        found.push(Violation {
            line: crate::counting::next(index),
            text: trimmed.to_string(),
        });
    }
    found
}

/// Where test code starts in a `src/` file: the line of the first
/// `#[cfg(test)]`, or the end of the file when there is none.
fn test_start(source: &str) -> usize {
    source
        .lines()
        .position(|line| line.trim() == "#[cfg(test)]")
        .unwrap_or_else(|| source.lines().count())
}

/// Every `.rs` file under `dir`, depth first.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, out)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Scan every crate's `tests/` and the test modules of its `src/`.
// See `gate::run` on `redundant_pub_crate` versus `unreachable_pub`.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn run() -> Result<()> {
    let mut whole = Vec::new();
    let mut modules = Vec::new();
    for entry in fs::read_dir("crates").context("reading crates/")? {
        let crate_dir = entry?.path();
        for (sub, into) in [("tests", &mut whole), ("src", &mut modules)] {
            let dir = crate_dir.join(sub);
            if dir.is_dir() {
                rust_files(&dir, into)?;
            }
        }
    }
    whole.sort();
    modules.sort();

    let mut report = Vec::new();
    let mut scanned = 0_usize;
    for (files, whole_file) in [(&whole, true), (&modules, false)] {
        for file in files {
            let source = fs::read_to_string(file).with_context(|| file.display().to_string())?;
            let first = if whole_file { 0 } else { test_start(&source) };
            scanned = scanned.checked_add(1).unwrap_or(scanned);
            for violation in violations(&source, first) {
                report.push(format!(
                    "{}:{}: a fixed pause in a test; wait on state, or say why with `{ANNOTATION} <reason>`\n    {}",
                    file.display(),
                    violation.line,
                    violation.text
                ));
            }
        }
    }
    if report.is_empty() {
        println!("check-pauses: {scanned} files, no unexcused fixed pause");
        return Ok(());
    }
    for line in &report {
        eprintln!("{line}");
    }
    bail!(
        "{} fixed pause(s) in test code (see spec/17 §5.3)",
        report.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(source: &str) -> Vec<usize> {
        violations(source, 0).iter().map(|v| v.line).collect()
    }

    #[test]
    fn a_bare_sleep_is_found_by_line() {
        let source = "fn t() {\n    start();\n    tokio::time::sleep(D).await;\n}\n";
        assert_eq!(lines(source), vec![3]);
        assert_eq!(lines("std::thread::sleep(D);"), vec![1]);
    }

    #[test]
    fn a_sleep_in_a_poll_loop_passes() {
        let source = "fn t() {\n    for _ in 0..200 {\n        if ready() {\n            break;\n        }\n        tokio::time::sleep(D).await;\n    }\n}\n";
        assert_eq!(lines(source), Vec::<usize>::new());
        let labelled =
            "'wait: loop {\n    if ready() {\n        break 'wait;\n    }\n    sleep(D);\n}\n";
        assert_eq!(lines(labelled), Vec::<usize>::new());
        let in_while = "while !ready() {\n    sleep(D);\n}\n";
        assert_eq!(lines(in_while), Vec::<usize>::new());
    }

    #[test]
    fn a_sleep_after_a_loop_has_ended_is_still_found() {
        let source = "fn t() {\n    for _ in 0..3 {\n        poll();\n    }\n    sleep(D);\n}\n";
        assert_eq!(lines(source), vec![5]);
    }

    #[test]
    fn a_sleep_in_a_closure_inside_a_loop_passes() {
        let source = "loop {\n    spawn(async move {\n        sleep(D).await;\n    });\n}\n";
        assert_eq!(lines(source), Vec::<usize>::new());
    }

    #[test]
    fn an_annotation_with_a_reason_excuses_one_pause() {
        let same_line = "sleep(D); // pause-ok: the gap is the stimulus";
        assert_eq!(lines(same_line), Vec::<usize>::new());
        let above = "fn t() {\n    // pause-ok: the gap is the stimulus.\n    sleep(D);\n}\n";
        assert_eq!(lines(above), Vec::<usize>::new());
        let too_far = "// pause-ok: far away\n\n\n\n\nsleep(D);\n";
        assert_eq!(lines(too_far), vec![6]);
    }

    #[test]
    fn a_sleep_on_a_paused_clock_passes_and_on_the_real_one_does_not() {
        let paused =
            "#[tokio::test(start_paused = true)]\nasync fn t() {\n    sleep(D).await;\n}\n";
        assert_eq!(lines(paused), Vec::<usize>::new());
        let real = "#[tokio::test]\nasync fn t() {\n    sleep(D).await;\n}\n";
        assert_eq!(lines(real), vec![3]);
        let neighbour = "#[tokio::test(start_paused = true)]\nasync fn a() {}\n\n#[tokio::test]\nasync fn b() {\n    sleep(D).await;\n}\n";
        assert_eq!(lines(neighbour), vec![6]);
    }

    #[test]
    fn a_fakes_sleep_method_is_not_a_pause() {
        assert_eq!(
            lines("    async fn sleep(&mut self, seconds: f64) {\n"),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn prose_and_names_that_merely_contain_sleep_are_not_pauses() {
        let source =
            "// never sleep(1) in a test\nlet sleeping = 1;\nlet slept = watcher.sleeper;\n";
        assert_eq!(lines(source), Vec::<usize>::new());
    }

    #[test]
    fn only_the_test_module_of_a_source_file_is_read() {
        let source = "fn production() {\n    sleep(D);\n}\n#[cfg(test)]\nmod tests {\n    fn t() {\n        sleep(D);\n    }\n}\n";
        let first = test_start(source);
        let found: Vec<usize> = violations(source, first).iter().map(|v| v.line).collect();
        assert_eq!(found, vec![7]);
        assert_eq!(test_start("fn only_production() {}\n"), 1);
    }
}
