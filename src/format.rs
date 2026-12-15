use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;

use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_formatter_htmlish::HtmlishVariant;
use oxc_htmlish_parser::ast::{Content, Namespace, NodeId, NodeKind, Root};

use crate::ast::{
    DirectiveEvent, ElementKind, RelatedDirective, has_ignore_file_marker,
    template::{BodyPart, BoundaryKind, BoundaryText, ChunkKind, ParsedTemplate},
};
use crate::engine::{Engine, MarkupContext};
use crate::source::SourceLines;

mod blade_only;
mod comments;
mod component;
mod dynamic_tags;
mod echo;
mod embedded;
mod fallback;
mod html_repair;
mod inline;
pub(crate) mod layout;
mod paired_tags;
mod prepare;
mod raw_markup;
mod restore;
pub(crate) mod script;
pub(crate) use crate::ast::template::{has_blade_syntax, split_line};
pub(crate) use blade_only::{TextTemplate, text_template_for_path};
use component::{BindingPass, SlotTags, format_bindings};
use embedded::Layout;
use inline::InlineProjection;
pub(crate) use inline::{MARKER as INLINE_MARKER, MARKERS as INLINE_MARKERS, fragment_index};
use prepare::MaskedMarkup;

/// The result of formatting a template with [`crate::Formatter::format_with_outcome`].
#[derive(Debug, PartialEq, Eq)]
pub enum FormatResult {
    /// The formatted output, which may match the original text.
    Formatted(String),
    /// The source was preserved. The message explains why formatting was skipped.
    Skipped(SkipReason),
}

/// Why a template was preserved instead of formatted.
#[derive(Debug, PartialEq, Eq)]
pub struct SkipReason {
    /// The unsupported construct or boundary that prevented formatting.
    pub message: String,
    /// One-based line in the original source, when it can be located reliably.
    pub line: Option<usize>,
}

impl SkipReason {
    pub(crate) fn new(message: impl Into<String>, line: Option<usize>) -> Self {
        Self {
            message: message.into(),
            line,
        }
    }
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        f.write_str(&self.message)
    }
}

pub fn format(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    if has_ignore_file_marker(source) {
        return Ok(FormatResult::Formatted(source.to_owned()));
    }
    if let Some(kind) = blade_only::detect(source, engine) {
        return blade_only::format(source, kind, engine);
    }
    if let Some(projected) = SlotTags::project_if_unmatched(source) {
        match format_template(&projected.source.text, engine)? {
            FormatResult::Formatted(formatted) => {
                if let Some(restored) = projected.restoration.restore(&formatted) {
                    return Ok(FormatResult::Formatted(restored));
                }
            }
            FormatResult::Skipped(reason) => {
                return fallback::format_after_slot_tags(source, engine, projected, reason);
            }
        }
    }
    match format_template(source, engine)? {
        FormatResult::Skipped(reason) => fallback::format(source, engine, reason),
        formatted => Ok(formatted),
    }
}

fn has_component_tag(text: &str) -> bool {
    static SELF_CLOSING: crate::source::Needle = crate::source::Needle::new("/>");
    let self_closing = SELF_CLOSING.contains(text);
    let bytes = text.as_bytes();
    memchr::memchr_iter(b'<', bytes).any(|pos| {
        let tail = &text[pos + 1..];
        let tag = crate::ast::markup::tag_name(tail.trim_start_matches('/'));
        let kind = ElementKind::classify(tag);
        kind.may_bind_php(self_closing)
    })
}

