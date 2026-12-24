//! The command itself (`spec/promslens.md` `§6`).

use std::io::Write as _;
use std::process::{Command, Output, Stdio};

/// A sample event, which is synthetic.
const SAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../local/sample_messages/wpas-to-proms.sample.xml"
);

/// Run `promslens` with this on standard input.
fn promslens(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_promslens"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that ends without reading its input closes the pipe first.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

/// What it printed.
fn printed(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn a_message_goes_round_the_commands() {
    let bundle = printed(&promslens(&["transform", SAMPLE], ""));
    assert!(bundle.contains("\"Bundle\""));

    let verified = promslens(&["verify", "-"], &bundle);
    assert_eq!(verified.status.code(), Some(0), "{verified:?}");
    let compared = promslens(&["compare", "-", SAMPLE], &bundle);
    assert_eq!(compared.status.code(), Some(0), "{compared:?}");

    let xml = printed(&promslens(&["reverse", "-"], &bundle));
    let again = promslens(
        &["compare", "-", SAMPLE],
        &printed(&promslens(&["transform", "-"], &xml)),
    );
    assert_eq!(again.status.code(), Some(0), "{again:?}");
}

#[test]
fn a_report_shows_values_only_when_asked() {
    let sample = std::fs::read_to_string(SAMPLE).unwrap();
    let marked = sample.replacen("<patientSurname>", "<patientSurname>TESTMARK", 1);
    assert_ne!(marked, sample);
    let bundle = printed(&promslens(&["transform", "-"], &marked));

    for args in [
        vec!["compare", "-", SAMPLE],
        vec!["fields", "-"],
        vec!["verify", "-"],
    ] {
        let quiet = promslens(&args, &bundle);
        let all = format!(
            "{}{}",
            printed(&quiet),
            String::from_utf8_lossy(&quiet.stderr)
        );
        assert!(!all.contains("TESTMARK"), "{args:?}: {all}");
    }
    let compared = promslens(&["compare", "-", SAMPLE, "--values"], &bundle);
    assert_eq!(compared.status.code(), Some(1));
    assert!(printed(&compared).contains("TESTMARK"));
    assert!(printed(&compared).contains("<patientSurname>"));
}

#[test]
fn a_wrong_command_line_is_status_2_and_a_bad_file_status_1() {
    for args in [
        vec![],
        vec!["reverse"],
        vec!["compare", "-", "-"],
        vec!["reverse", "-", "--values"],
    ] {
        assert_eq!(promslens(&args, "").status.code(), Some(2), "{args:?}");
    }
    let refused = promslens(&["reverse", "-"], "{TESTVALUE");
    assert_eq!(refused.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&refused.stderr).contains("TESTVALUE"));
    assert_eq!(
        promslens(&["transform", "-"], "<a>TESTVALUE").status.code(),
        Some(1)
    );
}
