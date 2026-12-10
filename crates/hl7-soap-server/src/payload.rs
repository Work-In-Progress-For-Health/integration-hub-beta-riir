//! Taking the business payload back out of the request text.
//!
//! Implements the `XmlPayload` half of `spec/08-hl7-soap-server.md` §3
//! step 12, and feeds the conversion of step 10.
//!
//! # Why this is not done from the parsed tree
//!
//! `hl7-2-soap` parses the envelope into an `Element` tree, which is what
//! §3's element-name checks read. That tree has no serialiser, and writing
//! one would mean this crate deciding how to re-render attributes,
//! namespaces and empty elements — inventing an XML document that never
//! arrived, and then storing it as if it had.
//!
//! `XmlPayload` is an audit record. It should be the bytes the sender sent,
//! character for character, so that an operator comparing it against the
//! sender's own logs sees the same thing. So the payload is *located* in the
//! original text and sliced out of it, rather than rebuilt.
//!
//! # Namespace declarations
//!
//! A payload whose `xmlns` is declared on an ancestor rather than on itself
//! loses that declaration when it is sliced out. That is accepted, because
//! nothing downstream resolves it: `hl7-2-from-xml-into-er7` 0.6 matches on
//! local name (`spec/06-validation.md` §5.8.1), and the message store keeps
//! the whole SOAP request as `RawPayload` beside this, so the full context
//! is never actually lost.

/// The raw XML of the first element with this local name.
///
/// Returns the slice from its opening `<` to the end of its closing tag,
/// including both. Handles any namespace prefix, self-closing elements, and
/// elements nested inside others of the same name.
///
/// # Examples
///
/// ```
/// use hl7_soap_server::payload::extract;
///
/// let request = concat!(
///     r#"<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/">"#,
///     r#"<SOAP-ENV:Body><ns0:ADT_A05 xmlns:ns0="urn:hl7-org:v2xml">"#,
///     r#"<ns0:MSH><ns0:MSH.10>M1</ns0:MSH.10></ns0:MSH>"#,
///     r#"</ns0:ADT_A05></SOAP-ENV:Body></SOAP-ENV:Envelope>"#,
/// );
///
/// let payload = extract(request, "ADT_A05").expect("the payload is there");
///
/// assert!(payload.starts_with(r#"<ns0:ADT_A05 xmlns:ns0="urn:hl7-org:v2xml">"#));
/// assert!(payload.ends_with("</ns0:ADT_A05>"));
/// assert!(!payload.contains("Envelope"), "and nothing outside it");
/// ```
///
/// An unprefixed payload works the same way:
///
/// ```
/// use hl7_soap_server::payload::extract;
///
/// let request = "<Envelope><Body><ADT_A39><MSH/></ADT_A39></Body></Envelope>";
///
/// assert_eq!(extract(request, "ADT_A39"), Some("<ADT_A39><MSH/></ADT_A39>"));
/// ```
#[must_use]
pub fn extract<'a>(request: &'a str, local_name: &str) -> Option<&'a str> {
    let (start, qualified) = find_open_tag(request, local_name, 0)?;

    // A self-closing payload — `<ADT_A05/>` — has no closing tag to find.
    let open_end = tag_end(request, start)?;
    let open_tag = request.get(start..open_end)?;
    if open_tag.trim_end_matches('>').ends_with('/') {
        return Some(open_tag);
    }

    let close_prefix = format!("</{qualified}");
    let mut depth = 1_usize;
    let mut cursor = open_end;

    while depth > 0 {
        let lt = next_markup_tag(request, cursor)?;
        let tail = request.get(lt..)?;
        if tail.starts_with("</") {
            let close_end = tag_end(request, lt)?;
            let tag_text = request.get(lt..close_end)?.trim_end_matches('>').trim();
            if tag_text == close_prefix {
                depth = depth.checked_sub(1)?;
            }
            cursor = close_end;
        } else {
            let end = tag_end(request, lt)?;
            if let Some((tag_q, self_closing)) = parse_open_tag(request, lt, end)
                && tag_q == qualified
                && !self_closing
            {
                depth = depth.checked_add(1)?;
            }
            cursor = end;
        }
    }

    request.get(start..cursor)
}

/// Advance to the next `'<'` at or after `from` that is not inside an XML
/// comment (`<!--...-->`) or CDATA section (`<![CDATA[...]]>`).
fn next_markup_tag(request: &str, mut from: usize) -> Option<usize> {
    while let Some(rel) = request.get(from..)?.find('<') {
        let at = from.checked_add(rel)?;
        let tail = request.get(at..)?;
        if tail.starts_with("<!--") {
            let after_open = at.checked_add(4)?;
            let close_rel = request.get(after_open..)?.find("-->")?;
            from = after_open.checked_add(close_rel)?.checked_add(3)?;
        } else if tail.starts_with("<![CDATA[") {
            let after_open = at.checked_add(9)?;
            let close_rel = request.get(after_open..)?.find("]]>")?;
            from = after_open.checked_add(close_rel)?.checked_add(3)?;
        } else {
            return Some(at);
        }
    }
    None
}

