use super::fallback::{Projection, Restore};
use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{Content, Namespace, NodeId, NodeKind},
};

use super::{has_blade_syntax, normal_html_context};
use crate::ast::{
    DirectiveBlock,
    grammar::{BlockKind, Directive, block_spec},
    inline::Fragment,
    template::{BodyPart, ChunkKind, ParsedTemplate, markup_chunks, mask_blade, mask_fragments},
};
use crate::source::span_in;

const MARKER: &str = "bladefmt-paired-tag";

struct PairedTags {
    tags: Vec<String>,
}

impl Restore for PairedTags {
    fn restore(&self, mut source: &str) -> Option<String> {
        let mut output = String::with_capacity(source.len());
        for (index, tag) in self.tags.iter().enumerate() {
            let (before, remaining) = source.split_once(&marker(index))?;
            if before.contains(MARKER) {
                return None;
            }
            output.push_str(before);
            output.push_str(tag);
            source = remaining;
        }
        if source.contains(MARKER) {
            return None;
        }
        output.push_str(source);
        Some(output)
    }
}

pub(super) fn project(source: &str) -> Option<Projection> {
    if source.contains(MARKER) || !source.contains('@') {
        return None;
    }
    let parsed = ParsedTemplate::parse(source).ok()?;
    let mut tags = Vec::new();
    for (left, right) in parsed.tree.sibling_pairs() {
        if let Some((open, close)) = conditional_pair(source, left, right) {
            tags.extend([open, close]);
        }
    }
    if let Some(restarts) = restarted_tags(&parsed) {
        tags.extend(restarts);
    }
    project_tags(source, tags)
}

fn conditional_pair<'a>(
    source: &'a str,
    left: &DirectiveBlock<'a, BodyPart<'a>>,
    right: &DirectiveBlock<'a, BodyPart<'a>>,
) -> Option<(&'a str, &'a str)> {
    if left.name != right.name || block_spec(&left.name)?.kind != BlockKind::Conditional {
        return None;
    }
    let (first, first_end) = left.single_branch()?;
    let (second, second_end) = right.single_branch()?;
    let condition = |head| {
        let args = Directive::parse(head)?.arguments;
        if args.is_empty() {
            return Some("");
        }
        let expression = args.strip_prefix('(')?.strip_suffix(')')?.trim();
        (!expression.is_empty()).then_some(expression)
    };
    if condition(first.source)? != condition(second.source)? {
        return None;
    }
    let between =
        |before, after| source.get(span_in(source, before)?.end..span_in(source, after)?.start);
    let open = between(first.source, first_end.source)?.trim();
    let close = between(second.source, second_end.source)?.trim();
    if !open.starts_with('<')
        || !close.starts_with("</")
        || has_blade_syntax(open)
        || has_blade_syntax(close)
    {
        return None;
    }
    let body = between(first_end.source, second.source)?;
    let (_, fragments) = markup_chunks(body)?;
    if !fragments
        .iter()
        .all(|fragment| matches!(fragment, Fragment::Comment(_) | Fragment::Echo(_)))
    {
        return None;
    }
    balanced_pair(open, &mask_fragments(body, &fragments)?, close).then_some((open, close))
}

fn restarted_tags<'a>(parsed: &ParsedTemplate<'a>) -> Option<Vec<&'a str>> {
    let source = parsed.source;
    let mut pairs = Vec::new();
    for body in parsed.tree.loop_conditional_contents() {
        fn tag<'s>(part: &BodyPart<'s>) -> Option<&'s str> {
            match part {
                BodyPart::Chunk {
                    source,
                    kind: ChunkKind::Opaque,
                    ..
                } => Some(source.trim()),
                _ => None,
            }
        }
        let mut parts = body.filter(|part| !tag(part).is_some_and(str::is_empty));
        let Some(close) = parts
            .next()
            .and_then(tag)
            .filter(|text| text.starts_with("</"))
        else {
            continue;
        };
        let Some(open) = parts
            .next()
            .and_then(tag)
            .filter(|text| text.starts_with('<') && !text.starts_with("</"))
        else {
            continue;
        };
        if parts.next().is_none() {
            pairs.push((close, open));
        }
    }
    if pairs.is_empty() {
        return None;
    }

    let masked = mask_blade(source)?;
    let allocator = Allocator::default();
    let root = Parser::new(&allocator, &masked, Dialect::Xhtml)
        .parse()
        .ok()?;
    let mut edits = Vec::new();
    for (close, open) in pairs {
        let closing = span_in(source, close)?.start;
        let opening = span_in(source, open)?.start;
        let Some((original, parent)) = root.nodes.iter().find_map(|node| {
            let NodeKind::Element(element) = &node.kind else {
                return None;
            };
            let end = element.end_tag?;
            (end.span.start as usize == closing && end.span.end as usize == closing + close.len())
                .then_some((element, node.parent?))
        }) else {
            continue;
        };
        let same_parent = normal_html_context(&root, parent, false)
            && root.nodes.iter().any(|node| {
                let NodeKind::Element(element) = &node.kind else {
                    return false;
                };
                element.start_tag.start as usize == opening
                    && element.start_tag.end as usize == opening + open.len()
                    && node.parent == Some(parent)
                    && original.key == element.key
                    && element.namespace == Namespace::Html
                    && element.content == Content::Normal
                    && element.end_tag.is_some()
            });
        if same_parent {
            edits.extend([close, open]);
        }
    }
    Some(edits)
}

fn project_tags<'a>(source: &'a str, tags: Vec<&'a str>) -> Option<Projection> {
    if tags.is_empty() {
        return None;
    }
    let mut spans = tags
        .into_iter()
        .map(|tag| span_in(source, tag))
        .collect::<Option<Vec<_>>>()?;
    spans.sort_by_key(|span| span.start);
    let tags = spans
        .iter()
        .map(|span| source[span.clone()].to_owned())
        .collect();
    let edits = spans
        .into_iter()
        .enumerate()
        .map(|(index, span)| (span, marker(index)));
    Projection::new(source, edits, PairedTags { tags })
}

fn marker(index: usize) -> String {
    format!("{{{{-- {MARKER}-{index} --}}}}")
}

fn balanced_pair(open: &str, body: &str, close: &str) -> bool {
    let source = format!("{open}{body}{close}");
    let allocator = Allocator::default();
    let Ok(root) = Parser::new(&allocator, &source, Dialect::Html).parse() else {
        return false;
    };
    let Some(child) = root[NodeId::DOCUMENT].first_child else {
        return false;
    };
    let node = &root[child];
    let NodeKind::Element(element) = &node.kind else {
        return false;
    };
    node.next.is_none()
        && normal_html_context(&root, child, false)
        && element.start_tag.slice(&source) == open
        && element.end_tag.is_some_and(|tag| {
            tag.span.end as usize == source.len() && tag.span.slice(&source) == close
        })
        && !element.self_closing
        && !element.void
        && root.nodes.iter().all(|node| match &node.kind {
            NodeKind::Element(element) => element.void || element.end_tag.is_some(),
            NodeKind::EndTag(_) => false,
            _ => true,
        })
}
