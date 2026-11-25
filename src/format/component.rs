use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{NodeKind, Quote},
};
use oxc_parser::Parser as JsParser;
use oxc_span::SourceType;
use regex::Regex;

use super::inline;
use crate::ast::{AttributeKind, ElementKind};
use crate::engine::Engine;

pub(super) fn is_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic() || !first.is_ascii())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric() || !byte.is_ascii())
}

pub(super) fn component_bindings(source: &str, engine: &Engine, multiline: bool) -> Option<String> {
    let allocator = Allocator::default();
    let root = Parser::new(&allocator, source, Dialect::Xhtml)
        .parse()
        .ok()?;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else if source.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    let mut adjusted = String::new();
    let mut copied = 0;
    for node in &root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        let tag = element.name.slice(source);
        let owner = ElementKind::classify(tag, &engine.component_prefixes);
        let dotted_fallback = element.self_closing && tag.contains('.');
        if !owner.is_component() && !dotted_fallback {
            continue;
        }
        for attribute in &element.attributes {
            let name = attribute.name.slice(source);
            let kind = owner.attribute(name);
            if kind != AttributeKind::BladeBinding
                && !(dotted_fallback && kind == AttributeKind::UnknownBinding)
            {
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
            if kind == AttributeKind::UnknownBinding
                && JsParser::new(&Allocator::default(), code, SourceType::mjs())
                    .parse_expression()
                    .is_ok()
            {
                // An unconfigured dotted tag may use frontend bindings.
                // Only format when the expression is unambiguously PHP.
                continue;
            }
            let formatted = if multiline {
                let before = &source[..attribute.name.start as usize];
                let line = before.rsplit(['\r', '\n']).next()?;
                let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
                engine
                    .php
                    .echo_at(code, indent, newline)
                    .filter(|formatted| formatted.contains(['\r', '\n']))
            } else {
                engine.php.echo(code)
            };
            let Some(formatted) = formatted else { continue };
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

// Laravel accepts both </x-slot> and </x-slot:name> for a named slot.
// Use a single tag key to build the tree, then put the source names back.
pub(super) struct SlotTags<'a> {
    pub source: String,
    names: Vec<(&'a str, bool)>,
}

impl<'a> SlotTags<'a> {
    pub fn project(source: &'a str, prefixes: &[String]) -> Option<Self> {
        if !ElementKind::classify("x-slot", prefixes).is_component() {
            return None;
        }
        static SLOTS: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)<(/?)(x-slot(?::[a-z0-9_.-]+)?)[\s/>]").unwrap());
        let mut projected = String::with_capacity(source.len());
        let mut names = Vec::new();
        let mut copied = 0;
        for capture in SLOTS.captures_iter(source) {
            let name = capture.get(2)?;
            projected.push_str(&source[copied..name.start()]);
            projected.push_str("x-slot");
            names.push((name.as_str(), !capture.get(1)?.is_empty()));
            copied = name.end();
        }
        if !names.iter().any(|(name, _)| name.contains(':')) {
            return None;
        }
        projected.push_str(&source[copied..]);
        Some(Self {
            source: projected,
            names,
        })
    }

    pub fn restore(&self, source: &str) -> Option<String> {
        let allocator = Allocator::default();
        let root = Parser::new(&allocator, source, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut tags = Vec::new();
        for node in &root.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            if element.key != "x-slot" {
                continue;
            }
            tags.push((element.name.start as usize, false));
            let end = element.end_tag?;
            tags.push((end.name.start as usize, true));
        }
        tags.sort_unstable_by_key(|(start, _)| *start);
        if tags.len() != self.names.len() {
            return None;
        }

        let mut restored = String::with_capacity(source.len());
        let mut copied = 0;
        for ((start, closing), &(name, expected_closing)) in tags.into_iter().zip(&self.names) {
            if closing != expected_closing || !source[start..].starts_with("x-slot") {
                return None;
            }
            restored.push_str(&source[copied..start]);
            restored.push_str(name);
            copied = start + "x-slot".len();
        }
        restored.push_str(&source[copied..]);
        Some(restored)
    }
}