/// Extract `(qualified_name, self_closing)` from an opening tag spanning `start..end`.
fn parse_open_tag(request: &str, start: usize, end: usize) -> Option<(&str, bool)> {
    let raw = request.get(start.checked_add(1)?..end)?;
    if raw.starts_with(['/', '?', '!']) {
        return None;
    }
    let body = raw.trim_end_matches('>');
    let self_closing = body.ends_with('/');
    let name_end = body
        .find(|c: char| c == '/' || c.is_whitespace())
        .unwrap_or(body.len());
    let qualified = body.get(..name_end)?;
    if qualified.is_empty() || qualified.matches(':').count() > 1 {
        return None;
    }
    Some((qualified, self_closing))
}

/// Find the first opening tag whose local name equals `local_name`, in one
/// forward pass skipping comments, CDATA sections, and attributes.
fn find_open_tag<'a>(request: &'a str, local_name: &str, from: usize) -> Option<(usize, &'a str)> {
    if local_name.is_empty() {
        return None;
    }
    let mut cursor = from;
    while let Some(lt) = next_markup_tag(request, cursor) {
        let Some(end) = tag_end(request, lt) else {
            cursor = lt.checked_add(1)?;
            continue;
        };
        if let Some((qualified, _)) = parse_open_tag(request, lt, end) {
            let local = qualified
                .split_once(':')
                .map_or(qualified, |(_, suffix)| suffix);
            if local == local_name {
                return Some((lt, qualified));
            }
        }
        cursor = end;
    }
    None
}

