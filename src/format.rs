use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io;

use oxc_allocator::Allocator;
use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_formatter_htmlish::{HtmlishFormatOptions, HtmlishVariant, parse_for_format};
use oxc_htmlish_parser::ast::{Content, Namespace, NodeId, NodeKind, Root};

use crate::engine::Engine;
use crate::php::{block_end, condition_end, has_multiple_arguments};

mod comments;
mod component;
mod embedded;
use comments::standalone_comment;
mod inline;
mod paired_tags;
mod raw_markup;
use component::{component_bindings, is_component, is_variable_name};
use embedded::{Language, Layout};
use inline::InlineProjection;
pub(crate) use inline::MARKER as INLINE_MARKER;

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
    fn new(message: impl Into<String>, line: Option<usize>) -> Self {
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

// Projection slices borrow the original source. Synthetic boundaries (such as
// an implicit @break) have no source location. Index once for large templates.
struct SourceLines<'a> {
    source: &'a str,
    starts: Vec<usize>,
}

impl<'a> SourceLines<'a> {
    fn new(source: &'a str) -> Self {
        let mut starts = vec![0];
        for (index, byte) in source.bytes().enumerate() {
            if byte == b'\n' || (byte == b'\r' && source.as_bytes().get(index + 1) != Some(&b'\n'))
            {
                starts.push(index + 1);
            }
        }
        Self { source, starts }
    }

    fn line(&self, fragment: &str) -> Option<usize> {
        let offset = (fragment.as_ptr() as usize).checked_sub(self.source.as_ptr() as usize)?;
        if offset.checked_add(fragment.len())? > self.source.len() {
            return None;
        }
        Some(self.starts.partition_point(|start| *start <= offset))
    }
}

pub fn format(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    let result = format_template(source, engine)?;
    if matches!(result, FormatResult::Skipped(_))
        && let Some(projection) = raw_markup::Projection::from_source(source)
        && let FormatResult::Formatted(formatted) = format_template(&projection.source, engine)?
        && let Some(restored) = projection.restore(&formatted)
    {
        return Ok(FormatResult::Formatted(restored));
    }
    if matches!(result, FormatResult::Skipped(_))
        && let Some(projection) = component::SlotTags::project(source, &engine.component_prefixes)
        && let FormatResult::Formatted(formatted) = format_template(&projection.source, engine)?
        && let Some(restored) = projection.restore(&formatted)
    {
        return Ok(FormatResult::Formatted(restored));
    }
    if matches!(result, FormatResult::Skipped(_))
        && let Some(projection) = paired_tags::project(source)
        && let FormatResult::Formatted(formatted) = format_template(&projection.source, engine)?
        && let Some(restored) = projection.restore(&formatted)
    {
        return Ok(FormatResult::Formatted(restored));
    }
    Ok(result)
}

fn format_template(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    let has_component = |text: &str| {
        engine.component_prefixes.iter().any(|prefix| {
            !prefix.is_empty()
                && (text.contains(&format!("<{prefix}")) || text.contains(&format!("</{prefix}")))
        })
    };
    if !has_blade_syntax(source) && !has_component(source) {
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
    let component = has_component(source);
    if !preamble.is_empty() && !has_blade_syntax(source) && !component {
        return engine.format_html(source).map(with_preamble);
    }
    let projection =
        TemplateProjection::from_source(source, engine, component, false).or_else(|reason| {
            if source.lines().any(starts_section) {
                TemplateProjection::from_source(source, engine, component, true)
            } else {
                Err(reason)
            }
        });
    let projection = match projection {
        Ok(projection) => projection,
        Err(mut reason) => {
            if let Some(line) = &mut reason.line {
                *line += SourceLines::new(preamble)
                    .line(&preamble[preamble.len()..])
                    .unwrap_or(1)
                    - 1;
            }
            return Ok(FormatResult::Skipped(reason));
        }
    };
    let layout = if projection.has_self_closing_html {
        engine.format_blade_markup(&projection.html)
    } else {
        engine.format_html(&projection.html)
    };
    let formatted = match layout {
        Ok(formatted) => formatted,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(FormatResult::Skipped(SkipReason::new(
                "template could not be parsed as independent HTML fragments",
                None,
            )));
        }
        Err(error) => return Err(error),
    };
    let formatted = component_bindings(&formatted, engine, true).unwrap_or(formatted);
    match projection.restore(&formatted, engine) {
        Some(restored) => Ok(with_preamble(restored)),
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

fn has_blade_syntax(source: &str) -> bool {
    has_blade_syntax_in_tag(source, false)
}

fn has_blade_syntax_in_tag(source: &str, inside_tag: bool) -> bool {
    source.contains("{{")
        || source.contains("{!!")
        || source.contains("<?")
        || source
            .match_indices('@')
            .any(|(index, _)| directive_at_in_tag(source, index, inside_tag))
}

// Laravel's statement matcher requires a non-word character before `@`.
fn directive_at(source: &str, index: usize) -> bool {
    directive_at_in_tag(source, index, false)
}

fn directive_at_in_tag(source: &str, index: usize, inside_tag: bool) -> bool {
    static WORD_END: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\w$").unwrap());
    if WORD_END.is_match(&source[..index]) {
        return false;
    }
    let tail = &source[index + 1..];
    if !tail
        .as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'_' | b'@'))
    {
        return false;
    }
    let mut tag = OpenTag {
        inside: inside_tag,
        ..OpenTag::default()
    };
    tag.consume(&source[..index]);
    if tag.inside {
        let end = tail
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(tail.len());
        // Alpine event names and modifiers are HTML attribute names.
        if tail[end..].starts_with(['=', '.', ':', '-'])
            || (directive_head(&source[index..]).is_some_and(|(name, arguments, _)| {
                arguments.is_empty()
                    && !is_leaf(&name, "")
                    && block_opener(&name, "").is_none()
                    && !name.starts_with("end")
                    && !name.starts_with("else")
            }))
        {
            return false;
        }
    }
    true
}

const MARKER: &str = "blade-oxc-boundary";
const END_CASE: &str = "@blade-oxc-boundary-case-end";
const STYLE_RULE_MARKER: &str = "<!--blade-oxc-boundary-css-";
const SCRIPT_SOURCE_MARKER: &str = "data-bladefmt-src-";

enum BoundaryKind {
    Open,
    OpenCase { switch: usize },
    Switch { previous: usize },
    Close { previous: usize },
    Literal,
}

