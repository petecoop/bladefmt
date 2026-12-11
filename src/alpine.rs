//! Alpine values are JS fragments. Insert their IR before the HTML document is
//! printed so width, indentation and group IDs belong to the shared session.
use std::borrow::Cow;
use std::sync::LazyLock;

use memchr::memmem;
use oxc_allocator::{Allocator, ArenaVec};
use oxc_formatter::{
    ExpressionLayout, ExpressionRoot, JsEmbeddedIn, JsFormatOptions, JsRoot, ProgramLayout,
    ProgramSemicolons,
};
use oxc_formatter_core::{FormatElement, FormatSession, Group, Tag, map_text_in_ir};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::{NodeKind, Quote};
use oxc_span::SourceType;

use crate::ast::{Alpine, AlpineFor, AttributeKind, ElementKind};
use crate::format::script::{self, BlockRole, CodeFragment};
use crate::format::{INLINE_MARKER, fragment_index};

const MARKER: &str = "bladefmt-alpine-value-";
static MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(MARKER));
static INLINE_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(INLINE_MARKER));

pub(crate) fn contains_marker(text: &str) -> bool {
    text.len() >= MARKER.len() && MARKER_FINDER.find(text.as_bytes()).is_some()
}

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
        fragments: &[(usize, CodeFragment)],
    ) -> Option<Self> {
        if MARKER_FINDER.find(source.as_bytes()).is_some() || !has_potential_alpine(source) {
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
                if kind != Alpine::For && is_canonical_simple_js_expr(raw) {
                    continue;
                }
                let Some(mut code) = code_of(raw) else {
                    continue;
                };
                let mut blade_strings = Vec::new();
                let has_inline_marker = INLINE_MARKER_FINDER.find(code.as_bytes()).is_some();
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
                let Some(ir) = format_value(session, &code, js, kind) else {
                    continue;
                };
                let mut delimiters_kept = true;
                // HTML attributes use double delimiters; JS strings use single
                // quotes, with any remaining double quotes escaped like Oxc Vue.
                let ir = if !has_inline_marker && !ir_contains_double_quote(&ir) {
                    ir
                } else {
                    map_text_in_ir(ir, allocator, &mut |text, out| {
                        if has_inline_marker
                            && text.starts_with(['\'', '"'])
                            && INLINE_MARKER_FINDER.find(text.as_bytes()).is_some()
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
                    })
                };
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
        // Spans index Oxc's normalized source. Restore its envelope below.
        let mut projected = String::with_capacity(source.len() + usize::from(has_bom) * 3);
        if has_bom {
            projected.push('\u{feff}');
        }
        let mut copied = if let Some(front_matter) = parsed.front_matter {
            projected.push_str(front_matter.raw);
            front_matter.raw.len()
        } else {
            0
        };
        for (start, end, marker) in replacements {
            projected.push_str(&source[copied..start]);
            projected.push_str(&marker);
            copied = end;
        }
        projected.push_str(&source[copied..]);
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
        if let Some(rest) = text.strip_prefix(MARKER)
            && let Ok(index) = rest.parse::<usize>()
            && let Some((_, _, child)) = self.values.get(index)
        {
            out.push(FormatElement::Tag(Tag::StartGroup(Group::new())));
            out.extend(child.iter().cloned());
            out.push(FormatElement::Tag(Tag::EndGroup));
            return true;
        }
        // An ignored attribute or element is emitted as one text run.
        // Restore its raw value without formatting it.
        if MARKER_FINDER.find(text.as_bytes()).is_none() {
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
    static BOUNDARY_FINDER: LazyLock<memmem::Finder<'static>> =
        LazyLock::new(|| memmem::Finder::new("blade-oxc-boundary"));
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
        && BOUNDARY_FINDER.find(code.as_bytes()).is_none())
    .then_some(code)
}

pub(crate) fn is_canonical_simple_js_expr(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 64 {
        return false;
    }
    let bytes = raw.as_bytes();
    if bytes[0].is_ascii_digit() {
        return raw == "0" || (bytes[0] != b'0' && bytes.iter().all(u8::is_ascii_digit));
    }
    let body = raw.strip_prefix('!').unwrap_or(raw);
    let expr = body.strip_suffix("()").unwrap_or(body);
    if !is_simple_js_ident_or_member(expr) {
        return false;
    }
    INLINE_MARKER_FINDER.find(bytes).is_none() && !crate::format::layout::contains_anchor(raw)
}

fn is_simple_js_ident_or_member(text: &str) -> bool {
    if let Some((left, right)) = text.split_once('.') {
        !right.contains('.') && is_simple_js_ident(left) && is_simple_js_property(right)
    } else {
        is_simple_js_ident(text)
    }
}

fn is_simple_js_property(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

fn is_simple_js_ident(text: &str) -> bool {
    is_simple_js_property(text)
        && !matches!(
            text,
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
                | "import"
                | "in"
                | "instanceof"
                | "let"
                | "new"
                | "return"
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

fn ir_contains_double_quote(elements: &[FormatElement<'_>]) -> bool {
    for element in elements {
        match element {
            FormatElement::Text { text, .. } | FormatElement::Token { text } => {
                if memchr::memchr(b'"', text.as_bytes()).is_some() {
                    return true;
                }
            }
            FormatElement::Interned(interned) => {
                if ir_contains_double_quote(interned) {
                    return true;
                }
            }
            FormatElement::BestFitting(best_fitting) => {
                if best_fitting
                    .variants()
                    .iter()
                    .any(|variant| ir_contains_double_quote(variant))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn has_potential_alpine(source: &str) -> bool {
    static X_LOWER: LazyLock<memmem::Finder<'static>> = LazyLock::new(|| memmem::Finder::new("x-"));
    static X_UPPER: LazyLock<memmem::Finder<'static>> = LazyLock::new(|| memmem::Finder::new("X-"));
    let bytes = source.as_bytes();
    memchr::memchr2(b'@', b':', bytes).is_some()
        || X_LOWER.find(bytes).is_some()
        || X_UPPER.find(bytes).is_some()
}

fn holds_character_reference(value: &str) -> bool {
    value.split('&').skip(1).any(|rest| {
        let name = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        rest.starts_with('#') || (name > 0 && rest.as_bytes().get(name) == Some(&b';'))
    })
}
