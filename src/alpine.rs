//! Alpine values are JS fragments. Insert their IR before the HTML document is
//! printed so width, indentation and group IDs belong to the shared session.
use oxc_allocator::{Allocator, ArenaVec};
use oxc_formatter::{
    ExpressionLayout, ExpressionRoot, JsEmbeddedIn, JsFormatOptions, JsRoot, ProgramLayout,
    ProgramSemicolons,
};
use oxc_formatter_core::{FormatElement, FormatSession, Group, Tag, map_text_in_ir};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::{NodeKind, Quote};
use oxc_span::SourceType;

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
            let component = component_prefixes
                .iter()
                .any(|prefix| tag.starts_with(prefix));
            for attribute in &element.attributes {
                let name = attribute.name.slice(source);
                let handler = name.starts_with("x-on:") || name.starts_with('@');
                let binding = name == "x-bind"
                    || name.starts_with("x-bind:")
                    // Blade escapes frontend bindings on components with an
                    // extra colon; these values are JavaScript, not PHP.
                    || matches!(name, "::class" | "::style")
                    || (name.starts_with(':')
                        && !name.starts_with("::")
                        && !component
                        && !tag.contains(['.', ':']));
                let expression =
                    matches!(name, "x-data" | "x-show" | "x-text" | "x-html" | "x-model")
                        || name.starts_with("x-model.");
                let statements = matches!(name, "x-init" | "x-effect");
                if !(handler || binding || expression || statements) {
                    continue;
                }
                let Some(value) = attribute.value else {
                    continue;
                };
                let raw = value.span.slice(source);
                // Match Oxc's HTML attribute unescaping; other references stay
                // opaque, since they may change how JS tokens are read.
                let code = raw.replace("&quot;", "\"").replace("&apos;", "'");
                // Do not interpret projected Blade fragments, PHP, or HTML
                // character references as JS. Oxc's HTML embedder does the same
                // for character references; decoding them needs a source map.
                if value.quote == Quote::None
                    || code.trim().is_empty()
                    || code.contains('@')
                    || holds_character_reference(&code)
                    || code.contains("{{")
                    || code.contains("{!!")
                    || code.contains("<?")
                    || code.contains(crate::format::INLINE_MARKER)
                    || code.contains("blade-oxc-boundary")
                {
                    continue;
                }
                let root = JsRoot::Expression(ExpressionRoot {
                    layout: ExpressionLayout::Hug { literals: binding },
                    tailwind_classes: false,
                    ends_at_double_brace: false,
                    reads_as_statements: handler || statements,
                    in_parens: handler || statements,
                });
                let embedded = JsEmbeddedIn {
                    in_html_attribute: true,
                    inlines_code: true,
                };
                let formatted = oxc_formatter::format_to_ir(
                    session,
                    &code,
                    SourceType::mjs(),
                    js.clone(),
                    root,
                    embedded,
                )
                .or_else(|error| {
                    if !(handler || statements) {
                        return Err(error);
                    }
                    oxc_formatter::format_to_ir(
                        session,
                        &code,
                        SourceType::mjs(),
                        js.clone(),
                        JsRoot::Program {
                            layout: ProgramLayout::Indented,
                            semicolons: ProgramSemicolons::MarksStatements,
                        },
                        embedded,
                    )
                });
                let Ok(formatted) = formatted else { continue };
                // HTML attributes use double delimiters; JS strings use single
                // quotes, with any remaining double quotes escaped like Oxc Vue.
                let ir = map_text_in_ir(formatted.ir, allocator, &mut |text, out| {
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

fn holds_character_reference(value: &str) -> bool {
    value.split('&').skip(1).any(|rest| {
        let name = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        rest.starts_with('#') || (name > 0 && rest.as_bytes().get(name) == Some(&b';'))
    })
}
