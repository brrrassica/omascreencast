//! Minimal XML support for the endpoints that speak XML.
//!
//! A capture against a real Sunshine host (see
//! `omascreencastd/tests/fixtures/m0/README.md`) showed that `/serverinfo`,
//! `/applist`, and the pairing endpoints all exchange XML documents whose
//! *element names* are part of the protocol. An earlier revision assumed JSON
//! for the first two, based on the M0 fake responder; the capture corrected
//! that. Rather than hand-rolling string concatenation (which is where escaping
//! bugs live), this module builds and parses a tiny document model on top of
//! `quick-xml`:
//!
//! - parsing is tolerant of whitespace and attribute order,
//! - serialising escapes text and attribute values correctly,
//! - the model has no namespace support, because the protocol uses none.

use quick_xml::Writer;
use quick_xml::events::Event;

use crate::packed::PackedError;

/// How deeply elements may nest before a document is rejected.
///
/// The real protocol documents are a handful of levels deep. Without a cap, a
/// ~45 KB body of unclosed `<a>` tags builds a tree tens of thousands of
/// levels deep, and the recursive `Drop` glue for that tree overflows the
/// parsing thread's default stack and aborts the whole daemon. The parse
/// endpoints that read untrusted bodies (`/clientchallenge`,
/// `/clientpairingsecret`) run before the client is trusted, so the overflow
/// is an unauthenticated remote DoS, not a crash-by-misconfiguration. 64
/// leaves every real document far behind.
const MAX_XML_DEPTH: usize = 64;

/// A single XML element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Local element name.
    pub name: String,
    /// Text content; empty for elements with children.
    pub text: String,
    /// Attributes in insertion order.
    pub attributes: Vec<(String, String)>,
    /// Child elements.
    pub children: Vec<Element>,
}

impl Element {
    /// Create an empty element with no attributes or children.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            text: String::new(),
            attributes: Vec::new(),
            children: Vec::new(),
        }
    }

    /// Create an element carrying text content.
    #[must_use]
    pub fn with_text(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::new(name)
        }
    }

    /// Add a child, returning `self` for chaining.
    #[must_use]
    pub fn child(mut self, child: Element) -> Self {
        self.children.push(child);
        self
    }

    /// Add an attribute, returning `self` for chaining.
    #[must_use]
    pub fn attr(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.push((key.into(), value.into()));
        self
    }

    /// Find the first child with the given name.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.name == name)
    }

    /// Read the text of the first child with the given name.
    #[must_use]
    pub fn child_text(&self, name: &str) -> Option<&str> {
        self.find(name).map(|child| child.text.as_str())
    }

    /// Serialise the element and its subtree to a string.
    ///
    /// # Errors
    ///
    /// Returns an error only when the writer fails, which for an in-memory
    /// buffer means the document is malformed (for example a name containing
    /// `<`). The caller treats that as a programming error.
    pub fn to_xml(&self) -> Result<String, XmlError> {
        let mut writer = Writer::new(Vec::new());
        write_element(&mut writer, self)?;
        let bytes = writer.into_inner();
        String::from_utf8(bytes).map_err(|_| XmlError::NotUtf8)
    }

    /// Serialise with the UTF-8 XML declaration the GameStream host emits.
    ///
    /// The captured Sunshine responses all begin with
    /// `<?xml version="1.0" encoding="utf-8"?>`, so a byte-faithful response
    /// needs the declaration in front of the document.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::to_xml`].
    pub fn to_document(&self) -> Result<String, XmlError> {
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{}",
            self.to_xml()?
        ))
    }

    /// Parse an XML document and return its root element.
    ///
    /// Nesting is bounded by [`MAX_XML_DEPTH`]: a deeper document is reported
    /// as malformed instead of being built, because a tree deep enough to
    /// overflow the stack in recursive `Drop` would abort the process.
    ///
    /// # Errors
    ///
    /// Returns [`XmlError`] for malformed input, an empty document, or bytes
    /// that are not UTF-8.
    pub fn parse(document: &str) -> Result<Self, XmlError> {
        let mut reader = quick_xml::Reader::from_str(document);

        let mut stack: Vec<Element> = Vec::new();
        // Open elements seen so far. Only `Start` raises it and `End` lowers
        // it: an `Empty` event is self-closing and cannot nest, and
        // `Text`/`GeneralRef`/`CData` attach text to the innermost open
        // element without opening one, so none of them can smuggle depth
        // past the cap below.
        let mut depth: usize = 0;
        loop {
            match reader.read_event().map_err(|_| XmlError::Malformed)? {
                Event::Start(start) => {
                    depth += 1;
                    if depth > MAX_XML_DEPTH {
                        return Err(XmlError::Malformed);
                    }
                    stack.push(start_to_element(&start)?);
                }
                Event::Empty(empty) => {
                    let element = start_to_element(&empty)?;
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(element),
                        None => return Ok(element),
                    }
                }
                Event::Text(text) => {
                    if let Some(top) = stack.last_mut() {
                        // quick-xml 0.43 emits entity references as separate
                        // `GeneralRef` events, so text is already unescaped
                        // and decoded. Append verbatim: the reader must not
                        // trim each chunk, because that would eat the spaces
                        // around a reference; the element's text is trimmed
                        // once when it closes.
                        top.text.push_str(text.as_ref());
                    }
                }
                Event::GeneralRef(reference) => {
                    if let Some(top) = stack.last_mut() {
                        let name = reference.as_ref();
                        let resolved = resolve_reference(name).ok_or(XmlError::Malformed)?;
                        top.text.push_str(&resolved);
                    }
                }
                Event::CData(data) => {
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(data.as_ref());
                    }
                }
                Event::End(_) => {
                    // A close without a matching open is malformed, whether
                    // quick-xml's own name check or the stack notices first.
                    if depth == 0 {
                        return Err(XmlError::Malformed);
                    }
                    depth -= 1;
                    let mut finished = stack.pop().ok_or(XmlError::Malformed)?;
                    // Trim once per element: formatting whitespace between
                    // children disappears, while spaces inside the text (for
                    // example around an escaped character) survive.
                    finished.text = finished.text.trim().to_owned();
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(finished),
                        None => return Ok(finished),
                    }
                }
                Event::Eof => {
                    // A non-empty stack means an element was opened and never
                    // closed, which is malformed rather than empty.
                    if stack.is_empty() {
                        break;
                    }
                    return Err(XmlError::Malformed);
                }
                // Declarations, comments, and processing instructions carry no
                // protocol data.
                _ => {}
            }
        }
        Err(XmlError::Empty)
    }
}

