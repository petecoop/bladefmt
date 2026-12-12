use super::fallback::{Projection, Restore};
use oxc_allocator::Allocator;
use oxc_htmlish_parser::{
    Dialect, Parser,
    ast::{Namespace, NodeKind},
};

use super::has_blade_syntax;
use crate::ast::{
    Echo,
    markup::{is_raw_container, tag_name},
    template::{ParsedTemplate, mask_blade},
};

const MARKER: &str = "bladefmt-raw-markup-";

pub(super) struct RawMarkup {
    bodies: Vec<Body>,
}

struct Body {
    name: String,
    content: String,
    marker: String,
}

impl RawMarkup {
    pub fn project(source: &str) -> Option<Projection> {
        if source.contains(MARKER) || !has_raw_container_tag(source) {
            return None;
        }
        let allocator = Allocator::default();
        let masked = mask_blade(source);
        let parsed = Parser::new(
            &allocator,
            masked.as_deref().unwrap_or(source),
            Dialect::Html,
        )
        .parse()
        .or_else(|_| Parser::new(&allocator, source, Dialect::Html).parse())
        .ok()?;
        let mut bodies = Vec::new();
        let mut edits = Vec::new();
        let mut copied = 0;
        for node in &parsed.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            if element.namespace != Namespace::Html || !is_raw_container(element.key) {
                continue;
            }
            let start = element.start_tag.end as usize;
            if start < copied {
                continue;
            }
            let Some(tag) = element.end_tag else { continue };
            let end = tag.span.start as usize;
            let body = source.get(start..end)?;
            let is_code = matches!(element.key, "script" | "style");
            if !has_blade_syntax(body)
                || !(echoes_only(body) || (!is_code && self_contained_blade(body)))
            {
                continue;
            }
            let index = bodies.len();
            let marker = if is_code {
                format!("/*{MARKER}{index};*/")
            } else {
                format!("{MARKER}{index};")
            };
            edits.push((start..end, marker.clone()));
            bodies.push(Body {
                name: element.name.slice(source).to_owned(),
                content: body.to_owned(),
                marker,
            });
            copied = end;
        }
        Projection::new(source, edits, Self { bodies })
    }
}

impl Restore for RawMarkup {
    fn restore(&self, mut source: &str) -> Option<String> {
        let mut original = String::with_capacity(source.len());
        for body in &self.bodies {
            let (before, remainder) = source.split_once(&body.marker)?;
            // The HTML printer can add a line break after a wrapped start
            // tag. The region supplies its own original whitespace.
            let before = before.trim_end_matches([' ', '\t', '\r', '\n']);
            let remainder = remainder.trim_start_matches([' ', '\t', '\r', '\n']);
            if before.contains(MARKER)
                || !before.ends_with('>')
                || !remainder
                    .strip_prefix("</")?
                    .get(..body.name.len())?
                    .eq_ignore_ascii_case(&body.name)
            {
                return None;
            }
            original.push_str(before);
            original.push_str(&body.content);
            source = remainder;
        }
        if source.contains(MARKER) {
            return None;
        }
        original.push_str(source);
        Some(original)
    }
}

fn has_raw_container_tag(source: &str) -> bool {
    source
        .split('<')
        .skip(1)
        .any(|tail| is_raw_container(tag_name(tail)))
}

// Every block that opens in the body also closes there, so hiding it cannot
// pair a directive inside the raw text with one outside it.
fn self_contained_blade(body: &str) -> bool {
    ParsedTemplate::parse(body).is_ok()
}

fn echoes_only(mut body: &str) -> bool {
    while let Some(start) = ["@{{", "@{!!", "{{", "{!!"]
        .into_iter()
        .filter_map(|open| body.find(open))
        .min()
    {
        let (before, expression) = body.split_at(start);
        if has_blade_syntax(before) {
            return false;
        }
        let Some((_, length)) = Echo::parse(expression) else {
            return false;
        };
        body = &expression[length..];
    }
    // A branch hidden inside the raw text can consume a boundary outside it.
    !has_blade_syntax(body)
}
