//! What an error may say about the message it refuses.
//!
//! Implements `spec/06-validation.md` §8.2 and §8.2a.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ihb_validation::{
    Flow, grammar, parse, validate_and_convert, validate_standard_parsed, xml_to_er7,
};

/// Text no error may repeat, as the start of a line that is not a segment.
///
/// It does not begin with `Z`: a local segment may be called anything that
/// does, so the standard check says nothing about one.
const MARK: &str = "QXMARK7 SMITH 9999999999";

/// A PHW message that conforms, with room to spoil it.
fn message(structure: &str, version: &str, extra: &str) -> String {
    format!(
        "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^{structure}|M1|P|{version}\r\
         EVN||20250502092900\r\
         PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r\
         PV1||U\r{extra}"
    )
}

#[test]
fn an_error_never_quotes_text_that_is_not_a_code() {
    // `spec/06-validation.md` §8.2a. Each of these errors reaches a NACK, an
    // HTTP body, an event and a log line.
    let mut errors = Vec::new();

    for line in [MARK.to_string(), format!("{MARK}|x"), format!("{MARK}[1|x")] {
        let spoiled = message("ADT_A05", "2.5", &line);
        let result = validate_and_convert(&spoiled, Flow::Phw, None).unwrap();
        errors.push(
            result
                .error
                .expect("the flow schema refuses it")
                .to_string(),
        );

        let parsed = parse(&spoiled).unwrap();
        errors.push(
            validate_standard_parsed(&parsed, "2.5")
                .unwrap_err()
                .to_string(),
        );

        let xsd = include_str!("../schemas/2_5_1/ORU_R01_2_5_1.xsd");
        let root = grammar::load(xsd, "ORU_R01").unwrap();
        let tags = ["MSH", line.split('|').next().unwrap()];
        errors.push(
            grammar::match_structure(&root, &tags)
                .unwrap_err()
                .to_string(),
        );
    }

    let structure = message(MARK, "2.5", "");
    errors.push(
        validate_and_convert(&structure, Flow::Phw, None)
            .unwrap_err()
            .to_string(),
    );
    let version = parse(&message("ADT_A05", MARK, "")).unwrap();
    errors.push(
        validate_standard_parsed(&version, "2.5")
            .unwrap_err()
            .to_string(),
    );
    errors.push(
        validate_standard_parsed(&version, MARK)
            .unwrap_err()
            .to_string(),
    );
    errors.push(parse(MARK).unwrap_err().to_string());

    for document in [
        format!("<ADT_A05><{MARK}</ADT_A05>"),
        "<ADT_A05><PID.5><QXMARK7></PID.5></ADT_A05>".to_string(),
        "<ADT_A05><QXMARK7>".to_string(),
        "<ADT_A05><QXMARK7>x</QXMARK7></ADT_A05>".to_string(),
        "<ADT_A05><PID><QXMARK7.1>x</QXMARK7.1></PID></ADT_A05>".to_string(),
        "<ADT_A05><PID><PID.5><QXMARK7>x</QXMARK7></PID.5></PID></ADT_A05>".to_string(),
        "<ADT_A05><PID>QXMARK7</PID></ADT_A05>".to_string(),
        "<ADT_A05/><QXMARK7>x</QXMARK7>".to_string(),
    ] {
        errors.push(xml_to_er7(&document).unwrap_err().to_string());
    }

    for error in errors {
        for part in ["QXMARK7", "SMITH", "9999999999"] {
            assert!(!error.contains(part), "{part} in: {error}");
        }
    }
}

#[test]
fn an_error_still_names_a_real_code() {
    // §8.2a is about what is not a code. What is one stays, because it is
    // what an operator needs first.
    let segment = message("ADT_A05", "2.5", "QQQ|1");
    let error = validate_and_convert(&segment, Flow::Phw, None)
        .unwrap()
        .error
        .unwrap()
        .to_string();
    assert!(
        error.contains("QQQ") || error.contains("ADT_A05"),
        "{error}"
    );

    let structure = message("ADT_A03", "2.5", "");
    let error = validate_and_convert(&structure, Flow::Phw, None).unwrap_err();
    assert!(error.to_string().contains("ADT_A03"), "{error}");

    let document = "<ADT_A05><MSH><MSH.1>|</MSH.1><MSH.2>^~\\&amp;</MSH.2></MSH>\
                    <PID><PID.3><CX.4x>1</CX.4x></PID.3></PID></ADT_A05>";
    let error = xml_to_er7(document).unwrap_err();
    assert!(error.to_string().contains("PID-3"), "{error}");
}
