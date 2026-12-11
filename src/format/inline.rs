use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

use memchr::memmem;
use oxc_allocator::Allocator;
use oxc_css_parser::ast::Statement;
use oxc_formatter_css::{CssFormatOptions, CssRoot, CssVariant};
use oxc_formatter_json::{JsonFormatOptions, JsonVariant};
use oxc_htmlish_parser::{
    Dialect, Parser as HtmlParser,
    ast::{Element, Namespace, NodeId, NodeKind, Quote, Root},
};
use oxc_parser::Parser;
use oxc_span::SourceType;

use super::script::{self, BlockRole, CodeFragment};
use super::{embedded, layout::Layout, normal_markup_context, split_line};
use crate::ast::{
    Alpine, AttributeKind, DirectiveHeader, Directives, Echo, ElementKind,
    grammar::{
        Directive, block_opener, is_attribute_directive, is_condition, is_custom_leaf, is_leaf,
        is_script_directive, space_before_arguments,
    },
    inline::{Fragment, InlineChunk, InlinePart},
};
use crate::engine::Engine;
use crate::php::PhpFormatter;

pub(crate) const MARKER: &str = "bFmt_";
const STRING_PREFIX: &str = "__bFs";
const JSON_PREFIX: &str = "__bFj";
const ATTRIBUTE_PREFIX: &str = "__bladefmt_attribute_";
static MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(MARKER));
static IGNORE_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new("-ignore"));
static ATTR_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(ATTRIBUTE_PREFIX));
static PROTECTED_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new("__bF"));

#[inline]
pub(super) fn contains_marker(text: &str) -> bool {
    text.len() >= MARKER.len() && MARKER_FINDER.find(text.as_bytes()).is_some()
}

#[inline]
fn split_once_marker(text: &str) -> Option<(&str, &str)> {
    let pos = MARKER_FINDER.find(text.as_bytes())?;
    Some((&text[..pos], &text[pos + MARKER.len()..]))
}

#[inline]
fn has_ignore_marker(source: &str) -> bool {
    IGNORE_FINDER.find(source.as_bytes()).is_some()
        && ["bladefmt-ignore", "prettier-ignore", "oxfmt-ignore"]
            .iter()
            .any(|marker| source.contains(marker))
}

pub(super) struct InlineProjection<'parsed, 'a> {
    fragments: &'parsed [Fragment<'a>],
    padding: Vec<usize>,
    cached_php: Vec<Option<String>>,
    arguments_on_one_line: Vec<bool>,
    strings: Vec<Preserved>,
    json_directives: Vec<(String, String)>,
    attributes: Vec<Preserved>,
    script_escapes: Option<ScriptEscapes>,
    alpine: Vec<(usize, CodeFragment)>,
}

#[derive(Default)]
pub(super) struct ValidatedFragments {
    arguments_on_one_line: Vec<bool>,
    alpine: Vec<(usize, CodeFragment)>,
}

#[derive(Clone)]
struct FragmentChecks {
    seen: Vec<bool>,
    arguments_on_one_line: Vec<bool>,
    alpine: Vec<(usize, CodeFragment)>,
}

impl FragmentChecks {
    fn new(count: usize) -> Self {
        Self {
            seen: vec![false; count],
            arguments_on_one_line: vec![false; count],
            alpine: Vec::new(),
        }
    }

    fn inline_directive<'a>(
        &mut self,
        blocks: &mut Directives<'a>,
        directive: &Directive<'a>,
        index: usize,
    ) -> bool {
        self.arguments_on_one_line[index] = true;
        inline_directive(blocks, directive, index, false)
    }

    fn attribute_directive<'a>(
        &mut self,
        blocks: &mut Directives<'a>,
        directive: &Directive<'a>,
        index: usize,
    ) -> bool {
        let multiline = directive.arguments.contains(['\r', '\n']);
        if !multiline {
            self.arguments_on_one_line[index] = true;
        }
        inline_directive(blocks, directive, index, true)
    }

    fn into_validated(self) -> Result<ValidatedFragments, usize> {
        if let Some(missing) = self.seen.iter().position(|&seen| !seen) {
            return Err(missing);
        }
        Ok(ValidatedFragments {
            arguments_on_one_line: self.arguments_on_one_line,
            alpine: self.alpine,
        })
    }
}

struct Preserved {
    marker: String,
    source: String,
    fragments: Vec<usize>,
    unquoted: bool,
    single_quoted: bool,
}

struct ScriptEscapes {
    fragments: Vec<usize>,
    count: usize,
}

enum AttributePart<'a> {
    Text(&'a str),
    Echo {
        fragment: usize,
        node: Echo<'a>,
        width: usize,
    },
}

struct QuotedAttribute<'a> {
    name: &'a str,
    quote: Quote,
    parts: Vec<AttributePart<'a>>,
}

impl QuotedAttribute<'_> {
    fn render(
        &self,
        engine: &Engine,
        indent: &str,
        attribute_indent: &str,
        cached_php: &[Option<String>],
        original: impl FnOnce() -> Option<String>,
    ) -> Option<(String, Vec<usize>)> {
        if self.quote == Quote::None {
            return None;
        }
        let render_single = || {
            let mut value = String::new();
            let mut fragments = Vec::new();
            for part in &self.parts {
                match part {
                    AttributePart::Text(text) => value.push_str(text),
                    AttributePart::Echo { fragment, node, .. } => {
                        let cached = cached_php.get(*fragment).and_then(Option::as_deref);
                        let echo = single_line_echo(node, engine, indent, cached)?;
                        value.push_str(&echo);
                        fragments.push(*fragment);
                    }
                }
            }
            Some((value, fragments))
        };
        let render_multiline = || {
            let mut value = String::new();
            let mut fragments = Vec::new();
            for part in &self.parts {
                match part {
                    AttributePart::Text(text) => value.push_str(text),
                    AttributePart::Echo { fragment, node, .. } => {
                        let cached = cached_php.get(*fragment).and_then(Option::as_deref);
                        let prefix = self.name.len() + 2 + value.chars().count();
                        let echo = multiline_echo(node, engine, attribute_indent, prefix, cached)
                            .or_else(|| single_line_echo(node, engine, indent, cached))?;
                        value.push_str(&echo);
                        fragments.push(*fragment);
                    }
                }
            }
            Some((value, fragments))
        };
        let fits_on_broken_tag_line = |value: &String| {
            let php = &engine.php;
            let indent = php.depth(attribute_indent) * php.settings.tab_width;
            let width = indent + self.name.len() + value.chars().count() + 3;
            width <= php.settings.print_width
        };
        let (value, fragments) = render_single()
            .filter(|(value, _)| fits_on_broken_tag_line(value))
            .or_else(render_multiline)?;
        // Match the ordinary HTML printer's quote preference when both
        // delimiters are safe. Escaping PHP quotes would change its source.
        let quote = match (value.contains('"'), value.contains('\'')) {
            (false, _) => '"',
            (true, false) => '\'',
            (true, true) => return Some((original()?, fragments)),
        };
        Some((format!("{}={quote}{value}{quote}", self.name), fragments))
    }
}

fn single_line_echo(
    echo: &Echo<'_>,
    engine: &Engine,
    indent: &str,
    cached: Option<&str>,
) -> Option<String> {
    if echo.kind.is_client() || echo.source.contains(['\r', '\n']) {
        return None;
    }
    let output = echo.format_with_cached(engine, indent, "\n", cached)?;
    (!output.contains(['\r', '\n'])).then_some(output)
}

