use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;
use std::sync::LazyLock;

use memchr::memmem;
use oxc_allocator::Allocator;
use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_formatter_htmlish::{HtmlishFormatOptions, HtmlishVariant, parse_for_format};
use oxc_htmlish_parser::{
    Dialect, Parser as HtmlParser,
    ast::{Content, Namespace, NodeId, NodeKind, Quote, Root},
};

use crate::ast::{
    AttributeKind, DirectiveEvent, ElementKind, RelatedDirective,
    grammar::space_before_arguments,
    has_ignore_file_marker,
    template::{
        BodyPart, BoundaryKind, BoundaryText, ChunkKind, ParsedTemplate, SourceLines,
        starts_section,
    },
};
use crate::engine::{Engine, MarkupContext};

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
mod raw_markup;
pub(crate) mod script;
pub(crate) use crate::ast::template::{has_blade_syntax, split_line};
pub(crate) use blade_only::{TextTemplate, text_template_for_path};
use component::{
    ComponentBindingsState, SlotTags, component_bindings_multiline, component_bindings_single_line,
    is_variable_name,
};
use embedded::{Language, Layout};
use inline::InlineProjection;
pub(crate) use inline::{MARKER as INLINE_MARKER, fragment_index};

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
    if let Some(projected) = SlotTags::project_if_unmatched(source)
        && let FormatResult::Formatted(formatted) = format_template(&projected.source, engine)?
        && let Some(restored) = projected.restore(&formatted)
    {
        return Ok(FormatResult::Formatted(restored));
    }
    match format_template(source, engine)? {
        FormatResult::Skipped(reason) => fallback::format(source, engine, reason),
        formatted => Ok(formatted),
    }
}

fn has_component_tag(text: &str) -> bool {
    static X_OPEN: LazyLock<memmem::Finder<'static>> = LazyLock::new(|| memmem::Finder::new("<x-"));
    static X_CLOSE: LazyLock<memmem::Finder<'static>> =
        LazyLock::new(|| memmem::Finder::new("</x-"));
    static LW_OPEN: LazyLock<memmem::Finder<'static>> =
        LazyLock::new(|| memmem::Finder::new("<livewire:"));
    static LW_CLOSE: LazyLock<memmem::Finder<'static>> =
        LazyLock::new(|| memmem::Finder::new("</livewire:"));
    let bytes = text.as_bytes();
    X_OPEN.find(bytes).is_some()
        || X_CLOSE.find(bytes).is_some()
        || LW_OPEN.find(bytes).is_some()
        || LW_CLOSE.find(bytes).is_some()
}

fn format_template(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    if !has_blade_syntax(source) && !has_component_tag(source) {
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
    let component = has_component_tag(source);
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
            Some(
                SourceLines::new(preamble)
                    .line(&preamble[preamble.len()..])
                    .unwrap_or(1),
            ),
        )));
    }
    let render = |parsed: &ParsedTemplate<'_>| {
        TemplateProjection::from_parsed(parsed, engine, component)
            .map(|projection| format_projection(&projection, engine))
    };
    let render_source = |adjacent_sections_are_declarations| {
        ParsedTemplate::parse(source, adjacent_sections_are_declarations)
            .map_err(|error| SkipReason::new(error.message, error.line))
            .and_then(|parsed| render(&parsed))
    };
    let result = render_source(false).or_else(|reason| {
        if source.lines().any(starts_section) {
            render_source(true)
        } else {
            Err(reason)
        }
    });
    match result {
        Ok(Ok(FormatResult::Formatted(body))) => Ok(with_preamble(body)),
        Ok(result) => result,
        Err(mut reason) => {
            if let Some(line) = &mut reason.line {
                *line += SourceLines::new(preamble)
                    .line(&preamble[preamble.len()..])
                    .unwrap_or(1)
                    - 1;
            }
            Ok(FormatResult::Skipped(reason))
        }
    }
}

fn format_projection(
    projection: &TemplateProjection<'_, '_>,
    engine: &Engine,
) -> io::Result<FormatResult> {
    // Blade supports explicitly self-closing HTML-shaped components.
    let variant = if projection.has_self_closing_html {
        HtmlishVariant::Xhtml
    } else {
        HtmlishVariant::Html
    };
    let alpine_fragments = projection.inline.alpine_fragments();
    let context = MarkupContext {
        alpine_fragments,
        skip_alpine: !projection.has_alpine,
        ..MarkupContext::default()
    };
    if let Some(ast) = &projection.ast_layout
        && let Some(html) = ast.source(&projection.html)
        && let Ok(formatted) = engine.format_markup(
            &html,
            variant,
            MarkupContext {
                layout: Some(ast),
                ..context
            },
        )
        && let Some(formatted) = crate::alpine::unwrap_blade_blocks(&formatted, alpine_fragments)
    {
        let formatted =
            component_bindings_multiline(&formatted, engine, projection.component_bindings_state)
                .unwrap_or(formatted);
        if let Some(restored) = projection.restore(&formatted, engine, &ast.fragments) {
            return Ok(FormatResult::Formatted(restored));
        }
    }
    let layout = engine.format_markup(&projection.html, variant, context);
    let formatted = match layout {
        Ok(formatted) => match crate::alpine::unwrap_blade_blocks(&formatted, alpine_fragments) {
            Some(formatted) => formatted,
            None => {
                return Ok(FormatResult::Skipped(SkipReason::new(
                    "could not restore Blade blocks in Alpine code",
                    None,
                )));
            }
        },
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(FormatResult::Skipped(SkipReason::new(
                "template could not be parsed as independent HTML fragments",
                None,
            )));
        }
        Err(error) => return Err(error),
    };
    let formatted =
        component_bindings_multiline(&formatted, engine, projection.component_bindings_state)
            .unwrap_or(formatted);
    match projection.restore(&formatted, engine, &[]) {
        Some(restored) => Ok(FormatResult::Formatted(restored)),
        None => Ok(FormatResult::Skipped(SkipReason::new(
            "could not restore the original Blade syntax boundaries",
            None,
        ))),
    }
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

