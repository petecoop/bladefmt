use std::borrow::Cow;
use std::fmt::Write as _;

use oxc_allocator::Allocator;
use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{Namespace, NodeKind, Quote},
};

use super::inline;
use crate::engine::Engine;

pub(super) fn is_component(name: &str, prefixes: &[String]) -> bool {
    prefixes
        .iter()
        .any(|prefix| !prefix.is_empty() && name.starts_with(prefix))
}

pub(super) fn is_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic() || !first.is_ascii())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric() || !byte.is_ascii())
}

// HTML ignores the slash on custom elements. Supply an end tag for each
// self-closing Blade component so the HTML tree assigns siblings correctly.
pub(super) fn component_closers<'a>(
    source: &'a str,
    prefixes: &[String],
    insert: bool,
) -> Option<(Cow<'a, str>, usize)> {
    let allocator = Allocator::default();
    if parse_front_matter(split_bom(source).1).is_some() {
        return None;
    }
    let root = Parser::new(&allocator, source, Dialect::Html)
        .parse()
        .ok()?;
    let mut output = String::new();
    let mut copied = 0;
    let mut count = 0;
    for node in &root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        let name = element.name.slice(source);
        if !element.self_closing
            || element.namespace != Namespace::Html
            || !is_component(name, prefixes)
        {
            continue;
        }
        let after_open = element.start_tag.end as usize;
        output.push_str(&source[copied..after_open]);
        if insert {
            if element.end_tag.is_some() {
                return None;
            }
            write!(output, "</{name}>").unwrap();
            copied = after_open;
        } else {
            let close = element.end_tag?;
            if !source[after_open..close.span.start as usize]
                .trim()
                .is_empty()
            {
                return None;
            }
            copied = close.span.end as usize;
        }
        count += 1;
    }
    if count == 0 {
        return Some((Cow::Borrowed(source), 0));
    }
    output.push_str(&source[copied..]);
    Some((Cow::Owned(output), count))
}

pub(super) fn component_bindings(source: &str, engine: &Engine) -> Option<String> {
    let allocator = Allocator::default();
    let parsed = parse_for_format(&allocator, source, &HtmlishFormatOptions::default()).ok()?;
    if parsed.source != source {
        return None;
    }
    let mut adjusted = String::new();
    let mut copied = 0;
    for node in &parsed.root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        if !is_component(element.name.slice(source), &engine.component_prefixes) {
            continue;
        }
        for attribute in &element.attributes {
            let name = attribute.name.slice(source);
            if !name.starts_with(':') || name.starts_with("::") {
                continue;
            }
            let Some(value) = attribute.value else {
                continue;
            };
            let code = value.span.slice(source);
            if code.contains(inline::MARKER) || code.contains('&') || code.trim_end().ends_with(';')
            {
                continue;
            }
            let Some(formatted) = engine.php.echo(code) else {
                continue;
            };
            if formatted == code {
                continue;
            }
            // Keep PHP quotes literal by choosing an HTML delimiter that is absent
            // from the expression. Leave the original value when both are in use.
            let quote = if !formatted.contains('"') {
                '"'
            } else if !formatted.contains('\'') {
                '\''
            } else {
                continue;
            };
            if value.quote == Quote::None {
                continue;
            }
            let start = value.span.start as usize - 1;
            adjusted.push_str(&source[copied..start]);
            adjusted.push(quote);
            adjusted.push_str(&formatted);
            adjusted.push(quote);
            copied = value.span.end as usize + 1;
        }
    }
    if copied == 0 {
        return None;
    }
    adjusted.push_str(&source[copied..]);
    Some(adjusted)
}