struct Boundary<'a> {
    line: Option<usize>,
    kind: BoundaryKind,
    text: BoundaryText<'a>,
    marker: String,
    layout: Layout,
}

enum BoundaryText<'a> {
    Line(Cow<'a, str>),
    BareCustomDirective(&'a str),
    Omitted,
    Protected {
        opening: &'a str,
        separator: &'a str,
        body: &'a str,
        closing: Option<&'a str>,
        last_separator: &'a str,
    },
    Directive {
        leading: Option<&'a str>,
        prefix: Cow<'a, str>,
        name: String,
        arguments: &'a str,
        suffix: &'a str,
    },
    Echo(inline::Echo<'a>),
    Php {
        open: &'a str,
        code: &'a str,
        close: &'a str,
    },
    AdjacentPhp(Vec<PhpTag<'a>>),
}

struct PhpTag<'a> {
    gap: &'a str,
    open: &'a str,
    code: &'a str,
    close: &'a str,
}

struct Chain {
    line: Option<usize>,
    name: String,
    ends: Vec<String>,
    branch: usize,
    saw_else: bool,
}

struct TemplateProjection<'a> {
    html: String,
    boundaries: Vec<Boundary<'a>>,
    inline: InlineProjection<'a>,
    style_rules: usize,
    has_self_closing_html: bool,
    script_sources: Vec<String>,
}

impl<'a> TemplateProjection<'a> {
    fn from_source(
        source: &'a str,
        engine: &Engine,
        component: bool,
        adjacent_sections_are_declarations: bool,
    ) -> Result<Self, SkipReason> {
        let php = &engine.php;
        let source_lines = SourceLines::new(source);
        if let Some(offset) = [MARKER, inline::MARKER, SCRIPT_SOURCE_MARKER]
            .iter()
            .filter_map(|marker| source.find(marker))
            .min()
        {
            return Err(SkipReason::new(
                "source contains a reserved formatter marker",
                source_lines.line(&source[offset..]),
            ));
        }
        if split_line(source.trim_start_matches('\u{feff}'))
            .0
            .trim()
            .strip_prefix("{{--")
            .and_then(|line| line.strip_suffix("--}}"))
            .is_some_and(|body| body.trim() == "blade-formatter-disable")
        {
            return Err(SkipReason::new(
                "formatting disabled by blade-formatter-disable",
                Some(1),
            ));
        }

        let mut projection = Self {
            html: String::with_capacity(source.len()),
            boundaries: Vec::new(),
            inline: InlineProjection::default(),
            style_rules: 0,
            has_self_closing_html: false,
            script_sources: Vec::new(),
        };
        let mut masked = String::with_capacity(source.len());
        let mut masked_locations = Vec::new();
        let mut chains = Vec::new();
        let custom_ends = CustomEnds::from_source(source);
        let mut pending = vec![source];
        let mut tag = OpenTag::default();
        while let Some(mut unprocessed) = pending.pop() {
            if unprocessed.is_empty() {
                continue;
            }
            let (line, next_line) = split_line(unprocessed);
            let content = line.trim();
            let location = source_lines.line(content);
            let issue = |message: String| SkipReason::new(message, location);
            if chains
                .last()
                .is_some_and(|chain: &Chain| chain.name == "case")
                && starts_case_boundary(content)
            {
                pending.push(unprocessed);
                pending.push(END_CASE);
                continue;
            }
            if !tag.inside
                && let Some(parts) = shorthand_parts(content, chains.last(), &custom_ends)
            {
                pending.push(next_line);
                pending.extend(parts.into_iter().rev());
                continue;
            }
            let html_ignore = comments::is_html_ignored_directive(content);
            if !has_blade_syntax_in_tag(line, tag.inside) && !html_ignore {
                tag.consume(line);
                masked_locations.push((masked.len(), location));
                writeln!(masked, "{line}").unwrap();
                writeln!(projection.html, "{line}").unwrap();
                pending.push(next_line);
                continue;
            }

            if let Some((masked_line, count)) = mask_style_rules(line) {
                tag.consume(&masked_line);
                masked_locations.push((masked.len(), location));
                writeln!(masked, "{masked_line}").unwrap();
                writeln!(projection.html, "{line}").unwrap();
                projection.style_rules += count;
                pending.push(next_line);
                continue;
            }

            let index = projection.boundaries.len();
            let mut add_blank_line = false;
            let (kind, text) = if content == END_CASE {
                let previous = chains
                    .pop()
                    .ok_or_else(|| issue("unexpected case boundary".into()))?
                    .branch;
                unprocessed = next_line;
                (BoundaryKind::Close { previous }, BoundaryText::Omitted)
            } else if !tag.inside
                && let Some((tags, remainder)) = adjacent_php(unprocessed)
            {
                unprocessed = remainder;
                (BoundaryKind::Literal, BoundaryText::AdjacentPhp(tags))
            } else if !tag.inside
                && let Some((text, remainder)) = standalone_php(unprocessed)
            {
                unprocessed = remainder;
                (BoundaryKind::Literal, text)
            } else if !tag.inside
                && tag.raw_text != Some("title")
                && let Some((echo, remainder)) = standalone_echo(unprocessed)
            {
                unprocessed = remainder;
                (BoundaryKind::Literal, BoundaryText::Echo(echo))
            } else if !tag.inside
                && let Some((raw, remainder)) = standalone_verbatim(unprocessed)
            {
                unprocessed = remainder;
                (
                    BoundaryKind::Literal,
                    BoundaryText::Line(Cow::Borrowed(raw)),
                )
            } else if !tag.inside
                && ((content.starts_with("@@") && escaped_directive(content))
                    || opaque_inline_directive(content))
            {
                unprocessed = next_line;
                (
                    BoundaryKind::Literal,
                    BoundaryText::Line(Cow::Borrowed(content)),
                )
            } else if !tag.inside && (content.starts_with("{{--") || html_ignore) {
                let (text, remaining) = standalone_comment(unprocessed, php).ok_or_else(|| {
                    issue("unterminated or unsupported Blade comment or ignore region".into())
                })?;
                unprocessed = remaining;
                (BoundaryKind::Literal, text)
            } else if !tag.inside
                && content.starts_with('@')
                && (!inline::starts_inline_directive(content)
                    || leading_directive(content).is_some())
            {
                let (content, remainder) =
                    multiline_directive(unprocessed).unwrap_or((content, next_line));
                unprocessed = remainder;
                let (leading, content) = leading_directive(content)
                    .map_or((None, content), |(leading, rest)| (Some(leading), rest));
                let (head, suffix) = inline_section_text(content).unwrap_or((
                    closing_directive_with_text(content, chains.last()).unwrap_or(content),
                    "",
                ));
                let (name, arguments) = split_directive(head).ok_or_else(|| {
                    issue("malformed Blade directive or unterminated arguments".into())
                })?;
                let keyword = name.to_ascii_lowercase();
                let section_declaration = adjacent_sections_are_declarations
                    && keyword == "section"
                    && is_condition(arguments)
                    && starts_section(unprocessed);
                let mut bare_custom = false;
                let kind = if keyword == "case" || keyword == "default" {
                    let chain = chains
                        .last_mut()
                        .ok_or_else(|| issue(format!("@{name} has no matching @switch")))?;
                    let valid = match keyword.as_str() {
                        "case" => is_condition(arguments),
                        _ => arguments.is_empty() && !chain.saw_else,
                    };
                    if chain.name != "switch" || !valid {
                        return Err(issue(format!(
                            "unexpected @{name} in @{} block",
                            chain.name
                        )));
                    }
                    if keyword == "default" {
                        chain.saw_else = true;
                    }
                    let switch = chain.branch;
                    chains.push(Chain {
                        line: location,
                        name: "case".into(),
                        ends: vec!["break".into()],
                        branch: index,
                        saw_else: false,
                    });
                    BoundaryKind::OpenCase { switch }
                } else if keyword == "break"
                    && arguments.is_empty()
                    && chains.last().is_some_and(|chain| chain.name == "case")
                {
                    let previous = chains
                        .pop()
                        .ok_or_else(|| issue("unexpected case boundary".into()))?
                        .branch;
                    add_blank_line =
                        starts_case_label(following(unprocessed, &pending).trim_start());
                    BoundaryKind::Close { previous }
                } else if is_leaf(&keyword, arguments) || section_declaration {
                    BoundaryKind::Literal
                } else if let Some((ends, optional)) = block_opener(&keyword, arguments)
                    .map(|(ends, optional)| {
                        (ends.iter().map(|end| (*end).into()).collect(), optional)
                    })
                    .or_else(|| custom_ends.opener(&keyword).map(|end| (vec![end], true)))
                {
                    if !(optional && arguments.is_empty() || is_condition(arguments)) {
                        return Err(issue(format!("invalid or missing arguments for @{name}")));
                    }
                    chains.push(Chain {
                        line: location,
                        name: keyword.clone(),
                        ends,
                        branch: index,
                        saw_else: false,
                    });
                    BoundaryKind::Open
                } else {
                    if let Some(chain) = chains.last_mut()
                        && chain.ends.contains(&keyword)
                        && arguments.is_empty()
                    {
                        let previous = chain.branch;
                        chains.pop();
                        BoundaryKind::Close { previous }
                    } else if let Some(chain) = chains.last_mut()
                        && !chain.saw_else
                        && is_alternate(&chain.name, &keyword, arguments)
                    {
                        let previous = chain.branch;
                        chain.branch = index;
                        chain.saw_else = arguments.is_empty();
                        BoundaryKind::Switch { previous }
                    } else if is_custom_leaf(&keyword, arguments) {
                        BoundaryKind::Literal
                    } else if arguments.is_empty() && is_bare_custom_directive(&keyword) {
                        bare_custom = true;
                        BoundaryKind::Literal
                    } else {
                        return Err(issue(format!("unmatched or unsupported directive @{name}")));
                    }
                };
                let prefix = if space_before_arguments(&keyword) {
                    Cow::Owned(format!("@{name} "))
                } else if head[..head.len() - arguments.len()].contains(['\r', '\n']) {
                    Cow::Owned(format!("@{name}"))
                } else {
                    Cow::Borrowed(&head[..head.len() - arguments.len()])
                };
                let text = if bare_custom {
                    BoundaryText::BareCustomDirective(content)
                } else if arguments.is_empty() {
                    BoundaryText::Line(Cow::Borrowed(content))
                } else {
                    BoundaryText::Directive {
                        leading,
                        prefix,
                        name: keyword,
                        arguments,
                        suffix,
                    }
                };
                (kind, text)
            } else {
                let (html, remaining) = projection
                    .inline
                    .project_line(unprocessed, php, tag.inside)
                    .ok_or_else(|| {
                        let (fragment, message) = projection.inline.failure.unwrap_or((
                            unprocessed,
                            "unterminated or unsupported inline Blade syntax",
                        ));
                        SkipReason::new(message, source_lines.line(fragment))
                    })?;
                tag.consume(&html);
                masked_locations.push((masked.len(), location));
                writeln!(masked, "{html}").unwrap();
                writeln!(projection.html, "{html}").unwrap();
                pending.push(remaining);
                continue;
            };

            let marker = format!("<!--{MARKER}-{index}-->");
            masked_locations.push((masked.len(), location));
            writeln!(masked, "{marker}").unwrap();
            let boundary = Boundary {
                line: location,
                kind,
                text,
                marker,
                layout: Layout::Markup,
            };
            writeln!(projection.html, "{}", boundary.project()).unwrap();
            if add_blank_line
                && !split_line(following(unprocessed, &pending))
                    .0
                    .trim()
                    .is_empty()
            {
                projection.html.push('\n');
            }
            projection.boundaries.push(boundary);
            pending.push(unprocessed);
        }

        if let Some(chain) = chains.first() {
            return Err(SkipReason::new(
                format!(
                    "unclosed @{} block; expected {}",
                    chain.name,
                    chain
                        .ends
                        .iter()
                        .map(|end| format!("@{end}"))
                        .collect::<Vec<_>>()
                        .join(" or ")
                ),
                chain.line,
            ));
        }
        if projection.boundaries.is_empty()
            && projection.inline.is_empty()
            && projection.style_rules == 0
            && !component
        {
            return Err(SkipReason::new(
                "no safely formattable Blade syntax found",
                None,
            ));
        }
        projection.has_supported_contexts(
            &masked,
            &masked_locations,
            &engine.component_prefixes,
        )?;
        if let Some(html) = projection.inline.separate_attribute_names(&projection.html) {
            projection.html = html;
        }
        if let Some(html) = component_bindings(&projection.html, engine, false) {
            projection.html = html;
        }
        Ok(projection)
    }

    fn has_supported_contexts(
        &mut self,
        masked: &str,
        locations: &[(usize, Option<usize>)],
        prefixes: &[String],
    ) -> Result<(), SkipReason> {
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
            SkipReason::new(
                format!("template HTML could not be parsed: {error}"),
                error
                    .labels
                    .first()
                    .and_then(|label| location(label.offset() as usize)),
            )
        })?;
        // Every sentinel must be a whole HTML comment in normal markup. In
        // particular, a sentinel in an attribute, comment, script, or style
        // will not be a comment node of its own.
        let mut parents = Vec::with_capacity(self.boundaries.len());
        let mut style_rules = 0;
        let mut scripts = Vec::new();
        let mut replacements = Vec::new();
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
                && element.namespace == Namespace::Html
            {
                let text = node.span.slice(parsed.source);
                if element.key == "style" {
                    style_rules += text.matches(STYLE_RULE_MARKER).count();
                }
                if text.matches(MARKER).count() > text.matches(STYLE_RULE_MARKER).count()
                    && matches!(element.key, "script" | "style")
                {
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
                        scripts.push((parent, body));
                    }
                }
            }
            if let NodeKind::Element(element) = &node.kind
                && is_component(element.name.slice(parsed.source), prefixes)
            {
                let ambiguous_binding = element.attributes.iter().find(|attribute| {
                    let name = attribute.name.slice(parsed.source);
                    if let Some(variable) = name.strip_prefix(":$") {
                        return attribute.value.is_some() || !is_variable_name(variable);
                    }
                    name.starts_with(':') && !name.starts_with("::") && attribute.value.is_none()
                });
                if let Some(attribute) = ambiguous_binding {
                    return Err(SkipReason::new(
                        format!(
                            "ambiguous component binding `{}`",
                            attribute.name.slice(parsed.source)
                        ),
                        location(attribute.name.start as usize),
                    ));
                }
            }
            if !matches!(node.kind, NodeKind::Comment(_)) {
                continue;
            }
            let comment = node.span.slice(parsed.source);
            if !comment.contains(MARKER) {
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
            if !normal_html_context(parsed.root, parent, true) {
                return Err(issue(boundary.line));
            }

            if !record_parent(boundary, &mut parents, parent) {
                return Err(SkipReason::new(
                    "Blade branches cross HTML tag boundaries",
                    boundary.line,
                ));
            }
            if !matches!(boundary.kind, BoundaryKind::Literal)
                && !normal_html_context(parsed.root, parent, false)
            {
                let markup = boundary.project();
                boundary.layout = Layout::Phrasing;
                replacements.push((markup, boundary.project()));
            }
        }
        if parents.len() != self.boundaries.len()
            || style_rules != self.style_rules
            || !self
                .inline
                .validate(parsed.root, parsed.source, prefixes, &scripts)
        {
            return Err(issue(None));
        }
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
        let Some(html) = self.inline.protect_literals(&self.html) else {
            return Err(issue(None));
        };
        self.html = html;
        Ok(())
    }

    fn restore(&self, html: &str, engine: &Engine) -> Option<String> {
        let php = &engine.php;
        let newline = if html.contains("\r\n") {
            "\r\n"
        } else if html.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        let html = self.inline.restore_quotes(html, engine, newline)?;
        let lines: Vec<_> = html.split_terminator(newline).collect();
        let mut lines = lines.as_slice();
        let mut blade = String::with_capacity(html.len());
        let mut wrappers = Vec::new();

        for boundary in &self.boundaries {
            let (open_wrapper, _) = boundary.layout.wrapper();
            let preceding_indent = if let BoundaryKind::Switch { previous } = boundary.kind {
                let marker = end_marker(previous);
                let marker = boundary.layout_marker(&marker);
                let (body_indent, _) =
                    copy_to_marker(&mut lines, &marker, None, true, newline, &mut blade)?;
                let (indent, expected_body_indent) = wrappers.pop()?;
                if body_indent != expected_body_indent
                    || !boundary
                        .layout
                        .closes(take_line(&mut lines)?.strip_prefix(indent)?)
                {
                    return None;
                }
                Some(indent)
            } else {
                None
            };

            let opens = matches!(
                boundary.kind,
                BoundaryKind::Open | BoundaryKind::OpenCase { .. } | BoundaryKind::Switch { .. }
            );
            let (marker_indent, wrapper_indent) = copy_to_marker(
                &mut lines,
                &boundary.layout_marker(&boundary.marker),
                opens.then_some(open_wrapper),
                matches!(boundary.kind, BoundaryKind::Close { .. }),
                newline,
                &mut blade,
            )?;
            let indent = match boundary.kind {
                BoundaryKind::Open
                | BoundaryKind::OpenCase { .. }
                | BoundaryKind::Switch { .. } => {
                    let indent = wrapper_indent?;
                    if !is_deeper_indent(marker_indent, indent)
                        || preceding_indent.is_some_and(|previous| previous != indent)
                    {
                        return None;
                    }
                    wrappers.push((indent, marker_indent));
                    indent
                }
                BoundaryKind::Close { .. } => {
                    let (indent, body_indent) = wrappers.pop()?;
                    if marker_indent != body_indent
                        || !boundary
                            .layout
                            .closes(take_line(&mut lines)?.strip_prefix(indent)?)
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
            match &boundary.text {
                BoundaryText::Line(text) => blade.push_str(text),
                BoundaryText::BareCustomDirective(text) => blade.push_str(text),
                BoundaryText::Omitted => unreachable!(),
                BoundaryText::Protected {
                    opening,
                    separator,
                    body,
                    closing,
                    last_separator: source_separator,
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
                    prefix,
                    name,
                    arguments,
                    suffix,
                } => {
                    if let Some(leading) = leading {
                        let (name, arguments, _) = directive_head(leading)?;
                        let prefix = &leading[..leading.len() - arguments.len()];
                        let formatted = php.arguments(&name, arguments, indent, newline)?;
                        if formatted.contains(newline) {
                            return None;
                        }
                        blade.push_str(prefix);
                        blade.push_str(&formatted);
                        blade.push(' ');
                    }
                    blade.push_str(prefix);
                    match php.arguments(name, arguments, indent, newline) {
                        Some(formatted) => blade.push_str(&formatted),
                        None if !php.no_syntax_check && arguments.contains(['\r', '\n']) => {
                            return None;
                        }
                        None => blade.push_str(arguments),
                    }
                    blade.push_str(suffix);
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
        for line in lines {
            append_html_line(&mut blade, line, newline)?;
        }
        if !html.ends_with(newline) && blade.ends_with(['\r', '\n']) {
            let ending = if blade.ends_with("\r\n") { 2 } else { 1 };
            blade.truncate(blade.len() - ending);
        }
        for (index, name) in self.script_sources.iter().enumerate() {
            let marker = format!("{SCRIPT_SOURCE_MARKER}{index}=\"");
            let mut matches = blade.match_indices(&marker);
            let (start, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            blade.replace_range(start..start + marker.len() - 2, name);
        }
        self.inline.restore(&blade, engine, newline)
    }
}

fn end_marker(previous: usize) -> String {
    format!("<!--{MARKER}-end-{previous}-->")
}

impl Boundary<'_> {
    fn layout_marker<'a>(&self, marker: &'a str) -> Cow<'a, str> {
        match self.layout {
            Layout::Markup | Layout::Phrasing => Cow::Borrowed(marker),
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
            BoundaryKind::Switch { previous } => {
                let end = end_marker(previous);
                let end = self.layout_marker(&end);
                format!("{end}\n{close}\n{open}\n{marker}")
            }
            BoundaryKind::Close { .. } => format!("{marker}\n{close}"),
            BoundaryKind::Literal => marker.into_owned(),
        }
    }
}

fn record_parent(boundary: &Boundary<'_>, parents: &mut Vec<NodeId>, parent: NodeId) -> bool {
    // Branches must share a parent. This detects crossings accepted via HTML's optional end tags.
    let related = match boundary.kind {
        BoundaryKind::Switch { previous } | BoundaryKind::Close { previous } => Some(previous),
        BoundaryKind::OpenCase { switch } => Some(switch),
        _ => None,
    };
    if related.is_some_and(|index| parents.get(index) != Some(&parent)) {
        return false;
    }
    parents.push(parent);
    true
}

// Mark only known at-rule names for the HTML context check. Oxc receives the
// original CSS after we have established that every marker is in a style body.
fn mask_style_rules(line: &str) -> Option<(String, usize)> {
    let mut masked = String::new();
    let mut copied = 0;
    let mut count = 0;
    for (offset, _) in line.match_indices('@') {
        let before = &line[copied..offset];
        let rule = &line[offset + 1..];
        if !rule
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'@' | b'-'))
        {
            continue;
        }
        let name_len = rule
            .bytes()
            .take_while(|byte| byte.is_ascii_alphabetic() || *byte == b'-')
            .count();
        let name = rule[..name_len].to_ascii_lowercase();
        if has_blade_syntax(before)
            || !matches!(
                name.as_str(),
                "charset"
                    | "container"
                    | "counter-style"
                    | "font-face"
                    | "font-feature-values"
                    | "font-palette-values"
                    | "import"
                    | "keyframes"
                    | "-webkit-keyframes"
                    | "layer"
                    | "media"
                    | "namespace"
                    | "page"
                    | "property"
                    | "scope"
                    | "starting-style"
                    | "supports"
                    | "view-transition"
            )
            || rule[name_len..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
        {
            return None;
        }
        masked.push_str(before);
        write!(masked, "{STYLE_RULE_MARKER}{}-->", &rule[..name_len]).unwrap();
        copied = offset + name_len + 1;
        count += 1;
    }
    let remaining = &line[copied..];
    if count == 0 || has_blade_syntax(remaining) {
        return None;
    }
    masked.push_str(remaining);
    Some((masked, count))
}

pub(crate) fn normal_html_context(
    root: &Root<'_>,
    mut ancestor: NodeId,
    allow_paragraph: bool,
) -> bool {
    while ancestor != NodeId::DOCUMENT {
        let node = &root[ancestor];
        let NodeKind::Element(element) = &node.kind else {
            return false;
        };
        // A synthetic div would implicitly close a paragraph.
        if element.namespace != Namespace::Html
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
                    | "noscript"
            )
        {
            return false;
        }
        ancestor = node.parent.expect("non-document node has a parent");
    }
    true
}

