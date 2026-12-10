use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{NodeKind, Quote, Root},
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

#[derive(Clone, Copy, Default)]
pub(super) enum ComponentBindingsState {
    #[default]
    None,
    SingleLineMax(usize),
    MayWrap,
}

impl ComponentBindingsState {
    fn record_single_line(&mut self, len: usize) {
        match self {
            Self::None => *self = Self::SingleLineMax(len),
            Self::SingleLineMax(max) => *max = (*max).max(len),
            Self::MayWrap => {}
        }
    }

    fn record_may_wrap(&mut self) {
        *self = Self::MayWrap;
    }

    pub(super) fn needs_multiline_pass(self, formatted: &str, php: &PhpFormatter) -> bool {
        match self {
            Self::None => false,
            Self::MayWrap => true,
            Self::SingleLineMax(max_len) => {
                let print_width = php.settings.print_width;
                let tab_width = php.settings.tab_width;
                formatted.lines().any(|line| {
                    if memchr::memchr(b':', line.as_bytes()).is_none() {
                        return false;
                    }
                    let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
                    php.depth(indent) * tab_width + max_len + 6 > print_width
                })
            }
        }
    }
}

pub(super) fn component_bindings_multiline(
    source: &str,
    engine: &Engine,
    state: ComponentBindingsState,
) -> Option<String> {
    if !state.needs_multiline_pass(source, &engine.php)
        || !source.contains(':')
        || !has_potential_component(source)
    {
        return None;
    }
    let allocator = Allocator::default();
    let root = Parser::new(&allocator, source, Dialect::Xhtml)
        .parse()
        .ok()?;
    component_bindings_inner(source, &root, engine, true, matches!(state, ComponentBindingsState::SingleLineMax(_))).0
}

pub(super) fn component_bindings_single_line(
    source: &str,
    root: &Root<'_>,
    engine: &Engine,
) -> (Option<String>, ComponentBindingsState) {
    if !source.contains(':') {
        return (None, ComponentBindingsState::None);
    }
    component_bindings_inner(source, root, engine, false, false)
}

fn component_bindings_inner(
    source: &str,
    root: &Root<'_>,
    engine: &Engine,
    multiline: bool,
    all_single_line: bool,
) -> (Option<String>, ComponentBindingsState) {
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else if source.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    let mut adjusted = String::new();
    let mut copied = 0;
    let mut state = ComponentBindingsState::None;
    for node in &root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        let tag = element.name.slice(source);
        let owner = ElementKind::classify(tag);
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
                let Some(line) = before.rsplit(['\r', '\n']).next() else {
                    return (None, state);
                };
                let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
                if all_single_line
                    && !code.contains(['\r', '\n', '\t'])
                    && engine.php.depth(indent) * engine.php.settings.tab_width + code.len() + 6
                        <= engine.php.settings.print_width
                {
                    continue;
                }
                engine
                    .php
                    .echo_at(code, indent, newline)
                    .filter(|formatted| formatted.contains(['\r', '\n']))
            } else {
                let single = engine.php.echo(code);
                match &single {
                    Some(formatted) if !formatted.contains('\t') => {
                        state.record_single_line(formatted.len().max(code.len()));
                    }
                    _ => state.record_may_wrap(),
                }
                single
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
                state.record_may_wrap();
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
        return (None, state);
    }
    adjusted.push_str(&source[copied..]);
    (Some(adjusted), state)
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
            let owner = ElementKind::classify(tag.split_ascii_whitespace().next().unwrap_or(""));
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
            let owner = ElementKind::classify(element.name.slice(&masked));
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

fn has_potential_component(source: &str) -> bool {
    source.contains("<x-") || source.contains("<livewire:") || source.contains("/>")
}

fn attribute_boundary(tail: &str) -> bool {
    tail.starts_with(|c: char| c.is_ascii_whitespace() || c == '>') || tail.starts_with("/>")
}