fn format_template(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    let component = has_component_tag(source);
    if !has_blade_syntax(source) && !component {
        return engine.format_html(source).map(FormatResult::Formatted);
    }

    let (preamble, source) = front_matter_prefix(source).unwrap_or(("", source));
    let with_preamble = |body: String| {
        if preamble.is_empty() {
            FormatResult::Formatted(body)
        } else {
            FormatResult::Formatted(format!("{preamble}{body}"))
        }
    };
    let component = if preamble.is_empty() {
        component
    } else {
        has_component_tag(source)
    };
    if !preamble.is_empty() && !has_blade_syntax(source) && !component {
        return engine.format_html(source).map(with_preamble);
    }
    if split_line(source.trim_start_matches('\u{feff}'))
        .0
        .trim()
        .strip_prefix("{{--")
        .and_then(|line| line.strip_suffix("--}}"))
        .is_some_and(|body| body.trim() == "blade-formatter-disable")
    {
        return Ok(FormatResult::Skipped(SkipReason::new(
            "formatting disabled by blade-formatter-disable",
            Some(SourceLines::new(preamble).line_at(preamble.len())),
        )));
    }
    let skipped = |mut reason: SkipReason| {
        if let Some(line) = &mut reason.line {
            *line += SourceLines::new(preamble).line_at(preamble.len()) - 1;
        }
        Ok(FormatResult::Skipped(reason))
    };
    let parsed = match ParsedTemplate::parse(source) {
        Ok(parsed) => parsed,
        Err(error) => return skipped(SkipReason::new(error.message, error.line)),
    };
    let projection = match TemplateProjection::from_parsed(&parsed, engine, component) {
        Ok(projection) => projection,
        Err(reason) => return skipped(reason),
    };
    match format_projection(&projection, engine)? {
        FormatResult::Formatted(body) => Ok(with_preamble(body)),
        FormatResult::Skipped(reason) => skipped(reason),
    }
}

fn format_projection(
    projection: &TemplateProjection<'_, '_>,
    engine: &Engine,
) -> io::Result<FormatResult> {
    let validated = &projection.validated;
    let alpine_fragments = validated.inline.alpine_fragments();
    let print = |source: &str, layout: Option<&layout::Layout>| {
        let context = MarkupContext {
            layout,
            alpine_fragments,
            skip_alpine: !validated.has_alpine,
        };
        let formatted = match engine.format_markup(source, validated.variant, context) {
            Ok(formatted) => formatted,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Ok(FormatResult::Skipped(SkipReason::new(
                    "template could not be parsed as independent HTML fragments",
                    None,
                )));
            }
            Err(error) => return Err(error),
        };
        let Some(mut formatted) = crate::alpine::unwrap_blade_blocks(formatted, alpine_fragments)
        else {
            return Ok(FormatResult::Skipped(SkipReason::new(
                "could not restore Blade blocks in Alpine code",
                None,
            )));
        };
        if validated.has_component_bindings
            && let Some(bound) = format_bindings(&formatted, engine, BindingPass::AfterLayout)
        {
            formatted = bound;
        }
        let rendered = layout.map_or(&[][..], |layout| &layout.fragments);
        let printed = PrintedMarkup {
            html: formatted,
            rendered,
        };
        Ok(match projection.restore(printed, engine) {
            Some(restored) => FormatResult::Formatted(restored),
            None => FormatResult::Skipped(SkipReason::new(
                "could not restore the original Blade syntax boundaries",
                None,
            )),
        })
    };
    if let Some(layout) = &projection.ast_layout
        && let Some(html) = layout.source(&validated.html)
        && let result @ FormatResult::Formatted(_) = print(&html, Some(layout))?
    {
        return Ok(result);
    }
    print(&validated.html, None)
}

// Leave the Blade template's header and its spacing outside the projection.
fn front_matter_prefix(source: &str) -> Option<(&str, &str)> {
    let (_, text) = split_bom(source);
    let header = parse_front_matter(text)?;
    let (trailing, mut body) = split_line(&text[header.raw.len()..]);
    if !trailing.trim().is_empty() {
        return None;
    }
    while !body.is_empty() {
        let (line, remaining) = split_line(body);
        if !line.trim().is_empty() {
            break;
        }
        body = remaining;
    }
    Some(source.split_at(source.len() - body.len()))
}