fn split_line(source: &str) -> (&str, &str) {
    let Some(end) = source.find(['\r', '\n']) else {
        return (source, "");
    };
    let separator = if source[end..].starts_with("\r\n") {
        2
    } else {
        1
    };
    (&source[..end], &source[end + separator..])
}

fn following<'a>(remainder: &'a str, pending: &[&'a str]) -> &'a str {
    if remainder.is_empty() {
        pending
            .iter()
            .rev()
            .copied()
            .find(|part| !part.is_empty())
            .unwrap_or("")
    } else {
        remainder
    }
}

fn standalone_php(source: &str) -> Option<(BoundaryText<'_>, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (open_len, close_len, directive) = if source
        .as_bytes()
        .get(..4)
        .is_some_and(|open| open.eq_ignore_ascii_case(b"@php"))
    {
        (4, 7, true)
    } else if source
        .as_bytes()
        .get(..5)
        .is_some_and(|open| open.eq_ignore_ascii_case(b"<?php"))
    {
        (5, 2, false)
    } else {
        return None;
    };
    let (open, body) = source.split_at(open_len);
    if !body.starts_with(char::is_whitespace) || (directive && body.trim_start().starts_with('(')) {
        return None;
    }
    let end = block_end(body, directive)?;
    let (code, close) = body.split_at(end);
    let (close, tail) = close.split_at(close_len);
    let (trailing, remaining) = split_line(tail);
    if !trailing.trim().is_empty() {
        return None;
    }
    if !directive && !code.contains(['\r', '\n']) {
        let raw = &source[..open.len() + code.len() + close.len()];
        return Some((BoundaryText::Line(Cow::Borrowed(raw)), remaining));
    }
    Some((BoundaryText::Php { open, code, close }, remaining))
}

fn adjacent_php(source: &str) -> Option<(Vec<PhpTag<'_>>, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let mut remaining = source;
    let mut tags = Vec::new();
    loop {
        let tag = remaining.trim_start_matches([' ', '\t']);
        if !tag
            .as_bytes()
            .get(..5)
            .is_some_and(|open| open.eq_ignore_ascii_case(b"<?php"))
            || !tag[5..].starts_with(char::is_whitespace)
        {
            break;
        }
        let close = 5 + block_end(&tag[5..], false)?;
        tags.push(PhpTag {
            gap: &remaining[..remaining.len() - tag.len()],
            open: &tag[..5],
            code: &tag[5..close],
            close: &tag[close..close + 2],
        });
        remaining = &tag[close + 2..];
    }
    let (trailing, next) = split_line(remaining);
    (tags.len() > 1 && trailing.trim().is_empty()).then_some((tags, next))
}

fn multiline_directive(source: &str) -> Option<(&str, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (_, expression) = split_directive(source)?;
    let end = condition_end(expression)?;
    let (trailing, remaining) = split_line(&expression[end..]);
    let end = source.len() - expression.len() + end;
    let directive = &source[..end];
    if !trailing.trim().is_empty() || !directive.contains(['\r', '\n']) {
        return None;
    }
    Some((directive, remaining))
}

fn take_line<'a>(lines: &mut &[&'a str]) -> Option<&'a str> {
    let (line, rest) = lines.split_first()?;
    *lines = rest;
    Some(line)
}

