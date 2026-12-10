use std::fmt::Write as _;

use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{Content, Namespace, NodeId, NodeKind},
};

use super::{has_blade_syntax, normal_html_context};
use crate::{
    ast::{
        grammar::split_directive,
        template::{BodyPart, ChunkKind, ParsedTemplate, mask_blade},
    },
    php::condition_end,
};

const MARKER: &str = "bladefmt-paired-tag";

pub(super) struct Projection<'a> {
    pub source: String,
    tags: Vec<&'a str>,
}

impl Projection<'_> {
    pub fn restore(&self, mut source: &str) -> Option<String> {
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

pub(super) fn project(source: &str) -> Option<Projection<'_>> {
    if source.contains(MARKER) || !contains_ascii_ignore_case(source, "@endif") {
        return None;
    }
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut projection = Projection {
        source: String::new(),
        tags: Vec::new(),
    };
    let mut copied = 0;
    for opening in 0..lines.len().saturating_sub(5) {
        if opening < copied {
            continue;
        }
        let Some(condition) = if_condition(lines[opening]) else {
            continue;
        };
        let tag = lines[opening + 1].trim();
        if !tag.starts_with('<') || has_blade_syntax(tag) || !is_endif(lines[opening + 2]) {
            continue;
        }
        // Only consider the next Blade line. A control directive in the
        // intervening fragment could change the tag boundaries.
        let Some(closing) = (opening + 3..lines.len()).find(|&i| has_blade_syntax(lines[i])) else {
            break;
        };
        if closing + 2 >= lines.len()
            || if_condition(lines[closing]) != Some(condition)
            || !is_endif(lines[closing + 2])
        {
            continue;
        }
        let end_tag = lines[closing + 1].trim();
        if !end_tag.starts_with("</") || !balanced_pair(tag, &lines[opening + 3..closing], end_tag)
        {
            continue;
        }

        append_lines(&mut projection.source, &lines[copied..opening + 1]);
        writeln!(projection.source, "{}", marker(projection.tags.len())).unwrap();
        projection.tags.push(tag);
        append_lines(&mut projection.source, &lines[opening + 2..closing + 1]);
        writeln!(projection.source, "{}", marker(projection.tags.len())).unwrap();
        projection.tags.push(end_tag);
        copied = closing + 2;
    }
    if projection.tags.is_empty() {
        return None;
    }
    append_lines(&mut projection.source, &lines[copied..]);
    Some(projection)
}

pub(super) fn restart(source: &str) -> Option<Projection<'_>> {
    if source.contains(MARKER)
        || (!contains_ascii_ignore_case(source, "@for")
            && !contains_ascii_ignore_case(source, "@while"))
    {
        return None;
    }
    let parsed = ParsedTemplate::parse(source, false).ok()?;
    let mut pairs = Vec::new();
    for body in parsed.tree.loop_if_contents() {
        let mut parts = body.filter_map(|part| match part {
            BodyPart::Chunk {
                source,
                kind: ChunkKind::Opaque,
                ..
            } if source.trim().is_empty() => None,
            _ => Some(part),
        });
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
    let position = |tag: &str| tag.as_ptr() as usize - source.as_ptr() as usize;
    let mut edits = Vec::new();
    for (close, open) in pairs {
        let closing = position(close);
        let opening = position(open);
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
            edits.extend([(closing, close), (opening, open)]);
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_unstable_by_key(|(offset, _)| *offset);
    let mut projection = Projection {
        source: String::with_capacity(source.len()),
        tags: Vec::with_capacity(edits.len()),
    };
    let mut copied = 0;
    for (start, tag) in edits {
        projection.source.push_str(&source[copied..start]);
        projection.source.push_str(&marker(projection.tags.len()));
        projection.tags.push(tag);
        copied = start + tag.len();
    }
    projection.source.push_str(&source[copied..]);
    Some(projection)
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    let Some(&first) = needle.first() else {
        return true;
    };
    let lower = first.to_ascii_lowercase();
    let upper = first.to_ascii_uppercase();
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

fn append_lines(output: &mut String, lines: &[&str]) {
    for line in lines {
        output.push_str(line);
    }
}

fn marker(index: usize) -> String {
    format!("{{{{-- {MARKER}-{index} --}}}}")
}

fn is_endif(line: &str) -> bool {
    line.trim().eq_ignore_ascii_case("@endif")
}

fn if_condition(line: &str) -> Option<&str> {
    let (name, arguments) = split_directive(line.trim())?;
    let end = condition_end(arguments)?;
    if !name.eq_ignore_ascii_case("if") || end != arguments.len() {
        return None;
    }
    Some(arguments[1..end - 1].trim())
}

fn balanced_pair(open: &str, body: &[&str], close: &str) -> bool {
    let mut source = String::from(open);
    append_lines(&mut source, body);
    source.push_str(close);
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
