//! Blade inside JavaScript. Script bodies and Alpine attribute code share these
//! rules for where Blade may sit and how Blade blocks travel through Oxc.
use std::collections::HashSet;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrayExpression, ArrayExpressionElement, BlockStatement, Expression, ObjectProperty, Program,
    Statement, StringLiteral, TemplateElement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use super::embedded::Layout;
use super::inline::{MARKER, Site};

/// Where a Blade block directive line sits among the temporary JavaScript blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockRole {
    Open,
    Alternate,
    Close,
}

/// How a validated Blade fragment appears in Alpine code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodeFragment {
    Value,
    Block(BlockRole),
}

/// Code whose Blade block lines each own a temporary JavaScript block.
pub(crate) struct Wrapped {
    pub code: String,
    pub spans: Vec<(usize, usize)>,
    pub blocks: Vec<String>,
}

pub(crate) fn comment(marker: &str) -> String {
    format!("/*{marker}*/")
}

/// Give each Blade block its own JS block, as script bodies do, so its body indents.
pub(crate) fn wrap_blocks(code: &str, role: impl Fn(&str) -> Option<BlockRole>) -> Option<Wrapped> {
    let (open, close) = Layout::Script.wrapper();
    let mut wrapped = String::with_capacity(code.len());
    let mut opened = Vec::new();
    let mut spans = Vec::new();
    let mut blocks = Vec::new();
    for line in code.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let marker = content.trim();
        let Some(role) = role(marker) else {
            wrapped.push_str(line);
            continue;
        };
        let ending = &line[content.len()..];
        let ending = if ending.is_empty() { "\n" } else { ending };
        if role == BlockRole::Close {
            wrapped.push_str(&comment(marker));
            wrapped.push('\n');
        }
        if role != BlockRole::Open {
            spans.push((opened.pop()?, wrapped.len() + close.len()));
            wrapped.push_str(close);
            wrapped.push_str(if role == BlockRole::Close {
                ending
            } else {
                "\n"
            });
        }
        if role != BlockRole::Close {
            opened.push(wrapped.len());
            wrapped.push_str(open);
            wrapped.push('\n');
            wrapped.push_str(&comment(marker));
            wrapped.push_str(ending);
        }
        blocks.push(marker.to_owned());
    }
    opened.is_empty().then_some(Wrapped {
        code: wrapped,
        spans,
        blocks,
    })
}

/// Remove the temporary blocks after printing and put each directive at its block's indent.
pub(crate) fn unwrap_blocks(
    printed: &str,
    role: impl Fn(&str) -> Option<BlockRole>,
) -> Option<String> {
    if !printed.contains(&format!("/*{MARKER}")) {
        return Some(printed.to_owned());
    }
    let (open, close) = Layout::Script.wrapper();
    let lines: Vec<&str> = printed.split_inclusive('\n').collect();
    let marker_of = |line: &str| {
        let marker = line.trim().strip_prefix("/*")?.strip_suffix("*/")?;
        Some((marker.to_owned(), role(marker)?))
    };
    let mut removed = vec![false; lines.len()];
    let mut directives = vec![None; lines.len()];
    for (index, line) in lines.iter().enumerate() {
        let Some((marker, role)) = marker_of(line) else {
            continue;
        };
        let wrapper = match role {
            BlockRole::Open | BlockRole::Alternate => index.checked_sub(1)?,
            BlockRole::Close => index + 1,
        };
        let expected = if role == BlockRole::Close {
            close
        } else {
            open
        };
        let wrapper_line = lines.get(wrapper)?;
        if wrapper_line.trim() != expected || removed[wrapper] {
            return None;
        }
        removed[wrapper] = true;
        let wrapper_indent = indent(wrapper_line);
        if role == BlockRole::Alternate {
            let previous = index.checked_sub(2)?;
            if lines[previous].trim() != close || indent(lines[previous]) != wrapper_indent {
                return None;
            }
            removed[previous] = true;
        }
        if indent(line).len() <= wrapper_indent.len() {
            return None;
        }
        let ending = &line[line.trim_end_matches(['\r', '\n']).len()..];
        directives[index] = Some(format!("{wrapper_indent}{marker}{ending}"));
    }
    Some(
        lines
            .iter()
            .zip(removed)
            .zip(directives)
            .filter(|((_, removed), _)| !removed)
            .map(|((line, _), directive)| directive.unwrap_or_else(|| (*line).to_owned()))
            .collect(),
    )
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Temporary blocks must be real blocks, and removing them must not join
/// expressions or change ASI. Statement spans are compared at source offsets.
pub(super) fn wrappers_are_blocks(
    projected: &str,
    source_type: SourceType,
    wrapper_spans: &[(usize, usize)],
    (comment_marker, comment_count): (&str, usize),
    arrays: bool,
) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, projected, source_type).parse();
    if !parsed.diagnostics.is_empty()
        || parsed
            .program
            .comments
            .iter()
            .filter(|comment| comment.span.source_text(projected).contains(comment_marker))
            .count()
            != comment_count
    {
        return false;
    }
    if !arrays {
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

/// Blade markers in parsed JavaScript, with the syntax that holds each one.
pub(super) fn markers<'a>(program: &Program<'a>, source: &'a str) -> Vec<(&'a str, Site)> {
    let mut visitor = Markers::default();
    visitor.visit_program(program);
    visitor
        .markers
        .extend(program.comments.iter().filter_map(|comment| {
            let text = comment.span.source_text(source);
            text.contains(MARKER).then_some((text, Site::ScriptComment))
        }));
    visitor.markers
}

