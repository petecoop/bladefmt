use super::fallback::{Projection, Restore};
use crate::ast::markup::{after_comment, is_raw_container, raw_container_end, tag_name};
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{NodeKind, Quote, Root},
};
use oxc_parser::Parser as JsParser;
use oxc_span::SourceType;
use regex::Regex;

use super::{element_depth, inline};
use crate::ast::{AttributeKind, ElementKind, template::mask_blade};
use crate::engine::{Engine, with_allocator};
use crate::php::{PhpFormatter, condition_end};

pub(super) fn is_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic() || !first.is_ascii())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric() || !byte.is_ascii())
}

pub(super) enum BindingPass {
    BeforeLayout,
    AfterLayout,
}

pub(super) struct BindingResult {
    pub(super) html: Option<String>,
    pub(super) needs_after_layout: bool,
}

pub(super) fn format_bindings(source: &str, engine: &Engine, pass: BindingPass) -> Option<String> {
    with_allocator(|allocator| {
        let root = Parser::new(allocator, source, Dialect::Xhtml).parse().ok()?;
        format_parsed_bindings(source, &root, engine, pass).html
    })
}

pub(super) fn format_parsed_bindings(
    source: &str,
    root: &Root<'_>,
    engine: &Engine,
    pass: BindingPass,
) -> BindingResult {
    let newline = crate::source::source_newline(source);
    let mut edits = Vec::new();
    let mut needs_after_layout = false;
    for node in &root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        let tag = element.name.slice(source);
        let owner = ElementKind::classify(tag);
        if !owner.may_bind_php(element.self_closing) {
            continue;
        }
        let mut max_depth = None;
        for attribute in &element.attributes {
            let name = attribute.name.slice(source);
            let kind = owner.attribute(name);
            if !matches!(
                kind,
                AttributeKind::BladeBinding | AttributeKind::UnknownBinding
            ) {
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
                && with_allocator(|allocator| {
                    JsParser::new(allocator, code, SourceType::mjs())
                        .parse_expression()
                        .is_ok()
                })
            {
                // An unconfigured dotted tag may use frontend bindings.
                // Only format when the expression is unambiguously PHP.
                continue;
            }
            let formatted = match pass {
                BindingPass::BeforeLayout => {
                    let Some(formatted) = engine.php.echo_at(code, "", newline) else {
                        continue;
                    };
                    if formatted.contains(['\r', '\n']) {
                        needs_after_layout = true;
                        continue;
                    }
                    let depth =
                        *max_depth.get_or_insert_with(|| element_depth(root, node.parent) + 1);
                    if !engine.php.fits_single_line_at_depth(&formatted, 1, depth) {
                        needs_after_layout = true;
                    }
                    Some(formatted)
                }
                BindingPass::AfterLayout => {
                    let Some(line) = source[..attribute.name.start as usize]
                        .rsplit(['\r', '\n'])
                        .next()
                    else {
                        return BindingResult {
                            html: None,
                            needs_after_layout,
                        };
                    };
                    let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
                    if !code.contains(['\r', '\n'])
                        && engine
                            .php
                            .fits_single_line_at_depth(code, 1, engine.php.depth(indent))
                        && engine.php.prints_unchanged(code)
                    {
                        continue;
                    }
                    engine
                        .php
                        .echo_at(code, indent, newline)
                        .filter(|formatted| formatted.contains(['\r', '\n']))
                }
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
            let span = value.span.start as usize - 1..value.span.end as usize + 1;
            edits.push((span, format!("{quote}{formatted}{quote}")));
        }
    }
    let html = if edits.is_empty() {
        None
    } else {
        crate::source::EditedSource::apply(source, edits).map(|edited| edited.text)
    };
    BindingResult {
        html,
        needs_after_layout,
    }
}

const BINDING_MARKER: &str = "bQ_";

pub(super) struct QuotedBindings {
    values: Vec<String>,
}

impl QuotedBindings {
    pub fn project(source: &str, engine: &Engine) -> Option<Projection> {
        if source.contains(BINDING_MARKER)
            || !source.contains(':')
            || !super::has_component_tag(source)
        {
            return None;
        }
        static BINDINGS: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"\s(:[a-zA-Z_][\w.:-]*)\s*=\s*(["'])"#).unwrap());
        let masked = mask_blade(source)?;
        let mut values = Vec::new();
        let mut edits = Vec::new();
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
            let marker = binding_marker(values.len(), value);
            edits.push((quote.start()..end, format!("\"{marker}\"")));
            values.push(value.to_owned());
            copied = end;
        }
        let count = values.len();
        let projected = Projection::new(source, edits, Self { values })?;
        let masked = mask_blade(&projected.source.text)?;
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
        (found == count).then_some(projected)
    }
}