fn is_binding_expression(code: &str, php: &PhpFormatter) -> bool {
    let expression = format!("({code})");
    condition_end(&expression) == Some(expression.len()) && php.is_valid_expression(code)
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

static SLOT_TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<(/?)(x-slot(?::[a-z0-9_.-]+)?)[\s/>]").unwrap());

impl<'a> SlotTags<'a> {
    pub fn has_unmatched_named_slot(source: &str) -> bool {
        if !has_named_slot_tag(source)
            || (!source.contains("</x-slot>") && !contains_ascii_ignore_case(source, "</x-slot>"))
        {
            return false;
        }
        let has_opaque_container = source.contains("<!--")
            || source.contains("@verbatim")
            || contains_ascii_ignore_case(source, "<pre")
            || contains_ascii_ignore_case(source, "<textarea")
            || contains_ascii_ignore_case(source, "<script")
            || contains_ascii_ignore_case(source, "<style");
        let opaque_ranges = if has_opaque_container {
            opaque_container_ranges(source)
        } else {
            Vec::new()
        };
        let mut stack: Vec<bool> = Vec::new();
        for capture in SLOT_TAGS.captures_iter(source) {
            let Some(whole) = capture.get(0) else { continue };
            let start = whole.start();
            if opaque_ranges.iter().any(|range| range.contains(&start)) {
                return false;
            }
            let Some(slash) = capture.get(1) else { continue };
            let Some(name) = capture.get(2) else { continue };
            let is_closing = !slash.is_empty();
            let is_named = name.as_str().contains(':');
            if is_closing {
                let Some(opened_named) = stack.pop() else {
                    return false;
                };
                if opened_named && !is_named {
                    return true;
                }
            } else if !whole.as_str().ends_with('/') {
                let tail = &source[whole.end()..];
                let self_closing = tail
                    .find('>')
                    .is_some_and(|end| tail[..end].trim_end().ends_with('/'));
                if !self_closing {
                    stack.push(is_named);
                }
            }
        }
        false
    }

    pub fn project(source: &'a str) -> Option<Self> {
        if !has_named_slot_tag(source) {
            return None;
        }
        let mut projected = String::with_capacity(source.len());
        let mut names = Vec::new();
        let mut copied = 0;
        for capture in SLOT_TAGS.captures_iter(source) {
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

    // Other fallbacks may restore unbalanced markup first, so match tags in order without parsing.
    pub fn restore(&self, source: &str) -> Option<String> {
        let tags: Vec<_> = SLOT_TAGS.captures_iter(source).collect();
        if tags.len() != self.names.len() {
            return None;
        }
        let mut restored = String::with_capacity(source.len());
        let mut copied = 0;
        for (capture, &(name, expected_closing)) in tags.iter().zip(&self.names) {
            let tag = capture.get(2)?;
            if !capture.get(1)?.is_empty() != expected_closing || tag.as_str() != "x-slot" {
                return None;
            }
            restored.push_str(&source[copied..tag.start()]);
            restored.push_str(name);
            copied = tag.end();
        }
        restored.push_str(&source[copied..]);
        Some(restored)
    }
}

fn opaque_container_ranges(source: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = source.as_bytes();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(pos) = memchr::memchr2(b'<', b'@', &bytes[cursor..]) {
        let start = cursor + pos;
        let tail = &source[start..];
        if tail.starts_with("<!--") {
            let end = tail[4..]
                .find("-->")
                .map_or(source.len(), |i| start + 4 + i + 3);
            ranges.push(start..end);
            cursor = end;
            continue;
        }
        if tail
            .as_bytes()
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"@verbatim"))
            && tail
                .as_bytes()
                .get(9)
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
        {
            let end = tail[9..]
                .find("@endverbatim")
                .map_or(source.len(), |i| start + 9 + i + 12);
            ranges.push(start..end);
            cursor = end;
            continue;
        }
        if let Some(tag) = ["script", "style", "pre", "textarea"].into_iter().find(|t| {
            tail.as_bytes()
                .get(1..1 + t.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(t.as_bytes()))
                && tail
                    .as_bytes()
                    .get(1 + t.len())
                    .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        }) {
            if let Some(gt) = tail.find('>') {
                if !tail[..gt].trim_end().ends_with('/') {
                    let body_start = start + gt + 1;
                    let close_needle = format!("</{tag}");
                    let end = find_ascii_ignore_case(&source[body_start..], &close_needle)
                        .and_then(|i| {
                            let close_pos = body_start + i;
                            source[close_pos..].find('>').map(|g| close_pos + g + 1)
                        })
                        .unwrap_or(source.len());
                    ranges.push(start..end);
                    cursor = end;
                    continue;
                }
            }
        }
        cursor = start + 1;
    }
    ranges
}

fn find_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    let &first = needle.first()?;
    let lower = first.to_ascii_lowercase();
    let upper = first.to_ascii_uppercase();
    let mut offset = 0;
    while let Some(pos) = memchr::memchr2(lower, upper, &haystack[offset..]) {
        let start = offset + pos;
        if haystack
            .get(start..start + needle.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
        {
            return Some(start);
        }
        offset = start + 1;
    }
    None
}

fn has_named_slot_tag(source: &str) -> bool {
    let bytes = source.as_bytes();
    let mut offset = 0;
    while let Some(pos) = memchr::memchr(b':', &bytes[offset..]) {
        let colon = offset + pos;
        if colon >= 6 && bytes[colon - 6..colon].eq_ignore_ascii_case(b"x-slot") {
            return true;
        }
        offset = colon + 1;
    }
    false
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    let Some(&first) = needle.first() else {
        return true;
    };
    let upper = first.to_ascii_uppercase();
    let lower = first.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(pos) = memchr::memchr2(lower, upper, &haystack[offset..]) {
        let start = offset + pos;
        if haystack
            .get(start..start + needle.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
        {
            return true;
        }
        offset = start + 1;
    }
    false
}
