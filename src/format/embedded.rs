use std::collections::HashSet;
use std::fmt::Write as _;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrayExpression, ArrayExpressionElement, BlockStatement, Statement as JsStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_css_parser::ast::Statement;
use oxc_formatter_css::{CssFormatOptions, CssRoot, CssVariant};
use oxc_htmlish_parser::ast::{Element, NodeId};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use super::{Boundary, BoundaryText, MARKER, STYLE_RULE_MARKER, record_parent};

pub(super) fn comment(marker: &str) -> String {
    format!("/*{}*/", &marker[4..marker.len() - 3])
}

#[derive(Clone, Copy, Default)]
pub(super) enum Layout {
    #[default]
    Markup,
    Phrasing,
    Svg,
    Script,
    ScriptArray,
    Style,
}

impl Layout {
    pub fn wrapper(self) -> (&'static str, &'static str) {
        match self {
            Self::Markup => ("<div>", "</div>"),
            Self::Phrasing => ("<span>", "</span>"),
            Self::Svg => ("<g>", "</g>"),
            Self::Script => ("{", "}"),
            Self::ScriptArray => ("[", "],"),
            Self::Style => ("@media all {", "}"),
        }
    }

    pub fn closes(self, text: &str) -> bool {
        text == self.wrapper().1 || (matches!(self, Self::ScriptArray) && text == "]")
    }
}

#[derive(Clone, Copy)]
pub(super) enum Language {
    Script(SourceType),
    Style(CssVariant),
}

pub(super) fn project(
    text: &str,
    language: Language,
    boundaries: &mut [Boundary<'_, '_>],
    parents: &mut Vec<NodeId>,
    parent: NodeId,
    replacements: &mut Vec<(String, String)>,
) -> Option<String> {
    let layouts: &[Layout] = match language {
        Language::Script(_) => &[Layout::Script, Layout::ScriptArray],
        Language::Style(_) => &[Layout::Style],
    };
    let first = parents.len();
    let replacement_start = replacements.len();
    for &layout in layouts {
        if let Some(projected) = project_as(
            text,
            language,
            layout,
            boundaries,
            parents,
            parent,
            replacements,
        ) {
            return Some(projected);
        }
        for boundary in &mut boundaries[first..parents.len()] {
            boundary.layout = Layout::Markup;
        }
        parents.truncate(first);
        replacements.truncate(replacement_start);
    }
    None
}

fn project_as(
    text: &str,
    language: Language,
    layout: Layout,
    boundaries: &mut [Boundary<'_, '_>],
    parents: &mut Vec<NodeId>,
    parent: NodeId,
    replacements: &mut Vec<(String, String)>,
) -> Option<String> {
    let (open, close) = layout.wrapper();
    let text = match layout {
        Layout::Style => restore_at_rules(text)?,
        _ => text.to_owned(),
    };
    let mut projected = String::with_capacity(text.len());
    let mut opening_offsets = Vec::new();
    let mut wrapper_spans = Vec::new();
    let mut comment_count = 0;
    for line in text.split('\n') {
        if !line.contains(MARKER) {
            writeln!(projected, "{line}").unwrap();
            continue;
        }
        let boundary = boundaries.get_mut(parents.len())?;
        if line.trim() != boundary.marker
            || matches!(boundary.text, BoundaryText::BareCustomDirective(_))
            || !record_parent(boundary, parents, parent)
        {
            return None;
        }
        let markup = boundary.project();
        boundary.layout = layout;
        let embedded = boundary.project();
        for fragment in embedded.split('\n') {
            if fragment == open {
                opening_offsets.push(projected.len());
            } else if fragment == close {
                wrapper_spans.push((
                    opening_offsets.pop()?,
                    projected.len() + close.trim_end_matches(',').len(),
                ));
            } else if fragment.starts_with("/*") {
                comment_count += 1;
            }
            writeln!(projected, "{fragment}").unwrap();
        }
        replacements.push((markup, embedded));
    }
    if !opening_offsets.is_empty() {
        return None;
    }

    let valid = match language {
        Language::Script(source_type) => validate_script(
            &projected,
            source_type,
            &wrapper_spans,
            comment_count,
            matches!(layout, Layout::ScriptArray),
        ),
        Language::Style(variant) => {
            validate_style(&projected, variant, &wrapper_spans, comment_count)
        }
    };
    valid.then_some(projected)
}

