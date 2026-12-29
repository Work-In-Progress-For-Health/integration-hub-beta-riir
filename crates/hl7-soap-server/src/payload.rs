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

//!
//! # The payload is found by position, not by name
//!
//! The element that is authorised must be the element that is forwarded
//! (`spec/08-hl7-soap-server.md` §3.6). An element's *name* does not
//! identify it: a header entry, or an element nested in another, can carry
//! the same name as the payload and come first. So this walks to the same
//! place the processor reads, the one element child of the `Body`
//! that is itself a child of the root, and the caller checks that what was
//! sliced parses back to the very element it authorised.

use hl7_2_soap::xml::Element;
use hl7_2_soap::{Envelope, Fault};

/// How many elements are open around the `Body`: the `Envelope`.
const BODY_DEPTH: usize = 1;

/// How many elements are open around the payload: `Envelope` and `Body`.
const PAYLOAD_DEPTH: usize = 2;

/// The one element of the SOAP body (`§3.1`). The library's
/// `Envelope::payload` also checks ER7 carriage, which would replace the
/// Hub's unsupported-structure fault before the allow-list check.
pub(crate) fn single(envelope: &Envelope) -> Result<&Element, Fault> {
    match envelope.body()?.children.as_slice() {
        [payload] => Ok(payload),
        _ => Err(Fault::client(
            "SOAP Body must contain exactly one business payload element.",
        )),
    }
}

/// The raw XML of the element the envelope's `Body` carries, provided it is
/// `authorised`.
///
/// Returns the slice from the payload's opening `<` to the end of its
/// closing tag, including both. Handles any namespace prefix, self-closing
/// elements, and elements nested inside others of the same name.
///
/// `authorised` is the element the caller read its checks from. The slice is
/// parsed again and compared with it, so `None` means either that no payload
/// was found or that the two readings disagree, and in both cases there is
/// nothing safe to forward (`spec/08-hl7-soap-server.md` §3.6).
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
/// let envelope = hl7_2_soap::envelope::parse(request)?;
///
/// let payload = extract(request, envelope.payload()?).expect("the payload is there");
///
/// assert!(payload.starts_with(r#"<ns0:ADT_A05 xmlns:ns0="urn:hl7-org:v2xml">"#));
/// assert!(payload.ends_with("</ns0:ADT_A05>"));
/// assert!(!payload.contains("Envelope"), "and nothing outside it");
/// # Ok::<(), hl7_2_soap::fault::Fault>(())
/// ```
#[must_use]
pub fn extract<'a>(request: &'a str, authorised: &Element) -> Option<&'a str> {
    body_child(request).filter(|slice| {
        hl7_2_soap::xml::parse_single(slice).is_ok_and(|element| element == *authorised)
    })
}

/// The first element child of the first `Body` child of the root element.
fn body_child(request: &str) -> Option<&str> {
    let mut cursor = 0;
    let mut depth = 0_usize;
    let mut in_body = false;
    let mut payload_start = None;

    loop {
        let start = next_markup_tag(request, cursor)?;
        let end = tag_end(request, start)?;
        cursor = end;
        let tag = request.get(start..end)?;

        // A declaration opens nothing.
        if tag.starts_with("<!") {
            continue;
        }
        if tag.starts_with("</") {
            depth = depth.checked_sub(1)?;
            match payload_start {
                Some(from) if depth == PAYLOAD_DEPTH => return request.get(from..end),
                None if depth == BODY_DEPTH => in_body = false,
                _ => {}
            }
            continue;
        }

        let (local, self_closing) = parse_open_tag(tag)?;
        if payload_start.is_none() && in_body && depth == PAYLOAD_DEPTH {
            // A self-closing payload, `<ADT_A05/>`, has no closing tag to find.
            if self_closing {
                return Some(tag);
            }
            payload_start = Some(start);
        }
        if !self_closing {
            if depth == BODY_DEPTH {
                in_body = local == "Body";
            }
            depth = depth.checked_add(1)?;
        }
    }
}

/// Advance to the next `'<'` at or after `from` that is not inside an XML
/// comment (`<!--...-->`), a CDATA section (`<![CDATA[...]]>`) or a processing
/// instruction (`<?...?>`).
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
        } else if tail.starts_with("<?") {
            let after_open = at.checked_add(2)?;
            let close_rel = request.get(after_open..)?.find("?>")?;
            from = after_open.checked_add(close_rel)?.checked_add(2)?;
        } else {
            return Some(at);
        }
    }
    None
}