fn copy_to_marker<'a>(
    lines: &mut &[&'a str],
    marker: &str,
    wrapper_open: Option<&str>,
    trim_trailing_blank: bool,
    newline: &str,
    output: &mut String,
) -> Option<(&'a str, Option<&'a str>)> {
    let index = lines
        .iter()
        .position(|line| line.trim_start_matches([' ', '\t']) == marker)?;
    let before = index.checked_sub(usize::from(wrapper_open.is_some()))?;
    let prefix = &lines[..before];
    let length = if trim_trailing_blank {
        prefix
            .iter()
            .rposition(|line| !line.trim().is_empty())
            .map_or(0, |index| index + 1)
    } else {
        prefix.len()
    };
    for line in &prefix[..length] {
        append_html_line(output, line, newline)?;
    }
    let indent = lines[index].strip_suffix(marker)?;
    let wrapper_indent = if let Some(open) = wrapper_open {
        Some(lines[before].strip_suffix(open)?)
    } else {
        None
    };
    *lines = &lines[index + 1..];
    Some((indent, wrapper_indent))
}

fn append_html_line(output: &mut String, line: &str, newline: &str) -> Option<()> {
    if line.contains(MARKER) {
        return None;
    }
    output.push_str(line);
    output.push_str(newline);
    Some(())
}

