//! Alpine values are JS fragments. Insert their IR before the HTML document is
//! printed so width, indentation and group IDs belong to the shared session.
use std::borrow::Cow;

use oxc_allocator::{Allocator, ArenaVec};
use oxc_formatter::{
    ExpressionLayout, ExpressionRoot, JsEmbeddedIn, JsFormatOptions, JsRoot, ProgramLayout,
    ProgramSemicolons,
};
use oxc_formatter_core::{FormatElement, FormatSession, Group, Tag, map_text_in_ir};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::{NodeKind, Quote};
use oxc_span::SourceType;

use crate::ast::grammar::BlockRole;
use crate::ast::{Alpine, AlpineFor, AttributeKind, ElementKind};
use crate::format::script::{self, CodeFragment};
use crate::format::{INLINE_MARKER, fragment_index};

const MARKER: &str = "bladefmt-alpine-value-";

pub(crate) struct Projection<'a> {
    pub source: String,
    values: Vec<(String, &'a str, ArenaVec<'a, FormatElement<'a>>)>,
}

impl<'a> Projection<'a> {
    pub fn new(
        session: &FormatSession<'a>,
        source: &'a str,
        html: &HtmlishFormatOptions,
        js: &JsFormatOptions,
        fragments: &[(usize, CodeFragment)],
    ) -> Option<Self> {
        if source.contains(MARKER) || !has_potential_alpine(source) {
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
            let owner = ElementKind::classify(tag);
            for attribute in &element.attributes {
                let name = attribute.name.slice(source);
                let AttributeKind::Alpine(kind) = owner.attribute(name) else {
                    continue;
                };
                let Some(value) = attribute.value else {
                    continue;
                };
                let raw = value.span.slice(source);
                if value.quote == Quote::None {
                    continue;
                }
                let Some(mut code) = code_of(raw) else {
                    continue;
                };
                let mut blade_strings = Vec::new();
                let has_inline_marker = code.contains(INLINE_MARKER);
                if has_inline_marker {
                    if !all_validated(&code, fragments) {
                        continue;
                    }
                    let Some(wrapped) =
                        script::wrap_blocks(&code, |marker| block_role(marker, fragments))
                    else {
                        continue;
                    };
                    code = Cow::Owned(wrapped.code);
                    blade_strings = strings_with_blade(&code, kind);
                }
                let depth = crate::format::element_depth(parsed.root, node.parent) + 1;
                let Some(ir) = attribute_ir(session, &code, js, kind, depth) else {
                    continue;
                };
                let mut delimiters_kept = true;
                // HTML attributes use double delimiters; JS strings use single
                // quotes, with any remaining double quotes escaped like Oxc Vue.
                let ir = map_text_in_ir(ir, allocator, &mut |text, out| {
                    if has_inline_marker
                        && text.starts_with(['\'', '"'])
                        && text.contains(INLINE_MARKER)
                        && !blade_strings.iter().any(|original| original == text)
                    {
                        delimiters_kept = false;
                    }
                    if memchr::memchr(b'"', text.as_bytes()).is_none() {
                        return false;
                    }
                    out.push(FormatElement::text(
                        allocator.alloc_str(&text.replace('"', "&quot;")),
                        html.indent_width,
                    ));
                    true
                });
                if !delimiters_kept {
                    continue;
                }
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
        let edits = replacements
            .into_iter()
            .map(|(start, end, marker)| (start..end, marker));
        let mut projected = crate::source::EditedSource::apply(source, edits)?.text;
        if let Some(header) = parsed.front_matter {
            projected.replace_range(..header.raw.len(), header.raw);
        }
        if has_bom {
            projected.insert(0, '\u{feff}');
        }
        Some(Self {
            source: projected,
            values,
        })
    }

    pub fn try_insert_text(
        &self,
        text: &'a str,
        allocator: &'a Allocator,
        html: &HtmlishFormatOptions,
        out: &mut ArenaVec<'a, FormatElement<'a>>,
    ) -> bool {
        if text.len() < MARKER.len() {
            return false;
        }
        let quoted = text.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        if let Some(rest) = quoted.unwrap_or(text).strip_prefix(MARKER)
            && let Ok(index) = rest.parse::<usize>()
            && let Some((_, _, child)) = self.values.get(index)
        {
            if quoted.is_some() {
                out.push(FormatElement::text("\"", html.indent_width));
            }
            out.push(FormatElement::Tag(Tag::StartGroup(Group::new())));
            out.extend(child.iter().cloned());
            out.push(FormatElement::Tag(Tag::EndGroup));
            if quoted.is_some() {
                out.push(FormatElement::text("\"", html.indent_width));
            }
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
    }
}

/// Attribute text as Alpine code. Other character references stay opaque, as
/// in Oxc's HTML embedder, since they may change how JS tokens are read.
pub(crate) fn code_of(raw: &str) -> Option<Cow<'_, str>> {
    let code = if memchr::memchr(b'&', raw.as_bytes()).is_some() {
        let replaced = raw.replace("&quot;", "\"").replace("&apos;", "'");
        if holds_character_reference(&replaced) {
            return None;
        }
        Cow::Owned(replaced)
    } else {
        Cow::Borrowed(raw)
    };
    (!code.trim().is_empty()
        && !crate::ast::template::has_blade_syntax_in_code(&code)
        && !code.contains(crate::format::MARKER))
    .then_some(code)
}

fn validated(marker: &str, fragments: &[(usize, CodeFragment)]) -> Option<CodeFragment> {
    let (index, padding) = fragment_index(marker)?;
    if !padding.bytes().all(|byte| byte == b'_') {
        return None;
    }
    let position = fragments
        .binary_search_by_key(&index, |(index, _)| *index)
        .ok()?;
    Some(fragments[position].1)
}

fn all_validated(code: &str, fragments: &[(usize, CodeFragment)]) -> bool {
    code.split(INLINE_MARKER).skip(1).all(|marker| {
        let end = marker
            .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .unwrap_or(marker.len());
        validated(&marker[..end], fragments).is_some()
    })
}

fn block_role(marker: &str, fragments: &[(usize, CodeFragment)]) -> Option<BlockRole> {
    match validated(marker.strip_prefix(INLINE_MARKER)?, fragments)? {
        CodeFragment::Block(role) => Some(role),
        CodeFragment::Value => None,
    }
}

/// Remove the JS blocks that carried Blade blocks through the Alpine printer.
pub(crate) fn unwrap_blade_blocks(
    printed: String,
    fragments: &[(usize, CodeFragment)],
) -> Option<String> {
    if !fragments
        .iter()
        .any(|(_, code)| matches!(code, CodeFragment::Block(_)))
    {
        return Some(printed);
    }
    script::unwrap_blocks(&printed, |marker| block_role(marker, fragments))
}

fn strings_with_blade(code: &str, kind: Alpine) -> Vec<String> {
    let allocator = Allocator::default();
    let statements = matches!(kind, Alpine::Handler | Alpine::Statements);
    let Some((source, program, _)) = script::parse_alpine(&allocator, code, statements) else {
        return Vec::new();
    };
    script::marker_strings(&program)
        .into_iter()
        .map(|(start, end)| source[start..end].to_owned())
        .collect()
}

// Oxc chooses member-chain breaks using the existing layout of nested calls.
// Resolve multiline code at attribute depth before inserting their IR.
fn attribute_ir<'a>(
    session: &FormatSession<'a>,
    source: &str,
    options: &JsFormatOptions,
    kind: Alpine,
    depth: usize,
) -> Option<ArenaVec<'a, FormatElement<'a>>> {
    let ir = format_value(session, source, options, kind)?;
    let printed = crate::engine::print_nested_js(session, &ir, source.len(), options, depth)?;
    let normalized = printed.trim();
    if normalized.contains(['\r', '\n']) && normalized != source.trim() {
        format_value(session, normalized, options, kind)
    } else {
        Some(ir)
    }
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
                ..JsEmbeddedIn::default()
            },
        )
    };
    let statements = matches!(kind, Alpine::Handler | Alpine::Statements);
    let expression = |layout| {
        JsRoot::Expression(ExpressionRoot {
            host_suffix: 0,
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

fn has_potential_alpine(source: &str) -> bool {
    source.contains(['@', ':']) || source.contains("x-")
}

fn holds_character_reference(value: &str) -> bool {
    value.split('&').skip(1).any(|rest| {
        let name = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        rest.starts_with('#') || (name > 0 && rest.as_bytes().get(name) == Some(&b';'))
    })
}
