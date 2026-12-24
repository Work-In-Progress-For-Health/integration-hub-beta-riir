//! One view of a FHIR resource, whether it is written as JSON or as XML.
//!
//! The two carry the same content differently: a value is a JSON string or a
//! `value` attribute, a repeat is an array or a run of elements, and a
//! resource names its type in `resourceType` or in its own tag. Reading both
//! into this lets `fhir` state each rule once.

use roxmltree::Node;

/// How deep a document may be nested. `serde_json` has the same limit.
const MAX_DEPTH: usize = 128;

/// An element with where it is.
#[derive(Debug, Default)]
pub(super) struct Element {
    /// The property or tag name.
    pub name: String,
    /// The path from the root, as `$.entry[0].resource`.
    pub path: String,
    /// The line it starts on, from 1.
    pub line: usize,
    /// The value, for a primitive.
    pub text: Option<String>,
    /// The resource type, for a resource.
    pub kind: Option<String>,
    /// What it contains; a repeating property appears once for each repeat.
    pub children: Vec<Self>,
}

impl Element {
    /// The first child of that name.
    pub(super) fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    /// The value of the first child of that name, or empty.
    pub(super) fn text_of(&self, name: &str) -> &str {
        self.child(name)
            .and_then(|child| child.text.as_deref())
            .unwrap_or_default()
            .trim()
    }

    /// Whether some child of that name says something.
    pub(super) fn has(&self, name: &str) -> bool {
        self.children.iter().any(|child| {
            child.name == name
                && (!child.children.is_empty()
                    || child
                        .text
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty()))
        })
    }

    /// Call `visit` on this and everything under it, in document order.
    pub(super) fn walk(&self, visit: &mut dyn FnMut(&Self)) {
        visit(self);
        for child in &self.children {
            child.walk(visit);
        }
    }
}

/// The line a node starts on, from 1.
pub(super) fn line_of(node: Node<'_, '_>) -> usize {
    let row = node.document().text_pos_at(node.range().start).row;
    usize::try_from(row).unwrap_or(usize::MAX)
}

/// Read a FHIR XML resource. `None` when it is nested too deeply.
pub(super) fn from_xml(root: Node<'_, '_>) -> Option<Element> {
    let mut element = xml_element(root, "$".to_owned(), 0)?;
    element.kind = Some(root.tag_name().name().to_owned());
    Some(element)
}

/// Read one element and everything in it.
fn xml_element(node: Node<'_, '_>, path: String, depth: usize) -> Option<Element> {
    if depth >= MAX_DEPTH {
        return None;
    }
    let deeper = depth.checked_add(1)?;
    let name = node.tag_name().name().to_owned();
    let elements: Vec<Node<'_, '_>> = node.children().filter(Node::is_element).collect();

    // `<resource><Patient>…`: the tag inside is the type, and the content is
    // the resource's own, as it is in JSON.
    if matches!(name.as_str(), "resource" | "contained")
        && let Some(inner) = elements.first()
    {
        let mut resource = xml_element(*inner, path, deeper)?;
        resource.kind = Some(std::mem::replace(&mut resource.name, name));
        return Some(resource);
    }

    let mut children = Vec::with_capacity(elements.len());
    for (at, child) in elements.iter().enumerate() {
        let tag = child.tag_name().name();
        let same = |other: &&Node<'_, '_>| other.tag_name().name() == tag;
        let repeats = elements.iter().filter(same).count() > 1;
        let before = elements.iter().take(at).filter(same).count();
        // An entry is always numbered, as in JSON, where it is an array.
        let path = if repeats || tag == "entry" {
            format!("{path}.{tag}[{before}]")
        } else {
            format!("{path}.{tag}")
        };
        children.push(xml_element(*child, path, deeper)?);
    }
    Some(Element {
        name,
        path,
        line: line_of(node),
        text: node.attribute("value").map(str::to_owned),
        kind: None,
        children,
    })
}

/// Read JSON that `serde_json` has already accepted, keeping the line of each
/// value, which its `Value` does not. `None` if it is not valid after all.
pub(super) fn from_json(content: &str) -> Option<Element> {
    let mut reader = Reader {
        rest: content.chars().peekable(),
        line: 1,
    };
    let mut found = Vec::new();
    let is_array = reader.peek()? == '[';
    reader.value("", "$", 0, &mut found)?;
    if is_array {
        // One element holding the items.
        return Some(Element {
            path: "$".to_owned(),
            line: 1,
            children: found,
            ..Element::default()
        });
    }
    found.pop()
}