/// Resolves a predefined XML entity or a numeric character reference.
///
/// quick-xml reports `&name;` as a separate `GeneralRef` event carrying
/// just the name, so the text event no longer unescapes it.
fn resolve_reference(name: &str) -> Option<String> {
    match name {
        "lt" => Some(String::from("<")),
        "gt" => Some(String::from(">")),
        "amp" => Some(String::from("&")),
        "apos" => Some(String::from("'")),
        "quot" => Some(String::from("\"")),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix('x') {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse::<u32>().ok()?,
            };
            char::from_u32(code).map(String::from)
        }
    }
}

fn start_to_element(event: &quick_xml::events::BytesStart<'_>) -> Result<Element, XmlError> {
    let name = event.name().as_ref().to_owned();
    let mut element = Element::new(name);
    for attribute in event.attributes() {
        let attribute = attribute.map_err(|_| XmlError::Malformed)?;
        let key = attribute.key.as_ref().to_owned();
        let value = attribute
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|_| XmlError::Malformed)?
            .into_owned();
        element.attributes.push((key, value));
    }
    Ok(element)
}

fn write_element(writer: &mut Writer<Vec<u8>>, element: &Element) -> Result<(), XmlError> {
    let mut start = quick_xml::events::BytesStart::new(element.name.as_str());
    for (key, value) in &element.attributes {
        start.push_attribute((key.as_str(), value.as_str()));
    }
    if element.children.is_empty() {
        if element.text.is_empty() {
            // A captured GameStream host writes `<root status_code="404"/>`,
            // not an open/close pair, so an empty element is self-closing.
            writer
                .write_event(Event::Empty(start))
                .map_err(|_| XmlError::Write)?;
            return Ok(());
        }
        writer
            .write_event(Event::Start(start))
            .map_err(|_| XmlError::Write)?;
        writer
            .write_event(Event::Text(quick_xml::events::BytesText::new(
                &element.text,
            )))
            .map_err(|_| XmlError::Write)?;
        writer
            .write_event(Event::End(quick_xml::events::BytesEnd::new(
                element.name.as_str(),
            )))
            .map_err(|_| XmlError::Write)?;
    } else {
        writer
            .write_event(Event::Start(start))
            .map_err(|_| XmlError::Write)?;
        for child in &element.children {
            write_element(writer, child)?;
        }
        writer
            .write_event(Event::End(quick_xml::events::BytesEnd::new(
                element.name.as_str(),
            )))
            .map_err(|_| XmlError::Write)?;
    }
    Ok(())
}

/// Why an XML document could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum XmlError {
    /// The document was syntactically invalid or did not end where expected.
    #[error("malformed XML document")]
    Malformed,
    /// The document contained no element.
    #[error("empty XML document")]
    Empty,
    /// The document contained bytes that are not UTF-8.
    #[error("XML document is not UTF-8")]
    NotUtf8,
    /// The writer could not emit the document.
    #[error("could not write XML document")]
    Write,
}