fn multiline_echo(
    echo: &Echo<'_>,
    engine: &Engine,
    indent: &str,
    prefix: usize,
    cached: Option<&str>,
) -> Option<String> {
    if echo.kind.is_client() || echo.source.contains('\r') {
        return None;
    }
    let php = &engine.php;
    let (open, _) = echo.kind.delimiters();
    let levels = (prefix + open.len() + 1).div_ceil(php.settings.tab_width.max(1));
    let depth = php.depth(indent) + levels;
    let print_width = php.settings.print_width;
    let indent_cols = depth * php.settings.tab_width.max(1);
    let remaining_width = print_width.saturating_sub(indent_cols);
    let too_narrow_to_break = remaining_width < print_width / 3;
    if too_narrow_to_break {
        return None;
    }
    if let Some(formatted) = cached
        && indent_cols + formatted.len() + 6 <= print_width
    {
        return None;
    }
    let measured = php.indent(depth);
    let output = echo.format(engine, &measured, "\n")?;
    let (first, rest) = output.split_once('\n')?;
    let mut rebased = first.to_owned();
    for line in rest.split('\n') {
        let line = line.strip_prefix(measured.as_str())?;
        let would_leave_trailing_indent = line.trim().is_empty();
        if would_leave_trailing_indent {
            return None;
        }
        rebased.push('\n');
        rebased.push_str(line);
    }
    Some(rebased)
}

fn reformatted_attribute(name: &str) -> bool {
    matches!(name, "class" | "style" | "srcset" | "sizes" | "allow")
        || name.starts_with("on")
        || name.bytes().any(|byte| byte.is_ascii_uppercase())
}

fn preview_padding(
    fragment: &Fragment<'_>,
    index: usize,
    php: &PhpFormatter,
    indent: &str,
    arguments_on_one_line: bool,
) -> (usize, Option<String>) {
    let (width, cached) = match fragment {
        Fragment::Echo(echo) => echo.preview_width(php, indent),
        Fragment::Directive(directive) => {
            let name = &directive.keyword;
            let arguments = directive.arguments;
            let prefix = directive.prefix();
            if arguments.is_empty() {
                (prefix.len(), None)
            } else {
                let preview = if arguments_on_one_line {
                    php.arguments_on_one_line(name, arguments)
                } else {
                    php.arguments(name, arguments, indent, "\n")
                };
                let raw_preview = preview.as_deref().unwrap_or(arguments);
                let (first_line, _) = split_line(raw_preview);
                let prefix_width = if space_before_arguments(name) {
                    prefix.trim_end().len() + 1
                } else {
                    prefix.len()
                };
                let width = if raw_preview.contains(['\r', '\n'])
                    && block_opener(name, arguments).is_some()
                {
                    php.settings.print_width
                } else {
                    prefix_width + first_line.len()
                };
                let cached = preview.filter(|output| !output.contains(['\r', '\n', '\t']));
                (width, cached)
            }
        }
        Fragment::TagComment(source) => {
            let width = if source.contains(['\r', '\n']) {
                php.settings.print_width
            } else {
                source.len()
            };
            (width, None)
        }
        _ => return (0, None),
    };
    let digits = index.checked_ilog10().unwrap_or(0) as usize + 1;
    let marker_len = MARKER.len() + marker_kind(fragment).len() + digits + 1;
    (width.saturating_sub(marker_len), cached)
}

fn conservative_indent(root: &Root<'_>, parent: Option<NodeId>, engine: &Engine) -> String {
    // Include room for a wrapped start tag and any root/document indentation.
    engine.php.indent(3 + element_depth(root, parent))
}

fn element_depth(root: &Root<'_>, mut node: Option<NodeId>) -> usize {
    let mut depth = 0;
    while let Some(id) = node {
        if matches!(root[id].kind, NodeKind::Element(_)) {
            depth += 1;
        }
        node = root[id].parent;
    }
    depth
}

