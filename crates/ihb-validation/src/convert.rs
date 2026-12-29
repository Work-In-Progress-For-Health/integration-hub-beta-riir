//! Between ER7 and the v2.xml representation.
//!
//! Implements `spec/06-validation.md` §4 and §5.
//!
//! Two directions, and they are not symmetrical in importance:
//!
//! - **ER7 → v2.xml** is what the message store keeps alongside the raw
//!   payload, and what the flow schema validates. Every ingress message goes
//!   through it.
//! - **v2.xml → ER7** is the SOAP ingress path: LIMS sends XML and the rest
//!   of the pipeline speaks ER7.
//!
//! The conversion itself is `hl7-2-from-er7-into-xml` and its sibling. What
//! this module adds is the **flow dictionary** and **schema shape**, which
//! together are what make the output validate against the XSDs the
//! dictionary was built from.

use hl7_2_from_er7_into_xml::{Hl7Error as RenderError, Options as XmlOptions};
use hl7_2_from_xml_into_er7::Hl7Error;
use hl7_2_from_xml_into_er7::er7::RenderOptions;
use hl7_2_from_xml_into_er7::reconstruct::reconstruct;
use hl7_2_from_xml_into_er7::xml::{Element, parse_single};

use crate::error::ValidationError;
use crate::flow::Flow;

/// Convert ER7 to v2.xml against a flow's schema.
///
/// Schema shape is **on**: the dictionary decides which elements appear, so
/// a field the schema requires is written even when the message leaves it
/// empty, a field the schema does not mark as repeating keeps its `~` as
/// ordinary text, and nothing undeclared is written at all
/// (`spec/06-validation.md` §4.3, §4.5).
///
/// That is the difference between a document that happens to describe the
/// message and one that validates against the schema.
///
/// `override_structure` names the root element when the message did not
/// carry `MSH-9.3`; see
/// [`structure::resolve`](crate::structure::resolve).
///
/// # Errors
///
/// [`ValidationError::Xml`] when the message has no usable `MSH` header.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_validation::{Flow, convert::er7_to_xml_for_flow};
///
/// let er7 = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r\
///            EVN||20250502092900\r\
///            PID|||8888888^^^252^PI||SURNAME^FORENAME\r\
///            PV1||U";
///
/// let xml = er7_to_xml_for_flow(er7, Flow::Phw, None)?;
///
/// assert!(xml.contains("urn:hl7-org:v2xml"));
/// assert!(xml.contains("<ADT_A05"));
/// // Components are named for their HL7 data type.
/// assert!(xml.contains("<CX.1>8888888</CX.1>"));
/// # Ok(())
/// # }
/// ```
pub fn er7_to_xml_for_flow(
    er7: &str,
    flow: Flow,
    override_structure: Option<&str>,
) -> Result<String, ValidationError> {
    let options = XmlOptions {
        flat: false,
        schema_shape: true,
    };

    let text = with_structure(er7, override_structure);

    hl7_2_from_er7_into_xml::convert_with_dictionary(&text, &flow.render_dictionary(), options)
        .map_err(render_error)
}