pub(crate) const MARKER: &str = "blade-oxc-boundary";
const STYLE_RULE_MARKER: &str = "<!--blade-oxc-boundary-css-";
const SCRIPT_SOURCE_MARKER: &str = "data-bladefmt-src-";

static BOUNDARY_MARKERS: crate::source::Needle = crate::source::Needle::new(MARKER);
static SCRIPT_SOURCE_MARKERS: crate::source::Needle =
    crate::source::Needle::new(SCRIPT_SOURCE_MARKER);

struct Boundary<'parsed, 'a> {
    line: Option<usize>,
    kind: BoundaryKind,
    text: &'parsed BoundaryText<'a>,
    marker: String,
    layout: Layout,
    blank_after: bool,
}

struct LoweredTemplate<'parsed, 'a> {
    html: String,
    boundaries: Vec<Boundary<'parsed, 'a>>,
    inline: InlineProjection<'parsed, 'a>,
    style_rules: usize,
}

struct ValidatedTemplate<'parsed, 'a> {
    html: String,
    boundaries: Vec<Boundary<'parsed, 'a>>,
    inline: InlineProjection<'parsed, 'a>,
    script_sources: Vec<String>,
    variant: HtmlishVariant,
    has_alpine: bool,
    has_component_bindings: bool,
}

struct TemplateProjection<'parsed, 'a> {
    validated: ValidatedTemplate<'parsed, 'a>,
    ast_layout: Option<layout::Layout>,
}

struct PrintedMarkup<'layout> {
    html: String,
    rendered: &'layout [usize],
}

impl<'parsed, 'a> TemplateProjection<'parsed, 'a> {
    fn from_parsed(
        parsed: &'parsed ParsedTemplate<'a>,
        engine: &Engine,
        component: bool,
    ) -> Result<Self, SkipReason> {
        let (lowered, markup) = LoweredTemplate::from_parsed(parsed, component)?;
        lowered.validate_and_prepare(markup, engine)
    }
}

impl<'parsed, 'a> LoweredTemplate<'parsed, 'a> {
    fn from_parsed(
        parsed: &'parsed ParsedTemplate<'a>,
        component: bool,
    ) -> Result<(Self, MaskedMarkup), SkipReason> {
        let source = parsed.source;
        if let Some(offset) = [&BOUNDARY_MARKERS, &inline::MARKERS, &SCRIPT_SOURCE_MARKERS]
            .into_iter()
            .filter_map(|needle| needle.find(source))
            .min()
        {
            return Err(SkipReason::new(
                "source contains a reserved formatter marker",
                SourceLines::new(source).line(&source[offset..]),
            ));
        }
        if parsed.boundaries.is_empty()
            && parsed.fragments.is_empty()
            && !component
            && !parsed.tree.events().any(|event| {
                matches!(
                    event,
                    DirectiveEvent::Content(BodyPart::Chunk {
                        kind: ChunkKind::Style(_),
                        ..
                    })
                )
            })
        {
            return Err(SkipReason::new(
                "no safely formattable Blade syntax found",
                None,
            ));
        }
        for boundary in &parsed.boundaries {
            if let BoundaryText::Echo(echo) = boundary.text
                && !echo.can_format()
            {
                return Err(SkipReason::new(
                    "unterminated or unsupported Blade echo",
                    boundary.line,
                ));
            }
            if let Some(message) = comments::validate(&boundary.text) {
                return Err(SkipReason::new(message, boundary.line));
            }
        }
        let mut projection = Self {
            html: String::with_capacity(source.len()),
            boundaries: parsed
                .boundaries
                .iter()
                .enumerate()
                .map(|(index, boundary)| Boundary {
                    line: boundary.line,
                    kind: boundary.kind,
                    text: &boundary.text,
                    marker: format!("<!--{MARKER}-{index}-->"),
                    layout: Layout::Markup,
                    blank_after: boundary.followed_by_case,
                })
                .collect(),
            inline: InlineProjection::new(&parsed.fragments),
            style_rules: 0,
        };
        let markup = projection.lower(parsed);
        Ok((projection, markup))
    }

