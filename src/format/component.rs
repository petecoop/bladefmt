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
use crate::ast::{AttributeKind, ElementKind, template::mask_blade};
use crate::engine::Engine;
use crate::php::{PhpFormatter, condition_end};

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

const BINDING_MARKER: &str = "bQ_";

pub(super) struct QuotedBindings<'a> {
    pub source: String,
    values: Vec<&'a str>,
}

impl<'a> QuotedBindings<'a> {
    pub fn project(source: &'a str, engine: &Engine) -> Option<Self> {
        if source.contains(BINDING_MARKER) || !source.contains(':') {
            return None;
        }
        static BINDINGS: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"\s(:[a-zA-Z_][\w.:-]*)\s*=\s*(["'])"#).unwrap());
        let masked = mask_blade(source)?;
        let mut projected = Self {
            source: String::with_capacity(source.len()),
            values: Vec::new(),
        };
        let mut copied = 0;
        for capture in BINDINGS.captures_iter(&masked) {
            let name = capture.get(1)?;
            let quote = capture.get(2)?;
            if quote.start() < copied {
                continue;
            }
            let head = &masked[..name.start()];
            let Some((_, tag)) = head.rsplit_once('<') else {
                continue;
            };
            let owner = ElementKind::classify(
                tag.split_ascii_whitespace().next().unwrap_or(""),
                &engine.component_prefixes,
            );
            if !owner.is_component()
                || tag.contains('>')
                || owner.attribute(name.as_str()) != AttributeKind::BladeBinding
            {
                continue;
            }
            let delimiter = quote.as_str().chars().next()?;
            let tail = &source[quote.end()..];
            let Some(first) = tail.find(delimiter) else {
                continue;
            };
            if first != 0
                && attribute_boundary(&tail[first + 1..])
                && is_binding_expression(&tail[..first], &engine.php)
            {
                continue;
            }
            // A later delimiter must end a complete PHP expression and be
            // followed by a possible attribute or tag boundary.
            let Some((end, _)) = tail
                .match_indices(delimiter)
                .skip(1)
                .take(32)
                .find(|(end, _)| {
                    let code = &tail[..*end];
                    !code.contains(['<', '\r', '\n'])
                        && attribute_boundary(&tail[end + 1..])
                        && is_binding_expression(code, &engine.php)
                })
            else {
                continue;
            };
            let end = quote.end() + end + 1;
            let value = &source[quote.start()..end];
            projected.source.push_str(&source[copied..quote.start()]);
            projected.source.push('"');
            projected
                .source
                .push_str(&binding_marker(projected.values.len(), value));
            projected.source.push('"');
            projected.values.push(value);
            copied = end;
        }
        if projected.values.is_empty() {
            return None;
        }
        projected.source.push_str(&source[copied..]);
        let masked = mask_blade(&projected.source)?;
        let allocator = Allocator::default();
        let root = Parser::new(&allocator, &masked, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut found = 0;
        for node in &root.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            let owner =
                ElementKind::classify(element.name.slice(&masked), &engine.component_prefixes);
            if owner.is_component() {
                found += element
                    .attributes
                    .iter()
                    .filter(|attribute| {
                        owner.attribute(attribute.name.slice(&masked))
                            == AttributeKind::BladeBinding
                            && attribute.value.is_some_and(|value| {
                                value.span.slice(&masked).starts_with(BINDING_MARKER)
                            })
                    })
                    .count();
            }
        }
        (found == projected.values.len()).then_some(projected)
    }

    pub fn restore(&self, source: &str) -> Option<String> {
        let mut restored = source.to_owned();
        for (index, value) in self.values.iter().enumerate() {
            let marker = binding_marker(index, value);
            let mut matches = restored.match_indices(&marker);
            let (start, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            let open = start.checked_sub(1)?;
            let close = start + marker.len();
            let quote = *restored.as_bytes().get(open)?;
            if !matches!(quote, b'\'' | b'"') || restored.as_bytes().get(close) != Some(&quote) {
                return None;
            }
            restored.replace_range(open..close + 1, value);
        }
        (!restored.contains(BINDING_MARKER)).then_some(restored)
    }
}

fn attribute_boundary(tail: &str) -> bool {
    tail.starts_with(|c: char| c.is_ascii_whitespace() || c == '>') || tail.starts_with("/>")
}

fn is_binding_expression(code: &str, php: &PhpFormatter) -> bool {
    let expression = format!("({code})");
    condition_end(&expression) == Some(expression.len())
        && php
            .block(&format!("return {expression};"), 0, "\n")
            .is_some()
}

fn binding_marker(index: usize, value: &str) -> String {
    let mut marker = format!("{BINDING_MARKER}{index}_");
    marker.extend(std::iter::repeat_n(
        '_',
        (value.len() - 2).saturating_sub(marker.len()),
    ));
    marker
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