fn is_deeper_indent(child: &str, parent: &str) -> bool {
    child.strip_prefix(parent).is_some_and(|extra| {
        !extra.is_empty() && extra.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
    })
}

fn standalone_echo(source: &str) -> Option<(inline::Echo<'_>, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (echo, end) = inline::Echo::parse(source)?;
    let (trailing, remainder) = split_line(&source[end..]);
    if !trailing.trim().is_empty() {
        return None;
    }
    Some((echo, remainder))
}

fn standalone_verbatim(source: &str) -> Option<(&str, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (name, _, _) = directive_head(source)?;
    if name != "verbatim" {
        return None;
    }
    let (_, mut rest) = split_line(source);
    while !rest.is_empty() {
        let (line, remaining) = split_line(rest);
        if line.trim().eq_ignore_ascii_case("@endverbatim") {
            let start = source.len() - rest.len();
            let end = start + line.trim_end().len();
            if !comments::independent_markup(
                &source["@verbatim".len()..start],
                &InlineProjection::default(),
            ) {
                return None;
            }
            return Some((&source[..end], remaining));
        }
        if line.to_ascii_lowercase().contains("@endverbatim") {
            return None;
        }
        rest = remaining;
    }
    None
}

fn split_directive(line: &str) -> Option<(&str, &str)> {
    let directive = line.strip_prefix('@')?;
    if !directive
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
    {
        return None;
    }
    let end = directive
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(directive.len());
    Some((&directive[..end], directive[end..].trim_start()))
}