/// Re-export so callers can construct the shared truncation error without
/// reaching into `packed` for trivia.
pub type XmlResult<T> = Result<T, XmlError>;

/// Convenience: an error type that carries both XML and packed failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    /// A packed struct could not be read or written.
    #[error(transparent)]
    Packed(#[from] PackedError),
    /// An XML document could not be read or written.
    #[error(transparent)]
    Xml(#[from] XmlError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialises_a_simple_document() {
        let document = Element::new("root").child(Element::with_text("client-cert", "abc"));
        assert_eq!(
            document.to_xml().unwrap(),
            "<root><client-cert>abc</client-cert></root>"
        );
    }

    #[test]
    fn escapes_special_characters() {
        let document = Element::with_text("root", "a < b & c > d");
        let xml = document.to_xml().unwrap();
        assert!(xml.contains("<"));
        assert!(xml.contains("&"));
        let parsed = Element::parse(&xml).unwrap();
        assert_eq!(parsed.text, "a < b & c > d");
    }

    #[test]
    fn round_trips_nested_documents() {
        let document = Element::new("root")
            .attr("version", "1")
            .child(Element::with_text("client-cert", "PEM"))
            .child(Element::with_text("challenge", "0011AABB"));
        let xml = document.to_xml().unwrap();
        let parsed = Element::parse(&xml).unwrap();
        assert_eq!(parsed, document);
        assert_eq!(parsed.attributes[0], ("version".to_owned(), "1".to_owned()));
        assert_eq!(parsed.child_text("challenge"), Some("0011AABB"));
    }

    #[test]
    fn parses_whitespace_prefixed_documents() {
        let xml = "\n<?xml version=\"1.0\"?>\n<root>\n  <a>1</a>\n</root>\n";
        let parsed = Element::parse(xml).unwrap();
        assert_eq!(parsed.name, "root");
        assert_eq!(parsed.child_text("a"), Some("1"));
    }

    #[test]
    fn parses_self_closing_root() {
        let parsed = Element::parse("<root/>").unwrap();
        assert_eq!(parsed, Element::new("root"));
    }

    #[test]
    fn rejects_malformed_and_empty_documents() {
        assert_eq!(Element::parse("<root>"), Err(XmlError::Malformed));
        assert_eq!(Element::parse(""), Err(XmlError::Empty));
        assert_eq!(Element::parse("   "), Err(XmlError::Empty));
    }

    #[test]
    fn a_document_nested_well_past_the_cap_is_malformed_without_overflowing() {
        // The shape the pre-fix DoS produced: thousands of unclosed starts
        // whose tree's recursive `Drop` overflowed the stack on the error
        // return path. The depth cap makes the parse fail while the tree is
        // still shallow, so this runs on an ordinary test thread.
        let document = "<a>".repeat(100 * MAX_XML_DEPTH);
        assert_eq!(Element::parse(&document), Err(XmlError::Malformed));
    }

    #[test]
    fn nesting_exactly_at_the_cap_still_parses() {
        let opens = "<a>".repeat(MAX_XML_DEPTH);
        let closes = "</a>".repeat(MAX_XML_DEPTH);
        let parsed = Element::parse(&(opens + &closes)).unwrap();
        // Walk the one-child chain down to the innermost element: the whole
        // depth survived the cap.
        let mut node = &parsed;
        for _ in 1..MAX_XML_DEPTH {
            node = node.children.first().unwrap();
        }
        assert!(node.children.is_empty());
        assert_eq!(node.name, "a");
    }

    #[test]
    fn self_closing_and_text_events_do_not_bypass_the_depth_cap() {
        // An `Empty` event is self-closing and opens nothing, and
        // `Text`/`GeneralRef`/`CData` attach to an open element, so padding a
        // body with thousands of them stays at depth 1: the cap bounds
        // nesting, not siblings, and this parses.
        let body = "<a/>".repeat(100 * MAX_XML_DEPTH);
        let document = format!("<root>{body}<![CDATA[payload]]></root>");
        let parsed = Element::parse(&document).unwrap();
        assert_eq!(parsed.children.len(), 100 * MAX_XML_DEPTH);
        assert_eq!(parsed.text, "payload");
    }

    #[test]
    fn a_mismatched_close_is_still_malformed() {
        // The depth cap must not relax the structural checks: quick-xml's
        // end-name check and the stack both reject this.
        assert_eq!(Element::parse("<a><b></a></b>"), Err(XmlError::Malformed));
        // A stray close under the cap fails the same way.
        assert_eq!(Element::parse("</a>"), Err(XmlError::Malformed));
    }

    #[test]
    fn missing_child_lookups_return_none() {
        let document = Element::new("root");
        assert!(document.find("nope").is_none());
        assert!(document.child_text("nope").is_none());
    }
}