const MARKER: &str = "blade-oxc-boundary";
const STYLE_RULE_MARKER: &str = "<!--blade-oxc-boundary-css-";
const SCRIPT_SOURCE_MARKER: &str = "data-bladefmt-src-";

static BOUNDARY_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(MARKER));
static INLINE_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(inline::MARKER));
static SCRIPT_SOURCE_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(SCRIPT_SOURCE_MARKER));

struct Boundary<'parsed, 'a> {
    line: Option<usize>,
    kind: BoundaryKind,
    text: &'parsed BoundaryText<'a>,
    marker: String,
    layout: Layout,
    blank_after: bool,
}

struct TemplateProjection<'parsed, 'a> {
    html: String,
    boundaries: Vec<Boundary<'parsed, 'a>>,
    inline: InlineProjection<'parsed, 'a>,
    style_rules: usize,
    has_self_closing_html: bool,
    has_alpine: bool,
    has_component_bindings: bool,
    component_bindings_state: ComponentBindingsState,
    ast_layout: Option<layout::Layout>,
    script_sources: Vec<String>,
}

impl<'parsed, 'a> TemplateProjection<'parsed, 'a> {
    fn from_parsed(
        parsed: &'parsed ParsedTemplate<'a>,
        engine: &Engine,
        component: bool,
    ) -> Result<Self, SkipReason> {
        let source = parsed.source;
        let source_bytes = source.as_bytes();
        if let Some(offset) = [
            BOUNDARY_MARKER_FINDER.find(source_bytes),
            INLINE_MARKER_FINDER.find(source_bytes),
            SCRIPT_SOURCE_MARKER_FINDER.find(source_bytes),
        ]
        .into_iter()
        .flatten()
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
            has_self_closing_html: false,
            has_alpine: false,
            has_component_bindings: false,
            component_bindings_state: ComponentBindingsState::None,
            ast_layout: None,
            script_sources: Vec::new(),
        };
        let (masked, masked_locations) = projection.lower(parsed);
        projection.has_supported_contexts(&masked, &masked_locations, engine)?;
        Ok(projection)
    }

    /// Visit each arm in source order and give Oxc the chunks between its
    /// directives. HTML and embedded code remain in their own languages.
    fn lower(&mut self, parsed: &ParsedTemplate<'_>) -> (String, Vec<(usize, Option<usize>)>) {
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
            writeln!(masked, "{}", boundary.marker).unwrap();
            writeln!(self.html, "{}", boundary.project()).unwrap();
            if boundary.blank_after {
                self.html.push('\n');
            }
        }
        (masked, locations)
    }

    /// Names the innermost element still open at a rejected end tag, and the
    /// directive that ends its branch first.
    fn unclosed_element_hint(
        &self,
        masked: &str,
        end_tag_offset: usize,
        location: impl Fn(usize) -> Option<usize>,
    ) -> Option<String> {
        let before_end_tag = masked.get(..end_tag_offset)?;
        let allocator = Allocator::default();
        let parsed = parse_for_format(
            &allocator,
            before_end_tag,
            &HtmlishFormatOptions {
                variant: HtmlishVariant::Xhtml,
                ..HtmlishFormatOptions::default()
            },
        )
        .ok()?;
        let open_element = parsed
            .root
            .nodes
            .iter()
            .rev()
            .find_map(|node| match &node.kind {
                NodeKind::Element(element)
                    if element.end_tag.is_none()
                        && !element.void
                        && !element.self_closing
                        && node.span.end as usize == before_end_tag.len() =>
                {
                    Some(element)
                }
                _ => None,
            })?;
        let raw_name = open_element.name.slice(parsed.source);
        if raw_name.contains(MARKER) {
            return None;
        }
        let name: Cow<'_, str> = if raw_name.contains(inline::MARKER) {
            let restored = self.inline.restore_raw(raw_name);
            if restored.contains(inline::MARKER)
                || restored.contains(['\r', '\n'])
                || restored.len() > 80
            {
                return None;
            }
            Cow::Owned(restored)
        } else {
            Cow::Borrowed(raw_name)
        };
        let element_start = open_element.start_tag.start as usize;
        let element = match location(element_start) {
            Some(line) => format!("`<{name}>` opened on line {line}"),
            None => format!("`<{name}>`"),
        };
        let marker_offsets: Vec<_> = self
            .boundaries
            .iter()
            .map(|boundary| masked.find(&boundary.marker))
            .collect();
        let branch_end = self
            .boundaries
            .iter()
            .zip(&marker_offsets)
            .find(|(boundary, offset)| {
                let (BoundaryKind::Switch(related) | BoundaryKind::Close(related)) = boundary.kind
                else {
                    return false;
                };
                let opened_before_element = marker_offsets
                    .get(related.opening)
                    .copied()
                    .flatten()
                    .is_some_and(|opening| opening < element_start);
                opened_before_element
                    && offset
                        .is_some_and(|offset| (element_start..end_tag_offset).contains(&offset))
            });
        let Some((boundary, _)) = branch_end else {
            return Some(format!("{element} is still open"));
        };
        let directive = boundary.directive_source().map_or_else(
            || "the end of its Blade branch".to_owned(),
            |source| format!("`{source}`"),
        );
        Some(match boundary.line {
            Some(line) => format!("{element} is not closed before {directive} on line {line}"),
            None => format!("{element} is not closed before {directive}"),
        })
    }

    fn has_supported_contexts(
        &mut self,
        masked: &str,
        locations: &[(usize, Option<usize>)],
        engine: &Engine,
    ) -> Result<(), SkipReason> {
        let php = &engine.php;
        let issue = |line| {
            SkipReason::new(
                "Blade syntax is in an unsupported HTML, attribute, script, or style context",
                line,
            )
        };
        let allocator = Allocator::default();
        let location = |offset: usize| {
            locations
                .get(
                    locations
                        .partition_point(|(start, _)| *start <= offset)
                        .checked_sub(1)?,
                )
                .and_then(|(_, line)| *line)
        };
        let parsed = parse_for_format(
            &allocator,
            masked,
            &HtmlishFormatOptions {
                variant: HtmlishVariant::Xhtml,
                ..HtmlishFormatOptions::default()
            },
        )
        .map_err(|error| {
            let label = error
                .labels
                .first()
                .map(|label| (label.offset() as usize, label.len() as usize));
            let snippet = label
                .and_then(|(offset, len)| masked.get(offset..offset + len))
                .filter(|text| !text.contains(MARKER))
                .map(|text| {
                    if text.contains(inline::MARKER) {
                        Cow::Owned(self.inline.restore_raw(text))
                    } else {
                        Cow::Borrowed(text)
                    }
                })
                .filter(|text| {
                    text.len() <= 80
                        && !text.contains(['\r', '\n'])
                        && !text.contains(inline::MARKER)
                });
            let mut message = html_error_message(&error.to_string(), snippet.as_deref());
            if let Some((offset, _)) = label
                && error.to_string().contains("unexpected end tag")
                && let Some(hint) = self.unclosed_element_hint(masked, offset, location)
            {
                write!(message, ": {hint}").unwrap();
            }
            SkipReason::new(message, label.and_then(|(offset, _)| location(offset)))
        })?;
        // Every sentinel must be a whole HTML comment in normal markup. In
        // particular, a sentinel in an attribute, comment, script, or style
        // will not be a comment node of its own.
        let mut parents = Vec::with_capacity(self.boundaries.len());
        let mut style_rules = 0;
        let mut embedded_bodies = Vec::new();
        let mut replacements = Vec::new();
        let mut boundary_deltas = Vec::new();
        for node in &parsed.root.nodes {
            if let NodeKind::Element(element) = &node.kind
                && element.namespace == Namespace::Html
                && element.self_closing
                && !element.void
            {
                self.has_self_closing_html = true;
            }
            if let NodeKind::Text(_) = node.kind
                && let Some(parent) = node.parent
                && let NodeKind::Element(element) = &parsed.root[parent].kind
                && matches!(element.key, "script" | "style")
                && matches!(element.namespace, Namespace::Html | Namespace::Svg)
            {
                let text = node.span.slice(parsed.source);
                let style_rule_count = if element.key == "style" {
                    let count = text.matches(STYLE_RULE_MARKER).count();
                    style_rules += count;
                    count
                } else {
                    0
                };
                if text.matches(MARKER).count() > style_rule_count {
                    let language = if element.key == "script" {
                        inline::script_type(element, parsed.source, true).map(Language::Script)
                    } else {
                        embedded::style_variant(element, parsed.source).map(Language::Style)
                    };
                    let boundary_line = self
                        .boundaries
                        .get(parents.len())
                        .and_then(|boundary| boundary.line);
                    let Some(language) = language else {
                        return Err(SkipReason::new(
                            format!(
                                "unsupported language for Blade directives in <{}>",
                                element.key
                            ),
                            boundary_line,
                        ));
                    };
                    let first = self
                        .boundaries
                        .get(parents.len())
                        .map(|boundary| boundary.marker.clone());
                    let first_replacement = replacements.len();
                    let Some(body) = embedded::project(
                        text,
                        language,
                        &mut self.boundaries,
                        &mut parents,
                        parent,
                        &mut replacements,
                    ) else {
                        return Err(SkipReason::new(
                            format!(
                                "Blade boundaries split unsupported code in <{}>",
                                element.key
                            ),
                            boundary_line,
                        ));
                    };
                    if matches!(language, Language::Script(_)) {
                        if let Some(attribute) = element.attributes.iter().find(|attribute| {
                            attribute.value.is_some()
                                && attribute
                                    .name
                                    .slice(parsed.source)
                                    .eq_ignore_ascii_case("src")
                        }) {
                            let Some((prefix, _)) =
                                first.as_deref().and_then(|marker| text.split_once(marker))
                            else {
                                return Err(issue(location(node.span.start as usize)));
                            };
                            let tag = element.start_tag.slice(parsed.source);
                            let name = attribute.name.slice(parsed.source);
                            let start = (attribute.name.start - element.start_tag.start) as usize;
                            let mut temporary = tag.to_owned();
                            let id = self.script_sources.len();
                            temporary.replace_range(
                                start..start + name.len(),
                                &format!("{SCRIPT_SOURCE_MARKER}{id}"),
                            );
                            let (before, after) = &mut replacements[first_replacement];
                            *before = format!("{tag}{prefix}{before}");
                            *after = format!("{temporary}{prefix}{after}");
                            self.script_sources.push(name.to_owned());
                        }
                    }
                    embedded_bodies.push((parent, body));
                }
            }
            if let NodeKind::Element(element) = &node.kind {
                let tag = element.name.slice(parsed.source);
                let owner = ElementKind::classify(tag);
                let dotted_fallback = element.self_closing && tag.contains('.');
                for attribute in &element.attributes {
                    let name = attribute.name.slice(parsed.source);
                    let kind = owner.attribute(name);
                    if let AttributeKind::Alpine(alpine_kind) = kind
                        && let Some(value) = attribute.value
                        && value.quote != Quote::None
                        && (alpine_kind == crate::ast::Alpine::For
                            || !crate::alpine::is_canonical_simple_js_expr(
                                value.span.slice(parsed.source),
                            ))
                    {
                        self.has_alpine = true;
                    }
                    if kind == AttributeKind::BladeBinding && owner.is_component() {
                        if let Some(variable) = name.strip_prefix(":$") {
                            if attribute.value.is_some() || !is_variable_name(variable) {
                                return Err(SkipReason::new(
                                    format!("ambiguous component binding `{name}`"),
                                    location(attribute.name.start as usize),
                                ));
                            }
                        } else if attribute.value.is_none() {
                            return Err(SkipReason::new(
                                format!("ambiguous component binding `{name}`"),
                                location(attribute.name.start as usize),
                            ));
                        } else {
                            self.has_component_bindings = true;
                        }
                    } else if dotted_fallback
                        && kind == AttributeKind::UnknownBinding
                        && attribute.value.is_some()
                    {
                        self.has_component_bindings = true;
                    }
                }
            }
            if !matches!(node.kind, NodeKind::Comment(_)) {
                continue;
            }
            let comment = node.span.slice(parsed.source);
            if comment.len() < MARKER.len()
                || BOUNDARY_MARKER_FINDER.find(comment.as_bytes()).is_none()
            {
                continue;
            }
            let Some(boundary) = self.boundaries.get_mut(parents.len()) else {
                return Err(issue(location(node.span.start as usize)));
            };
            let Some(parent) = node.parent else {
                return Err(issue(location(node.span.start as usize)));
            };
            if comment != boundary.marker {
                return Err(issue(location(node.span.start as usize)));
            }
            if !normal_markup_context(parsed.root, parent, true) {
                return Err(issue(boundary.line));
            }

            let opening = related_opening(boundary.kind);
            if !record_parent(boundary, &mut parents, parent) {
                let line = boundary.line;
                let current = boundary.directive_source().map(str::to_owned);
                let opener_boundary = opening.and_then(|index| self.boundaries.get(index));
                let opener = opener_boundary.and_then(Boundary::directive_source);
                let opener_line = opener_boundary.and_then(|boundary| boundary.line);
                let open_parent = opening.and_then(|index| parents.get(index).copied());
                let element_note =
                    crossing_element_note(parsed.root, parsed.source, &self.inline, open_parent, parent, location);
                let message = match opener {
                    Some(opener) => {
                        let opener_ref = match opener_line {
                            Some(opener_line) => format!("`{opener}` (line {opener_line})"),
                            None => format!("`{opener}`"),
                        };
                        let current_ref = match current {
                            Some(current) => format!("`{current}`"),
                            None => "this directive".to_owned(),
                        };
                        match element_note {
                            Some(note) => format!(
                                "Blade branches cross HTML tag boundaries; {opener_ref} and {current_ref} are in different HTML elements ({note})"
                            ),
                            None => format!(
                                "Blade branches cross HTML tag boundaries; {opener_ref} and {current_ref} are in different HTML elements"
                            ),
                        }
                    }
                    None => "Blade branches cross HTML tag boundaries".to_owned(),
                };
                return Err(SkipReason::new(message, line));
            }
            if !matches!(boundary.kind, BoundaryKind::Literal) {
                let layout = match &parsed.root[parent].kind {
                    NodeKind::Element(element) if element.namespace == Namespace::Svg => {
                        Layout::Svg
                    }
                    _ if !normal_markup_context(parsed.root, parent, false) => Layout::Phrasing,
                    _ => Layout::Markup,
                };
                if !matches!(layout, Layout::Markup) {
                    let markup = boundary.project();
                    boundary.layout = layout;
                    replacements.push((markup, boundary.project()));
                }
                match boundary.kind {
                    BoundaryKind::Open | BoundaryKind::OpenCase { .. } => {
                        boundary_deltas.push((node.span.start as usize, 1));
                    }
                    BoundaryKind::Close(_) => {
                        boundary_deltas.push((node.span.start as usize, -1));
                    }
                    _ => {}
                }
            }
        }
        let validated = match self
            .inline
            .validate(parsed.root, parsed.source, &embedded_bodies)
        {
            Ok(validated)
                if parents.len() == self.boundaries.len() && style_rules == self.style_rules =>
            {
                validated
            }
            Ok(_) => {
                let line = self
                    .boundaries
                    .get(parents.len())
                    .and_then(|boundary| boundary.line);
                return Err(issue(line));
            }
            Err((offset, message)) => {
                if let Some(offset) = self
                    .inline
                    .unquoted_block_directive(parsed.root, parsed.source)
                {
                    return Err(SkipReason::new(
                        "Blade block directive in an unquoted attribute value; quote the value",
                        location(offset),
                    ));
                }
                return Err(SkipReason::new(message, offset.and_then(location)));
            }
        };
        self.inline.use_validated(validated);
        if !replacements.is_empty() {
            let mut html = String::with_capacity(self.html.len());
            let mut remaining = self.html.as_str();
            for (markup, script) in replacements {
                let Some((before, after)) = remaining.split_once(&markup) else {
                    return Err(issue(None));
                };
                html.push_str(before);
                html.push_str(&script);
                remaining = after;
            }
            html.push_str(remaining);
            self.html = html;
        }
        if let Some(html) = self.inline.measure_at_depth(
            &self.html,
            parsed.source,
            parsed.root,
            &boundary_deltas,
            php,
        ) {
            self.html = html;
        }
        if self.inline.is_empty() && !self.has_component_bindings {
            if !self.inline.check_protected_markers(&self.html) {
                return Err(issue(None));
            }
            return Ok(());
        }
        let html_allocator = Allocator::default();
        let can_reuse_parsed =
            self.boundaries.is_empty() && self.style_rules == 0 && self.html == parsed.source;
        let parsed_html_owned = if can_reuse_parsed {
            None
        } else {
            HtmlParser::new(&html_allocator, &self.html, Dialect::Xhtml)
                .parse()
                .ok()
        };
        let mut parsed_html: Option<&Root<'_>> = if can_reuse_parsed {
            Some(parsed.root)
        } else {
            parsed_html_owned.as_ref()
        };
        let Some(root) = parsed_html else {
            return Err(issue(None));
        };
        let Some(protected) = self.inline.protect_literals_with_root(&self.html, root) else {
            return Err(issue(None));
        };
        if let Some(html) = protected {
            self.html = html;
            parsed_html = None;
        }
        if self.inline.has_directives() {
            let sep_allocator = Allocator::default();
            let separated = if let Some(root) = parsed_html {
                self.inline
                    .separate_attribute_names_with_root(&self.html, root)
            } else {
                HtmlParser::new(&sep_allocator, &self.html, Dialect::Xhtml)
                    .parse()
                    .ok()
                    .and_then(|root| {
                        self.inline
                            .separate_attribute_names_with_root(&self.html, &root)
                    })
            };
            if let Some(html) = separated {
                self.html = html;
                self.has_alpine = true;
                self.has_component_bindings = true;
                parsed_html = None;
            }
        }
        if self.has_component_bindings {
            let bind_allocator = Allocator::default();
            let (bound, state) = if let Some(root) = parsed_html {
                component_bindings_single_line(&self.html, root, engine)
            } else {
                HtmlParser::new(&bind_allocator, &self.html, Dialect::Xhtml)
                    .parse()
                    .ok()
                    .map_or((None, ComponentBindingsState::MayWrap), |root| {
                        component_bindings_single_line(&self.html, &root, engine)
                    })
            };
            self.component_bindings_state = state;
            if let Some(html) = bound {
                self.html = html;
                parsed_html = None;
            }
        }
        if self.inline.has_echoes() {
            let layout_allocator = Allocator::default();
            self.ast_layout = if let Some(root) = parsed_html {
                self.inline.ast_layout_with_root(&self.html, root, engine)
            } else {
                HtmlParser::new(&layout_allocator, &self.html, Dialect::Xhtml)
                    .parse()
                    .ok()
                    .and_then(|root| self.inline.ast_layout_with_root(&self.html, &root, engine))
            };
        }
        Ok(())
    }

    fn restore(&self, html: &str, engine: &Engine, rendered: &[usize]) -> Option<String> {
        self.inline.check_script_escapes(html)?;
        let php = &engine.php;
        let newline = if html.contains("\r\n") {
            "\r\n"
        } else if html.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        let html = self
            .inline
            .restore_quotes(html, engine, newline, rendered)?;
        if self.boundaries.is_empty() {
            if BOUNDARY_MARKER_FINDER.find(html.as_bytes()).is_some() {
                return None;
            }
            if self.script_sources.is_empty() {
                return self.inline.restore(&html, engine, newline, rendered);
            }
            let mut blade = html.into_owned();
            restore_script_sources(&mut blade, &self.script_sources)?;
            return self.inline.restore(&blade, engine, newline, rendered);
        }
        let mut rest = html.as_ref();
        let mut blade = String::with_capacity(html.len());
        let mut wrappers = Vec::new();

        for boundary in &self.boundaries {
            let (open_wrapper, _) = boundary.layout.wrapper();
            let preceding_indent =
                if let BoundaryKind::Switch(RelatedDirective { previous, .. }) = boundary.kind {
                    let marker = end_marker(previous);
                    let marker = boundary.layout_marker(&marker);
                    let (body_indent, _) =
                        copy_to_marker(&mut rest, &marker, None, true, newline, &mut blade)?;
                    let (indent, expected_body_indent) = wrappers.pop()?;
                    if body_indent != expected_body_indent
                        || !boundary
                            .layout
                            .closes(take_line(&mut rest, newline)?.strip_prefix(indent)?)
                    {
                        return None;
                    }
                    Some(indent)
                } else {
                    None
                };

            let opens = matches!(
                boundary.kind,
                BoundaryKind::Open | BoundaryKind::OpenCase { .. } | BoundaryKind::Switch(_)
            );
            let (marker_indent, wrapper_indent) = copy_to_marker(
                &mut rest,
                &boundary.layout_marker(&boundary.marker),
                opens.then_some(open_wrapper),
                matches!(boundary.kind, BoundaryKind::Close(_)),
                newline,
                &mut blade,
            )?;
            let indent = match boundary.kind {
                BoundaryKind::Open | BoundaryKind::OpenCase { .. } | BoundaryKind::Switch(_) => {
                    let indent = wrapper_indent?;
                    if !is_deeper_indent(marker_indent, indent)
                        || preceding_indent.is_some_and(|previous| previous != indent)
                    {
                        return None;
                    }
                    wrappers.push((indent, marker_indent));
                    indent
                }
                BoundaryKind::Close(_) => {
                    let (indent, body_indent) = wrappers.pop()?;
                    if marker_indent != body_indent
                        || !boundary
                            .layout
                            .closes(take_line(&mut rest, newline)?.strip_prefix(indent)?)
                    {
                        return None;
                    }
                    indent
                }
                BoundaryKind::Literal => marker_indent,
            };
            if matches!(boundary.text, BoundaryText::Omitted) {
                continue;
            }
            blade.push_str(indent);
            let mut last_separator = newline;
            match boundary.text {
                BoundaryText::Line(text) => {
                    blade.push_str(text);
                }
                BoundaryText::Comment { source, body } => {
                    if body.contains(['\r', '\n']) {
                        let before = if body.starts_with(char::is_whitespace) {
                            ""
                        } else {
                            " "
                        };
                        let after = if body.ends_with(char::is_whitespace) {
                            ""
                        } else {
                            " "
                        };
                        blade.push_str("{{--");
                        write!(blade, "{before}{body}{after}").unwrap();
                        blade.push_str("--}}");
                    } else {
                        blade.push_str(source);
                    }
                }
                BoundaryText::BareCustomDirective(text) => blade.push_str(text),
                BoundaryText::Omitted => unreachable!(),
                BoundaryText::Protected {
                    opening,
                    separator,
                    body,
                    closing,
                    last_separator: source_separator,
                    ..
                } => {
                    blade.push_str(opening);
                    blade.push_str(separator);
                    blade.push_str(body);
                    if let Some(closing) = closing {
                        blade.push_str(indent);
                        blade.push_str(closing);
                    } else if !source_separator.is_empty() {
                        last_separator = source_separator;
                    }
                }
                BoundaryText::Directive {
                    leading,
                    source,
                    directive,
                    suffix,
                } => {
                    if directive.arguments.is_empty() {
                        blade.push_str(source);
                    } else {
                        if let Some(leading) = leading {
                            let formatted = php.arguments(
                                &leading.keyword,
                                leading.arguments,
                                indent,
                                newline,
                            )?;
                            if formatted.contains(newline) {
                                return None;
                            }
                            blade.push_str(leading.prefix());
                            blade.push_str(&formatted);
                            blade.push(' ');
                        }
                        let name = directive.name;
                        let keyword = &directive.keyword;
                        let arguments = directive.arguments;
                        let prefix = directive.prefix();
                        if space_before_arguments(keyword) {
                            write!(blade, "@{name} ").unwrap();
                        } else if prefix.contains(['\r', '\n']) {
                            write!(blade, "@{name}").unwrap();
                        } else {
                            blade.push_str(prefix);
                        }
                        match php.arguments(keyword, arguments, indent, newline) {
                            Some(formatted) => blade.push_str(&formatted),
                            None if arguments.contains(['\r', '\n']) => {
                                return None;
                            }
                            None => blade.push_str(arguments),
                        }
                        blade.push_str(suffix);
                    }
                }
                BoundaryText::Php { open, code, close } => {
                    let depth = php.depth(indent) + usize::from(open.starts_with('@'));
                    let body = if code.trim().is_empty() {
                        Some(String::new())
                    } else {
                        php.block(code, depth, newline)
                    };
                    if !code.contains(['\r', '\n'])
                        && body.as_deref().is_none_or(|body| !body.contains(newline))
                    {
                        blade.push_str(open);
                        blade.push_str(code);
                        blade.push_str(close);
                        blade.push_str(newline);
                        continue;
                    }
                    blade.push_str(open);
                    blade.push_str(newline);
                    let body = body?;
                    if !body.is_empty() {
                        blade.push_str(&body);
                        blade.push_str(newline);
                    }
                    blade.push_str(indent);
                    blade.push_str(close);
                }
                BoundaryText::Echo(echo) => {
                    blade.push_str(&echo.format(engine, indent, newline)?);
                }
                BoundaryText::AdjacentPhp(tags) => {
                    for tag in tags {
                        blade.push_str(tag.gap);
                        blade.push_str(tag.open);
                        let multiline = tag.code.contains(['\r', '\n']);
                        if multiline {
                            let body = php.block(tag.code, php.depth(indent), newline)?;
                            blade.push_str(newline);
                            if !body.is_empty() {
                                blade.push_str(&body);
                                blade.push_str(newline);
                            }
                            blade.push_str(indent);
                        } else if let Some(body) = php
                            .block(tag.code, 0, newline)
                            .or_else(|| php.block(&format!("{};", tag.code), 0, newline))
                            && !body.contains(newline)
                        {
                            blade.push(' ');
                            blade.push_str(&body);
                            if !body.is_empty() {
                                blade.push(' ');
                            }
                        } else {
                            blade.push_str(tag.code);
                        }
                        blade.push_str(tag.close);
                    }
                }
            }
            blade.push_str(last_separator);
        }
        if !rest.is_empty() {
            if BOUNDARY_MARKER_FINDER.find(rest.as_bytes()).is_some() {
                return None;
            }
            blade.push_str(rest);
        } else if !html.ends_with(newline) && blade.ends_with(['\r', '\n']) {
            let ending = if blade.ends_with("\r\n") { 2 } else { 1 };
            blade.truncate(blade.len() - ending);
        }
        if !self.script_sources.is_empty() {
            restore_script_sources(&mut blade, &self.script_sources)?;
        }
        self.inline.restore(&blade, engine, newline, rendered)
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
        let (open, close) = self.layout.wrapper();
        let marker = self.layout_marker(&self.marker);
        match self.kind {
            BoundaryKind::Open | BoundaryKind::OpenCase { .. } => format!("{open}\n{marker}"),
            BoundaryKind::Switch(RelatedDirective { previous, .. }) => {
                let end = end_marker(previous);
                let end = self.layout_marker(&end);
                format!("{end}\n{close}\n{open}\n{marker}")
            }
            BoundaryKind::Close(_) => format!("{marker}\n{close}"),
            BoundaryKind::Literal => marker.into_owned(),
        }
    }
}

