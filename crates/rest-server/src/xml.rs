//! Small, namespace-agnostic XML helpers shared by the content adapters.
//!
//! Implements `spec/19-rest-servers.md` §9.4.
//!
//! Only trusted, already-parsed elements are inspected here; untrusted text
//! is parsed once, by `roxmltree`, which resolves neither DTDs nor external
//! entities (§9.4.2).

use roxmltree::Node;

/// The local part of an element's name; the namespace prefix is ignored.
#[must_use]
pub fn local_name<'a>(node: Node<'a, '_>) -> &'a str {
    node.tag_name().name()
}

/// Walk a path of local element names from `parent` and return the first
/// non-blank text.
///
/// Namespace prefixes are ignored, so the same path works whichever XML
/// namespace a sender uses.
///
/// # Examples
///
/// ```
/// use rest_server::xml::find_first_text;
///
/// let document = roxmltree::Document::parse(
///     "<a:Doc xmlns:a='urn:x'><a:Header><a:Source>  252 </a:Source></a:Header></a:Doc>",
/// )?;
///
/// assert_eq!(
///     find_first_text(document.root_element(), &["Header", "Source"]).as_deref(),
///     Some("252")
/// );
/// assert_eq!(find_first_text(document.root_element(), &["Header", "Nope"]), None);
/// # Ok::<(), roxmltree::Error>(())
/// ```
#[must_use]
pub fn find_first_text<S: AsRef<str>>(parent: Node<'_, '_>, path: &[S]) -> Option<String> {
    let mut current = vec![parent];

    for segment in path {
        let next: Vec<Node<'_, '_>> = current
            .iter()
            .flat_map(roxmltree::Node::children)
            .filter(|child| child.is_element() && local_name(*child) == segment.as_ref())
            .collect();
        if next.is_empty() {
            return None;
        }
        current = next;
    }

    current
        .iter()
        .filter_map(roxmltree::Node::text)
        .map(str::trim)
        .find(|text| !text.is_empty())
        .map(ToString::to_string)
}

/// `& < > " '` escaped, for interpolation into a response.
///
/// `spec/19-rest-servers.md` §9.4.1.
///
/// # Examples
///
/// ```
/// use rest_server::xml::escape;
///
/// assert_eq!(escape(r#"<a href="x">&'"#), "&lt;a href=&quot;x&quot;&gt;&amp;&apos;");
/// ```
#[must_use]
pub fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// An element as standalone XML text, namespaces included.
///
/// The slice of `source` the element occupies, so the bytes are the sender's
/// own (the same reason `hl7-soap-server` slices rather than re-renders; see
/// its `payload` module) — with the namespace declarations that were in
/// scope **from an ancestor** added to the opening tag. Without them an
/// element taken out of a `<soap:Envelope xmlns:ns0=…>` would have an unbound
/// prefix, and `roxmltree` rightly refuses a document with one. Python's
/// `ElementTree.tostring` does the same hoisting.
///
/// # Examples
///
/// ```
/// use rest_server::xml::standalone;
///
/// let source = r#"<e:Envelope xmlns:e="urn:env" xmlns:ns0="urn:hl7-org:v2xml"><e:Body><ns0:ADT_A05><ns0:MSH/></ns0:ADT_A05></e:Body></e:Envelope>"#;
/// let document = roxmltree::Document::parse(source)?;
/// let payload = document.descendants().find(|n| n.has_tag_name("ADT_A05")).unwrap();
///
/// let text = standalone(source, payload);
///
/// assert!(text.starts_with("<ns0:ADT_A05"));
/// assert!(roxmltree::Document::parse(&text).is_ok(), "parses on its own: {text}");
/// # Ok::<(), roxmltree::Error>(())
/// ```
#[must_use]
pub fn standalone(source: &str, node: Node<'_, '_>) -> String {
    let slice = source.get(node.range()).unwrap_or_default();

    let inherited: Vec<(Option<&str>, &str)> = node.parent_element().map_or_default(|parent| {
        parent
            .namespaces()
            .filter(|ns| ns.name() != Some("xml"))
            .map(|ns| (ns.name(), ns.uri()))
            .collect()
    });

    // After the qualified name: `<ns0:ADT_A05` | `<ADT_A05` + declarations.
    let Some((open, after_open)) = slice.split_at_checked(1) else {
        return slice.to_string();
    };
    let name_length = after_open
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .unwrap_or(after_open.len());
    let Some((name, rest)) = after_open.split_at_checked(name_length) else {
        return slice.to_string();
    };

    // Read the `xmlns` declarations actually written on this element's opening
    // tag rather than comparing against `node.namespaces()` — an element that
    // redeclares the same `(prefix, uri)` or unbinds with `xmlns=""` must not
    // receive a duplicate attribute.
    let own = own_xmlns_prefixes(rest);

    let declarations: String = inherited
        .iter()
        .filter(|(prefix, _)| !own.contains(prefix))
        .map(|(prefix, uri)| {
            let uri = escape_attribute(uri);
            prefix.map_or_else(
                || format!(" xmlns=\"{uri}\""),
                |prefix| format!(" xmlns:{prefix}=\"{uri}\""),
            )
        })
        .collect();

    if declarations.is_empty() {
        return slice.to_string();
    }

    format!("{open}{name}{declarations}{rest}")
}

