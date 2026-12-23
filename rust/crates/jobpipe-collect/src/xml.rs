//! The little of `xml.etree.ElementTree` that feeds and sitemaps need.

use roxmltree::{Document, Node, ParsingOptions};

use crate::source::{UnitResult, failed};

pub fn parse(text: &str) -> UnitResult<Document<'_>> {
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    match Document::parse_with_options(text, options) {
        Ok(doc) => Ok(doc),
        Err(e) => failed(format!("ParseError: {e}")),
    }
}

pub fn is(node: &Node, namespace: Option<&str>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name && node.tag_name().namespace() == namespace
}

/// The text of the first child with this name: empty when it has none, None when there is no such child.
pub fn child_text(node: &Node, namespace: Option<&str>, name: &str) -> Option<String> {
    let child = node.children().find(|n| is(n, namespace, name))?;
    let text = child
        .children()
        .take_while(|n| !n.is_element())
        .filter(Node::is_text);
    Some(text.filter_map(|n| n.text()).collect())
}
