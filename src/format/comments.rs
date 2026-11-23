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
    let comment = source.strip_prefix("{{--")?;
    let end = comment.find("--}}")?;
    let body = &comment[..end];
    let (trailing, remaining) = split_line(&comment[end + 4..]);
    if !trailing.trim().is_empty() {
        return None;
    }

    let opening = &source[..end + 8];
    let separator = &source[opening.len() + trailing.len()..source.len() - remaining.len()];
    let mut closing = None;
    let mut last_separator = "";
    let (protected, rest) = match body.trim() {
        "blade-formatter-disable-next-line" => {
            if remaining.is_empty() {
                return None;
            }
            let (line, rest) = split_line(remaining);
            last_separator = &remaining[line.len()..remaining.len() - rest.len()];
            (line, rest)
        }
        "blade-formatter-disable" => {
            let mut rest = remaining;
            loop {
                if rest.is_empty() {
                    return None;
                }
                let (line, next) = split_line(rest);
                if line
                    .trim()
                    .strip_prefix("{{--")
                    .and_then(|text| text.strip_suffix("--}}"))
                    .is_some_and(|text| text.trim() == "blade-formatter-enable")
                {
                    closing = Some(line.trim());
                    break (&remaining[..remaining.len() - rest.len()], next);
                }
                rest = next;
            }
        }
        "blade-formatter-enable"
        | "prettier-ignore"
        | "prettier-ignore-start"
        | "prettier-ignore-end" => {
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
    if !independent_protected_body(protected, php) {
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
            let Some((html, remaining)) = inline.project_line(rest, php) else {
                return false;
            };
            writeln!(masked, "{html}").unwrap();
            rest = remaining;
        } else {
            writeln!(masked, "{line}").unwrap();
            rest = next;
        }
    }
    let allocator = Allocator::default();
    let Ok(parsed) = parse_for_format(&allocator, &masked, &HtmlishFormatOptions::default()) else {
        return false;
    };
    parsed.front_matter.is_none()
        && parsed.root.nodes.iter().all(|node| match &node.kind {
            NodeKind::Element(element) => element.end_tag.is_some() || element.void,
            NodeKind::EndTag(_) | NodeKind::DocType(_) => false,
            _ => true,
        })
        && inline.validate(parsed.root, parsed.source, &[])
}