/// A position in JSON text.
struct Reader<'a> {
    /// What has not been read.
    rest: std::iter::Peekable<std::str::Chars<'a>>,
    /// The line of the next character, from 1.
    line: usize,
}

impl Reader<'_> {
    /// Take one character.
    fn next(&mut self) -> Option<char> {
        let c = self.rest.next()?;
        if c == '\n' {
            self.line = self.line.checked_add(1)?;
        }
        Some(c)
    }

    /// Skip white space and look at what follows.
    fn peek(&mut self) -> Option<char> {
        while self.rest.peek().is_some_and(char::is_ascii_whitespace) {
            self.next()?;
        }
        self.rest.peek().copied()
    }

    /// Read a string, quotes and escapes resolved.
    fn string(&mut self) -> Option<String> {
        let mut raw = String::from(self.next().filter(|c| *c == '"')?);
        loop {
            let c = self.next()?;
            raw.push(c);
            match c {
                '"' => return serde_json::from_str(&raw).ok(),
                '\\' => raw.push(self.next()?),
                _ => {}
            }
        }
    }

    /// Read a value into `into`: an array adds an element for each item.
    fn value(
        &mut self,
        name: &str,
        path: &str,
        depth: usize,
        into: &mut Vec<Element>,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let deeper = depth.checked_add(1)?;
        let first = self.peek()?;
        let mut element = Element {
            name: name.to_owned(),
            path: path.to_owned(),
            line: self.line,
            ..Element::default()
        };
        match first {
            '[' => {
                self.next()?;
                let mut index = 0_usize;
                while self.peek()? != ']' {
                    self.value(name, &format!("{path}[{index}]"), deeper, into)?;
                    index = index.checked_add(1)?;
                    if self.peek()? == ',' {
                        self.next()?;
                    }
                }
                self.next()?;
                return Some(());
            }
            '{' => {
                self.next()?;
                while self.peek()? != '}' {
                    let key = self.string()?;
                    if self.peek()? != ':' {
                        return None;
                    }
                    self.next()?;
                    self.value(
                        &key,
                        &format!("{path}.{key}"),
                        deeper,
                        &mut element.children,
                    )?;
                    if self.peek()? == ',' {
                        self.next()?;
                    }
                }
                self.next()?;
                element.kind = element.child("resourceType").and_then(|t| t.text.clone());
            }
            '"' => element.text = Some(self.string()?),
            _ => {
                let mut text = String::new();
                while let Some(c) = self
                    .rest
                    .next_if(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                {
                    text.push(c);
                }
                if text.is_empty() {
                    return None;
                }
                // `null` is a property with no value.
                element.text = (text != "null").then_some(text);
            }
        }
        into.push(element);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_and_xml_read_alike() {
        let json = r#"{
  "resourceType": "Bundle",
  "entry": [
    {"resource": {"resourceType": "Patient", "birthDate": "1985"}}
  ]
}"#;
        let xml = "<Bundle xmlns='http://hl7.org/fhir'>\n<entry>\n\n<resource>\
                   <Patient><birthDate value='1985'/></Patient></resource></entry></Bundle>";
        let document = roxmltree::Document::parse(xml).unwrap();
        for tree in [
            from_json(json).unwrap(),
            from_xml(document.root_element()).unwrap(),
        ] {
            assert_eq!(tree.kind.as_deref(), Some("Bundle"));
            let resource = tree.child("entry").unwrap().child("resource").unwrap();
            assert_eq!(resource.kind.as_deref(), Some("Patient"));
            assert_eq!(resource.line, 4);
            let born = resource.child("birthDate").unwrap();
            assert_eq!(born.text.as_deref(), Some("1985"));
            assert_eq!(born.path, "$.entry[0].resource.birthDate");
        }
    }

    #[test]
    fn arrays_escapes_and_plain_values_read() {
        let tree = from_json(r#"[1, true, null, {"a": [[], [2.5e3]], "b": "x\"]\\"}]"#).unwrap();
        assert_eq!(tree.children.len(), 4);
        assert_eq!(tree.children[2].text, None);
        assert_eq!(tree.children[3].text_of("a"), "2.5e3");
        assert_eq!(tree.children[3].text_of("b"), r#"x"]\"#);
        assert!(from_json("[]").unwrap().children.is_empty());
        assert!(from_json("{\"a\"").is_none());
    }

    #[test]
    fn deep_nesting_is_refused_not_followed() {
        let xml = format!("{}{}", "<a>".repeat(400), "</a>".repeat(400));
        let document = roxmltree::Document::parse(&xml).unwrap();
        assert!(from_xml(document.root_element()).is_none());
        assert!(from_json(&"[".repeat(400)).is_none());
    }
}