/// Preserve patient groups in the audit record of a rejected message
/// (`§4.6.5`, `§4.7`). The renderer otherwise flattens the entire document
/// on any grammar mismatch, even an unrelated trailing segment.
///
/// Only the rejection path can append the misplaced event to this XML.
/// Neither the validator nor the forwarding path sees a repaired message.
pub(crate) fn rejected_xml(
    message: &str,
    flow: Flow,
    resolved: &crate::structure::Resolved,
) -> Result<String, ValidationError> {
    use hl7_2_from_er7_into_xml::{er7, xml};
    use hl7_core::v2::dictionary::Item;

    let dictionary = flow.render_dictionary();
    let structure = &resolved.structure_id;
    let override_id = resolved.override_structure.as_deref();
    // ADT_A39 and ADT_A40 end in a required EVN followed by a
    // repeating patient group. Its name and members vary by flow.
    let Some(
        [
            ..,
            Item::Segment {
                name: event,
                required: true,
                ..
            },
            Item::Group { name, items, .. },
        ],
    ) = dictionary.structure(structure)
    else {
        return er7_to_xml_for_flow(message, flow, override_id);
    };
    if event != "EVN" || items.first().is_none_or(|item| item.name() != "PID") {
        return er7_to_xml_for_flow(message, flow, override_id);
    }

    let parsed = er7::parse(&with_structure(message, override_id))
        .map_err(|error| render_error(error.into()))?;
    let mut padding = xml::MAX_PADDING;
    let mut render = |segment: &er7::Segment| {
        xml::segment_to_node(segment, &parsed.separators, &dictionary, true, &mut padding)
            .map_err(render_error)
    };
    let mut root = xml::Node::group(structure);
    let mut missing_event = !parsed.segments.iter().any(|s| s.name == "EVN");
    let mut segments = parsed.segments.iter().peekable();
    while let Some(segment) = segments.next() {
        let node = render(segment)?;
        if segment.name == "PID" {
            let mut group = xml::Node::group(format!("{structure}.{name}"));
            group.kids.push(node);
            while let Some(member) = segments.next_if(|next| {
                next.name != "PID" && items.iter().any(|item| item.name() == next.name)
            }) {
                group.kids.push(render(member)?);
            }
            root.kids.push(group);
        } else {
            root.kids.push(node);
        }
        // Python appends the group before inserting EVN at the root.
        if missing_event && !matches!(segment.name.as_str(), "MSH" | "SFT") {
            let timestamp = parsed.segments.first().and_then(|msh| msh.field(7));
            let event = er7::Segment {
                name: "EVN".into(),
                fields: vec![
                    er7::Field::default(),
                    timestamp.cloned().unwrap_or_default(),
                ],
            };
            root.kids.push(render(&event)?);
            missing_event = false;
        }
    }
    Ok(xml::render_document(&root))
}

/// Convert ER7 to v2.xml without a flow schema.
///
/// The message store's fallback, for flows with no schema group — `mpi` —
/// and for senders, which store what they forward without re-validating it
/// (`spec/06-validation.md` §4.8, `spec/07-hl7-server.md` §3.5).
///
/// Schema shape is **off**: with no schema to be shaped by, the message
/// decides what appears. No required-field padding, no repetition gating,
/// no segment insertion.
///
/// # Errors
///
/// [`ValidationError::Xml`] when the message has no usable `MSH` header.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_validation::convert::er7_to_xml;
///
/// let xml = er7_to_xml("MSH|^~\\&|100|100|200|200|20260218||ADT^A31^ADT_A05|M1|P|2.5")?;
/// assert!(xml.contains("<ADT_A05"));
/// # Ok(())
/// # }
/// ```
pub fn er7_to_xml(er7: &str) -> Result<String, ValidationError> {
    hl7_2_from_er7_into_xml::convert(er7).map_err(render_error)
}

/// The parser's header detail quotes the character it read (§8.2a).
fn render_error(error: RenderError) -> ValidationError {
    match error {
        RenderError::BadMshHeader(_) => ValidationError::xml("malformed MSH header"),
        other => ValidationError::xml(other),
    }
}

/// Convert a v2.xml document back to ER7.
///
/// Group elements are flattened, so grouped and flat input produce the same
/// message (`spec/06-validation.md` §5.1).
///
/// # Errors
///
/// [`ValidationError::Xml`] when the document cannot be read, or holds
/// something that has no exact place in ER7 (`spec/06-validation.md` §5.10).
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ihb_validation::convert::xml_to_er7;
///
/// let xml = r#"<ADT_A05 xmlns="urn:hl7-org:v2xml">
///   <MSH><MSH.1>|</MSH.1><MSH.2>^~\&amp;</MSH.2>
///        <MSH.9><MSG.1>ADT</MSG.1><MSG.2>A31</MSG.2></MSH.9></MSH>
///   <PID><PID.5><XPN.1><FN.1>SURNAME</FN.1></XPN.1></PID.5></PID>
/// </ADT_A05>"#;
///
/// let er7 = xml_to_er7(xml)?;
/// assert!(er7.starts_with("MSH|^~\\&"));
/// assert!(er7.contains("SURNAME"));
/// # Ok(())
/// # }
/// ```
///
/// # Namespace prefixes
///
/// Prefixed documents (`<ns0:MSH>`) convert as readily as ones using a
/// default namespace. That is worth stating because it was not always true:
/// `hl7-2-from-xml-into-er7` 0.5 matched element names verbatim and failed
/// a prefixed document with `MissingMsh`, which this module worked around
/// by rewriting every tag. 0.6 matches on local name and the workaround is
/// gone. `spec/06-validation.md` §5.8.1 has the history; the test below is
/// what keeps it fixed, since the real LIMS payload is `ns0:`-prefixed and
/// a regression upstream would take the whole SOAP flow down.
///
pub fn xml_to_er7(xml: &str) -> Result<String, ValidationError> {
    // §5.10.5 applies to the original document. Removing empty tags from
    // the raw XML first could hide a second root or malformed markup.
    let mut root = parse_single(xml).map_err(|error| malformed(&error))?;
    trim_field_padding(&mut root);
    crate::xml_shape::check(&root)?;
    crate::xml_shape::fold(&mut root);
    let mut message = reconstruct(&root).map_err(|error| match error {
        Hl7Error::Xml(error) => malformed(&error),
        Hl7Error::BadMshHeader(_) => ValidationError::xml("malformed MSH header"),
        other => ValidationError::xml(other),
    })?;
    crate::xml_shape::prepare_for_render(&root, &mut message)?;
    Ok(message.to_er7_with(RenderOptions::default()))
}