#[derive(Clone, Copy)]
pub(super) enum Site {
    Text,
    TitleText,
    StyleValue,
    AttributeName,
    AttributeWithValue,
    QuotedValue,
    QuotedAlpineValue,
    QuotedDataValue,
    QuotedComponentBinding,
    ScriptExpression,
    ScriptString,
    ScriptTemplate,
    ScriptComment,
    ScriptBlock,
    JsonString,
    JsonValue,
}

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    pub(super) fn new(fragments: &'parsed [Fragment<'a>]) -> Self {
        Self {
            fragments,
            padding: vec![0; fragments.len()],
            cached_php: vec![None; fragments.len()],
            arguments_on_one_line: vec![false; fragments.len()],
            strings: Vec::new(),
            json_directives: Vec::new(),
            attributes: Vec::new(),
            script_escapes: None,
            alpine: Vec::new(),
        }
    }

    pub(super) fn measure_at_depth(
        &mut self,
        html: &str,
        masked_source: &str,
        masked_root: &Root<'_>,
        boundary_deltas: &[(usize, isize)],
        php: &PhpFormatter,
    ) -> Option<String> {
        if self.is_empty() || !contains_marker(html) {
            return None;
        }
        let mut elements: Vec<_> = masked_root
            .nodes
            .iter()
            .filter(|node| matches!(node.kind, NodeKind::Element(_)))
            .map(|node| node.span.start as usize..node.span.end as usize)
            .collect();
        elements.sort_unstable_by_key(|span| span.start);
        let mut element_cursor = 0;
        let mut delta_cursor = 0;
        let mut blade_depth: isize = 0;
        let mut active_ends: Vec<usize> = Vec::new();
        let mut padding = self.padding.clone();
        let mut cached_php = vec![None; self.fragments.len()];
        let mut remaining_masked = masked_source;
        while let Some((before, marker)) = split_once_marker(remaining_masked) {
            let start = masked_source.len() - remaining_masked.len() + before.len();
            let (index, rest) = fragment_index(marker)?;
            let fragment = self.fragments.get(index)?;
            let filler = rest.get(..self.padding[index])?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            while let Some(span) = elements.get(element_cursor) {
                if span.start > start {
                    break;
                }
                if span.end > start {
                    active_ends.push(span.end);
                }
                element_cursor += 1;
            }
            active_ends.retain(|&end| end > start);
            while let Some(&(offset, delta)) = boundary_deltas.get(delta_cursor) {
                if offset >= start {
                    break;
                }
                blade_depth += delta;
                delta_cursor += 1;
            }
            let depth = active_ends.len().saturating_add_signed(blade_depth);
            let (pad, cached) = preview_padding(
                fragment,
                index,
                php,
                &php.indent(depth),
                self.arguments_on_one_line[index],
            );
            padding[index] = pad;
            cached_php[index] = cached;
            remaining_masked = &rest[self.padding[index]..];
        }
        if padding == self.padding {
            self.cached_php = cached_php;
            return None;
        }
        let mut output = String::with_capacity(html.len());
        let mut remaining = html;
        while let Some((before, marker)) = split_once_marker(remaining) {
            let (index, rest) = fragment_index(marker)?;
            let filler = rest.get(..self.padding[index])?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            output.push_str(before);
            output.push_str(MARKER);
            output.push_str(&marker[..marker.len() - rest.len()]);
            output.extend(std::iter::repeat_n('_', padding[index]));
            remaining = &rest[self.padding[index]..];
        }
        output.push_str(remaining);
        self.padding = padding;
        self.cached_php = cached_php;
        Some(output)
    }

    pub(super) fn write_chunk(&self, chunk: &InlineChunk<'_>, output: &mut String) {
        for part in &chunk.parts {
            match part {
                InlinePart::Text(text) => output.push_str(text),
                InlinePart::Blade(index) => {
                    let fragment = &self.fragments[*index];
                    let comment = comment_fragment(fragment);
                    if comment {
                        output.push_str("/*");
                    }
                    write!(output, "{MARKER}{}{index}_", marker_kind(fragment)).unwrap();
                    output.extend(std::iter::repeat_n('_', self.padding[*index]));
                    if comment {
                        output.push_str("*/");
                    }
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    pub fn has_echoes(&self) -> bool {
        self.fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::Echo(_)))
    }

    pub fn has_directives(&self) -> bool {
        self.fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::Directive(_)))
    }

    /// Lift supported echoes out of the projection before it reaches Oxc's
    /// printer. The old restoration path still handles mixed or multiline values.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn ast_layout(&self, source: &str, engine: &Engine) -> Option<Layout> {
        if !self.has_echoes() || has_ignore_marker(source) {
            return None;
        }
        let allocator = Allocator::default();
        let root = HtmlParser::new(&allocator, source, Dialect::Xhtml)
            .parse()
            .ok()?;
        self.ast_layout_with_root(source, &root, engine)
    }

    pub fn ast_layout_with_root(
        &self,
        source: &str,
        root: &Root<'_>,
        engine: &Engine,
    ) -> Option<Layout> {
        if !self.has_echoes() || has_ignore_marker(source) {
            return None;
        }
        let mut layout = Layout::default();
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Element(element) => {
                    if !contains_marker(element.start_tag.slice(source))
                        || !matches!(element.namespace, Namespace::Html | Namespace::Svg)
                    {
                        continue;
                    }
                    let owner = ElementKind::classify(element.name.slice(source));
                    let mut cached_indents: Option<(String, String)> = None;
                    for attribute in &element.attributes {
                        let name = attribute.name.slice(source);
                        let class = name == "class";
                        if owner.attribute(name) != AttributeKind::Plain
                            || (!class && reformatted_attribute(name))
                        {
                            continue;
                        }
                        let Some(value) =
                            attribute.value.filter(|value| value.quote != Quote::None)
                        else {
                            continue;
                        };
                        let content = value.span.slice(source);
                        if !contains_marker(content) || content.contains(['&', '\r', '\n']) {
                            continue;
                        }
                        let sorted;
                        let content = if class {
                            sorted = engine.sort_classes(content);
                            sorted.as_str()
                        } else {
                            content
                        };
                        let Some(parts) = self.echo_parts(content) else {
                            continue;
                        };
                        let attribute_node = QuotedAttribute {
                            name,
                            quote: value.quote,
                            parts,
                        };
                        let span = attribute.span();
                        let original =
                            || Some(self.preserve(span.slice(source), String::new())?.source);
                        let (indent, attribute_indent) = cached_indents.get_or_insert_with(|| {
                            let depth = element_depth(root, node.parent);
                            (engine.php.indent(3 + depth), engine.php.indent(1 + depth))
                        });
                        let Some((printed, fragments)) = attribute_node.render(
                            engine,
                            indent,
                            attribute_indent,
                            &self.cached_php,
                            original,
                        ) else {
                            continue;
                        };
                        layout.add(span.start as usize..span.end as usize, printed, fragments);
                    }
                }
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    let Some(parent) = node.parent else { continue };
                    if !contains_marker(text) || !normal_markup_context(root, parent, true) {
                        continue;
                    }
                    let Some(parts) = self.echo_parts(text) else {
                        continue;
                    };
                    let indent = conservative_indent(root, node.parent, engine);
                    let mut offset = node.span.start as usize;
                    for part in parts {
                        match part {
                            AttributePart::Text(text) => offset += text.len(),
                            AttributePart::Echo {
                                fragment,
                                node,
                                width,
                            } => {
                                let cached =
                                    self.cached_php.get(fragment).and_then(Option::as_deref);
                                if let Some(printed) =
                                    single_line_echo(&node, engine, &indent, cached)
                                {
                                    layout.add(offset..offset + width, printed, vec![fragment]);
                                }
                                offset += width;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Some(layout)
    }

    fn echo_parts<'s>(&self, mut text: &'s str) -> Option<Vec<AttributePart<'s>>>
    where
        'a: 's,
    {
        let mut parts = Vec::new();
        while let Some((before, marker)) = split_once_marker(text) {
            let (index, rest) = fragment_index(marker)?;
            let Fragment::Echo(echo) = self.fragments.get(index)? else {
                return None;
            };
            let (filler, remaining) = rest.split_at_checked(self.padding[index])?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            parts.push(AttributePart::Text(before));
            parts.push(AttributePart::Echo {
                fragment: index,
                node: *echo,
                width: MARKER.len() + marker.len() - remaining.len(),
            });
            text = remaining;
        }
        parts.push(AttributePart::Text(text));
        Some(parts)
    }

    pub fn separate_attribute_names_with_root(
        &self,
        source: &str,
        parsed: &Root<'_>,
    ) -> Option<String> {
        if !self.has_directives() {
            return None;
        }
        let mut output = String::new();
        let mut copied = 0;
        for node in &parsed.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            for attribute in &element.attributes {
                let name = attribute.name.slice(source);
                let Some((index, suffix)) = name.strip_prefix(MARKER).and_then(fragment_index)
                else {
                    continue;
                };
                let fragment = self.fragments.get(index)?;
                if !matches!(fragment, Fragment::Directive(_))
                    || attribute.value.is_none()
                    || suffix.len() <= self.padding[index]
                {
                    continue;
                }
                let start = attribute.name.end as usize - suffix.len() + self.padding[index];
                output.push_str(&source[copied..start]);
                output.push(' ');
                copied = start;
            }
        }
        if copied == 0 {
            return None;
        }
        output.push_str(&source[copied..]);
        Some(output)
    }

    pub fn use_validated(&mut self, mut validated: ValidatedFragments) {
        self.arguments_on_one_line = validated.arguments_on_one_line;
        validated.alpine.sort_unstable_by_key(|(index, _)| *index);
        self.alpine = validated.alpine;
    }

    /// Fragments that Alpine code validated like a script body.
    pub fn alpine_fragments(&self) -> &[(usize, CodeFragment)] {
        &self.alpine
    }

    pub fn restore_raw(&self, mut text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        while let Some((before, marker)) = split_once_marker(text) {
            let Some((index, rest)) = fragment_index(marker) else {
                out.push_str(before);
                out.push_str(MARKER);
                text = marker;
                continue;
            };
            let Some(fragment) = self.fragments.get(index) else {
                out.push_str(before);
                out.push_str(MARKER);
                text = marker;
                continue;
            };
            let (before, rest) = if comment_fragment(fragment) {
                match (before.strip_suffix("/*"), rest.strip_prefix("*/")) {
                    (Some(b), Some(r)) => (b, r),
                    _ => (before, rest),
                }
            } else {
                (before, rest)
            };
            out.push_str(before);
            out.push_str(fragment.source());
            let pad = self.padding.get(index).copied().unwrap_or(0);
            text = rest
                .get(..pad)
                .filter(|filler| filler.bytes().all(|byte| byte == b'_'))
                .map_or(rest, |_| &rest[pad..]);
        }
        out.push_str(text);
        out
    }

    pub fn validate(
        &self,
        root: &Root<'_>,
        source: &str,
        embedded_bodies: &[(NodeId, String)],
    ) -> Result<ValidatedFragments, (Option<usize>, &'static str)> {
        if self.is_empty() {
            return Ok(ValidatedFragments::default());
        }
        let mut checks = FragmentChecks::new(self.fragments.len());
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    let Some(first) = MARKER_FINDER.find(text.as_bytes()) else {
                        continue;
                    };
                    let offset = node.span.start as usize + first;
                    let parent = node.parent.unwrap();
                    let projected = embedded_bodies.iter().find(|(id, _)| *id == parent);
                    let script_type = match &root[parent].kind {
                        NodeKind::Element(element) if element.key == "script" => {
                            script_type(element, source, projected.is_some())
                        }
                        _ => None,
                    };
                    let (valid, reason) = if let Some(script_type) = script_type {
                        let text = projected.map_or(text, |(_, projected)| projected);
                        (
                            self.validate_script(text, script_type, &mut checks),
                            "Blade syntax is in an unsupported <script> context",
                        )
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "script"
                        && let Some(variant) = script_json_variant(element, source)
                    {
                        (
                            self.validate_json(text, variant, &mut checks),
                            "Blade syntax is in an unsupported JSON <script> context",
                        )
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "title"
                    {
                        (
                            self.record_fragments(text, Site::TitleText, &mut checks, || {
                                normal_markup_context(root, root[parent].parent.unwrap(), true)
                            }),
                            "Blade syntax is in an unsupported <title> context",
                        )
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "style"
                        && matches!(element.namespace, Namespace::Html | Namespace::Svg)
                    {
                        (
                            embedded::style_variant(element, source).is_some_and(|variant| {
                                if let Some((_, body)) = projected {
                                    self.validate_style(body, variant, &mut checks)
                                } else {
                                    embedded::restore_at_rules(text).is_some_and(|css| {
                                        self.validate_style(&css, variant, &mut checks)
                                    })
                                }
                            }),
                            "Blade syntax is in an unsupported <style> context",
                        )
                    } else {
                        (
                            self.record_fragments(text, Site::Text, &mut checks, || {
                                normal_markup_context(root, parent, true)
                            }),
                            "Blade syntax is in an unsupported HTML, attribute, script, or style context",
                        )
                    };
                    if !valid {
                        return Err((Some(offset), reason));
                    }
                }
                NodeKind::Element(element) => {
                    if !contains_marker(element.start_tag.slice(source)) {
                        continue;
                    }
                    let parent = node.parent.unwrap();
                    let markup_context = normal_markup_context(root, parent, true);
                    let owner = ElementKind::classify(element.name.slice(source));
                    let mut blocks = Directives::default();
                    for attribute in &element.attributes {
                        let name = attribute.name.slice(source);
                        if !self.record_fragments_in(
                            name,
                            match attribute.value {
                                Some(_) => Site::AttributeWithValue,
                                None => Site::AttributeName,
                            },
                            &mut checks,
                            &mut blocks,
                            || markup_context,
                        ) {
                            return Err((
                                Some(attribute.name.start as usize),
                                "Blade syntax is in an unsupported HTML attribute context",
                            ));
                        }
                        let kind = owner.attribute(name);
                        let checked_as_code = match (kind, attribute.value) {
                            (AttributeKind::Alpine(kind), Some(value))
                                if value.quote != Quote::None =>
                            {
                                self.validate_alpine(value.span.slice(source), kind, &mut checks)
                            }
                            _ => false,
                        };
                        if let Some(value) = attribute.value
                            && !checked_as_code
                            && !self.record_fragments(
                                value.span.slice(source),
                                if name == "x-data" && value.quote == Quote::Double {
                                    Site::QuotedDataValue
                                } else if value.quote == Quote::Double
                                    && kind == AttributeKind::BladeBinding
                                {
                                    Site::QuotedComponentBinding
                                } else if value.quote != Quote::None
                                    && matches!(kind, AttributeKind::Alpine(_))
                                {
                                    Site::QuotedAlpineValue
                                } else {
                                    Site::QuotedValue
                                },
                                &mut checks,
                                || markup_context,
                            )
                        {
                            return Err((
                                Some(value.span.start as usize),
                                "Blade syntax is in an unsupported HTML attribute value context",
                            ));
                        }
                    }
                    if blocks.current().is_some() {
                        return Err((
                            Some(element.start_tag.start as usize),
                            "unclosed Blade directive inside HTML start tag",
                        ));
                    }
                }
                _ => {}
            }
        }
        checks.into_validated().map_err(|missing| {
            let needle = format!(
                "{MARKER}{}{missing}_",
                marker_kind(&self.fragments[missing])
            );
            (
                source.find(&needle),
                "Blade syntax is in an unsupported HTML, attribute, script, or style context",
            )
        })
    }

    // Keep source attributes for the ambiguous-quote fallback, and hide each
    // JS literal whose delimiter and escapes depend on unknown echo output.
    pub fn check_protected_markers(&self, html: &str) -> bool {
        let has_protected = |bytes: &[u8]| {
            PROTECTED_MARKER_FINDER.find(bytes).is_some()
                && (memmem::find(bytes, STRING_PREFIX.as_bytes()).is_some()
                    || memmem::find(bytes, JSON_PREFIX.as_bytes()).is_some())
        };
        let bytes = html.as_bytes();
        !has_protected(bytes)
            && ATTR_MARKER_FINDER.find(bytes).is_none()
            && !self.fragments.iter().any(|fragment| {
                let bytes = fragment.source().as_bytes();
                has_protected(bytes) || ATTR_MARKER_FINDER.find(bytes).is_some()
            })
    }

    pub fn protect_literals_with_root(
        &mut self,
        html: &str,
        parsed: &Root<'_>,
    ) -> Option<Option<String>> {
        if !self.check_protected_markers(html) {
            return None;
        }
        if self.is_empty() {
            return Some(None);
        }
        enum LiteralSpan {
            JsString(usize, usize),
            JsonDirective(usize, usize),
        }
        let mut spans = Vec::new();
        let mut js_allocator: Option<Allocator> = None;
        for node in &parsed.nodes {
            if let NodeKind::Element(element) = &node.kind {
                if contains_marker(element.start_tag.slice(html)) {
                    for attribute in &element.attributes {
                        if let Some(value) = attribute.value
                            && contains_marker(value.span.slice(html))
                        {
                            let text = attribute.span().slice(html);
                            let marker = format!("{ATTRIBUTE_PREFIX}{}__", self.attributes.len());
                            let preserved = Preserved {
                                unquoted: value.quote == Quote::None,
                                single_quoted: value.quote == Quote::Single,
                                ..self.preserve(text, marker)?
                            };
                            self.attributes.push(preserved);
                        }
                    }
                }
            }
            let NodeKind::Text(_) = &node.kind else {
                continue;
            };
            let Some(parent) = node.parent else { continue };
            let NodeKind::Element(element) = &parsed[parent].kind else {
                continue;
            };
            if element.key != "script" {
                continue;
            }
            let body = node.span.slice(html);
            if !contains_marker(body) {
                continue;
            }
            if let Some(source_type) = script_type(element, html, false) {
                let js_allocator = js_allocator.get_or_insert_with(Allocator::default);
                let script = Parser::new(js_allocator, body, source_type).parse();
                for (start, end) in script::marker_strings(&script.program) {
                    spans.push(LiteralSpan::JsString(
                        node.span.start as usize + start,
                        node.span.start as usize + end,
                    ));
                }
            } else if script_json_variant(element, html).is_some() {
                for (start, end, _) in self.bare_json_directive_spans(body) {
                    spans.push(LiteralSpan::JsonDirective(
                        node.span.start as usize + start,
                        node.span.start as usize + end,
                    ));
                }
            }
        }
        let has_escapes = self
            .fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::ScriptEscape(_)));
        if spans.is_empty() && !has_escapes {
            return Some(None);
        }
        spans.sort_unstable_by_key(|span| match *span {
            LiteralSpan::JsString(start, end) | LiteralSpan::JsonDirective(start, end) => {
                (start, end)
            }
        });
        let mut protected = String::new();
        let mut copied = 0;
        for span in spans {
            match span {
                LiteralSpan::JsString(start, end) => {
                    let mut marker = format!("{STRING_PREFIX}{}__", self.strings.len());
                    marker.extend(std::iter::repeat_n(
                        '_',
                        (end - start).saturating_sub(marker.len() + 2),
                    ));
                    let literal = self.preserve(&html[start..end], marker)?;
                    if literal
                        .fragments
                        .iter()
                        .all(|&index| matches!(self.fragments[index], Fragment::ScriptEscape(_)))
                    {
                        continue;
                    }
                    protected.push_str(&html[copied..start]);
                    protected.push('\'');
                    protected.push_str(&literal.marker);
                    protected.push('\'');
                    self.strings.push(literal);
                    copied = end;
                }
                LiteralSpan::JsonDirective(start, end) => {
                    let mut marker = format!("{JSON_PREFIX}{}__", self.json_directives.len());
                    marker.extend(std::iter::repeat_n(
                        '_',
                        (end - start).saturating_sub(marker.len() + 2),
                    ));
                    protected.push_str(&html[copied..start]);
                    protected.push('"');
                    protected.push_str(&marker);
                    protected.push('"');
                    self.json_directives
                        .push((marker, html[start..end].to_owned()));
                    copied = end;
                }
            }
        }
        if copied == 0 {
            return self.expose_script_escapes(html.to_owned()).map(Some);
        }
        protected.push_str(&html[copied..]);
        self.expose_script_escapes(protected).map(Some)
    }

    fn expose_script_escapes(&mut self, html: String) -> Option<String> {
        if !self
            .fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::ScriptEscape(_)))
        {
            return Some(html);
        }
        let mut projected = String::with_capacity(html.len());
        let mut remaining = html.as_str();
        let mut fragments = Vec::new();
        while let Some((before, marker)) = remaining.split_once(MARKER) {
            let (index, rest) = fragment_index(marker)?;
            projected.push_str(before);
            if let Fragment::ScriptEscape(original) = self.fragments.get(index)? {
                projected.push_str(original);
                fragments.push(index);
            } else {
                projected.push_str(MARKER);
                projected.push_str(&marker[..marker.len() - rest.len()]);
            }
            remaining = rest;
        }
        projected.push_str(remaining);
        self.script_escapes = Some(ScriptEscapes {
            count: projected.matches("@@").count(),
            fragments,
        });
        Some(projected)
    }

    pub fn check_script_escapes(&self, html: &str) -> Option<()> {
        self.script_escapes
            .as_ref()
            .is_none_or(|escapes| html.matches("@@").count() == escapes.count)
            .then_some(())
    }

    fn preserve(&self, mut text: &str, marker: String) -> Option<Preserved> {
        let mut source = String::new();
        let mut fragments = Vec::new();
        while let Some((before, tail)) = text.split_once(MARKER) {
            let (index, rest) = fragment_index(tail)?;
            let fragment = self.fragments.get(index)?;
            let (before, rest) = if comment_fragment(fragment) {
                (before.strip_suffix("/*")?, rest.strip_prefix("*/")?)
            } else {
                (before, rest)
            };
            source.push_str(before);
            source.push_str(fragment.source());
            let (padding, rest) = rest.split_at_checked(self.padding[index])?;
            if !padding.bytes().all(|byte| byte == b'_') {
                return None;
            }
            fragments.push(index);
            text = rest;
        }
        source.push_str(text);
        Some(Preserved {
            marker,
            source,
            fragments,
            unquoted: false,
            single_quoted: false,
        })
    }

    pub fn restore(
        &self,
        html: &str,
        engine: &Engine,
        newline: &str,
        rendered: &[usize],
    ) -> Option<String> {
        let mut consumed = rendered.to_vec();
        if let Some(escapes) = &self.script_escapes {
            consumed.extend_from_slice(&escapes.fragments);
        }
        for item in &self.strings {
            consumed.extend_from_slice(&item.fragments);
        }
        let mut preserved = Vec::new();
        if !self.attributes.is_empty() && ATTR_MARKER_FINDER.find(html.as_bytes()).is_some() {
            preserved.resize(self.attributes.len(), false);
            for tail in html.split(ATTRIBUTE_PREFIX).skip(1) {
                let index = tail.split_once('_')?.0.parse::<usize>().ok()?;
                if std::mem::replace(preserved.get_mut(index)?, true) {
                    return None;
                }
                consumed.extend_from_slice(&self.attributes[index].fragments);
            }
        }
        let html = if !self.json_directives.is_empty() {
            Cow::Owned(Self::restore_tokens(
                html,
                JSON_PREFIX,
                vec![true; self.json_directives.len()],
                |index| {
                    let (marker, source) = &self.json_directives[index];
                    (marker, source)
                },
            )?)
        } else {
            Cow::Borrowed(html)
        };
        let mut restored = self.restore_fragments(&html, engine, newline, true, &consumed)?;
        if !self.strings.is_empty() {
            restored = Self::restore_tokens(
                &restored,
                STRING_PREFIX,
                vec![true; self.strings.len()],
                |index| {
                    let item = &self.strings[index];
                    (&item.marker, &item.source)
                },
            )?;
        }
        if !preserved.is_empty() {
            restored = Self::restore_tokens(&restored, ATTRIBUTE_PREFIX, preserved, |index| {
                let item = &self.attributes[index];
                (&item.marker, &item.source)
            })?;
        }
        Some(restored)
    }

    fn restore_tokens<'source>(
        mut remaining: &str,
        prefix: &str,
        mut pending: Vec<bool>,
        token: impl Fn(usize) -> (&'source str, &'source str),
    ) -> Option<String> {
        let mut restored = String::with_capacity(remaining.len());
        while let Some(offset) = remaining.find(prefix) {
            let (before, marker) = remaining.split_at(offset);
            let (digits, _) = marker[prefix.len()..].split_once('_')?;
            let index = digits.parse::<usize>().ok()?;
            if !std::mem::take(pending.get_mut(index)?) {
                return None;
            }
            let (placeholder, source) = token(index);
            let after = marker.strip_prefix(placeholder)?;
            let (before, after) = match before.as_bytes().last() {
                Some(&quote @ (b'\'' | b'"')) if after.as_bytes().first() == Some(&quote) => {
                    (&before[..before.len() - 1], &after[1..])
                }
                _ if prefix == JSON_PREFIX => return None,
                _ => (before, after),
            };
            restored.push_str(before);
            restored.push_str(source);
            remaining = after;
        }
        restored.push_str(remaining);
        (!pending.contains(&true)).then_some(restored)
    }

    pub fn restore_quotes<'h>(
        &self,
        html: &'h str,
        engine: &Engine,
        newline: &str,
        rendered: &[usize],
    ) -> Option<Cow<'h, str>> {
        if self.attributes.iter().all(|attribute| {
            !attribute.unquoted
                && attribute.fragments.iter().all(|&fragment| {
                    rendered.contains(&fragment)
                        || (memchr::memchr2(
                            b'"',
                            b'\'',
                            self.fragments[fragment].source().as_bytes(),
                        )
                        .is_none()
                            && !(attribute.single_quoted
                                && matches!(
                                    &self.fragments[fragment],
                                    Fragment::Directive(directive) if directive.keyword == "json"
                                )))
                })
        }) {
            return Some(Cow::Borrowed(html));
        }
        // Inspect values after restoring PHP, before committing to the HTML
        // printer's delimiter. A placeholder alone cannot inform this choice.
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, html, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut by_fragment = vec![None; self.fragments.len()];
        for item in &self.attributes {
            by_fragment[*item.fragments.first()?] = Some(item);
        }
        let mut quotes = Vec::new();
        for node in &parsed.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            if !contains_marker(element.start_tag.slice(html)) {
                continue;
            }
            for attribute in &element.attributes {
                let Some(value) = attribute.value else {
                    continue;
                };
                let text = value.span.slice(html);
                if value.quote == Quote::None || !contains_marker(text) {
                    continue;
                }
                let preserved_attr = self
                    .preserve(attribute.span().slice(html), String::new())
                    .and_then(|value| {
                        by_fragment[*value.fragments.first()?]
                            .filter(|item| item.fragments == value.fragments)
                    });
                // Quoting an unquoted echo can change how its output splits into attributes.
                if let Some(original) = preserved_attr
                    && original.unquoted
                {
                    quotes.push((
                        attribute.span().start as usize,
                        attribute.span().end as usize,
                        Cow::Borrowed(original.marker.as_str()),
                    ));
                    continue;
                }
                let restored = self.restore_fragments(text, engine, newline, false, &[])?;
                let preferred = if value.quote == Quote::Single {
                    '\''
                } else {
                    '"'
                };
                let alternate = if preferred == '"' { '\'' } else { '"' };
                let keep_single_for_json = preferred == '"'
                    && !restored.contains('\'')
                    && preserved_attr.is_some_and(|original| {
                        original.single_quoted
                            && original.fragments.iter().any(|&fragment| {
                                matches!(
                                    &self.fragments[fragment],
                                    Fragment::Directive(directive) if directive.keyword == "json"
                                )
                            })
                    });
                let quote = if keep_single_for_json {
                    alternate
                } else if !restored.contains(preferred) {
                    continue;
                } else if !restored.contains(alternate) {
                    alternate
                } else {
                    let item = preserved_attr?;
                    quotes.push((
                        attribute.span().start as usize,
                        attribute.span().end as usize,
                        Cow::Borrowed(item.marker.as_str()),
                    ));
                    continue;
                };
                let quote_str = if quote == '"' { "\"" } else { "'" };
                quotes.push((
                    value.span.start as usize - 1,
                    value.span.start as usize,
                    Cow::Borrowed(quote_str),
                ));
                quotes.push((
                    value.span.end as usize,
                    value.span.end as usize + 1,
                    Cow::Borrowed(quote_str),
                ));
            }
        }
        if quotes.is_empty() {
            return Some(Cow::Borrowed(html));
        }
        let mut out = String::with_capacity(html.len());
        let mut copied = 0;
        for (start, end, replacement) in quotes {
            out.push_str(&html[copied..start]);
            out.push_str(&replacement);
            copied = end;
        }
        out.push_str(&html[copied..]);
        Some(Cow::Owned(out))
    }

    fn restore_fragments(
        &self,
        mut html: &str,
        engine: &Engine,
        newline: &str,
        complete: bool,
        consumed: &[usize],
    ) -> Option<String> {
        let php = &engine.php;
        let mut blade = String::with_capacity(html.len());
        let mut found = vec![false; self.fragments.len()];
        for &index in consumed {
            if std::mem::replace(found.get_mut(index)?, true) {
                return None;
            }
        }
        while let Some((before, marker)) = split_once_marker(html) {
            let (index, rest) = fragment_index(marker)?;
            if std::mem::replace(found.get_mut(index)?, true) {
                return None;
            }
            let fragment = &self.fragments[index];
            let (before, rest) = if comment_fragment(fragment) {
                (before.strip_suffix("/*")?, rest.strip_prefix("*/")?)
            } else {
                (before, rest)
            };
            blade.push_str(before);
            let line = blade.rsplit(['\r', '\n']).next()?;
            let indent = line.trim_start_matches([' ', '\t']);
            let indent = &line[..line.len() - indent.len()];
            let padding = self.padding[index];
            let (filler, remaining) = rest.split_at_checked(padding)?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            html = remaining;
            match fragment {
                Fragment::Echo(echo) => {
                    let cached = self.cached_php.get(index).and_then(Option::as_deref);
                    blade.push_str(&echo.format_with_cached(engine, indent, newline, cached)?);
                }
                Fragment::RawPhp(value)
                | Fragment::ScriptPhp(value)
                | Fragment::Verbatim(value)
                | Fragment::Escaped(value)
                | Fragment::ScriptEscape(value)
                | Fragment::Comment(value)
                | Fragment::TagComment(value) => blade.push_str(value),
                Fragment::Directive(directive) => {
                    let name = &directive.keyword;
                    let arguments = directive.arguments;
                    let prefix = directive.prefix();
                    let cached = self.cached_php.get(index).and_then(Option::as_deref);
                    let formatted = if arguments.is_empty() {
                        String::new()
                    } else if self.arguments_on_one_line[index] {
                        cached
                            .map(str::to_owned)
                            .or_else(|| php.arguments_on_one_line(name, arguments))
                            .unwrap_or_else(|| arguments.to_owned())
                    } else if let Some(cached) = cached
                        && php.depth(indent) * php.settings.tab_width
                            + cached.len()
                            + name.len()
                            + 4
                            <= php.settings.print_width
                    {
                        cached.to_owned()
                    } else if let Some(formatted) = php.arguments(name, arguments, indent, newline)
                    {
                        formatted
                    } else if arguments.contains(['\r', '\n']) {
                        return None;
                    } else {
                        arguments.to_owned()
                    };
                    if name == "env" && formatted.contains(['"', '\r', '\n']) {
                        return None;
                    }
                    if !arguments.is_empty() && space_before_arguments(name) {
                        blade.push_str(prefix.trim_end());
                        blade.push(' ');
                    } else {
                        blade.push_str(prefix);
                    }
                    blade.push_str(&formatted);
                }
            }
        }
        if complete && found.into_iter().any(|present| !present) {
            return None;
        }
        blade.push_str(html);
        Some(blade)
    }

    fn validate_script(
        &self,
        source: &str,
        source_type: SourceType,
        checks: &mut FragmentChecks,
    ) -> bool {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, source_type).parse();
        parsed.diagnostics.is_empty()
            && self.validate_script_markers(
                source,
                script::markers(&parsed.program, source),
                checks,
            )
    }

    /// The start of an unquoted attribute value whose Blade block the HTML parser splits.
    pub fn unquoted_block_directive(&self, root: &Root<'_>, source: &str) -> Option<usize> {
        root.nodes.iter().find_map(|node| {
            let NodeKind::Element(element) = &node.kind else {
                return None;
            };
            element.attributes.iter().find_map(|attribute| {
                let value = attribute.value.filter(|value| value.quote == Quote::None)?;
                value
                    .span
                    .slice(source)
                    .split(MARKER)
                    .skip(1)
                    .filter_map(|marker| self.fragments.get(fragment_index(marker)?.0))
                    .any(|fragment| {
                        matches!(fragment, Fragment::Directive(directive)
                            if !is_leaf(&directive.keyword, directive.arguments))
                    })
                    .then_some(attribute.name.start as usize)
            })
        })
    }

    /// Validate Alpine code with Blade like a script body. Unsupported code is
    /// left to the attribute rules, which keep the value as written.
    fn validate_alpine(&self, value: &str, kind: Alpine, checks: &mut FragmentChecks) -> bool {
        if kind == Alpine::For || !value.contains(MARKER) {
            return false;
        }
        let Some(code) = crate::alpine::code_of(value) else {
            return false;
        };
        let Some(wrapped) = script::wrap_blocks(&code, |marker| self.block_role(marker)) else {
            return false;
        };
        let allocator = Allocator::default();
        let statements = matches!(kind, Alpine::Handler | Alpine::Statements);
        let Some((source, program, offset)) =
            script::parse_alpine(&allocator, &wrapped.code, statements)
        else {
            return false;
        };
        let spans: Vec<_> = wrapped
            .spans
            .iter()
            .map(|(start, end)| (start + offset, end + offset))
            .collect();
        let comments = source.matches(&format!("/*{MARKER}")).count();
        if !spans.is_empty()
            && !script::wrappers_are_blocks(
                source,
                SourceType::mjs(),
                &spans,
                (MARKER, comments),
                false,
            )
        {
            return false;
        }
        let block_comments: Vec<_> = wrapped
            .blocks
            .iter()
            .map(|marker| script::comment(marker))
            .collect();
        let mut markers: Vec<_> = script::markers(&program, source)
            .into_iter()
            .filter(|(text, _)| !block_comments.iter().any(|comment| comment == text))
            .collect();
        markers.extend(
            wrapped
                .blocks
                .iter()
                .map(|marker| (marker.as_str(), Site::ScriptBlock)),
        );
        if markers
            .iter()
            .map(|(marker, _)| marker.matches(MARKER).count())
            .sum::<usize>()
            != code.matches(MARKER).count()
        {
            return false;
        }
        let mut trial = checks.clone();
        let mut blocks = Directives::default();
        if !markers.iter().all(|(marker, site)| {
            self.record_fragments_in(marker, *site, &mut trial, &mut blocks, || true)
        }) || blocks.current().is_some()
        {
            return false;
        }
        for marker in code.split(MARKER).skip(1) {
            let Some((index, _)) = fragment_index(marker) else {
                return false;
            };
            let end = marker
                .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                .unwrap_or(marker.len());
            let role = self.block_role(&format!("{MARKER}{}", &marker[..end]));
            if matches!(self.fragments[index], Fragment::Directive(_)) {
                trial.arguments_on_one_line[index] = true;
            }
            trial
                .alpine
                .push((index, role.map_or(CodeFragment::Value, CodeFragment::Block)));
        }
        *checks = trial;
        true
    }

    fn block_role(&self, marker: &str) -> Option<BlockRole> {
        let (index, padding) = fragment_index(marker.strip_prefix(MARKER)?)?;
        if !padding.bytes().all(|byte| byte == b'_') {
            return None;
        }
        let Fragment::Directive(directive) = self.fragments.get(index)? else {
            return None;
        };
        alpine_block(&directive.keyword, directive.arguments)
    }

    fn bare_json_directive_spans(&self, source: &str) -> Vec<(usize, usize, usize)> {
        let bytes = source.as_bytes();
        let mut spans = Vec::new();
        let mut i = 0;
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        while i < bytes.len() {
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if bytes[i] == b'\\' {
                    escaped = true;
                } else if bytes[i] == delimiter {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                i = source[i + 2..]
                    .find('\n')
                    .map_or(bytes.len(), |end| i + 2 + end + 1);
                continue;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = source[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| i + 2 + end + 2);
                continue;
            }
            if matches!(bytes[i], b'"' | b'\'') {
                quote = Some(bytes[i]);
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(MARKER.as_bytes())
                && let Some((index, rest)) = fragment_index(&source[i + MARKER.len()..])
                && let Some(Fragment::Directive(directive)) = self.fragments.get(index)
                && directive.keyword == "json"
                && is_condition(directive.arguments)
            {
                let pad = self.padding[index];
                if let Some(filler) = rest.get(..pad)
                    && filler.bytes().all(|byte| byte == b'_')
                {
                    let end = source.len() - rest.len() + pad;
                    let after_ident = bytes
                        .get(end)
                        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
                    if !after_ident {
                        spans.push((i, end, index));
                        i = end;
                        continue;
                    }
                }
            }
            i += 1;
        }
        spans
    }

    fn validate_json(
        &self,
        source: &str,
        variant: JsonVariant,
        checks: &mut FragmentChecks,
    ) -> bool {
        let bare_spans = self.bare_json_directive_spans(source);
        let wrapped_source;
        let mut wrapped_indices = HashSet::new();
        let parse_source = if bare_spans.is_empty() {
            source
        } else {
            let mut out = String::with_capacity(source.len() + bare_spans.len() * 2);
            let mut copied = 0;
            for (start, end, index) in bare_spans {
                out.push_str(&source[copied..start]);
                out.push('"');
                out.push_str(&source[start..end]);
                out.push('"');
                wrapped_indices.insert(index);
                copied = end;
            }
            out.push_str(&source[copied..]);
            wrapped_source = out;
            &wrapped_source
        };
        let allocator = Allocator::default();
        let options = JsonFormatOptions {
            variant,
            ..JsonFormatOptions::default()
        };
        let Ok(parsed) = oxc_formatter_json::parse_for_format(&allocator, parse_source, options)
        else {
            return false;
        };
        let Some(expression) = parsed.expression else {
            return false;
        };
        let mut markers = Vec::new();
        for (value, in_object_key) in script::json_expression_markers(expression) {
            let is_wrapped = value
                .strip_prefix(MARKER)
                .and_then(fragment_index)
                .is_some_and(|(index, rest)| {
                    wrapped_indices.contains(&index) && rest.len() == self.padding[index]
                });
            if is_wrapped {
                if in_object_key {
                    return false;
                }
                markers.push((value, Site::JsonValue));
            } else {
                markers.push((value, Site::JsonString));
            }
        }
        self.validate_script_markers(parse_source, markers, checks)
    }

    fn validate_script_markers(
        &self,
        source: &str,
        markers: Vec<(&str, Site)>,
        checks: &mut FragmentChecks,
    ) -> bool {
        markers
            .iter()
            .map(|(marker, _)| marker.matches(MARKER).count())
            .sum::<usize>()
            == source.matches(MARKER).count()
            && markers
                .into_iter()
                .all(|(marker, site)| self.record_fragments(marker, site, checks, || true))
    }

    fn validate_style(
        &self,
        source: &str,
        variant: CssVariant,
        checks: &mut FragmentChecks,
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
        let mut count = 0;
        let mut pending = vec![parsed.stylesheet.statements.as_slice()];
        while let Some(statements) = pending.pop() {
            for statement in statements {
                match statement {
                    Statement::AtRule(rule) => {
                        let prelude_end = rule
                            .block
                            .as_ref()
                            .map_or(rule.span.end, |block| block.span.start);
                        let prelude = &source[rule.name.span.end as usize..prelude_end as usize];
                        count += prelude.matches(MARKER).count();
                        if !self.record_fragments(prelude, Site::StyleValue, checks, || true) {
                            return false;
                        }
                        if let Some(block) = &rule.block {
                            pending.push(&block.statements);
                        }
                    }
                    Statement::QualifiedRule(rule) => pending.push(&rule.block.statements),
                    Statement::KeyframeBlock(rule) => pending.push(&rule.block.statements),
                    Statement::Declaration(declaration) => {
                        let value = &source
                            [declaration.colon_span.end as usize..declaration.span.end as usize];
                        count += value.matches(MARKER).count();
                        if !self.record_fragments(value, Site::StyleValue, checks, || true) {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
        count == source.matches(MARKER).count()
    }

    fn record_fragments(
        &self,
        text: &str,
        site: Site,
        checks: &mut FragmentChecks,
        allowed: impl Fn() -> bool,
    ) -> bool {
        let mut blocks = Directives::default();
        self.record_fragments_in(text, site, checks, &mut blocks, allowed)
            && blocks.current().is_none()
    }

    fn record_fragments_in<'b>(
        &'b self,
        text: &str,
        site: Site,
        checks: &mut FragmentChecks,
        blocks: &mut Directives<'b>,
        allowed: impl Fn() -> bool,
    ) -> bool {
        let Some((_, markers)) = split_once_marker(text) else {
            return true;
        };
        for marker in markers.split(MARKER) {
            let Some((index, rest)) = fragment_index(marker) else {
                return false;
            };
            if index >= checks.seen.len() {
                return false;
            }
            let supported = match (&self.fragments[index], site) {
                (Fragment::Echo(echo), _) if !echo.can_format() => false,
                (
                    Fragment::Echo(..)
                    | Fragment::RawPhp(_)
                    | Fragment::Verbatim(_)
                    | Fragment::Escaped(_)
                    | Fragment::Comment(_),
                    Site::Text
                    | Site::QuotedValue
                    | Site::QuotedAlpineValue
                    | Site::QuotedDataValue
                    | Site::QuotedComponentBinding,
                ) => true,
                (
                    Fragment::RawPhp(_)
                    | Fragment::Verbatim(_)
                    | Fragment::Escaped(_)
                    | Fragment::Comment(_),
                    Site::TitleText,
                ) => true,
                (Fragment::RawPhp(_) | Fragment::TagComment(_), Site::AttributeName) => {
                    text.starts_with(MARKER) && rest.len() == self.padding[index]
                }
                (Fragment::Echo(echo), Site::AttributeName | Site::AttributeWithValue) => {
                    (text.starts_with(MARKER) && rest.len() == self.padding[index])
                        || (!echo.kind.is_client()
                            && text.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || b"_:-.".contains(&byte)
                            }))
                }
                (Fragment::Echo(echo), Site::ScriptExpression) => {
                    !echo.kind.is_client()
                        && text.starts_with(MARKER)
                        && rest.len() == self.padding[index]
                }
                (Fragment::Echo(echo), Site::ScriptString) => !echo.kind.is_client(),
                (
                    Fragment::ScriptEscape(_),
                    Site::ScriptString | Site::ScriptTemplate | Site::JsonString,
                ) => true,
                (Fragment::Echo(echo), Site::TitleText | Site::StyleValue) => {
                    !echo.kind.is_client()
                }
                (Fragment::Comment(_) | Fragment::ScriptPhp(_), Site::ScriptComment) => {
                    text.starts_with(&format!("/*{MARKER}")) && rest == "*/"
                }
                (Fragment::Directive(directive), _) => {
                    let name = &directive.keyword;
                    let arguments = directive.arguments;
                    let whole = text.starts_with(MARKER) && rest.len() == self.padding[index];
                    match site {
                        Site::Text | Site::TitleText => {
                            is_leaf(name, arguments) || is_custom_leaf(name, arguments)
                        }
                        Site::JsonValue => name == "json" && is_condition(arguments) && whole,
                        Site::QuotedValue
                        | Site::QuotedAlpineValue
                        | Site::QuotedDataValue
                        | Site::QuotedComponentBinding
                            if name != "env"
                                && !is_attribute_directive(name)
                                && (!matches!(
                                    site,
                                    Site::QuotedDataValue | Site::QuotedComponentBinding
                                ) || !is_script_directive(name)) =>
                        {
                            // Alpine code that is not valid JavaScript keeps its lines as written.
                            let multiline_code =
                                matches!(site, Site::QuotedAlpineValue | Site::QuotedDataValue);
                            (is_leaf(name, arguments)
                                || multiline_code
                                || !text.contains(['\r', '\n']))
                                && checks.inline_directive(blocks, directive, index)
                        }
                        Site::QuotedComponentBinding => name == "env" && whole,
                        Site::ScriptExpression => is_script_directive(name) && whole,
                        Site::ScriptBlock => {
                            whole
                                && alpine_block(name, arguments).is_some()
                                && checks.inline_directive(blocks, directive, index)
                        }
                        Site::QuotedDataValue => is_script_directive(name),
                        Site::AttributeName => {
                            whole
                                && (name == "php"
                                    || is_attribute_directive(name)
                                    || (!is_leaf(name, arguments)
                                        && checks.attribute_directive(blocks, directive, index)))
                        }
                        Site::AttributeWithValue => {
                            text.starts_with(MARKER)
                                && rest.len() > self.padding[index]
                                && !arguments.is_empty()
                                && block_opener(name, arguments).is_some()
                                && checks.inline_directive(blocks, directive, index)
                        }
                        _ => false,
                    }
                }
                _ => false,
            };
            if !supported || !allowed() || std::mem::replace(&mut checks.seen[index], true) {
                return false;
            }
        }
        true
    }
}

// Conditionals and loops can wrap Alpine statements. Bodies of other blocks,
// such as @php or @switch, are not JavaScript statements.
fn alpine_block(name: &str, arguments: &str) -> Option<BlockRole> {
    const BLOCKS: &[&str] = &[
        "if",
        "unless",
        "isset",
        "empty",
        "auth",
        "guest",
        "env",
        "production",
        "can",
        "cannot",
        "canany",
        "foreach",
        "forelse",
        "for",
        "while",
    ];
    let has_arguments = !arguments.is_empty();
    if let Some(block) = name.strip_prefix("end") {
        return (BLOCKS.contains(&block) && !has_arguments).then_some(BlockRole::Close);
    }
    if matches!(name, "else" | "empty") && !has_arguments
        || matches!(
            name,
            "elseif"
                | "elseauth"
                | "elseguest"
                | "elseenv"
                | "elsecan"
                | "elsecannot"
                | "elsecanany"
        )
    {
        return Some(BlockRole::Alternate);
    }
    let optional = matches!(name, "auth" | "guest" | "production");
    (BLOCKS.contains(&name) && (has_arguments || optional)).then_some(BlockRole::Open)
}

fn comment_fragment(fragment: &Fragment<'_>) -> bool {
    matches!(fragment, Fragment::Comment(_) | Fragment::ScriptPhp(_))
}

fn inline_directive<'a>(
    blocks: &mut Directives<'a>,
    directive: &Directive<'a>,
    index: usize,
    allow_multiline: bool,
) -> bool {
    let name = &directive.keyword;
    let arguments = directive.arguments;
    if !allow_multiline && arguments.contains(['\r', '\n']) {
        return false;
    }
    if is_leaf(name, arguments) {
        return true;
    }
    if blocks.transition(directive, index).is_some() {
        return true;
    }
    if let Some((ends, optional)) = block_opener(name, arguments)
        && (optional || !arguments.is_empty())
    {
        blocks.open(
            name.clone(),
            ends.iter().map(|end| (*end).into()).collect(),
            DirectiveHeader {
                source: directive.source,
                boundary: index,
            },
        );
        return true;
    }
    false
}

fn script_attribute<'a>(element: &Element<'_>, source: &'a str, name: &str) -> Option<&'a str> {
    element.attributes.iter().find_map(|attribute| {
        attribute
            .name
            .slice(source)
            .eq_ignore_ascii_case(name)
            .then_some(attribute.value?)
            .map(|value| value.span.slice(source))
    })
}

fn script_json_variant(element: &Element<'_>, source: &str) -> Option<JsonVariant> {
    if script_attribute(element, source, "src").is_some() {
        return None;
    }
    Some(match script_attribute(element, source, "lang") {
        Some("json") => JsonVariant::Json,
        Some("jsonc") => JsonVariant::Jsonc,
        Some("json5") => JsonVariant::Json5,
        None if script_attribute(element, source, "type").is_some_and(|kind| {
            kind.ends_with("json") || kind.ends_with("importmap") || kind == "speculationrules"
        }) =>
        {
            JsonVariant::Json
        }
        _ => return None,
    })
}

pub(super) fn script_type(
    element: &Element<'_>,
    source: &str,
    allow_src: bool,
) -> Option<SourceType> {
    let attribute = |name| script_attribute(element, source, name);
    if !allow_src && attribute("src").is_some() {
        return None;
    }
    let language = match (attribute("lang"), attribute("type")) {
        (Some("js" | "javascript"), _)
        | (None, None | Some("module" | "text/javascript" | "application/javascript")) => "js",
        (Some("ts" | "typescript"), _) | (None, Some("application/x-typescript")) => "ts",
        (Some("jsx"), _) | (None, Some("text/babel" | "text/jsx")) => "jsx",
        (Some("tsx"), _) => "tsx",
        _ => return None,
    };
    SourceType::from_extension(language).ok()
}

pub(crate) fn fragment_index(marker: &str) -> Option<(usize, &str)> {
    let (index, rest) = marker.split_once('_')?;
    let index = index.strip_prefix(['e', 'o', 'c']).unwrap_or(index);
    Some((index.parse().ok()?, rest))
}

fn marker_kind(fragment: &Fragment<'_>) -> &'static str {
    match fragment {
        Fragment::Echo(_) => "e",
        Fragment::Directive(directive) if !is_leaf(&directive.keyword, directive.arguments) => {
            let name = &directive.keyword;
            let arguments = directive.arguments;
            if block_opener(name, arguments)
                .is_some_and(|(_, optional)| optional || !arguments.is_empty())
            {
                "o"
            } else if name.starts_with("end") {
                "c"
            } else {
                ""
            }
        }
        _ => "",
    }
}