    /// Visit each arm in source order and give Oxc the chunks between its
    /// directives. HTML and embedded code remain in their own languages.
    fn lower(&mut self, parsed: &ParsedTemplate<'_>) -> MaskedMarkup {
        let mut masked = String::with_capacity(self.html.capacity());
        let mut locations = Vec::new();
        for event in parsed.tree.events() {
            let index = match event {
                DirectiveEvent::Boundary(index) => index,
                DirectiveEvent::Content(BodyPart::Literal(index)) => *index,
                DirectiveEvent::Content(BodyPart::Chunk { source, line, kind }) => {
                    let original = split_line(source).0;
                    locations.push((masked.len(), *line));
                    match kind {
                        ChunkKind::Opaque => {
                            masked.push_str(original);
                            masked.push('\n');
                            self.html.push_str(original);
                            self.html.push('\n');
                        }
                        ChunkKind::Inline(chunk) => {
                            let start = self.html.len();
                            self.inline.write_chunk(chunk, &mut self.html);
                            self.html.push('\n');
                            masked.push_str(&self.html[start..]);
                        }
                        ChunkKind::Style(rules) => {
                            let mut copied = 0;
                            for &(offset, name) in rules {
                                masked.push_str(&original[copied..offset]);
                                write!(masked, "{STYLE_RULE_MARKER}{name}-->").unwrap();
                                copied = offset + name.len() + 1;
                            }
                            writeln!(masked, "{}", &original[copied..]).unwrap();
                            writeln!(self.html, "{original}").unwrap();
                            self.style_rules += rules.len();
                        }
                    }
                    continue;
                }
            };
            let boundary = &self.boundaries[index];
            locations.push((masked.len(), boundary.line));
            masked.push_str(&boundary.marker);
            masked.push('\n');
            boundary.write_projection(&mut self.html);
            self.html.push('\n');
            if boundary.blank_after {
                self.html.push('\n');
            }
        }
        MaskedMarkup {
            text: masked,
            locations,
        }
    }
}

fn end_marker(previous: usize) -> String {
    format!("<!--{MARKER}-end-{previous}-->")
}

impl Boundary<'_, '_> {
    fn directive_source(&self) -> Option<&str> {
        match self.text {
            BoundaryText::Line(text)
            | BoundaryText::BareCustomDirective(text)
            | BoundaryText::Directive { source: text, .. } => {
                Some(text.trim()).filter(|text| text.len() <= 80 && !text.contains('\n'))
            }
            _ => None,
        }
    }

    fn layout_marker<'a>(&self, marker: &'a str) -> Cow<'a, str> {
        match self.layout {
            Layout::Markup | Layout::Phrasing | Layout::Svg => Cow::Borrowed(marker),
            Layout::Script | Layout::ScriptArray | Layout::Style => {
                Cow::Owned(embedded::comment(marker))
            }
        }
    }

    fn project(&self) -> String {
        let mut output = String::new();
        self.write_projection(&mut output);
        output
    }

    fn write_projection(&self, output: &mut String) {
        let (open, close) = self.layout.wrapper();
        let marker = self.layout_marker(&self.marker);
        match self.kind {
            BoundaryKind::Open | BoundaryKind::OpenCase { .. } => {
                write!(output, "{open}\n{marker}").unwrap();
            }
            BoundaryKind::Switch(RelatedDirective { previous, .. }) => {
                let end = end_marker(previous);
                let end = self.layout_marker(&end);
                write!(output, "{end}\n{close}\n{open}\n{marker}").unwrap();
            }
            BoundaryKind::Close(_) => write!(output, "{marker}\n{close}").unwrap(),
            BoundaryKind::Literal => output.push_str(&marker),
        }
    }
}

// Parser spans index the projected HTML, so name the source text instead.
fn related_opening(kind: BoundaryKind) -> Option<usize> {
    match kind {
        BoundaryKind::Switch(related) | BoundaryKind::Close(related) => Some(related.opening),
        BoundaryKind::OpenCase { switch } => Some(switch),
        _ => None,
    }
}

