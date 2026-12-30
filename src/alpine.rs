//! Alpine values are JS fragments. Insert their IR before the HTML document is
//! printed so width, indentation and group IDs belong to the shared session.
use std::borrow::Cow;

use oxc_allocator::{Allocator, ArenaVec};
use oxc_formatter::{
    ExpressionLayout, ExpressionRoot, HostSequence, JsEmbeddedIn, JsFormatOptions, JsRoot,
    ParamsParens, ProgramLayout, ProgramSemicolons, QuoteStyle,
};
use oxc_formatter_core::{
    FormatElement, FormatSession, Group, GroupMode, LineMode, Tag, map_text_in_ir,
};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::{NodeKind, Quote};
use oxc_span::SourceType;

use crate::ast::grammar::BlockRole;
use crate::ast::{Alpine, AlpineFor, AttributeKind, ElementKind};
use crate::engine::with_allocator;
use crate::format::script::{self, CodeFragment};
use crate::format::{INLINE_MARKER, fragment_index};

const MARKER: &str = "bladefmt-alpine-value-";
static MARKERS: crate::source::Needle = crate::source::Needle::new(MARKER);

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
        if MARKERS.contains(source) || !has_potential_alpine(source) {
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
                let ir = map_text_in_ir(ir, allocator, &mut |text, _, out| {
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
        if !MARKERS.contains(text) {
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
    with_allocator(|allocator| {
        let statements = matches!(kind, Alpine::Handler | Alpine::Statements);
        let Some((source, program, _)) = script::parse_alpine(allocator, code, statements) else {
            return Vec::new();
        };
        script::marker_strings(&program)
            .into_iter()
            .map(|(start, end)| source[start..end].to_owned())
            .collect()
    })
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
    let trimmed = source.trim();
    if kind != Alpine::For && is_trivial_js_expression(trimmed) {
        let mut ir = ArenaVec::with_capacity_in(5, &session.allocator());
        ir.push(FormatElement::Tag(Tag::StartIndent));
        ir.push(FormatElement::Line(LineMode::Soft));
        ir.push(FormatElement::text(
            session.allocator().alloc_str(trimmed),
            options.indent_width,
        ));
        ir.push(FormatElement::Tag(Tag::EndIndent));
        ir.push(FormatElement::Line(LineMode::Soft));
        return Some(ir);
    }
    let ir = format_value(session, source, options, kind)?;
    let indent_cols = depth * usize::from(options.indent_width.value());
    let remaining = usize::from(options.line_width.value()).saturating_sub(indent_cols);
    if ir_fits_on_one_line(&ir, remaining) {
        return Some(ir);
    }
    let printed = crate::engine::print_nested_js(session, &ir, source.len(), options, depth)?;
    let normalized = printed.trim();
    if normalized.contains(['\r', '\n']) && normalized != trimmed {
        format_value(session, normalized, options, kind)
    } else {
        Some(ir)
    }
}

fn ir_fits_on_one_line(ir: &[FormatElement<'_>], remaining: usize) -> bool {
    let mut width = 0usize;
    ir_slice_fits_on_one_line(ir, remaining, &mut width)
}

fn ir_slice_fits_on_one_line(
    ir: &[FormatElement<'_>],
    remaining: usize,
    width: &mut usize,
) -> bool {
    let mut cond_mask = 0u32;
    let mut cond_depth = 0u32;
    let mut skip_depth = 0u32;
    for element in ir {
        match element {
            FormatElement::Tag(Tag::StartConditionalContent(condition)) => {
                if condition.group_id().is_some() || cond_depth >= 32 {
                    return false;
                }
                let skips = !condition.mode().is_flat();
                if skips {
                    cond_mask |= 1 << cond_depth;
                    skip_depth += 1;
                } else {
                    cond_mask &= !(1 << cond_depth);
                }
                cond_depth += 1;
                continue;
            }
            FormatElement::Tag(Tag::EndConditionalContent) => {
                let Some(prev) = cond_depth.checked_sub(1) else {
                    return false;
                };
                cond_depth = prev;
                if (cond_mask & (1 << cond_depth)) != 0 {
                    skip_depth -= 1;
                }
                continue;
            }
            _ if skip_depth > 0 => continue,
            _ => {}
        }
        match element {
            FormatElement::Space | FormatElement::Line(LineMode::SoftOrSpace) => *width += 1,
            FormatElement::Line(LineMode::Soft) => {}
            FormatElement::Token { text } => *width += text.len(),
            FormatElement::Text { text, .. } => {
                let text = text.as_str();
                if !text.is_ascii() || text.contains(['\r', '\n', '\t']) {
                    return false;
                }
                *width += text.len();
            }
            FormatElement::Interned(interned) => {
                if !ir_slice_fits_on_one_line(interned, remaining, width) {
                    return false;
                }
            }
            FormatElement::Tag(Tag::StartGroup(group)) => {
                if group.mode() != GroupMode::Flat {
                    return false;
                }
            }
            FormatElement::Tag(
                Tag::StartLineSuffix(_)
                | Tag::EndLineSuffix
                | Tag::StartFill
                | Tag::EndFill
                | Tag::StartEntry
                | Tag::EndEntry,
            ) => return false,
            FormatElement::Tag(_) => {}
            _ => return false,
        }
        if *width > remaining {
            return false;
        }
    }
    cond_depth == 0
}

fn is_trivial_js_expression(text: &str) -> bool {
    let ident = text.strip_prefix('!').unwrap_or(text);
    let bytes = ident.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || matches!(first, b'_' | b'$'))
        || !rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
    {
        return false;
    }
    !matches!(
        ident,
        "await"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "implements"
            | "import"
            | "in"
            | "instanceof"
            | "interface"
            | "let"
            | "new"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "static"
            | "super"
            | "switch"
            | "throw"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
    )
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
                html_attribute_quote: Some(QuoteStyle::Double),
                inlines_code: true,
                ..JsEmbeddedIn::default()
            },
            None,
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
            sequence: if statements {
                HostSequence::InHostParens
            } else {
                HostSequence::Code
            },
            in_jsx_braces: false,
            regex_start_in_parens: false,
        })
    };
    if kind == Alpine::For {
        let loop_header = AlpineFor::parse(source)?;
        let mut aliases = format(
            loop_header.aliases,
            JsRoot::FunctionParams {
                parens: ParamsParens::WhenMany,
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

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_formatter_core::{Document, FormatOptions, InputKind, SessionServices};

    #[test]
    fn trivial_alpine_expressions_match_oxc_ir() {
        let options = JsFormatOptions::default();
        for kind in [
            Alpine::Expression,
            Alpine::Binding,
            Alpine::Handler,
            Alpine::Statements,
        ] {
            for expr in [
                "open",
                "!open",
                "$target",
                "true",
                "false",
                "null",
                "this",
                "veryLongIdentifierNameThatExceedsTheDefaultPrintWidthWhenNestedDeeplyInMarkup",
            ] {
                with_allocator(|allocator| {
                    let session = FormatSession::with_services(
                        allocator,
                        InputKind::Fragment,
                        SessionServices::default(),
                    );
                    let fast = attribute_ir(&session, expr, &options, kind, 2).unwrap();
                    let full = format_value(&session, expr, &options, kind).unwrap();
                    let fast_printed = Document::new(fast, Vec::new())
                        .print(expr.len(), options.as_print_options())
                        .unwrap()
                        .into_code();
                    let full_printed = Document::new(full, Vec::new())
                        .print(expr.len(), options.as_print_options())
                        .unwrap()
                        .into_code();
                    assert_eq!(fast_printed, full_printed, "{expr} ({kind:?})");
                });
            }
        }
    }
}