/// Why a document is not well-formed, without the tag names the reader's own
/// error quotes: a misplaced `<` makes a "tag" of whatever follows it
/// (`spec/06-validation.md` §8.2a).
fn malformed(error: &hl7_2_from_xml_into_er7::xml::Error) -> ValidationError {
    use hl7_2_from_xml_into_er7::xml::Error;
    let reason = match error {
        Error::NoRootElement => "no root element found".to_string(),
        // The reader's own fixed wording, and an offset.
        Error::Malformed(reason, at) => format!("{reason} at byte {at}"),
        // Two older variants, which carry tag names and are no longer returned.
        _ => "the document is not well-formed".to_string(),
    };
    ValidationError::xml(format!("malformed XML: {reason}"))
}

/// Only fields and their parts can be padding (§5.6, §5.8.2). Keep the
/// segments in each group for the shape check, even an empty second header.
fn trim_field_padding(group: &mut Element) {
    for child in &mut group.children {
        if child.local_name().contains('.') {
            trim_field_padding(child);
        } else {
            child.children.retain_mut(keep_populated);
        }
    }
}

/// Drop empty padding from the leaves up (§5.8.2–§5.8.4). A container
/// whose last child disappears is itself empty. The reader strips layout
/// around children, so leaf spaces and explicit nulls remain data.
fn keep_populated(node: &mut Element) -> bool {
    // Keep mixed content intact for §5.10.4 to reject, even if every
    // child is empty. An HL7 escape element can carry its value in an
    // attribute alone and must reach the shape check too.
    if !node.text.is_empty() || node.local_name() == "escape" {
        return true;
    }
    node.children.retain_mut(keep_populated);
    !node.children.is_empty()
}

/// Write a structure identifier into `MSH-9.3` when the message lacks one.
///
/// The conversion names its root element from `MSH-9`, so a message that did
/// not say what structure it is would otherwise get a root named for its
/// trigger — `<ADT_A28>` rather than `<ADT_A05>` — and validate against
/// nothing.
///
/// Done as a text edit on a parsed copy rather than by asking the converter
/// to take a root name, because the converter derives grouping from the same
/// place and the two must agree.
fn with_structure(er7: &str, override_structure: Option<&str>) -> String {
    let Some(structure) = override_structure else {
        return er7.to_string();
    };

    let Ok(mut message) = crate::parse(er7) else {
        // Unparseable input is the caller's problem, reported by the
        // conversion itself with a better message than anything here.
        return er7.to_string();
    };

    if message.set("MSH-9.3", structure).is_err() {
        return er7.to_string();
    }

    message.to_er7()
}

#[cfg(test)]
mod tests {