// Parser spans index the projected HTML, so name the source text instead.
fn html_error_message(error: &str, snippet: Option<&str>) -> String {
    let error = error
        .rsplit_once(" at ")
        .filter(|(_, span)| {
            span.split_once("..").is_some_and(|(start, end)| {
                [start, end]
                    .iter()
                    .all(|offset| offset.parse::<usize>().is_ok())
            })
        })
        .map_or(error, |(message, _)| message);
    let error = error.strip_prefix("Syntax error: ").unwrap_or(error);
    match snippet {
        Some(snippet) if !snippet.trim().is_empty() => {
            format!(
                "template HTML could not be parsed: {error} `{}`",
                snippet.trim()
            )
        }
        _ => format!("template HTML could not be parsed: {error}"),
    }
}

fn crossing_element_note(
    root: &Root<'_>,
    source: &str,
    inline: &InlineProjection<'_, '_>,
    open_parent: Option<NodeId>,
    current_parent: NodeId,
    location: impl Fn(usize) -> Option<usize>,
) -> Option<String> {
    let format_tag = |id: NodeId| -> Option<(String, Option<usize>)> {
        let NodeKind::Element(element) = &root[id].kind else {
            return None;
        };
        let raw_name = element.name.slice(source);
        if raw_name.contains(MARKER) {
            return None;
        }
        let name = if raw_name.contains(inline::MARKER) {
            let restored = inline.restore_raw(raw_name);
            if restored.contains(inline::MARKER)
                || restored.contains(['\r', '\n'])
                || restored.len() > 80
            {
                return None;
            }
            restored
        } else {
            raw_name.to_owned()
        };
        Some((name, location(element.start_tag.start as usize)))
    };
    let mut ancestor = current_parent;
    let is_descendant = open_parent.is_some_and(|open| {
        while ancestor != NodeId::DOCUMENT {
            if ancestor == open {
                return true;
            }
            ancestor = root[ancestor].parent.unwrap_or(NodeId::DOCUMENT);
        }
        open == NodeId::DOCUMENT && current_parent != NodeId::DOCUMENT
    });
    if is_descendant && let Some((name, line)) = format_tag(current_parent) {
        return Some(match line {
            Some(line) => format!("`<{name}>` opened on line {line} is still open"),
            None => format!("`<{name}>` is still open"),
        });
    }
    if let Some(open) = open_parent
        && let Some((name, line)) = format_tag(open)
    {
        return Some(match line {
            Some(line) => format!("`<{name}>` opened on line {line} was closed inside this branch"),
            None => format!("`<{name}>` was closed inside this branch"),
        });
    }
    None
}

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
                "pre"
                    | "listing"
                    | "xmp"
                    | "plaintext"
                    | "iframe"
                    | "noembed"
                    | "noframes"
            )
        {
            return false;
        }
        ancestor = node.parent.expect("non-document node has a parent");
    }
    true
}

