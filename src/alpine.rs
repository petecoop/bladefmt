//! Alpine values are JS fragments. Insert their IR before the HTML document is
//! printed so width, indentation and group IDs belong to the shared session.
use oxc_allocator::{Allocator, ArenaVec};
use oxc_ast::ast::{Argument, Expression, ObjectPropertyKind};
use oxc_formatter::{
    ExpressionLayout, ExpressionRoot, JsEmbeddedIn, JsFormatOptions, JsRoot, ProgramLayout,
    ProgramSemicolons,
};
use oxc_formatter_core::{FormatElement, FormatSession, Group, Tag, map_text_in_ir};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::{NodeKind, Quote};
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::ast::{Alpine, AlpineBladeValue, AlpineFor, AttributeKind, ElementKind};
use crate::format::{INLINE_MARKER, fragment_index};

const MARKER: &str = "bladefmt-alpine-value-";

pub(crate) struct Projection<'a> {
    pub source: String,
    values: Vec<(String, &'a str, ArenaVec<'a, FormatElement<'a>>)>,
}

impl<'a> Projection<'a> {
    pub fn new(
        session: &FormatSession<'a>,
        source: &str,
        html: &HtmlishFormatOptions,
        js: &JsFormatOptions,
        component_prefixes: &[String],
        blade_values: &[(usize, AlpineBladeValue)],
    ) -> Option<Self> {
        if source.contains(MARKER) {
            return None;
        }
        let allocator = session.allocator();
        let has_bom = source.starts_with('\u{feff}');
        let parsed = parse_for_format(allocator, source, html).ok()?;
        let source = parsed.source;
        let mut values = Vec::new();
        let mut replacements = Vec::new();
        for node in &parsed.root.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            let tag = element.name.slice(source);
            let owner = ElementKind::classify(tag, component_prefixes);
            for attribute in &element.attributes {
                let name = attribute.name.slice(source);
                let AttributeKind::Alpine(kind) = owner.attribute(name) else {
                    continue;
                };
                let Some(value) = attribute.value else {
                    continue;
                };
                let raw = value.span.slice(source);
                // Match Oxc's HTML attribute unescaping; other references stay
                // opaque, since they may change how JS tokens are read.
                let code = raw.replace("&quot;", "\"").replace("&apos;", "'");
                // Character references other than the handled quote entities
                // remain opaque, as in Oxc's HTML embedder.
                if value.quote == Quote::None
                    || code.trim().is_empty()
                    || crate::format::has_blade_syntax(&code)
                    || holds_character_reference(&code)
                    || code.contains("blade-oxc-boundary")
                {
                    continue;
                }
                if code.contains(INLINE_MARKER)
                    && (name != "x-data"
                        || value.quote != Quote::Double
                        || !safe_blade_data_values(&code, blade_values))
                {
                    continue;
                }
                let Some(ir) = format_value(session, &code, js, kind) else {
                    continue;
                };
                // HTML attributes use double delimiters; JS strings use single
                // quotes, with any remaining double quotes escaped like Oxc Vue.
                let ir = map_text_in_ir(ir, allocator, &mut |text, out| {
                    if !text.contains('"') {
                        return false;
                    }
                    out.push(FormatElement::text(
                        allocator.alloc_str(&text.replace('"', "&quot;")),
                        html.indent_width,
                    ));
                    true
                });
                let marker = format!("{MARKER}{}", values.len());
                replacements.push((
                    value.span.start as usize,
                    value.span.end as usize,
                    marker.clone(),
                ));
                values.push((marker, raw, ir));
            }
        }
        if values.is_empty() {
            return None;
        }
        // Spans index Oxc's normalized source. Restore its envelope below.
        let mut projected = source.to_owned();
        for (start, end, marker) in replacements.into_iter().rev() {
            projected.replace_range(start..end, &marker);
        }
        // parse_for_format blanks front matter and strips the BOM. Keep those
        // outside the span edits rather than losing them in the projection.
        if let Some(front_matter) = parsed.front_matter {
            projected.replace_range(..front_matter.raw.len(), front_matter.raw);
        }
        if has_bom {
            projected.insert(0, '\u{feff}');
        }
        Some(Self {
            source: projected,
            values,
        })
    }

    pub fn insert(
        &self,
        ir: ArenaVec<'a, FormatElement<'a>>,
        allocator: &'a Allocator,
        html: &HtmlishFormatOptions,
    ) -> ArenaVec<'a, FormatElement<'a>> {
        map_text_in_ir(ir, allocator, &mut |text, out| {
            if let Some((_, _, child)) = self.values.iter().find(|(marker, _, _)| marker == text) {
                out.push(FormatElement::Tag(Tag::StartGroup(Group::new())));
                out.extend(child.iter().cloned());
                out.push(FormatElement::Tag(Tag::EndGroup));
                return true;
            }
            // An ignored attribute or element is emitted as one text run.
            // Restore its raw value without formatting it.
            if !text.contains(MARKER) {
                return false;
            }
            let mut restored = text.to_owned();
            for (marker, code, _) in self.values.iter().rev() {
                restored = restored.replace(marker, code);
            }
            out.push(FormatElement::text(
                allocator.alloc_str(&restored),
                html.indent_width,
            ));
            true
        })
    }
}

