use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    DiagnosticKind, Dialect, Parser,
    ast::{Content, Namespace, NodeKind},
};

use crate::ast::template::{ParsedTemplate, mask_blade};

const MARKER: &str = "bladefmt-original-end-tag-";

enum Edit {
    Surplus(String),
    Missing(String),
}

pub(super) struct Projection {
    pub source: String,
    edits: Vec<Edit>,
}

impl Projection {
    pub fn project(source: &str) -> Option<Self> {
        if source.contains(MARKER) || !source.contains("</") {
            return None;
        }
        let mut masked = mask_blade(source)?.into_owned();
        let mut projected = Self {
            source: source.to_owned(),
            edits: Vec::new(),
        };
        let mut original_end = 0;
        let mut projected_end = 0;
        let mut block_ranges = None;
        // The parser reports the first error. Every repair advances through
        // the original source and the limit bounds repeated parsing.
        for _ in 0..32 {
            let allocator = Allocator::default();
            let diagnostic = match Parser::new(&allocator, &masked, Dialect::Xhtml).parse() {
                Ok(_) => return (!projected.edits.is_empty()).then_some(projected),
                Err(diagnostic) if diagnostic.kind == DiagnosticKind::UnexpectedEndTag => {
                    diagnostic
                }
                Err(_) => return None,
            };
            let start = diagnostic.span.start as usize;
            let end = diagnostic.span.end as usize;
            let original_start = original_end + start.checked_sub(projected_end)?;
            let blocks = match &block_ranges {
                Some(blocks) => blocks,
                None => block_ranges.insert(control_ranges(source)?),
            };
            if blocks.iter().any(|range| range.contains(&original_start)) {
                return None;
            }
            let tag = masked.get(start..end)?;
            let name = tag.strip_prefix("</")?.strip_suffix('>')?.trim_end();
            if !ordinary_name(name) {
                return None;
            }
            let prefix = Parser::new(&allocator, &masked[..start], Dialect::Xhtml)
                .parse()
                .ok()?;
            let open: Vec<_> = prefix
                .nodes
                .iter()
                .filter_map(|node| {
                    let NodeKind::Element(element) = &node.kind else {
                        return None;
                    };
                    (node.span.end as usize == start
                        && element.end_tag.is_none()
                        && !element.self_closing
                        && !element.void)
                        .then_some(element)
                })
                .collect();
            let mut replacement = String::new();
            let range = if let Some(index) = open
                .iter()
                .rposition(|element| element.key.eq_ignore_ascii_case(name))
            {
                let line = masked[..start].rsplit(['\r', '\n']).next()?;
                if !line.trim().is_empty() {
                    replacement.push('\n');
                }
                for element in open[index + 1..].iter().rev() {
                    if element.namespace != Namespace::Html
                        || element.content != Content::Normal
                        || !ordinary_name(element.key)
                    {
                        return None;
                    }
                    let close = format!("</{}>", element.key);
                    replacement.push_str(&marker(projected.edits.len()));
                    replacement.push_str(&close);
                    projected.edits.push(Edit::Missing(close));
                }
                if open.len() == index + 1 {
                    return None;
                }
                start..start
            } else {
                replacement = marker(projected.edits.len());
                projected
                    .edits
                    .push(Edit::Surplus(projected.source[start..end].to_owned()));
                start..end
            };
            original_end = original_start + range.len();
            projected_end = start + replacement.len();
            masked.replace_range(range.clone(), &replacement);
            projected.source.replace_range(range, &replacement);
        }
        None
    }

    pub fn restore(&self, mut source: &str) -> Option<String> {
        let mut restored = String::with_capacity(source.len());
        for (index, edit) in self.edits.iter().enumerate() {
            let (before, after) = source.split_once(&marker(index))?;
            if before.contains(MARKER) {
                return None;
            }
            match edit {
                Edit::Surplus(tag) => {
                    restored.push_str(before);
                    restored.push_str(tag);
                    source = after;
                }
                Edit::Missing(tag) => {
                    source = after.trim_start().strip_prefix(tag)?;
                    let indent = before.rsplit(['\r', '\n']).next()?;
                    if indent.trim().is_empty()
                        && let Some(next) = source
                            .strip_prefix("\r\n")
                            .or_else(|| source.strip_prefix(['\r', '\n']))
                    {
                        restored.push_str(&before[..before.len() - indent.len()]);
                        source = next;
                    } else {
                        restored.push_str(before);
                    }
                }
            }
        }
        if source.contains(MARKER) {
            return None;
        }
        restored.push_str(source);
        Some(restored)
    }
}

fn ordinary_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn marker(index: usize) -> String {
    format!("<!--{MARKER}{index}-->")
}

fn control_ranges(source: &str) -> Option<Vec<Range<usize>>> {
    let parsed = ParsedTemplate::parse(source, false).ok()?;
    let offset = |text: &str| text.as_ptr() as usize - source.as_ptr() as usize;
    Some(
        parsed
            .tree
            .top_level_bounds()
            .map(|(open, close)| offset(open.source)..offset(close.source))
            .collect(),
    )
}