/// The local name of an opening tag, and whether it closes itself.
fn parse_open_tag(tag: &str) -> Option<(&str, bool)> {
    let body = tag.strip_prefix('<')?.strip_suffix('>')?;
    let self_closing = body.ends_with('/');
    let name_end = body
        .find(|c: char| c == '/' || c.is_whitespace())
        .unwrap_or(body.len());
    let qualified = body.get(..name_end).filter(|name| !name.is_empty())?;
    Some((hl7_2_soap::xml::local_name(qualified), self_closing))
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

    /// What the server does: authorise the parsed payload, then slice it.
    fn payload_of(request: &str) -> Option<&str> {
        let envelope = hl7_2_soap::envelope::parse(request).ok()?;
        extract(request, single(&envelope).ok()?)
    }

    /// The real LIMS request.
    const LIMS: &str = include_str!("../../../local/sample_messages/lims-to-mpi.sample.xml");

    #[test]
    fn the_real_lims_payload_comes_out_whole() {
        // spec/08-hl7-soap-server.md §3 step 12 — this is what is stored as
        // `XmlPayload`, so it is checked against the actual sample rather
        // than a synthetic envelope.
        let payload = payload_of(LIMS).expect("the sample carries an ADT_A05");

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
        let payload = payload_of(LIMS).unwrap();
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
                payload_of(&request),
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
            payload_of(request),
            Some("<p:ADT_A05 xmlns:p=\"urn:hl7-org:v2xml\"><p:MSH/></p:ADT_A05>")
        );
    }

    #[test]
    fn a_self_closing_payload_has_no_closing_tag_to_find() {
        assert_eq!(
            payload_of("<Envelope><Body><ADT_A05/></Body></Envelope>"),
            Some("<ADT_A05/>")
        );
        assert_eq!(
            payload_of("<Envelope><Body><ns0:ADT_A05 /></Body></Envelope>"),
            Some("<ns0:ADT_A05 />")
        );
    }

    #[test]
    fn an_element_of_the_same_name_elsewhere_is_never_taken_for_the_payload() {
        // `spec/08-hl7-soap-server.md` §3.6 — the payload is the child of the
        // Body, wherever else its name appears. Searching by name returned the
        // first of these, which nothing had authorised.
        let payload = "<ADT_A05><MSH><MSH.10>REAL</MSH.10></MSH></ADT_A05>";
        let decoy = "<ADT_A05><MSH><MSH.10>DECOY</MSH.10></MSH></ADT_A05>";
        for request in [
            format!("<Envelope><Header>{decoy}</Header><Body>{payload}</Body></Envelope>"),
            format!("<Envelope>{decoy}<Body>{payload}</Body></Envelope>"),
            format!(
                "<Envelope><Header><Body>{decoy}</Body></Header><Body>{payload}</Body></Envelope>"
            ),
            format!("<Envelope><Header/><Body>{payload}</Body>{decoy}</Envelope>"),
            format!("<?p <Body>{decoy}?><Envelope><Body><?p '{decoy}?>{payload}</Body></Envelope>"),
        ] {
            assert_eq!(payload_of(&request), Some(payload), "{request}");
        }
    }

    #[test]
    fn a_slice_that_is_not_the_authorised_element_is_refused() {
        // `spec/08-hl7-soap-server.md` §3.6 — the comparison, on its own.
        let request = "<Envelope><Body><ADT_A05><MSH/></ADT_A05></Body></Envelope>";
        let other = hl7_2_soap::xml::parse_single("<ADT_A05><PID/></ADT_A05>").unwrap();
        assert_eq!(extract(request, &other), None);
    }

    #[test]
    fn an_element_nested_inside_one_of_the_same_name_is_counted() {
        // Not a shape HL7 produces, but the depth counting is the part of
        // this that is easy to get wrong, and a wrong answer here would
        // truncate a payload silently.
        let request = "<Envelope><Body><A><A>inner</A>outer</A></Body></Envelope>";
        assert_eq!(payload_of(request), Some("<A><A>inner</A>outer</A>"));
    }

    #[test]
    fn a_missing_payload_is_none_rather_than_a_panic() {
        for request in [
            "<Envelope><Body/></Envelope>",
            "<Envelope><Body></Body><ADT_A05/></Envelope>",
            "",
            "<Envelope><Body><ADT_A05>never closed",
        ] {
            assert_eq!(body_child(request), None, "{request}");
        }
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
            let _ = body_child(input);
            let _ = body_child(&format!("<Envelope><Body>{input}</Body></Envelope>"));
        }

        // And with multi-byte characters around the boundaries, which is
        // the shape that broke `ihb_telemetry::redact`.
        for input in ["<ADT_A05>🏥</ADT_A05>", "🏥<ADT_A05/>🏥", "<ADT_A05>é"] {
            let _ = body_child(input);
            let _ = body_child(&format!("<Envelope><Body>{input}</Body></Envelope>"));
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
            payload_of(with_quoted_angles),
            Some(r#"<ns0:ADT_A05 attr="a/>" other='x>y'><ns0:MSH/></ns0:ADT_A05>"#)
        );

        let with_comments = concat!(
            "<!-- <ADT_A05><MSH>decoy</MSH></ADT_A05> -->",
            "<Envelope><Body>",
            "<ADT_A05><!-- </ADT_A05> --><MSH/></ADT_A05>",
            "</Body></Envelope>",
        );
        assert_eq!(
            payload_of(with_comments),
            Some("<ADT_A05><!-- </ADT_A05> --><MSH/></ADT_A05>")
        );
    }

    #[test]
    fn comment_flood_before_payload_stays_linear_time() {
        let comments = "<!-- <ADT_A05/> -->".repeat(25_000);
        let request =
            format!("<Envelope><Body>{comments}<ADT_A05><MSH/></ADT_A05></Body></Envelope>");
        let start = std::time::Instant::now();
        let extracted = payload_of(&request);
        assert_eq!(extracted, Some("<ADT_A05><MSH/></ADT_A05>"));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }
}