fn record_parent(boundary: &Boundary<'_, '_>, parents: &mut Vec<NodeId>, parent: NodeId) -> bool {
    // Branches must share a parent. This detects crossings accepted via HTML's optional end tags.
    if related_opening(boundary.kind).is_some_and(|index| parents.get(index) != Some(&parent)) {
        return false;
    }
    parents.push(parent);
    true
}

pub(crate) fn normal_html_context(
    root: &Root<'_>,
    ancestor: NodeId,
    allow_paragraph: bool,
) -> bool {
    markup_context(root, ancestor, allow_paragraph, false)
}

fn markup_context(
    root: &Root<'_>,
    mut ancestor: NodeId,
    allow_paragraph: bool,
    allow_svg: bool,
) -> bool {
    while ancestor != NodeId::DOCUMENT {
        let node = &root[ancestor];
        let NodeKind::Element(element) = &node.kind else {
            return false;
        };
        // A synthetic div would implicitly close a paragraph.
        if !(element.namespace == Namespace::Html
            || allow_svg && element.namespace == Namespace::Svg)
            || element.content != Content::Normal
            || (!allow_paragraph && element.key == "p")
            || matches!(
                element.key,
                "pre" | "listing" | "xmp" | "plaintext" | "iframe" | "noembed" | "noframes"
            )
        {
            return false;
        }
        ancestor = node.parent.expect("non-document node has a parent");
    }
    true
}

pub(crate) fn element_depth(root: &Root<'_>, mut node: Option<NodeId>) -> usize {
    let mut depth = 0;
    while let Some(id) = node {
        if matches!(root[id].kind, NodeKind::Element(_)) {
            depth += 1;
        }
        node = root[id].parent;
    }
    depth
}

fn normal_markup_context(root: &Root<'_>, ancestor: NodeId, allow_paragraph: bool) -> bool {
    markup_context(root, ancestor, allow_paragraph, true)
}

#[cfg(test)]
mod ast_tests {
    use super::*;