impl Restore for QuotedBindings {
    fn restore(&self, source: &str) -> Option<String> {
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
pub(super) struct SlotTags {
    names: Vec<(String, bool)>,
}

enum SlotPolicy {
    ShortClosers,
    Repair,
}

struct SlotTagMatch<'a> {
    tag_start: usize,
    tag_end: usize,
    name_start: usize,
    name_end: usize,
    name: &'a str,
    is_closing: bool,
    ends_with_slash: bool,
}

fn next_slot_tag<'a>(source: &'a str, mut offset: usize) -> Option<SlotTagMatch<'a>> {
    let bytes = source.as_bytes();
    while let Some(pos) = memchr::memchr(b'<', &bytes[offset..]) {
        let tag_start = offset + pos;
        let mut cursor = tag_start + 1;
        let is_closing = bytes.get(cursor) == Some(&b'/');
        if is_closing {
            cursor += 1;
        }
        if bytes
            .get(cursor..cursor + 6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"x-slot"))
        {
            let name_start = cursor;
            let mut name_end = cursor + 6;
            if bytes.get(name_end) == Some(&b':') {
                let after_colon = name_end + 1;
                let suffix_len = bytes[after_colon..]
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                    .count();
                if suffix_len > 0 {
                    name_end = after_colon + suffix_len;
                }
            }
            if let Some(&delim) = bytes.get(name_end)
                && (delim.is_ascii_whitespace() || matches!(delim, b'/' | b'>'))
            {
                return Some(SlotTagMatch {
                    tag_start,
                    tag_end: name_end + 1,
                    name_start,
                    name_end,
                    name: &source[name_start..name_end],
                    is_closing,
                    ends_with_slash: delim == b'/',
                });
            }
        }
        offset = tag_start + 1;
    }
    None
}

impl SlotTags {
    pub fn project_if_unmatched(source: &str) -> Option<Projection> {
        if !contains_ascii_ignore_case(source, "</x-slot>") {
            return None;
        }
        Self::project_with(source, SlotPolicy::ShortClosers)
    }

    pub fn project(source: &str) -> Option<Projection> {
        Self::project_with(source, SlotPolicy::Repair)
    }

    fn project_with(source: &str, policy: SlotPolicy) -> Option<Projection> {
        if !contains_ascii_ignore_case(source, "x-slot:") {
            return None;
        }
        let opaque = opaque_container_ranges(source);
        let mut edits = Vec::new();
        let mut names = Vec::new();
        let mut stack: Vec<&str> = Vec::new();
        let mut mismatch = false;
        let mut offset = 0;
        while let Some(tag) = next_slot_tag(source, offset) {
            offset = tag.tag_end;
            if opaque.iter().any(|range| range.contains(&tag.tag_start)) {
                return None;
            }
            if tag.is_closing {
                let opened = stack.pop();
                match policy {
                    SlotPolicy::ShortClosers => {
                        mismatch |= opened?.len() > 6 && tag.name.len() == 6
                    }
                    SlotPolicy::Repair => {
                        mismatch |= !opened.is_some_and(|name| name.eq_ignore_ascii_case(tag.name))
                    }
                }
            } else if !tag.ends_with_slash {
                let tail = &source[tag.name_end..];
                let self_closing = tail
                    .find('>')
                    .is_some_and(|end| tail[..end].trim_end().ends_with('/'));
                if !self_closing {
                    stack.push(tag.name);
                }
            }
            edits.push((tag.name_start..tag.name_end, "x-slot".to_owned()));
            names.push((tag.name.to_owned(), tag.is_closing));
        }
        if !mismatch && (stack.is_empty() || matches!(policy, SlotPolicy::ShortClosers)) {
            return None;
        }
        Projection::new(source, edits, Self { names })
    }
}

impl Restore for SlotTags {
    // Other fallbacks may restore unbalanced markup first, so match tags in order without parsing.
    fn restore(&self, source: &str) -> Option<String> {
        let mut restored = String::with_capacity(source.len());
        let mut copied = 0;
        let mut offset = 0;
        let mut matched = 0;
        while let Some(tag) = next_slot_tag(source, offset) {
            offset = tag.tag_end;
            let (name, expected_closing) = self.names.get(matched)?;
            if tag.is_closing != *expected_closing || tag.name != "x-slot" {
                return None;
            }
            restored.push_str(&source[copied..tag.name_start]);
            restored.push_str(name);
            copied = tag.name_end;
            matched += 1;
        }
        if matched != self.names.len() {
            return None;
        }
        restored.push_str(&source[copied..]);
        Some(restored)
    }
}

fn opaque_container_ranges(source: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = source.as_bytes();
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(pos) = memchr::memchr3(b'<', b'@', b'{', &bytes[cursor..]) {
        let start = cursor + pos;
        let tail = &source[start..];
        if let Some(rest) = after_comment(tail) {
            let end = source.len() - rest.len();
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
        if let Some(after_lt) = tail.strip_prefix('<')
            && let name = tag_name(after_lt)
            && is_raw_container(name)
            && let Some(gt) = tail.find('>')
            && !tail[..gt].trim_end().ends_with('/')
        {
            let end = raw_container_end(source, start + gt + 1, name);
            ranges.push(start..end);
            cursor = end;
            continue;
        }
        cursor = start + 1;
    }
    ranges
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let (haystack, needle) = (haystack.as_bytes(), needle.as_bytes());
    let Some(&first) = needle.first() else {
        return true;
    };
    memchr::memchr2_iter(
        first.to_ascii_lowercase(),
        first.to_ascii_uppercase(),
        haystack,
    )
    .any(|start| {
        haystack
            .get(start..start + needle.len())
            .is_some_and(|window| window.eq_ignore_ascii_case(needle))
    })
}

#[cfg(test)]
mod tests {
    use super::SlotTags;

    #[test]
    fn slot_short_closer_is_detected_before_following_self_closing_tag() {
        let source = "<div>\n    <x-slot:title>\n        Title\n    </x-slot>\n    <span />\n</div>\n";
        let projected = SlotTags::project_if_unmatched(source)
            .expect("named slot closed by </x-slot> should project upfront");
        assert!(projected.source.text.contains("<x-slot>\n"));
        assert_eq!(
            projected.restoration.restore(&projected.source.text).as_deref(),
            Some(source)
        );
    }
}