    /// `spec/06-validation.md` §5.8.1 — was a defect, is now a guarantee.
    ///
    /// The real LIMS payload is `ns0:`-prefixed. `hl7-2-from-xml-into-er7`
    /// 0.5 could not read it and this module rewrote every tag to cope; 0.6
    /// reads it directly. This test is what stands between an upstream
    /// regression and a silently dead SOAP flow, so it asserts on the
    /// prefixed form specifically rather than on conversion in general.
    #[test]
    fn a_namespace_prefixed_document_needs_no_help() {
        let xml = concat!(
            r#"<?xml version="1.0"?>"#,
            r#"<ns0:ADT_A05 xmlns:ns0="urn:hl7-org:v2xml">"#,
            r#"<ns0:MSH><ns0:MSH.1>|</ns0:MSH.1><ns0:MSH.2>^~\&amp;</ns0:MSH.2>"#,
            r#"<ns0:MSH.9><ns0:MSG.1>ADT</ns0:MSG.1><ns0:MSG.2>A31</ns0:MSG.2></ns0:MSH.9>"#,
            r#"<ns0:MSH.10>M1</ns0:MSH.10>"#,
            r#"<ns0:MSH.12><ns0:VID.1>2.5</ns0:VID.1></ns0:MSH.12></ns0:MSH>"#,
            r#"<ns0:PID><ns0:PID.5><ns0:XPN.1><ns0:FN.1>SURNAME</ns0:FN.1>"#,
            r#"</ns0:XPN.1></ns0:PID.5></ns0:PID></ns0:ADT_A05>"#,
        );

        let er7 = xml_to_er7(xml).expect("a prefixed document converts");

        assert!(er7.starts_with("MSH|^~\\&"), "{er7}");
        assert!(er7.contains("ADT^A31"), "{er7}");
        assert!(er7.contains("SURNAME"), "{er7}");
    }
    use super::*;

    /// A ChemoCare message: `ADT^A28` with no `MSH-9.3`, which is the case
    /// `with_structure` exists for.
    const CHEMO: &str = concat!(
        "MSH|^~\\&|224|224|100|100|20250624165855||ADT^A28|M1|P|2.4\r",
        "EVN|A28|20250624165855\r",
        "PID|1||8888888||SURNAME^FORENAME||19990101|M\r",
        "PV1||N"
    );

    /// A PHW message that states its structure.
    const PHW: &str = concat!(
        "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|M1|P|2.5\r",
        "EVN||20250502092900\r",
        "PID|||8888888^^^252^PI||SURNAME^FORENAME||19990101|M\r",
        "PV1||U"
    );

    #[test]
    fn the_document_is_in_the_hl7_namespace() {
        // spec/06-validation.md §4.1
        let xml = er7_to_xml_for_flow(PHW, Flow::Phw, None).unwrap();
        assert!(xml.contains("urn:hl7-org:v2xml"));
    }

    #[test]
    fn the_root_element_is_the_structure() {
        // spec/06-validation.md §4.1
        let xml = er7_to_xml_for_flow(PHW, Flow::Phw, None).unwrap();
        assert!(xml.contains("<ADT_A05"), "{xml}");
    }

    #[test]
    fn components_are_named_for_their_data_type() {
        // spec/06-validation.md §4.2
        let xml = er7_to_xml_for_flow(PHW, Flow::Phw, None).unwrap();
        assert!(xml.contains("<CX.1>8888888</CX.1>"), "{xml}");
        assert!(xml.contains("<FN.1>SURNAME</FN.1>"), "{xml}");
    }

