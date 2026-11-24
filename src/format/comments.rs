use std::borrow::Cow;
use std::fmt::Write as _;

use oxc_allocator::Allocator;
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::NodeKind;

use super::{BoundaryText, has_blade_syntax, inline::InlineProjection, split_line};
use crate::php::PhpFormatter;

pub(super) fn standalone_comment<'a>(
    source: &'a str,
    php: &PhpFormatter,
) -> Option<(BoundaryText<'a>, &'a str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (open, close) = if source.starts_with("{{--") {
        ("{{--", "--}}")
    } else if is_html_ignored_directive(split_line(source).0) {
        ("<!--", "-->")
    } else {
        return None;
    };
    let comment = source.strip_prefix(open)?;
    let end = comment.find(close)?;
    let body = &comment[..end];
    let (trailing, remaining) = split_line(&comment[end + close.len()..]);
    if !trailing.trim().is_empty() {
        return None;
    }

    let opening = &source[..open.len() + end + close.len()];
    let separator = &source[opening.len() + trailing.len()..source.len() - remaining.len()];
    let mut closing = None;
    let mut last_separator = "";
    let (protected, rest) = match body.trim() {
        "blade-formatter-disable-next-line" | "prettier-ignore" => {
            if remaining.is_empty() {
                return None;
            }
            let (line, rest) = split_line(remaining);
            last_separator = &remaining[line.len()..remaining.len() - rest.len()];
            (line, rest)
        }
        "blade-formatter-disable" | "prettier-ignore-start" => {
            let end_marker = if body.trim() == "prettier-ignore-start" {
                "prettier-ignore-end"
            } else {
                "blade-formatter-enable"
            };
            let mut rest = remaining;
            loop {
                if rest.is_empty() {
                    return None;
                }
                let (line, next) = split_line(rest);
                if line
                    .trim()
                    .strip_prefix(open)
                    .and_then(|text| text.strip_suffix(close))
                    .is_some_and(|text| text.trim() == end_marker)
                {
                    closing = Some(line.trim());
                    break (&remaining[..remaining.len() - rest.len()], next);
                }
                rest = next;
            }
        }
        "blade-formatter-enable" | "prettier-ignore-end" => {
            return None;
        }
        _ => {
            let text = if body.contains(['\r', '\n']) {
                let before = if body.starts_with(char::is_whitespace) {
                    ""
                } else {
                    " "
                };
                let after = if body.ends_with(char::is_whitespace) {
                    ""
                } else {
                    " "
                };
                Cow::Owned(format!("{{{{--{before}{body}{after}--}}}}"))
            } else {
                Cow::Borrowed(opening)
            };
            return Some((BoundaryText::Line(text), remaining));
        }
    };
    if !independent_protected_body(protected, php)
        && !(body.trim() == "prettier-ignore"
            && (rest.is_empty() || rest.trim_start().starts_with("{{-- prettier-ignore --}}"))
            && terminal_self_closing_tag(protected))
    {
        return None;
    }
    Some((
        BoundaryText::Protected {
            opening,
            separator,
            body: protected,
            closing,
            last_separator,
        },
        rest,
    ))
}

pub(super) fn is_html_ignored_directive(line: &str) -> bool {
    line.trim()
        .strip_prefix("<!--")
        .and_then(|body| body.strip_suffix("-->"))
        .is_some_and(|body| {
            matches!(
                body.trim(),
                "prettier-ignore" | "prettier-ignore-start" | "prettier-ignore-end"
            )
        })
}

fn terminal_self_closing_tag(source: &str) -> bool {
    if has_blade_syntax(source) {
        return false;
    }
    let allocator = Allocator::default();
    let Ok(parsed) = parse_for_format(&allocator, source, &HtmlishFormatOptions::default()) else {
        return false;
    };
    parsed
        .root
        .nodes
        .iter()
        .filter(|node| !matches!(node.kind, NodeKind::Document))
        .count()
        == 1
        && parsed.root.nodes.iter().any(|node| {
            matches!(&node.kind, NodeKind::Element(element) if element.self_closing)
                && node.span.slice(parsed.source) == source.trim()
        })
}

fn independent_protected_body(source: &str, php: &PhpFormatter) -> bool {
    // Parse a protected region on its own before replacing it with a comment.
    // A branch or a tag spanning either edge would otherwise disappear from
    // the template boundary check.
    let mut masked = String::new();
    let mut inline = InlineProjection::default();
    let mut rest = source;
    while !rest.is_empty() {
        let (line, next) = split_line(rest);
        if has_blade_syntax(line) {
            let Some((html, remaining)) = inline.project_line(rest, php, false) else {
                return false;
            };
            writeln!(masked, "{html}").unwrap();
            rest = remaining;
        } else {
            writeln!(masked, "{line}").unwrap();
            rest = next;
        }
    }
    independent_markup(&masked, &inline)
}

pub(super) fn independent_markup(source: &str, inline: &InlineProjection<'_>) -> bool {
    let allocator = Allocator::default();
    let Ok(parsed) = parse_for_format(&allocator, source, &HtmlishFormatOptions::default()) else {
        return false;
    };
    parsed.front_matter.is_none()
        && parsed.root.nodes.iter().all(|node| match &node.kind {
            NodeKind::Element(element) => element.end_tag.is_some() || element.void,
            NodeKind::EndTag(_) | NodeKind::DocType(_) => false,
            _ => true,
        })
        && inline.validate(parsed.root, parsed.source, &[], &[])
}