/// One past the `>` that ends the tag beginning at `start`, ignoring `>` inside quotes.
fn tag_end(request: &str, start: usize) -> Option<usize> {
    let tail = request.get(start..)?;
    let mut quote: Option<char> = None;
    for (offset, ch) in tail.char_indices() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            (None, '>') => return start.checked_add(offset)?.checked_add(1),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real LIMS request.
    const LIMS: &str = include_str!("../../../local/sample_messages/lims-to-mpi.sample.xml");

    #[test]
    fn the_real_lims_payload_comes_out_whole() {
        // spec/08-hl7-soap-server.md §3 step 12 — this is what is stored as
        // `XmlPayload`, so it is checked against the actual sample rather
        // than a synthetic envelope.
        let payload = extract(LIMS, "ADT_A05").expect("the sample carries an ADT_A05");

        assert!(payload.starts_with("<ns0:ADT_A05 "), "{}", &payload[..40]);
        assert!(payload.ends_with("</ns0:ADT_A05>"));
        assert!(!payload.contains("SOAP-ENV"), "nothing from the envelope");
        assert!(
            payload.contains("6778031837018553261z82215"),
            "MSH-10 is in it"
        );
    }

    #[test]
    fn the_extracted_payload_still_converts() {
        // The point of extracting it. If this passes, the SOAP flow works
        // end to end at the conversion boundary.
        let payload = extract(LIMS, "ADT_A05").unwrap();
        let er7 = ihb_validation::xml_to_er7(payload).expect("the real payload converts");

        assert!(er7.starts_with("MSH|^~\\&"), "{er7}");
        assert!(er7.contains("ADT^A28"), "{er7}");
    }

    #[test]
    fn every_prefix_spelling_is_read_alike() {
        // spec/08-hl7-soap-server.md §3.2 — the same envelope arrives as
        // `soapenv:`, `soap:`, `SOAP-ENV:` or unprefixed depending on the
        // sending stack.
        for prefix in ["soapenv:", "soap:", "SOAP-ENV:", ""] {
            let request = format!(
                "<{prefix}Envelope><{prefix}Body>\
                 <ADT_A05><MSH><MSH.10>M1</MSH.10></MSH></ADT_A05>\
                 </{prefix}Body></{prefix}Envelope>"
            );

            assert_eq!(
                extract(&request, "ADT_A05"),
                Some("<ADT_A05><MSH><MSH.10>M1</MSH.10></MSH></ADT_A05>"),
                "prefix {prefix:?}"
            );
        }
    }

    #[test]
    fn a_payload_prefix_may_differ_from_the_envelopes() {
        // Which is exactly what the real LIMS message does: `SOAP-ENV:` on
        // the envelope, `ns0:` on the payload.
        let request = "<S:Envelope><S:Body><p:ADT_A05 xmlns:p=\"urn:hl7-org:v2xml\">\
                       <p:MSH/></p:ADT_A05></S:Body></S:Envelope>";

        assert_eq!(
            extract(request, "ADT_A05"),
            Some("<p:ADT_A05 xmlns:p=\"urn:hl7-org:v2xml\"><p:MSH/></p:ADT_A05>")
        );
    }

    #[test]
    fn a_self_closing_payload_has_no_closing_tag_to_find() {
        assert_eq!(
            extract("<Envelope><Body><ADT_A05/></Body></Envelope>", "ADT_A05"),
            Some("<ADT_A05/>")
        );
        assert_eq!(
            extract(
                "<Envelope><Body><ns0:ADT_A05 /></Body></Envelope>",
                "ADT_A05"
            ),
            Some("<ns0:ADT_A05 />")
        );
    }

    #[test]
    fn a_name_that_is_a_prefix_of_another_is_not_matched() {
        // `MSH` must not match inside `MSH.10`, and `ADT_A05` must not
        // match inside `ADT_A05X`. Getting this wrong slices the payload at
        // the wrong place and stores a fragment.
        let request = "<Body><ADT_A05X><MSH.10>M1</MSH.10></ADT_A05X></Body>";
        assert_eq!(extract(request, "ADT_A05"), None);

        let nested = "<Body><X><MSH.10>M1</MSH.10><MSH>h</MSH></X></Body>";
        assert_eq!(extract(nested, "MSH"), Some("<MSH>h</MSH>"));
    }

    #[test]
    fn an_element_nested_inside_one_of_the_same_name_is_counted() {
        // Not a shape HL7 produces, but the depth counting is the part of
        // this that is easy to get wrong, and a wrong answer here would
        // truncate a payload silently.
        let request = "<Body><A><A>inner</A>outer</A></Body>";
        assert_eq!(extract(request, "A"), Some("<A><A>inner</A>outer</A>"));
    }

    #[test]
    fn a_missing_payload_is_none_rather_than_a_panic() {
        assert_eq!(extract("<Envelope><Body/></Envelope>", "ADT_A05"), None);
        assert_eq!(extract("", "ADT_A05"), None);
        assert_eq!(extract("<ADT_A05>never closed", "ADT_A05"), None);
    }

    #[test]
    fn arbitrary_text_never_panics() {
        // This runs on input from a public endpoint, before any of it has
        // been trusted. `hl7-2-soap` has already parsed it, but this
        // function reads the raw bytes, so it gets its own check.
        for input in [
            "<<<<>>>>",
            "</>",
            "<:>",
            "<a:b:ADT_A05>",
            "<ADT_A05",
            "ADT_A05",
            "<ADT_A05></ADT_A05",
            "< ADT_A05 >",
            "<ADT_A05/></ADT_A05>",
        ] {
            let _ = extract(input, "ADT_A05");
        }

        // And with multi-byte characters around the boundaries, which is
        // the shape that broke `ihb_telemetry::redact`.
        for input in ["<ADT_A05>🏥</ADT_A05>", "🏥<ADT_A05/>🏥", "<ADT_A05>é"] {
            let _ = extract(input, "ADT_A05");
        }
    }

    #[test]
    fn attributes_with_angle_brackets_and_comments_do_not_truncate_payload() {
        // spec/08-hl7-soap-server.md §3 step 12.
        let with_quoted_angles = concat!(
            r#"<Envelope><Body>"#,
            r#"<ns0:ADT_A05 attr="a/>" other='x>y'><ns0:MSH/></ns0:ADT_A05>"#,
            r#"</Body></Envelope>"#,
        );
        assert_eq!(
            extract(with_quoted_angles, "ADT_A05"),
            Some(r#"<ns0:ADT_A05 attr="a/>" other='x>y'><ns0:MSH/></ns0:ADT_A05>"#)
        );

        let with_comments = concat!(
            "<!-- <ADT_A05><MSH>decoy</MSH></ADT_A05> -->",
            "<Envelope><Body>",
            "<ADT_A05><!-- </ADT_A05> --><MSH/></ADT_A05>",
            "</Body></Envelope>",
        );
        assert_eq!(
            extract(with_comments, "ADT_A05"),
            Some("<ADT_A05><!-- </ADT_A05> --><MSH/></ADT_A05>")
        );
    }

    #[test]
    fn comment_flood_before_payload_stays_linear_time() {
        let comments = "<!-- <ADT_A05/> -->".repeat(25_000);
        let request =
            format!("<Envelope><Body>{comments}<ADT_A05><MSH/></ADT_A05></Body></Envelope>");
        let start = std::time::Instant::now();
        let extracted = extract(&request, "ADT_A05");
        assert_eq!(extracted, Some("<ADT_A05><MSH/></ADT_A05>"));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }
}