fn normal_markup_context(root: &Root<'_>, ancestor: NodeId, allow_paragraph: bool) -> bool {
    markup_context(root, ancestor, allow_paragraph, true)
}

fn restore_script_sources(blade: &mut String, script_sources: &[String]) -> Option<()> {
    for (index, name) in script_sources.iter().enumerate() {
        let marker = format!("{SCRIPT_SOURCE_MARKER}{index}=\"");
        let mut matches = blade.match_indices(&marker);
        let (start, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        blade.replace_range(start..start + marker.len() - 2, name);
    }
    Some(())
}

fn find_newline(text: &str, newline: &str) -> Option<usize> {
    if newline.len() == 1 {
        memchr::memchr(newline.as_bytes()[0], text.as_bytes())
    } else {
        text.find(newline)
    }
}

fn rfind_newline(text: &str, newline: &str) -> Option<usize> {
    if newline.len() == 1 {
        memchr::memrchr(newline.as_bytes()[0], text.as_bytes())
    } else {
        text.rfind(newline)
    }
}

fn take_line<'a>(rest: &mut &'a str, newline: &str) -> Option<&'a str> {
    if rest.is_empty() {
        return None;
    }
    match find_newline(rest, newline) {
        Some(pos) => {
            let line = &rest[..pos];
            *rest = &rest[pos + newline.len()..];
            Some(line)
        }
        None => Some(std::mem::take(rest)),
    }
}