    #[test]
    fn typed_echoes_reach_layout_before_text_is_printed() {
        let engine = Engine::with_defaults();
        let source = r#"<main><x-demo label='{{ "Hi $name" }}' /><p>Hi, {{ $name }}!</p></main>"#;
        let parsed = ParsedTemplate::parse(source).unwrap();
        let projection = TemplateProjection::from_parsed(&parsed, &engine, true).unwrap();
        let ast = projection.ast_layout.as_ref().unwrap();
        let input = ast.source(&projection.validated.html).unwrap();
        assert_eq!(ast.fragments, [0, 1]);
        let printed = engine
            .format_markup(
                &input,
                HtmlishVariant::Xhtml,
                MarkupContext {
                    layout: Some(ast),
                    ..MarkupContext::default()
                },
            )
            .unwrap();
        assert!(printed.contains(r#"label='{{ "Hi $name" }}'"#));
        assert!(printed.contains("Hi, {{ $name }}!"));
        assert!(!printed.contains("bFmt"));
        assert_eq!(
            projection
                .restore(
                    PrintedMarkup {
                        html: printed.clone(),
                        rendered: &ast.fragments
                    },
                    &engine
                )
                .as_deref(),
            Some(printed.as_str()),
        );
    }

    #[test]
    fn typed_attribute_preserves_the_original_when_both_delimiters_are_used() {
        let engine = Engine::with_defaults();
        let source = r#"<x-demo label='{{ "Hi $name's" }}' />"#;
        let parsed = ParsedTemplate::parse(source).unwrap();
        let projection = TemplateProjection::from_parsed(&parsed, &engine, true).unwrap();
        let ast = projection.ast_layout.as_ref().unwrap();
        let input = ast.source(&projection.validated.html).unwrap();
        assert_eq!(ast.fragments, [0]);
        let printed = engine
            .format_markup(
                &input,
                HtmlishVariant::Xhtml,
                MarkupContext {
                    layout: Some(ast),
                    ..MarkupContext::default()
                },
            )
            .unwrap();
        assert_eq!(printed.trim_end(), source);
    }

    #[test]
    fn one_parsed_template_can_be_laid_out_with_different_settings() {
        use std::fs;

        let source = "<main>\n@if($visible)\n<p>{{  $first+$second }}</p>\n@else\n<p>Empty</p>\n@endif\n</main>\n";
        let parsed = ParsedTemplate::parse(source).unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join(".editorconfig"),
            "root = true\n[*.blade.php]\nindent_style = tab\nmax_line_length = 50\n",
        )
        .unwrap();
        let tabbed = Engine::load(&project.path().join("view.blade.php"), None).unwrap();

        for (engine, indent) in [(&Engine::with_defaults(), "    "), (&tabbed, "\t")] {
            let projection = TemplateProjection::from_parsed(&parsed, engine, false).unwrap();
            let rendered = format_projection(&projection, engine).unwrap();
            let expected = format!(
                "<main>\n{indent}@if ($visible)\n{indent}{indent}<p>{{{{ $first + $second }}}}</p>\n{indent}@else\n{indent}{indent}<p>Empty</p>\n{indent}@endif\n</main>\n"
            );

            assert_eq!(rendered, FormatResult::Formatted(expected.clone()));
            assert_eq!(format(&expected, engine).unwrap(), rendered);
        }
    }

    #[test]
    fn layout_checks_host_boundaries_after_a_successful_parse() {
        let engine = Engine::with_defaults();
        for source in [
            "@if($open)\n<div>\n@else\n<section>\n@endif\n</div>",
            "<script>\nconst value = 1\n@if($extend)\n+ 2\n@endif\n</script>",
            "@verbatim\n<div>\n@endverbatim\n</div>",
        ] {
            let parsed = ParsedTemplate::parse(source).unwrap();
            let reason = TemplateProjection::from_parsed(&parsed, &engine, false)
                .err()
                .expect("layout must preserve a block with ambiguous host boundaries");
            assert_eq!(
                format(source, &engine).unwrap(),
                FormatResult::Skipped(reason)
            );
        }
    }

    #[test]
    fn documented_blocks_share_oxc_layout_at_the_same_depth() {
        let source = concat!(
            "<article>\n",
            "@session('status')\n",
            "@context('canonical')\n",
            "@hasstack('sidebar')\n",
            "@fragment('content')\n",
            "<section><h2>A saved view</h2><p>The active view has content.</p></section>\n",
            "@endfragment\n",
            "@endif\n",
            "@endcontext\n",
            "@endsession\n",
            "</article>\n",
        );
        let engine = Engine::with_defaults();
        let mut equivalent = source
            .replace("@session('status')", "<div data-block=\"session\">")
            .replace("@context('canonical')", "<div data-block=\"context\">")
            .replace("@hasstack('sidebar')", "<div data-block=\"hasstack\">")
            .replace("@fragment('content')", "<div data-block=\"fragment\">");
        for closing in ["@endfragment", "@endif", "@endcontext", "@endsession"] {
            equivalent = equivalent.replace(closing, "</div>");
        }
        let mut expected = engine
            .format_html(&equivalent)
            .unwrap()
            .replace("<div data-block=\"session\">", "@session('status')")
            .replace("<div data-block=\"context\">", "@context('canonical')")
            .replace("<div data-block=\"hasstack\">", "@hasstack('sidebar')")
            .replace("<div data-block=\"fragment\">", "@fragment('content')");
        for closing in ["@endfragment", "@endif", "@endcontext", "@endsession"] {
            expected = expected.replacen("</div>", closing, 1);
        }
        let formatted = format(source, &engine).unwrap();
        assert_eq!(formatted, FormatResult::Formatted(expected.clone()));
        assert_eq!(format(&expected, &engine).unwrap(), formatted);
    }
}