    #[test]
    fn deletion_blank_and_quoted_data_remain_distinct() {
        // spec/06-validation.md §4, §8.4.2. Each level can carry a deletion.
        let name = r#"""&A^""^^\X2222\"#;
        let message = PHW
            .replace("SURNAME^FORENAME", name)
            .replace("|M\r", "|\"\"\r");
        for xml in [
            er7_to_xml(&message).unwrap(),
            er7_to_xml_for_flow(&message, Flow::Phw, None).unwrap(),
        ] {
            assert!(xml.contains(r#"<FN.1>""</FN.1>"#));
            assert!(xml.contains(r#"<XPN.2>""</XPN.2>"#));
            assert!(xml.contains(r"<XPN.4>\X2222\</XPN.4>"));
            assert!(xml.contains(r#"<PID.8>""</PID.8>"#));
            let back = xml_to_er7(&xml).unwrap();
            assert!(back.contains(name));
            assert!(back.contains("|\"\"\r"));
        }
    }

    #[test]
    fn malformed_header_details_never_reach_the_diagnostic() {
        // spec/06-validation.md §8.2a. Both render paths use the same boundary.
        let message = "MSH|^~Q&|";
        for result in [
            er7_to_xml(message),
            er7_to_xml_for_flow(message, Flow::Phw, None),
        ] {
            assert!(
                matches!(result, Err(ValidationError::Xml { reason }) if reason == "malformed MSH header")
            );
        }
    }

    #[test]
    fn an_inferred_structure_names_the_root() {
        // spec/06-validation.md §2.2 and §4.1 together. Without this, a
        // ChemoCare ADT^A28 would produce <ADT_A28> and validate against
        // nothing.
        let xml = er7_to_xml_for_flow(CHEMO, Flow::Chemo, Some("ADT_A05")).unwrap();
        assert!(xml.contains("<ADT_A05"), "{xml}");
        assert!(!xml.contains("<ADT_A28"), "{xml}");
    }

    #[test]
    fn without_an_override_the_message_names_its_own_root() {
        let xml = er7_to_xml_for_flow(PHW, Flow::Phw, None).unwrap();
        assert!(xml.contains("<ADT_A05"), "{xml}");
    }

    #[test]
    fn the_schema_unaware_conversion_still_works() {
        // spec/06-validation.md §4.8 — the message store's fallback.
        let xml = er7_to_xml(PHW).unwrap();
        assert!(xml.contains("<ADT_A05"), "{xml}");
        assert!(xml.contains("SURNAME"), "{xml}");
    }

    #[test]
    fn an_unreadable_message_is_an_error_rather_than_a_panic() {
        assert!(er7_to_xml("").is_err());
        assert!(er7_to_xml_for_flow("", Flow::Phw, None).is_err());
    }

    #[test]
    fn xml_converts_back_to_er7() {
        // spec/06-validation.md §5
        let xml = er7_to_xml_for_flow(PHW, Flow::Phw, None).unwrap();
        let er7 = xml_to_er7(&xml).unwrap();

        assert!(er7.starts_with("MSH|^~\\&"), "{er7}");
        assert!(er7.contains("SURNAME"), "{er7}");
    }

    #[test]
    fn the_round_trip_keeps_the_fields_that_matter() {
        // spec/06-validation.md §7.4, in miniature: the full corpus
        // round-trip is the integration test.
        let xml = er7_to_xml_for_flow(PHW, Flow::Phw, None).unwrap();
        let back = xml_to_er7(&xml).unwrap();
        let reparsed = hl7_2::parse(&back).unwrap();

        assert_eq!(reparsed.get("MSH-10").unwrap().as_deref(), Some("M1"));
        assert_eq!(reparsed.get("PID-5.1").unwrap().as_deref(), Some("SURNAME"));
        assert_eq!(reparsed.get("PID-7").unwrap().as_deref(), Some("19990101"));
    }

    /// Upstream `c8bb7c0` (#458), `test_xml_to_er7.py`: the positional
    /// components of a CX survive the way back, the assigning authority in
    /// `CX.4` above all. Here the converter is the `hl7-2` crate's, so these
    /// pin it rather than port Python's hand-written one. The Rust converter
    /// wants a whole message, so each case goes ER7, XML, ER7.
    fn pid_after_round_trip(pid: &str) -> String {
        let er7 = format!(
            "MSH|^~\\&|328|328|200|200|20250101120000||ADT^A31^ADT_A05|C1|P|2.5\rEVN||2025\r{pid}\rPV1||U"
        );
        let back = xml_to_er7(&er7_to_xml(&er7).unwrap()).unwrap();
        back.split('\r')
            .find(|line| line.starts_with("PID"))
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn internal_empty_components_are_kept_and_trailing_ones_trimmed() {
        let pid = pid_after_round_trip("PID|1||B0000010612^^^328^PI");
        assert!(pid.contains("B0000010612^^^328^PI"), "{pid}");

        let pid = pid_after_round_trip("PID|1||A^B^^");
        assert!(pid.ends_with("A^B"), "{pid}");
    }

    #[test]
    fn subcomponents_are_joined_with_an_ampersand() {
        let pid = pid_after_round_trip("PID|1||B0000010612^^^328&X^PI");
        assert!(pid.contains("B0000010612^^^328&X^PI"), "{pid}");
    }

    #[test]
    fn the_assigning_authority_survives_a_round_trip() {
        let er7 = "MSH|^~\\&|328|328|200|200|20250101120000||ADT^A31^ADT_A05|CTRL1|P|2.5|||||GBR||EN\r\
                   EVN||20250101120000\r\
                   PID|1||B0000010612^^^328^PI~9876543210^^^NHS^NH||Lims2val^Test||20010909|M\r\
                   PV1||U";
        let back = xml_to_er7(&er7_to_xml_for_flow(er7, Flow::Phw, None).unwrap()).unwrap();
        assert!(back.contains("B0000010612^^^328^PI"), "{back}");
        assert!(back.contains("9876543210^^^NHS^NH"), "{back}");

        let back = xml_to_er7(&er7_to_xml(er7).unwrap()).unwrap();
        assert!(back.contains("B0000010612^^^328^PI"), "{back}");
    }

    #[test]
    fn an_unreadable_document_is_an_error() {
        assert!(xml_to_er7("not xml").is_err());
    }

    #[test]
    fn writing_a_structure_into_a_message_that_has_none() {
        let written = with_structure(CHEMO, Some("ADT_A05"));
        let message = hl7_2::parse(&written).unwrap();
        assert_eq!(message.get("MSH-9.3").unwrap().as_deref(), Some("ADT_A05"));
        // The rest of the header is untouched.
        assert_eq!(message.get("MSH-9.1").unwrap().as_deref(), Some("ADT"));
        assert_eq!(message.get("MSH-9.2").unwrap().as_deref(), Some("A28"));
    }

    #[test]
    fn no_override_leaves_the_message_exactly_as_it_was() {
        assert_eq!(with_structure(CHEMO, None), CHEMO);
    }

    #[test]
    fn an_unparseable_message_passes_through_the_structure_rewrite() {
        // The conversion reports a better failure than this helper could.
        assert_eq!(with_structure("rubbish", Some("ADT_A05")), "rubbish");
    }

    #[test]
    fn indented_nested_empty_elements_collapse_without_deletion_markers() {
        // spec/06-validation.md §5.8.2–§5.8.4 — pretty-printed empty containers
        // must collapse completely rather than leaving HL7 `""` deletion markers.
        let pretty = "<ADT_A05 xmlns=\"urn:hl7-org:v2xml\">\n  \
            <MSH><MSH.1>|</MSH.1><MSH.2>^~\\&amp;</MSH.2>\
            <MSH.9><MSG.1>ADT</MSG.1><MSG.2>A31</MSG.2><MSG.3>ADT_A05</MSG.3></MSH.9>\
            <MSH.10>C1</MSH.10><MSH.11><PT.1>P</PT.1></MSH.11>\
            <MSH.12><VID.1>2.5</VID.1><VID.2>\n      \n    </VID.2></MSH.12></MSH>\n  \
            <EVN><EVN.1>A31</EVN.1></EVN>\n  \
            <PID><PID.1>1</PID.1>\n    \
            <PID.5><XPN.1>SMITH</XPN.1>\n      \
            <XPN.10>\n        <DR.1>\n          <TS.1/>\n        </DR.1>\n      </XPN.10>\n    \
            </PID.5></PID>\n  \
            <PV1><PV1.1>1</PV1.1></PV1>\n\
            </ADT_A05>";
        let er7 = xml_to_er7(pretty).unwrap();
        assert!(!er7.contains("\"\""), "left empty-container null in {er7}");
        assert!(er7.contains("SMITH"), "{er7}");
    }

    #[test]
    fn leaf_whitespace_and_cdata_survive_padding_removal() {
        // spec/06-validation.md §5.8 and §5.10.9. Comments and quoted
        // attribute values cannot change where a tag ends.
        let xml = r#"<ADT_A05><MSH><MSH.1>|</MSH.1><MSH.2>^~\&amp;</MSH.2></MSH>
            <NTE><NTE.3>   </NTE.3></NTE><!-- <extra/> -->
            <OBX><OBX.5><![CDATA[a > <empty/>]]></OBX.5><OBX.6 attr="a>b"/></OBX>
            </ADT_A05>"#;
        let er7 = xml_to_er7(xml).unwrap();
        assert!(er7.ends_with("\rNTE|||   \rOBX|||||a > <empty/>"), "{er7}");
    }
}