fn copy_to_marker<'a>(
    rest: &mut &'a str,
    marker: &str,
    wrapper_open: Option<&str>,
    trim_trailing_blank: bool,
    newline: &str,
    output: &mut String,
) -> Option<(&'a str, Option<&'a str>)> {
    let bytes = rest.as_bytes();
    let needle = marker.as_bytes();
    let mut search_from = 0;
    let (line_start, marker_indent, next_rest) = loop {
        let rel = memmem::find(&bytes[search_from..], needle)?;
        let pos = search_from + rel;
        let line_start = rfind_newline(&rest[..pos], newline).map_or(0, |nl| nl + newline.len());
        let after = pos + marker.len();
        let line_ends = after == rest.len() || rest[after..].starts_with(newline);
        if line_ends
            && bytes[line_start..pos]
                .iter()
                .all(|&b| b == b' ' || b == b'\t')
        {
            let next_rest = if after == rest.len() {
                ""
            } else {
                &rest[after + newline.len()..]
            };
            break (line_start, &rest[line_start..pos], next_rest);
        }
        search_from = pos + 1;
    };
    let (prefix_end, wrapper_indent) = if let Some(open) = wrapper_open {
        let prev_end = line_start.checked_sub(newline.len())?;
        let prev_start =
            rfind_newline(&rest[..prev_end], newline).map_or(0, |nl| nl + newline.len());
        let prev_line = &rest[prev_start..prev_end];
        (prev_start, Some(prev_line.strip_suffix(open)?))
    } else {
        (line_start, None)
    };
    let mut prefix = &rest[..prefix_end];
    if trim_trailing_blank {
        while !prefix.is_empty() {
            let without_nl = &prefix[..prefix.len() - newline.len()];
            let last_start =
                rfind_newline(without_nl, newline).map_or(0, |nl| nl + newline.len());
            if without_nl[last_start..].trim().is_empty() {
                prefix = &prefix[..last_start];
            } else {
                break;
            }
        }
    }
    if prefix.len() >= MARKER.len() && BOUNDARY_MARKER_FINDER.find(prefix.as_bytes()).is_some() {
        return None;
    }
    output.push_str(prefix);
    *rest = next_rest;
    Some((marker_indent, wrapper_indent))
}