/// Every Blade fragment must occupy a complete object-property value, either
/// in a data object or the sole object argument to a factory such as chart().
/// Oxc formats the surroundings while Blade restoration owns the PHP arguments
/// and the final HTML delimiter.
fn safe_blade_data_values(source: &str, blade_values: &[(usize, AlpineBladeValue)]) -> bool {
    if blade_values.is_empty() {
        return false;
    }
    let allocator = Allocator::default();
    let Ok(expression) = Parser::new(&allocator, source, SourceType::mjs()).parse_expression()
    else {
        return false;
    };
    let object = match &expression {
        Expression::ObjectExpression(object) => object,
        Expression::CallExpression(call) if !call.optional && call.arguments.len() == 1 => {
            let Argument::ObjectExpression(object) = &call.arguments[0] else {
                return false;
            };
            object
        }
        _ => return false,
    };
    let kind_of = |expression: &Expression<'_>| {
        let Expression::Identifier(id) = expression else {
            return None;
        };
        let (index, padding) = fragment_index(id.name.as_str().strip_prefix(INLINE_MARKER)?)?;
        if !padding.bytes().all(|byte| byte == b'_') {
            return None;
        }
        let position = blade_values
            .binary_search_by_key(&index, |(index, _)| *index)
            .ok()?;
        Some(blade_values[position].1)
    };
    let found = object
        .properties
        .iter()
        .filter(|property| {
            let ObjectPropertyKind::ObjectProperty(property) = property else {
                return false;
            };
            match &property.value {
                // Livewire accepts the .live modifier on an entangled value.
                Expression::StaticMemberExpression(member)
                    if !member.optional && member.property.name == "live" =>
                {
                    kind_of(&member.object) == Some(AlpineBladeValue::Entangle)
                }
                value => kind_of(value).is_some(),
            }
        })
        .count();
    found == source.matches(INLINE_MARKER).count()
}

fn format_value<'a>(
    session: &FormatSession<'a>,
    source: &str,
    options: &JsFormatOptions,
    kind: Alpine,
) -> Option<ArenaVec<'a, FormatElement<'a>>> {
    let format = |code, root| {
        oxc_formatter::format_to_ir(
            session,
            code,
            SourceType::mjs(),
            options.clone(),
            root,
            JsEmbeddedIn {
                in_html_attribute: true,
                inlines_code: true,
            },
        )
    };
    let statements = matches!(kind, Alpine::Handler | Alpine::Statements);
    let expression = |layout| {
        JsRoot::Expression(ExpressionRoot {
            layout,
            tailwind_classes: false,
            ends_at_double_brace: false,
            reads_as_statements: statements,
            in_parens: statements,
        })
    };
    if kind == Alpine::For {
        let loop_header = AlpineFor::parse(source)?;
        let mut aliases = format(
            loop_header.aliases,
            JsRoot::FunctionParams {
                parens_when_many: true,
            },
        )
        .ok()?
        .ir;
        let iterable = format(loop_header.iterable, expression(ExpressionLayout::Group))
            .ok()?
            .ir;
        let separator = session
            .allocator()
            .alloc_str(&format!(" {} ", loop_header.keyword));
        aliases.push(FormatElement::text(separator, options.indent_width));
        aliases.extend(iterable);
        return Some(aliases);
    }

    format(
        source,
        expression(ExpressionLayout::Hug {
            literals: kind == Alpine::Binding,
        }),
    )
    .or_else(|error| {
        if !statements {
            return Err(error);
        }
        format(
            source,
            JsRoot::Program {
                layout: ProgramLayout::Indented,
                semicolons: ProgramSemicolons::MarksStatements,
            },
        )
    })
    .ok()
    .map(|formatted| formatted.ir)
}

fn holds_character_reference(value: &str) -> bool {
    value.split('&').skip(1).any(|rest| {
        let name = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        rest.starts_with('#') || (name > 0 && rest.as_bytes().get(name) == Some(&b';'))
    })
}
