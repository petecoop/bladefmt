use oxc_allocator::Allocator;
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::NodeKind;

use super::{BoundaryText, has_blade_syntax, inline::InlineProjection};
use crate::ast::template::markup_chunks;

pub(super) fn validate(boundary: &BoundaryText<'_>) -> Option<&'static str> {
    match boundary {
        BoundaryText::Verbatim { body, .. }
            if !independent_markup(body, &InlineProjection::new(&[], None)) =>
        {
            Some("verbatim block crosses a markup boundary")
        }
        BoundaryText::Protected {
            body,
            allow_terminal_tag,
            ..
        } if !(independent_protected_body(body)
            || *allow_terminal_tag && terminal_self_closing_tag(body)) =>
        {
            Some("unterminated or unsupported Blade comment or ignore region")
        }
        _ => None,
    }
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

fn independent_protected_body(source: &str) -> bool {
    // A branch or a tag spanning an edge would otherwise disappear from
    // the host boundary check when this region is replaced with a comment.
    let Some((chunks, fragments)) = markup_chunks(source) else {
        return false;
    };
    let inline = InlineProjection::new(&fragments, None);
    let mut masked = String::new();
    for chunk in chunks {
        inline.write_chunk(&chunk, &mut masked);
        masked.push('\n');
    }
    independent_markup(&masked, &inline)
}

pub(super) fn independent_markup(source: &str, inline: &InlineProjection<'_, '_>) -> bool {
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