// Split one recognized boundary at a time so nested shorthand is handled by
// the same stack as standalone directives. HTML parsing still checks that the
// resulting boundaries occupy complete nodes with the same parent.
fn shorthand_parts<'a>(
    line: &'a str,
    active: Option<&Chain>,
    custom_ends: &CustomEnds,
) -> Option<Vec<&'a str>> {
    if line.starts_with("<?")
        || inline_section_text(line).is_some()
        || closing_directive_with_text(line, active).is_some()
        || opaque_inline_directive(line)
        || split_directive(line).is_some_and(|(name, _)| {
            name.eq_ignore_ascii_case("php") || name.eq_ignore_ascii_case("verbatim")
        })
    {
        return None;
    }
    let mut cursor = 0;
    let leading = leading_directive(line);
    while let Some(offset) = line[cursor..].find(['@', '{', '<']) {
        let offset = cursor + offset;
        let token = &line[offset..];
        if let Some(comment) = token.strip_prefix("{{--") {
            cursor = offset + 8 + comment.find("--}}")?;
            continue;
        }
        if let Some((_, len)) = inline::Echo::parse(token) {
            cursor = offset + len;
            continue;
        }
        if let Some(end) = inline::raw_php_end(token) {
            cursor = offset + end;
            continue;
        }
        if let Some(end) = inline::blade_php_end(token) {
            cursor = offset + end;
            continue;
        }
        if token.starts_with('<')
            && let Some(end) = markup_end(token)
        {
            cursor = offset + end;
            continue;
        }
        cursor = offset + 1;
        if !token.starts_with('@') || !directive_at(line, offset) || line[..offset].ends_with('@') {
            continue;
        }
        let Some((name, arguments, end)) = directive_head(token) else {
            continue;
        };
        cursor = offset + end;
        let active_boundary = active.is_some_and(|chain| {
            (arguments.is_empty() && chain.ends.contains(&name))
                || is_alternate(&chain.name, &name, arguments)
                || is_switch_shorthand(&chain.name, &name, arguments)
        });
        let opens = !is_leaf(&name, arguments)
            && (block_opener(&name, arguments)
                .is_some_and(|(_, optional)| optional || !arguments.is_empty())
                || custom_ends.opener(&name).is_some());
        if opens || active_boundary {
            let after = &token[end..];
            if leading.is_some_and(|(_, rest)| rest.len() == token.len()) {
                return (!after.trim().is_empty()).then(|| vec![&line[..offset + end], after]);
            }
            let before = &line[..offset];
            if before.trim().is_empty() && after.trim().is_empty() {
                return None;
            }
            return Some(
                [before, &token[..end], after]
                    .into_iter()
                    .filter(|part| !part.trim().is_empty())
                    .collect(),
            );
        }
    }
    None
}

