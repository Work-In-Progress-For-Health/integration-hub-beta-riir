//! The `promslens` binary: `spec/promslens.md` `§6`.
//!
//! Output goes to stdout and stderr only, never to a log sink (`§1.3`).

// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): denied for the whole
// crate. Tests may use plain operators and indexing (RCA-EXC-5).
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::integer_division,
        clippy::unreachable,
        clippy::float_arithmetic,
        clippy::float_cmp,
        clippy::lossy_float_literal
    )
)]

use std::collections::BTreeSet;
use std::io::Read as _;
use std::process::ExitCode;

use promslens::bundle;
use promslens::compare::{Comparison, Reach, Settings, compare, effects, forward};
use promslens::reverse::{Reversed, reverse};

/// The usage text (`§6.1`).
const USAGE: &str = "usage: promslens <command>
  reverse BUNDLE            the WPAS XML a Bundle came from
  transform XML             the Bundle the transformer makes of WPAS XML
  fields FILE [--values]    which XML field feeds which FHIR field, for either
  compare BUNDLE XML [--values]
  verify BUNDLE [--values]  does the reversed XML give the same Bundle
A file of - is standard input. Values are patient data, so they are shown only
with --values.";

/// Why a command stopped (`§6.2`).
enum Failure {
    /// Exit 2.
    Usage,
    /// Exit 1. A reason, never message content.
    Error(String),
}

impl<E: std::fmt::Display> From<E> for Failure {
    fn from(error: E) -> Self {
        Self::Error(error.to_string())
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let given = args.len();
    args.retain(|arg| arg != "--values");
    let values = args.len() != given;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let outcome = match args.as_slice() {
        ["reverse", file] if !values => reverse_command(file),
        ["transform", file] if !values => transform_command(file),
        ["fields", file] => fields_command(file, values),
        ["compare", bundle, xml] => compare_command(bundle, xml, values),
        ["verify", file] => verify_command(file, values),
        _ => Err(Failure::Usage),
    };
    match outcome {
        Ok(code) => code,
        Err(Failure::Usage) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::Error(error)) => {
            eprintln!("promslens: {error}");
            ExitCode::from(1)
        }
    }
}

/// The text of a file, or of standard input for `-`.
fn read(file: &str) -> Result<String, Failure> {
    let mut text = String::new();
    if file == "-" {
        std::io::stdin().read_to_string(&mut text)?;
    } else {
        text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    }
    Ok(text)
}

/// Print the notes of a reversal to stderr, so stdout stays XML.
fn print_notes(reversed: &Reversed) {
    for note in &reversed.notes {
        eprintln!("note: {note}");
    }
}

/// `promslens reverse` (`§3`).
fn reverse_command(file: &str) -> Result<ExitCode, Failure> {
    let reversed = reverse(&bundle::read(&read(file)?)?);
    print_notes(&reversed);
    print!("{}", reversed.to_xml());
    Ok(ExitCode::SUCCESS)
}

/// `promslens transform` (`§4.1`).
fn transform_command(file: &str) -> Result<ExitCode, Failure> {
    let made = forward(&read(file)?, &Settings::default())?;
    println!("{}", serde_json::to_string_pretty(&made)?);
    Ok(ExitCode::SUCCESS)
}

/// `promslens fields` (`§4.3`), for a Bundle or an XML message.
fn fields_command(file: &str, values: bool) -> Result<ExitCode, Failure> {
    let text = read(file)?;
    let (xml, settings) = if text.trim_start().starts_with('<') {
        (text, Settings::default())
    } else {
        let bundle = bundle::read(&text)?;
        let reversed = reverse(&bundle);
        print_notes(&reversed);
        (reversed.to_xml(), Settings::of(&bundle))
    };

    let mut fed = BTreeSet::new();
    for effect in effects(&xml, &settings)? {
        if values {
            println!("<{}> {}", effect.tag, effect.value);
        } else {
            println!("<{}>", effect.tag);
        }
        match effect.reach {
            Reach::Decides => println!("  decides what kind of Bundle it is"),
            Reach::Paths(paths) if paths.is_empty() => println!("  not used"),
            Reach::Paths(paths) => {
                for path in &paths {
                    println!("  {path}");
                }
                fed.extend(paths);
            }
        }
    }
    println!("from no single field");
    for path in bundle::flatten(&forward(&xml, &settings)?).keys() {
        if !fed.contains(path) {
            println!("  {path}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `promslens compare` (`§5`).
fn compare_command(bundle: &str, xml: &str, values: bool) -> Result<ExitCode, Failure> {
    if bundle == "-" && xml == "-" {
        return Err(Failure::Usage);
    }
    let found = compare(&bundle::read(&read(bundle)?)?, &read(xml)?)?;
    for tag in &found.unused {
        println!("not used: <{tag}>");
    }
    Ok(report(&found, values))
}

/// `promslens verify` (`§5.4`).
fn verify_command(file: &str, values: bool) -> Result<ExitCode, Failure> {
    let bundle = bundle::read(&read(file)?)?;
    let reversed = reverse(&bundle);
    print_notes(&reversed);
    Ok(report(&compare(&bundle, &reversed.to_xml())?, values))
}

/// Print the differences, and the exit status they give (`§6.2`).
fn report(found: &Comparison, values: bool) -> ExitCode {
    for difference in &found.differences {
        let kind = match (&difference.in_bundle, &difference.from_xml) {
            (Some(_), None) => "only in the Bundle",
            (None, _) => "only from the XML",
            (Some(_), Some(_)) => "different",
        };
        let tags: Vec<String> = difference
            .tags
            .iter()
            .map(|tag| format!("<{tag}>"))
            .collect();
        println!("{kind}: {} {}", difference.path, tags.join(" "));
        if values {
            for (side, value) in [
                ("Bundle", &difference.in_bundle),
                ("XML", &difference.from_xml),
            ] {
                if let Some(value) = value {
                    println!("  {side}: {value}");
                }
            }
        }
    }
    if found.differences.is_empty() {
        println!("the XML gives this Bundle");
        return ExitCode::SUCCESS;
    }
    println!("{} difference(s)", found.differences.len());
    ExitCode::from(1)
}