/// Namespace prefixes (`None` for default `xmlns`, `Some(p)` for `xmlns:p`)
/// explicitly written as attributes on the opening tag remainder `rest`.
fn own_xmlns_prefixes(mut rest: &str) -> Vec<Option<&str>> {
    let mut prefixes = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('>') || rest.starts_with('/') {
            break;
        }
        let Some((attr_name, after_eq)) = rest.split_once('=') else {
            break;
        };
        let attr_name = attr_name.trim_end();
        if attr_name == "xmlns" {
            prefixes.push(None);
        } else if let Some(prefix) = attr_name.strip_prefix("xmlns:") {
            prefixes.push(Some(prefix));
        }
        let after_eq = after_eq.trim_start();
        let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') else {
            break;
        };
        let Some(after_open_quote) = after_eq.strip_prefix(quote) else {
            break;
        };
        let Some((_, after_value)) = after_open_quote.split_once(quote) else {
            break;
        };
        rest = after_value;
    }
    prefixes
}

/// A namespace URI as an attribute value.
fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_first_text_skips_blank_values_and_is_prefix_blind() {
        // test_content_adapters.py — the locator behaviour; spec/19 §9.4.
        let document = roxmltree::Document::parse(
            "<Doc><Header><Source>   </Source><Source> real </Source></Header></Doc>",
        )
        .unwrap();
        assert_eq!(
            find_first_text(document.root_element(), &["Header", "Source"]).as_deref(),
            Some("real")
        );
    }

    #[test]
    fn a_default_namespace_is_hoisted_too() {
        let source =
            r#"<Envelope xmlns="urn:default"><Body><Payload><Inner/></Payload></Body></Envelope>"#;
        let document = roxmltree::Document::parse(source).unwrap();
        let payload = document
            .descendants()
            .find(|n| n.has_tag_name("Payload"))
            .unwrap();
        let text = standalone(source, payload);
        assert_eq!(text, r#"<Payload xmlns="urn:default"><Inner/></Payload>"#);
    }

    #[test]
    fn a_prefix_the_element_declares_itself_is_not_declared_twice() {
        let source = r#"<e:Envelope xmlns:e="urn:env"><e:Body><ns0:P xmlns:ns0="urn:p"/></e:Body></e:Envelope>"#;
        let document = roxmltree::Document::parse(source).unwrap();
        let payload = document
            .descendants()
            .find(|n| n.has_tag_name("P"))
            .unwrap();
        let text = standalone(source, payload);
        assert!(roxmltree::Document::parse(&text).is_ok(), "{text}");
        assert_eq!(text.matches("xmlns:ns0").count(), 1, "{text}");
    }

    #[test]
    fn same_prefix_or_default_namespace_redeclared_on_payload_is_not_duplicated() {
        let source = concat!(
            r#"<e:Envelope xmlns:e="urn:env" xmlns:ns0="urn:hl7-org:v2xml">"#,
            r#"<e:Body><ns0:ADT_A05 xmlns:ns0="urn:hl7-org:v2xml"><e:Meta/></ns0:ADT_A05></e:Body></e:Envelope>"#,
        );
        let document = roxmltree::Document::parse(source).unwrap();
        let payload = document
            .descendants()
            .find(|n| n.has_tag_name("ADT_A05"))
            .unwrap();
        let text = standalone(source, payload);
        assert!(roxmltree::Document::parse(&text).is_ok(), "{text}");
        assert_eq!(text.matches("xmlns:ns0").count(), 1, "{text}");
        assert_eq!(text.matches("xmlns:e").count(), 1, "{text}");

        let same_default = r#"<Envelope xmlns="urn:default"><Body><Payload xmlns="urn:default"><Inner/></Payload></Body></Envelope>"#;
        let default_doc = roxmltree::Document::parse(same_default).unwrap();
        let default_payload = default_doc
            .descendants()
            .find(|n| n.has_tag_name("Payload"))
            .unwrap();
        let default_text = standalone(same_default, default_payload);
        assert!(
            roxmltree::Document::parse(&default_text).is_ok(),
            "{default_text}"
        );
        assert_eq!(default_text.matches("xmlns=").count(), 1, "{default_text}");
    }

    #[test]
    fn default_namespace_unbinding_and_attribute_value_lookalikes_preserve_valid_xml() {
        let unbind = r#"<Envelope xmlns="urn:outer"><Body><Payload xmlns=""><Inner/></Payload></Body></Envelope>"#;
        let unbind_doc = roxmltree::Document::parse(unbind).unwrap();
        let unbind_payload = unbind_doc
            .descendants()
            .find(|n| n.has_tag_name("Payload"))
            .unwrap();
        let unbind_text = standalone(unbind, unbind_payload);
        assert!(
            roxmltree::Document::parse(&unbind_text).is_ok(),
            "{unbind_text}"
        );
        assert_eq!(unbind_text, r#"<Payload xmlns=""><Inner/></Payload>"#);

        let lookalike = r#"<e:Envelope xmlns:e="urn:env" xmlns:ns0="urn:p"><e:Body><ns0:P note="xmlns:ns0='fake'"/></e:Body></e:Envelope>"#;
        let lookalike_doc = roxmltree::Document::parse(lookalike).unwrap();
        let lookalike_payload = lookalike_doc
            .descendants()
            .find(|n| n.has_tag_name("P"))
            .unwrap();
        let lookalike_text = standalone(lookalike, lookalike_payload);
        let reparsed = roxmltree::Document::parse(&lookalike_text).unwrap();
        assert_eq!(
            reparsed.root_element().attribute("note"),
            Some("xmlns:ns0='fake'")
        );
        assert_eq!(lookalike_text.matches("xmlns:e").count(), 1);
        assert_eq!(lookalike_text.matches(r#"xmlns:ns0=""#).count(), 1);
    }
}