pub(super) fn json_expression_markers<'a>(expression: &Expression<'a>) -> Vec<(&'a str, bool)> {
    let mut visitor = JsonMarkers::default();
    visitor.visit_expression(expression);
    visitor.markers
}

/// Parse Alpine code the way the Alpine printer reads it: as one expression,
/// or as statements for handlers and init code.
pub(crate) fn parse_alpine<'a>(
    allocator: &'a Allocator,
    code: &str,
    statements: bool,
) -> Option<(&'a str, Program<'a>, usize)> {
    const OPEN: &str = "(\n";
    let expression = allocator.alloc_str(&format!("{OPEN}{code}\n)"));
    let parsed = Parser::new(allocator, expression, SourceType::mjs()).parse();
    let single_expression = parsed.diagnostics.is_empty()
        && matches!(
            parsed.program.body.as_slice(),
            [Statement::ExpressionStatement(statement)]
                if matches!(&statement.expression, Expression::ParenthesizedExpression(inner)
                    if inner.span.start == 0 && inner.span.end as usize == expression.len())
        );
    if single_expression {
        return Some((expression, parsed.program, OPEN.len()));
    }
    if !statements {
        return None;
    }
    let source = allocator.alloc_str(code);
    let parsed = Parser::new(allocator, source, SourceType::mjs()).parse();
    parsed
        .diagnostics
        .is_empty()
        .then_some((source, parsed.program, 0))
}

/// String literals that hold Blade. Their delimiters must survive printing,
/// since echo output is escaped for the delimiter written in the source.
pub(crate) fn marker_strings(program: &Program<'_>) -> Vec<(usize, usize)> {
    let mut strings = LiteralStrings::default();
    strings.visit_program(program);
    strings.spans
}

#[derive(Default)]
struct Markers<'a> {
    markers: Vec<(&'a str, Site)>,
}

impl<'a> Visit<'a> for Markers<'a> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if let Expression::Identifier(identifier) = expression
            && identifier.name.starts_with(MARKER)
        {
            self.markers
                .push((identifier.name.as_str(), Site::ScriptExpression));
        }
        walk::walk_expression(self, expression);
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if !property.shorthand {
            walk::walk_object_property(self, property);
        }
    }

    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        if let Some(value) = literal.value.as_str()
            && value.contains(MARKER)
        {
            self.markers.push((value, Site::ScriptString));
        }
    }

    fn visit_template_element(&mut self, element: &TemplateElement<'a>) {
        let raw = element.value.raw.as_str();
        if raw.contains(MARKER) {
            self.markers.push((raw, Site::ScriptTemplate));
        }
    }
}

#[derive(Default)]
struct JsonMarkers<'a> {
    in_object_key: bool,
    markers: Vec<(&'a str, bool)>,
}

impl<'a> Visit<'a> for JsonMarkers<'a> {
    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        let prev = self.in_object_key;
        self.in_object_key = true;
        self.visit_property_key(&property.key);
        self.in_object_key = prev;
        self.visit_expression(&property.value);
    }

    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        if let Some(value) = literal.value.as_str()
            && value.contains(MARKER)
        {
            self.markers.push((value, self.in_object_key));
        }
    }
}

#[derive(Default)]
struct LiteralStrings {
    spans: Vec<(usize, usize)>,
}

impl<'a> Visit<'a> for LiteralStrings {
    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        if literal
            .value
            .as_str()
            .is_some_and(|value| value.contains(MARKER))
        {
            self.spans
                .push((literal.span.start as usize, literal.span.end as usize));
        }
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
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        let span = statement.span();
        self.spans.insert((span.start as usize, span.end as usize));
        walk::walk_statement(self, statement);
    }
}