fn markup_end(source: &str) -> Option<usize> {
    if let Some(comment) = source.strip_prefix("<!--") {
        return Some(7 + comment.find("-->")?);
    }
    let tag = source[1..].strip_prefix('/').unwrap_or(&source[1..]);
    if !tag.as_bytes().first()?.is_ascii_alphabetic() {
        return None;
    }
    let mut offset = source.len() - tag.len();
    let mut quote = None;
    while let Some(character) = source[offset..].chars().next() {
        if let Some((_, len)) = inline::Echo::parse(&source[offset..]) {
            offset += len;
            continue;
        }
        if let Some((_, _, len)) = directive_head(&source[offset..]) {
            offset += len;
            continue;
        }
        offset += character.len_utf8();
        match quote {
            Some(delimiter) if character == delimiter => quote = None,
            None if matches!(character, '\'' | '"') => quote = Some(character),
            None if character == '>' => return Some(offset),
            _ => {}
        }
    }
    // A start tag can continue on the next line. Leave its attributes to
    // the HTML context check.
    Some(source.len())
}

#[derive(Default)]
struct OpenTag {
    inside: bool,
    quote: Option<char>,
    comment: bool,
    raw_text: Option<&'static str>,
}

impl OpenTag {
    // This cursor only selects candidates. The HTML tree checks the actual
    // attribute spans and rejects a chain that crosses an element or value.
    fn consume(&mut self, mut text: &str) {
        while let Some(character) = text.chars().next() {
            if self.comment {
                let Some((_, after)) = text.split_once("-->") else {
                    return;
                };
                self.comment = false;
                text = after;
                continue;
            }
            if !self.inside
                && let Some(raw) = self.raw_text
            {
                let Some(end) = text.match_indices("</").find_map(|(offset, _)| {
                    let tail = &text[offset + 2..];
                    let (name, rest) = tail.split_at_checked(raw.len())?;
                    (name.eq_ignore_ascii_case(raw)
                        && (rest.is_empty()
                            || rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '>')))
                    .then_some(rest)
                }) else {
                    return;
                };
                self.raw_text = None;
                self.inside = true;
                text = end;
                continue;
            }
            let rest = &text[character.len_utf8()..];
            if !self.inside && text.starts_with("<!--") {
                self.comment = true;
                text = &text[4..];
                continue;
            }
            if self.inside {
                match self.quote {
                    Some(delimiter) if character == delimiter => self.quote = None,
                    None if matches!(character, '\'' | '"') => self.quote = Some(character),
                    None if text.starts_with("/>") => self.raw_text = None,
                    None if character == '>' => self.inside = false,
                    _ => {}
                }
            } else if character == '<'
                && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            {
                self.inside = true;
                let name = rest
                    .split(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
                    .next()
                    .unwrap();
                self.raw_text = ["script", "style", "textarea", "title"]
                    .into_iter()
                    .find(|raw| name.eq_ignore_ascii_case(raw));
            }
            text = rest;
        }
    }
}

fn directive_head(source: &str) -> Option<(String, &str, usize)> {
    let (name, arguments) = split_directive(source)?;
    let name_end = name.len() + 1;
    if name.is_empty()
        || !(source[name_end..].is_empty()
            || source[name_end..].starts_with([
                ' ', '\t', '\r', '\n', '(', '<', '>', '\'', '"', ',', ';', ')', ']', '}',
            ]))
    {
        return None;
    }
    let (arguments, end) = if arguments.starts_with('(') {
        let end = condition_end(arguments)?;
        (&arguments[..end], source.len() - arguments.len() + end)
    } else {
        ("", name_end)
    };
    Some((name.to_ascii_lowercase(), arguments, end))
}

fn inline_section_text(line: &str) -> Option<(&str, &str)> {
    let (name, arguments, end) = directive_head(line)?;
    let tail = &line[end..];
    if name == "section"
        && !arguments.is_empty()
        && !has_multiple_arguments(arguments)
        && !tail.trim().is_empty()
        && !has_blade_syntax(tail)
        && !tail.contains(['<', '>'])
    {
        Some(line.split_at(end))
    } else {
        None
    }
}

fn leading_directive(line: &str) -> Option<(&str, &str)> {
    let (name, arguments, end) = directive_head(line)?;
    if !inline::is_attribute_directive(&name) || arguments.is_empty() {
        return None;
    }
    let rest = line[end..].trim_start();
    let (opener, arguments, _) = directive_head(rest)?;
    if !is_leaf(&opener, arguments)
        && block_opener(&opener, arguments)
            .is_some_and(|(_, optional)| optional || !arguments.is_empty())
    {
        Some((&line[..end], rest))
    } else {
        None
    }
}

fn closing_directive_with_text<'a>(line: &'a str, active: Option<&Chain>) -> Option<&'a str> {
    let head = line.strip_suffix('>')?;
    let (name, arguments) = split_directive(head)?;
    let name = name.to_ascii_lowercase();
    (arguments.is_empty() && active?.ends.contains(&name)).then_some(head)
}

// Consecutive section declarations share an indentation level. The last
// declaration in the run owns the body and its closing directive.
fn starts_section(source: &str) -> bool {
    let (line, _) = split_line(source);
    split_directive(line.trim()).is_some_and(|(name, arguments)| {
        name.eq_ignore_ascii_case("section")
            && is_condition(arguments)
            && !has_multiple_arguments(arguments)
    })
}

fn is_switch_shorthand(opener: &str, name: &str, arguments: &str) -> bool {
    matches!(opener, "switch" | "case")
        && match name {
            "case" => is_condition(arguments),
            "default" | "break" | "endswitch" => arguments.is_empty(),
            _ => false,
        }
}

fn starts_case_label(source: &str) -> bool {
    split_directive(source).is_some_and(|(name, _)| {
        name.eq_ignore_ascii_case("case") || name.eq_ignore_ascii_case("default")
    })
}

fn starts_case_boundary(source: &str) -> bool {
    source.eq_ignore_ascii_case("@endswitch") || starts_case_label(source)
}