fn validate_script(
    projected: &str,
    source_type: SourceType,
    wrapper_spans: &[(usize, usize)],
    comment_count: usize,
    arrays: bool,
) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, projected, source_type).parse();
    if !parsed.diagnostics.is_empty()
        || parsed
            .program
            .comments
            .iter()
            .filter(|comment| comment.span.source_text(projected).contains(MARKER))
            .count()
            != comment_count
    {
        return false;
    }
    if !arrays {
        // Removing Blade's temporary blocks must not join expressions or
        // change ASI. Compare statement spans while retaining source offsets.
        let mut unwrapped = projected.as_bytes().to_vec();
        for &(start, end) in wrapper_spans {
            unwrapped[start] = b' ';
            unwrapped[end - 1] = b' ';
        }
        let unwrapped = String::from_utf8(unwrapped).unwrap();
        let plain = Parser::new(&allocator, &unwrapped, source_type).parse();
        if !plain.diagnostics.is_empty() {
            return false;
        }
        let mut wrapped_statements = Statements::default();
        wrapped_statements.visit_program(&parsed.program);
        for span in wrapper_spans {
            wrapped_statements.spans.remove(span);
        }
        let mut plain_statements = Statements::default();
        plain_statements.visit_program(&plain.program);
        if wrapped_statements.spans != plain_statements.spans {
            return false;
        }
    }
    let mut blocks = Blocks {
        spans: HashSet::new(),
        arrays,
    };
    blocks.visit_program(&parsed.program);
    wrapper_spans.iter().all(|span| blocks.spans.contains(span))
}

fn validate_style(
    source: &str,
    variant: CssVariant,
    wrapper_spans: &[(usize, usize)],
    comment_count: usize,
) -> bool {
    let allocator = Allocator::default();
    let options = CssFormatOptions {
        variant,
        ..CssFormatOptions::default()
    };
    let Ok(parsed) =
        oxc_formatter_css::parse_for_format(&allocator, source, options, CssRoot::Fragment)
    else {
        return false;
    };
    if parsed
        .comments
        .iter()
        .filter(|comment| comment.span.source_text(source).contains(MARKER))
        .count()
        != comment_count
    {
        return false;
    }
    let mut rules = HashSet::new();
    let mut pending = vec![parsed.stylesheet.statements.as_slice()];
    while let Some(statements) = pending.pop() {
        for statement in statements {
            match statement {
                Statement::AtRule(rule) => {
                    if let Some(block) = &rule.block {
                        rules.insert((rule.span.start as usize, rule.span.end as usize));
                        pending.push(&block.statements);
                    }
                }
                Statement::QualifiedRule(rule) => pending.push(&rule.block.statements),
                _ => {}
            }
        }
    }
    wrapper_spans.iter().all(|span| rules.contains(span))
}

pub(super) fn restore_at_rules(mut source: &str) -> Option<String> {
    let mut css = String::with_capacity(source.len());
    while let Some((before, rest)) = source.split_once(STYLE_RULE_MARKER) {
        let (name, remaining) = rest.split_once("-->")?;
        css.push_str(before);
        css.push('@');
        css.push_str(name);
        source = remaining;
    }
    css.push_str(source);
    Some(css)
}

pub(super) fn style_variant(element: &Element<'_>, source: &str) -> Option<CssVariant> {
    let lang = element.attributes.iter().find_map(|attribute| {
        attribute
            .name
            .slice(source)
            .eq_ignore_ascii_case("lang")
            .then_some(attribute.value?)
            .map(|value| value.span.slice(source))
    });
    match lang {
        None | Some("css" | "postcss") => Some(CssVariant::Css),
        Some("scss") => Some(CssVariant::Scss),
        Some("less") => Some(CssVariant::Less),
        _ => None,
    }
}

struct Blocks {
    spans: HashSet<(usize, usize)>,
    arrays: bool,
}

impl<'a> Visit<'a> for Blocks {
    fn visit_block_statement(&mut self, block: &BlockStatement<'a>) {
        if !self.arrays {
            self.spans
                .insert((block.span.start as usize, block.span.end as usize));
        }
        walk::walk_block_statement(self, block);
    }

    fn visit_array_expression(&mut self, array: &ArrayExpression<'a>) {
        if self.arrays {
            // A wrapper must occupy one array item, with its own bracket pair.
            for item in &array.elements {
                if let ArrayExpressionElement::ArrayExpression(item) = item {
                    self.spans
                        .insert((item.span.start as usize, item.span.end as usize));
                }
            }
        }
        walk::walk_array_expression(self, array);
    }
}

#[derive(Default)]
struct Statements {
    spans: HashSet<(usize, usize)>,
}

impl<'a> Visit<'a> for Statements {
    fn visit_statement(&mut self, statement: &JsStatement<'a>) {
        let span = statement.span();
        self.spans.insert((span.start as usize, span.end as usize));
        walk::walk_statement(self, statement);
    }
}