fn is_deeper_indent(child: &str, parent: &str) -> bool {
    child.strip_prefix(parent).is_some_and(|extra| {
        !extra.is_empty() && extra.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
    })
}

#[cfg(test)]
mod ast_tests {
    use super::*;

    #[test]
    fn typed_echoes_reach_layout_before_text_is_printed() {
        let engine = Engine::with_defaults();
        let source = r#"<main><x-demo label='{{ "Hi $name" }}' /><p>Hi, {{ $name }}!</p></main>"#;
        let parsed = ParsedTemplate::parse(source, false).unwrap();
        let projection = TemplateProjection::from_parsed(&parsed, &engine, true).unwrap();
        let ast = projection
            .inline
            .ast_layout(&projection.html, &engine)
            .unwrap();
        let input = ast.source(&projection.html).unwrap();
        assert_eq!(ast.fragments, [0, 1]);
        let printed = engine
            .format_markup(
                &input,
                HtmlishVariant::Xhtml,
                MarkupContext {
                    layout: Some(&ast),
                    ..MarkupContext::default()
                },
            )
            .unwrap();
        assert!(printed.contains(r#"label='{{ "Hi $name" }}'"#));
        assert!(printed.contains("Hi, {{ $name }}!"));
        assert!(!printed.contains("bFmt"));
        assert_eq!(
            projection
                .restore(&printed, &engine, &ast.fragments)
                .as_deref(),
            Some(printed.as_str()),
        );
    }

    #[test]
    fn typed_attribute_preserves_the_original_when_both_delimiters_are_used() {
        let engine = Engine::with_defaults();
        let source = r#"<x-demo label='{{ "Hi $name's" }}' />"#;
        let parsed = ParsedTemplate::parse(source, false).unwrap();
        let projection = TemplateProjection::from_parsed(&parsed, &engine, true).unwrap();
        let ast = projection
            .inline
            .ast_layout(&projection.html, &engine)
            .unwrap();
        let input = ast.source(&projection.html).unwrap();
        assert_eq!(ast.fragments, [0]);
        let printed = engine
            .format_markup(
                &input,
                HtmlishVariant::Xhtml,
                MarkupContext {
                    layout: Some(&ast),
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
        let parsed = ParsedTemplate::parse(source, false).unwrap();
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
            let parsed = ParsedTemplate::parse(source, false).unwrap();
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