fn block_opener(name: &str, arguments: &str) -> Option<(&'static [&'static str], bool)> {
    Some(match name {
        "if" | "sectionmissing" => (&["endif"], false),
        "hassection" => (&["endif", "endhassection"], false),
        "unless" => (&["endunless"], false),
        "isset" => (&["endisset", "endif"], false),
        "empty" if !arguments.is_empty() => (&["endempty"], false),
        "auth" => (&["endauth"], true),
        "guest" => (&["endguest"], true),
        "production" => (&["endproduction"], true),
        "env" => (&["endenv"], false),
        "persist" => (&["endpersist"], false),
        "can" => (&["endcan"], false),
        "cannot" => (&["endcannot"], false),
        "canany" => (&["endcanany"], false),
        "error" => (&["enderror"], false),
        "for" => (&["endfor"], false),
        "foreach" => (&["endforeach"], false),
        "forelse" => (&["endforelse"], false),
        "while" => (&["endwhile"], false),
        "switch" => (&["endswitch"], false),
        "component" => (&["endcomponent", "endcomponentfirst"], false),
        "slot" => (&["endslot"], false),
        "section" => (
            &["endsection", "show", "stop", "append", "overwrite"],
            false,
        ),
        "push" => (&["endpush"], false),
        "prepend" => (&["endprepend"], false),
        "pushonce" => (&["endpushonce"], false),
        "prependonce" => (&["endprependonce"], false),
        "once" => (&["endonce"], true),
        "role" => (&["endrole"], false),
        "hasrole" => (&["endhasrole"], false),
        "hasanyrole" => (&["endhasanyrole"], false),
        "hasallroles" => (&["endhasallroles"], false),
        "hasexactroles" => (&["endhasexactroles"], false),
        "unlessrole" => (&["endunlessrole"], false),
        "permission" => (&["endpermission"], false),
        _ => return None,
    })
}

#[derive(Default)]
struct CustomEnds(HashSet<String>);

impl CustomEnds {
    fn from_source(source: &str) -> Self {
        let ends = source.match_indices('@').filter_map(|(offset, _)| {
            if source[..offset].ends_with(|c: char| c == '@' || c.is_alphanumeric()) {
                return None;
            }
            let (name, _) = split_directive(&source[offset..])?;
            let name = name.to_ascii_lowercase();
            name.starts_with("end").then_some(name)
        });
        Self(ends.collect())
    }

    fn opener(&self, name: &str) -> Option<String> {
        if name.starts_with("end") || name.starts_with("else") || matches!(name, "php" | "verbatim")
        {
            return None;
        }
        let end = format!("end{name}");
        if self.0.contains(&end) {
            return Some(end);
        }
        let end = format!("end{}", name.strip_prefix("unless")?);
        self.0.contains(&end).then_some(end)
    }
}

fn is_custom_leaf(name: &str, arguments: &str) -> bool {
    name != "verbatim"
        && !name.starts_with("end")
        && !name.starts_with("else")
        && block_opener(name, arguments).is_none()
        && is_condition(arguments)
}

fn is_bare_custom_directive(name: &str) -> bool {
    !name.starts_with("end")
        && !name.starts_with("else")
        && !matches!(
            name,
            "verbatim" | "empty" | "show" | "stop" | "append" | "overwrite"
        )
        && !is_argument_leaf(name)
}

fn escaped_directive(source: &str) -> bool {
    split_directive(&source[1..])
        .is_some_and(|(_, arguments)| arguments.is_empty() || is_condition(arguments))
}

fn opaque_inline_directive(source: &str) -> bool {
    let Some((name, body)) = split_directive(source) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let Some((ends, false)) = block_opener(&name, body) else {
        return false;
    };
    if body.starts_with('(') || body.contains(['<', '>']) {
        return false;
    }
    let Some((text, close)) = body.rsplit_once('@') else {
        return false;
    };
    !text.trim().is_empty()
        && !has_blade_syntax(text)
        && ends.iter().any(|end| close.eq_ignore_ascii_case(end))
}

fn is_alternate(opener: &str, name: &str, arguments: &str) -> bool {
    if opener == "forelse" {
        return name == "empty" && arguments.is_empty();
    }
    if matches!(
        opener,
        "for"
            | "foreach"
            | "while"
            | "switch"
            | "case"
            | "component"
            | "slot"
            | "section"
            | "push"
            | "prepend"
            | "pushonce"
            | "prependonce"
            | "persist"
    ) {
        return false;
    }
    if name == "else" {
        return arguments.is_empty();
    }
    if name == "elseif" {
        return is_condition(arguments);
    }
    match (opener, name) {
        ("auth" | "guest", "elseauth" | "elseguest") | ("env", "elseenv") => {
            arguments.is_empty() || is_condition(arguments)
        }
        ("can", "elsecan") | ("cannot", "elsecannot") | ("canany", "elsecanany") => {
            is_condition(arguments)
        }
        _ => name.strip_prefix("else").is_some_and(|name| {
            (name == opener || Some(name) == opener.strip_prefix("unless"))
                && (arguments.is_empty() || is_condition(arguments))
        }),
    }
}

fn is_leaf(name: &str, arguments: &str) -> bool {
    match name {
        "csrf" | "true" | "false" | "this" => arguments.is_empty(),
        "fonts" | "fluxscripts" | "fluxappearance" => {
            arguments.is_empty() || is_condition(arguments)
        }
        "section" | "slot" => is_condition(arguments) && has_multiple_arguments(arguments),
        "break" | "continue" => arguments.is_empty() || is_condition(arguments),
        _ => is_argument_leaf(name) && is_condition(arguments),
    }
}

fn is_argument_leaf(name: &str) -> bool {
    matches!(
        name,
        "extends"
            | "include"
            | "includeif"
            | "includewhen"
            | "includeunless"
            | "includefirst"
            | "includeisolated"
            | "yield"
            | "stack"
            | "lang"
            | "choice"
            | "json"
            | "js"
            | "method"
            | "props"
            | "aware"
            | "php"
            | "class"
            | "style"
            | "checked"
            | "selected"
            | "disabled"
            | "readonly"
            | "required"
            | "script"
            | "entangle"
    )
}

fn is_condition(expression: &str) -> bool {
    condition_end(expression).is_some_and(|end| expression[end..].trim().is_empty())
}

fn space_before_arguments(name: &str) -> bool {
    matches!(
        name,
        "if" | "unless" | "elseif" | "for" | "foreach" | "while"
    )
}
