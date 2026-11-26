use std::fmt::Write as _;

use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ObjectProperty, StringLiteral};
use oxc_ast_visit::{Visit, walk};
use oxc_css_parser::ast::Statement;
use oxc_formatter_css::{CssFormatOptions, CssRoot, CssVariant};
use oxc_htmlish_parser::{
    Dialect, Parser as HtmlParser,
    ast::{Element, Namespace, NodeId, NodeKind, Quote, Root},
};
use oxc_parser::Parser;
use oxc_span::SourceType;

use super::{embedded, layout::Layout, normal_markup_context, split_line};
use crate::ast::{
    AlpineBladeValue, AttributeKind, DirectiveHeader, Directives, Echo, ElementKind,
    grammar::{
        Directive, block_opener, is_attribute_directive, is_custom_leaf, is_leaf,
        is_script_directive, space_before_arguments,
    },
    inline::{Fragment, InlineChunk, InlinePart},
};
use crate::engine::Engine;
use crate::php::PhpFormatter;

pub(crate) const MARKER: &str = "bFmt_";

pub(super) struct InlineProjection<'parsed, 'a> {
    fragments: &'parsed [Fragment<'a>],
    padding: Vec<usize>,
    strings: Vec<Preserved>,
    attributes: Vec<Preserved>,
}

struct Preserved {
    marker: String,
    source: String,
    fragments: Vec<usize>,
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
        original: impl FnOnce() -> Option<String>,
    ) -> Option<(String, Vec<usize>)> {
        if self.quote == Quote::None {
            return None;
        }
        let value = |multiline: bool| {
            let mut value = String::new();
            let mut fragments = Vec::new();
            for part in &self.parts {
                match part {
                    AttributePart::Text(text) => value.push_str(text),
                    AttributePart::Echo { fragment, node, .. } => {
                        let single = || single_line_echo(node, engine, indent);
                        let echo = if multiline {
                            // `name="` and the text before the echo share its first line.
                            let prefix = self.name.len() + 2 + value.chars().count();
                            multiline_echo(node, engine, attribute_indent, prefix).or_else(single)
                        } else {
                            single()
                        };
                        value.push_str(&echo?);
                        fragments.push(*fragment);
                    }
                }
            }
            Some((value, fragments))
        };
        // Mago sees only an echo's indentation, so measure the whole attribute
        // where a broken start tag prints it before keeping it on one line.
        let (value, fragments) = value(false)
            .filter(|(value, _)| {
                let php = &engine.php;
                let indent = php.depth(attribute_indent) * php.settings.tab_width;
                let width = indent + self.name.len() + value.chars().count() + 3;
                width <= php.settings.print_width
            })
            .or_else(|| value(true))?;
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

fn single_line_echo(echo: &Echo<'_>, engine: &Engine, indent: &str) -> Option<String> {
    if echo.kind.is_client() || echo.source.contains(['\r', '\n']) {
        return None;
    }
    let output = echo.format(engine, indent, "\n")?;
    (!output.contains(['\r', '\n'])).then_some(output)
}

/// Format an echo that breaks at `indent`, the indentation of an attribute
/// once its start tag breaks, after `prefix` columns of that attribute.
///
/// Mago measures from an indentation only, so the prefix narrows its width by
/// whole indentation levels while a third of the print width remains. Continuation lines are rebased to `indent`,
/// which the layout printer adds back as each line starts, so a multiline
/// value expands its tag as the same value in plain HTML does.
fn multiline_echo(echo: &Echo<'_>, engine: &Engine, indent: &str, prefix: usize) -> Option<String> {
    if echo.kind.is_client() || echo.source.contains('\r') {
        return None;
    }
    let php = &engine.php;
    let (open, _) = echo.kind.delimiters();
    let levels = (prefix + open.len() + 1).div_ceil(php.settings.tab_width.max(1));
    let depth = php.depth(indent) + levels;
    // Far into a long value, Mago would break the echo into fragments
    // narrower than the code they hold. Keep such an echo on one line.
    let width = php.settings.print_width;
    if width.saturating_sub(depth * php.settings.tab_width.max(1)) < width / 3 {
        return None;
    }
    let measured = php.indent(depth);
    let output = echo.format(engine, &measured, "\n")?;
    let (first, rest) = output.split_once('\n')?;
    let mut rebased = first.to_owned();
    for line in rest.split('\n') {
        // A blank line would print the attribute indentation as trailing space.
        let line = line.strip_prefix(measured.as_str())?;
        if line.trim().is_empty() {
            return None;
        }
        rebased.push('\n');
        rebased.push_str(line);
    }
    Some(rebased)
}

/// Oxc prints these values in its own form, so a projected value stays a
/// placeholder there.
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
) -> usize {
    let width = match fragment {
        Fragment::Echo(echo) => echo.preview_width(php, indent),
        Fragment::Directive(directive) => {
            let name = &directive.keyword;
            let arguments = directive.arguments;
            let prefix = directive.prefix();
            if arguments.is_empty() {
                prefix.len()
            } else {
                let preview = php.arguments(name, arguments, indent, "\n");
                let (first_line, _) = split_line(preview.as_deref().unwrap_or(arguments));
                let prefix_width = if space_before_arguments(name) {
                    prefix.trim_end().len() + 1
                } else {
                    prefix.len()
                };
                prefix_width + first_line.len()
            }
        }
        _ => return 0,
    };
    let marker_len = MARKER.len() + marker_kind(fragment).len() + index.to_string().len() + 1;
    width.saturating_sub(marker_len)
}

fn conservative_indent(root: &Root<'_>, parent: Option<NodeId>, engine: &Engine) -> String {
    // Include room for a wrapped start tag and any root/document indentation.
    engine.php.indent(3 + element_depth(root, parent))
}

/// The number of elements from `node` up to the root, `node` included.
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
enum Site {
    Text,
    TitleText,
    StyleValue,
    AttributeName,
    AttributeWithValue,
    QuotedValue,
    QuotedDataValue,
    QuotedComponentBinding,
    ScriptExpression,
    ScriptString,
    ScriptComment,
}

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    pub(super) fn new(fragments: &'parsed [Fragment<'a>], php: Option<&PhpFormatter>) -> Self {
        let padding = fragments
            .iter()
            .enumerate()
            .map(|(index, fragment)| php.map_or(0, |php| preview_padding(fragment, index, php, "")))
            .collect();
        Self {
            fragments,
            padding,
            strings: Vec::new(),
            attributes: Vec::new(),
        }
    }

    /// Measure each fragment at the indentation of its place in the projected
    /// markup instead of at the left margin.
    ///
    /// Mago can break a fragment at its final indentation and some presets
    /// keep those breaks on the next run. A preview measured at the left
    /// margin would then see a different width on each run. The indentation
    /// depends only on the markup structure and stays at or beyond the
    /// indentation the fragment receives in the output, so a fragment that
    /// fits in the preview also fits where it is printed.
    pub(super) fn measure_at_depth(&mut self, html: &str, php: &PhpFormatter) -> Option<String> {
        if !html.contains(MARKER) {
            return None;
        }
        let allocator = Allocator::default();
        let root = HtmlParser::new(&allocator, html, Dialect::Xhtml)
            .parse()
            .ok()?;
        let elements: Vec<_> = root
            .nodes
            .iter()
            .filter(|node| matches!(node.kind, NodeKind::Element(_)))
            .map(|node| node.span.start as usize..node.span.end as usize)
            .collect();
        let mut padding = self.padding.clone();
        let mut output = String::with_capacity(html.len());
        let mut remaining = html;
        while let Some((before, marker)) = remaining.split_once(MARKER) {
            let start = html.len() - remaining.len() + before.len();
            let (index, rest) = fragment_index(marker)?;
            let fragment = self.fragments.get(index)?;
            let filler = rest.get(..self.padding[index])?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            // Each enclosing element, including one whose start tag holds the
            // fragment, adds at most one level once Oxc breaks it.
            let depth = elements.iter().filter(|span| span.contains(&start)).count();
            padding[index] = preview_padding(fragment, index, php, &php.indent(depth));
            output.push_str(before);
            output.push_str(MARKER);
            output.push_str(&marker[..marker.len() - rest.len()]);
            output.extend(std::iter::repeat_n('_', padding[index]));
            remaining = &rest[self.padding[index]..];
        }
        output.push_str(remaining);
        self.padding = padding;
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

    /// Blade directives that can stand in for an Alpine data property value.
    pub fn alpine_values(&self, php: &PhpFormatter) -> Vec<(usize, AlpineBladeValue)> {
        self.fragments
            .iter()
            .enumerate()
            .filter_map(|(index, fragment)| {
                let Fragment::Directive(directive) = fragment else {
                    return None;
                };
                let name = &directive.keyword;
                let arguments = directive.arguments;
                let kind = match name.as_str() {
                    "js" => AlpineBladeValue::Js,
                    "entangle" => AlpineBladeValue::Entangle,
                    _ => return None,
                };
                if arguments.contains(['"', '\r', '\n']) {
                    return None;
                }
                let printed = php.arguments(name, arguments, "", "\n")?;
                (!printed.contains(['"', '\r', '\n'])).then_some((index, kind))
            })
            .collect()
    }

    /// Lift supported echoes out of the projection before it reaches Oxc's
    /// printer. The old restoration path still handles mixed or multiline values.
    pub fn ast_layout(&self, source: &str, engine: &Engine) -> Option<Layout> {
        if self.is_empty()
            || ["prettier-ignore", "oxfmt-ignore"]
                .iter()
                .any(|marker| source.contains(marker))
        {
            return None;
        }
        let allocator = Allocator::default();
        let root = HtmlParser::new(&allocator, source, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut layout = Layout::default();
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Element(element) => {
                    if !element.start_tag.slice(source).contains(MARKER)
                        || !matches!(element.namespace, Namespace::Html | Namespace::Svg)
                    {
                        continue;
                    }
                    let owner = ElementKind::classify(element.name.slice(source));
                    let indent = conservative_indent(&root, node.parent, engine);
                    let attribute_indent = engine.php.indent(1 + element_depth(&root, node.parent));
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
                        if !content.contains(MARKER) || content.contains(['&', '\r', '\n']) {
                            continue;
                        }
                        // The printer sorts a class list it sees. This one
                        // bypasses it, so it is sorted here around the Blade.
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
                        let Some((printed, fragments)) =
                            attribute_node.render(engine, &indent, &attribute_indent, original)
                        else {
                            continue;
                        };
                        layout.add(span.start as usize..span.end as usize, printed, fragments);
                    }
                }
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    let Some(parent) = node.parent else { continue };
                    if !text.contains(MARKER) || !normal_markup_context(&root, parent, true) {
                        continue;
                    }
                    let Some(parts) = self.echo_parts(text) else {
                        continue;
                    };
                    let indent = conservative_indent(&root, node.parent, engine);
                    let mut offset = node.span.start as usize;
                    for part in parts {
                        match part {
                            AttributePart::Text(text) => offset += text.len(),
                            AttributePart::Echo {
                                fragment,
                                node,
                                width,
                            } => {
                                if let Some(printed) = single_line_echo(&node, engine, &indent) {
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
        while let Some((before, marker)) = text.split_once(MARKER) {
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

    pub fn separate_attribute_names(&self, source: &str) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, source, Dialect::Xhtml)
            .parse()
            .ok()?;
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

    pub fn validate(
        &self,
        root: &Root<'_>,
        source: &str,
        embedded_bodies: &[(NodeId, String)],
    ) -> bool {
        let mut found = vec![false; self.fragments.len()];
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    if !text.contains(MARKER) {
                        continue;
                    }
                    let parent = node.parent.unwrap();
                    let projected = embedded_bodies.iter().find(|(id, _)| *id == parent);
                    let script_type = match &root[parent].kind {
                        NodeKind::Element(element) if element.key == "script" => {
                            script_type(element, source, projected.is_some())
                        }
                        _ => None,
                    };
                    let valid = if let Some(script_type) = script_type {
                        let text = projected.map_or(text, |(_, projected)| projected);
                        self.validate_script(text, script_type, &mut found)
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "title"
                    {
                        self.record_fragments(text, Site::TitleText, &mut found, || {
                            normal_markup_context(root, root[parent].parent.unwrap(), true)
                        })
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "style"
                        && matches!(element.namespace, Namespace::Html | Namespace::Svg)
                    {
                        embedded::style_variant(element, source).is_some_and(|variant| {
                            if let Some((_, body)) = projected {
                                self.validate_style(body, variant, &mut found)
                            } else {
                                embedded::restore_at_rules(text).is_some_and(|css| {
                                    self.validate_style(&css, variant, &mut found)
                                })
                            }
                        })
                    } else {
                        self.record_fragments(text, Site::Text, &mut found, || {
                            normal_markup_context(root, parent, true)
                        })
                    };
                    if !valid {
                        return false;
                    }
                }
                NodeKind::Element(element) => {
                    if !element.start_tag.slice(source).contains(MARKER) {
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
                            &mut found,
                            &mut blocks,
                            || markup_context,
                        ) {
                            return false;
                        }
                        if let Some(value) = attribute.value
                            && !self.record_fragments(
                                value.span.slice(source),
                                if name == "x-data" && value.quote == Quote::Double {
                                    Site::QuotedDataValue
                                } else if value.quote == Quote::Double
                                    && owner.attribute(name) == AttributeKind::BladeBinding
                                {
                                    Site::QuotedComponentBinding
                                } else {
                                    Site::QuotedValue
                                },
                                &mut found,
                                || value.quote != Quote::None && markup_context,
                            )
                        {
                            return false;
                        }
                    }
                    if blocks.current().is_some() {
                        return false;
                    }
                }
                _ => {}
            }
        }
        found.into_iter().all(|present| present)
    }

    // Keep source attributes for the ambiguous-quote fallback, and hide each
    // JS literal whose delimiter and escapes depend on unknown echo output.
    pub fn protect_literals(&mut self, html: &str) -> Option<String> {
        const PREFIX: &str = "__bFs";
        let original = self.preserve(html, String::new())?;
        if original.source.contains(PREFIX) || original.source.contains("__bladefmt_attribute_") {
            return None;
        }
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, html, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut spans = Vec::new();
        for node in &parsed.nodes {
            if let NodeKind::Element(element) = &node.kind {
                for attribute in &element.attributes {
                    if attribute
                        .value
                        .is_some_and(|value| value.span.slice(html).contains(MARKER))
                    {
                        let text = attribute.span().slice(html);
                        let marker = format!("__bladefmt_attribute_{}__", self.attributes.len());
                        self.attributes.push(self.preserve(text, marker)?);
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
            if !body.contains(MARKER) {
                continue;
            }
            let Some(source_type) = script_type(element, html, false) else {
                continue;
            };
            let script = Parser::new(&allocator, body, source_type).parse();
            let mut strings = LiteralStrings::default();
            strings.visit_program(&script.program);
            for (start, end) in strings.spans {
                spans.push((
                    node.span.start as usize + start,
                    node.span.start as usize + end,
                ));
            }
        }
        spans.sort_unstable();
        let mut protected = String::new();
        let mut copied = 0;
        for (start, end) in spans {
            protected.push_str(&html[copied..start]);
            let mut marker = format!("{PREFIX}{}__", self.strings.len());
            marker.extend(std::iter::repeat_n(
                '_',
                (end - start).saturating_sub(marker.len() + 2),
            ));
            protected.push('\'');
            protected.push_str(&marker);
            protected.push('\'');
            self.strings.push(self.preserve(&html[start..end], marker)?);
            copied = end;
        }
        protected.push_str(&html[copied..]);
        Some(protected)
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
        let mut preserved = Vec::new();
        for item in self.strings.iter().chain(&self.attributes) {
            let count = html.matches(&item.marker).count();
            if count > 1 || (count == 0 && self.strings.iter().any(|s| s.marker == item.marker)) {
                return None;
            }
            if count == 1 {
                consumed.extend_from_slice(&item.fragments);
                preserved.push(item);
            }
        }
        let mut restored = self.restore_fragments(html, engine, newline, true, &consumed)?;
        for item in preserved {
            // Oxc may change string quotes or unquote a property name.
            let single = format!("'{}'", item.marker);
            let double = format!("\"{}\"", item.marker);
            let marker = if restored.contains(&single) {
                &single
            } else if restored.contains(&double) {
                &double
            } else {
                &item.marker
            };
            restored = restored.replace(marker, &item.source);
        }
        Some(restored)
    }

    pub fn restore_quotes(
        &self,
        html: &str,
        engine: &Engine,
        newline: &str,
        rendered: &[usize],
    ) -> Option<String> {
        if self.attributes.iter().all(|attribute| {
            attribute
                .fragments
                .iter()
                .all(|fragment| rendered.contains(fragment))
        }) {
            return Some(html.to_owned());
        }
        let mut html = html.to_owned();
        // Inspect values after restoring PHP, before committing to the HTML
        // printer's delimiter. A placeholder alone cannot inform this choice.
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, &html, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut quotes = Vec::new();
        for node in &parsed.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            for attribute in &element.attributes {
                let Some(value) = attribute.value else {
                    continue;
                };
                let text = value.span.slice(&html);
                if value.quote == Quote::None || !text.contains(MARKER) {
                    continue;
                }
                let restored = self.restore_fragments(text, engine, newline, false, &[])?;
                let preferred = if value.quote == Quote::Single {
                    '\''
                } else {
                    '"'
                };
                let alternate = if preferred == '"' { '\'' } else { '"' };
                let quote = if !restored.contains(preferred) {
                    preferred
                } else if !restored.contains(alternate) {
                    alternate
                } else {
                    let original = self.preserve(attribute.span().slice(&html), String::new())?;
                    let item = self
                        .attributes
                        .iter()
                        .find(|item| item.fragments == original.fragments)?;
                    quotes.push((
                        attribute.span().start as usize,
                        attribute.span().end as usize,
                        item.marker.clone(),
                    ));
                    continue;
                };
                quotes.push((
                    value.span.start as usize - 1,
                    value.span.start as usize,
                    quote.to_string(),
                ));
                quotes.push((
                    value.span.end as usize,
                    value.span.end as usize + 1,
                    quote.to_string(),
                ));
            }
        }
        for (start, end, replacement) in quotes.into_iter().rev() {
            html.replace_range(start..end, &replacement);
        }
        Some(html)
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
        while let Some((before, marker)) = html.split_once(MARKER) {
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
                Fragment::Echo(echo) => blade.push_str(&echo.format(engine, indent, newline)?),
                Fragment::RawPhp(value)
                | Fragment::ScriptPhp(value)
                | Fragment::Verbatim(value)
                | Fragment::Escaped(value)
                | Fragment::Comment(value) => blade.push_str(value),
                Fragment::Directive(directive) => {
                    let name = &directive.keyword;
                    let arguments = directive.arguments;
                    let prefix = directive.prefix();
                    let formatted = if arguments.is_empty() {
                        String::new()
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

    fn validate_script(&self, source: &str, source_type: SourceType, found: &mut [bool]) -> bool {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, source_type).parse();
        if !parsed.diagnostics.is_empty() {
            return false;
        }
        let mut visitor = ScriptExpressions::default();
        visitor.visit_program(&parsed.program);
        visitor
            .markers
            .extend(parsed.program.comments.iter().filter_map(|comment| {
                let text = comment.span.source_text(source);
                text.contains(MARKER).then_some((text, Site::ScriptComment))
            }));
        // There must be one full identifier expression for each marker,
        // including markers the JS parser sees as string or comment content.
        visitor
            .markers
            .iter()
            .map(|(marker, _)| marker.matches(MARKER).count())
            .sum::<usize>()
            == source.matches(MARKER).count()
            && visitor
                .markers
                .into_iter()
                .all(|(marker, site)| self.record_fragments(marker, site, found, || true))
    }

    fn validate_style(&self, source: &str, variant: CssVariant, found: &mut [bool]) -> bool {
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
                        if !self.record_fragments(value, Site::StyleValue, found, || true) {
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
        found: &mut [bool],
        allowed: impl Fn() -> bool,
    ) -> bool {
        let mut blocks = Directives::default();
        self.record_fragments_in(text, site, found, &mut blocks, allowed)
            && blocks.current().is_none()
    }

    fn record_fragments_in<'b>(
        &'b self,
        text: &str,
        site: Site,
        found: &mut [bool],
        blocks: &mut Directives<'b>,
        allowed: impl Fn() -> bool,
    ) -> bool {
        for marker in text.split(MARKER).skip(1) {
            let Some((index, rest)) = fragment_index(marker) else {
                return false;
            };
            let Some(present) = found.get_mut(index) else {
                return false;
            };
            let supported = match (&self.fragments[index], site) {
                (Fragment::Echo(echo), _) if !echo.can_format() => false,
                (
                    Fragment::Echo(..)
                    | Fragment::RawPhp(_)
                    | Fragment::Escaped(_)
                    | Fragment::Comment(_),
                    Site::Text
                    | Site::QuotedValue
                    | Site::QuotedDataValue
                    | Site::QuotedComponentBinding,
                ) => true,
                (Fragment::RawPhp(_), Site::AttributeName) => {
                    text.starts_with(MARKER) && rest.len() == self.padding[index]
                }
                (Fragment::Echo(echo), Site::AttributeName | Site::AttributeWithValue) => {
                    // The parser has isolated the name from its value. An echo
                    // can supply either the whole name or any part of it.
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
                        Site::Text => is_leaf(name, arguments) || is_custom_leaf(name, arguments),
                        Site::QuotedValue
                        | Site::QuotedDataValue
                        | Site::QuotedComponentBinding
                            if name != "env"
                                && !is_attribute_directive(name)
                                && (!matches!(
                                    site,
                                    Site::QuotedDataValue | Site::QuotedComponentBinding
                                ) || !is_script_directive(name)) =>
                        {
                            (is_leaf(name, arguments) || !text.contains(['\r', '\n']))
                                && inline_directive(blocks, directive, index)
                        }
                        Site::QuotedComponentBinding => name == "env" && whole,
                        Site::ScriptExpression => is_script_directive(name) && whole,
                        Site::QuotedDataValue => is_script_directive(name),
                        Site::AttributeName => {
                            whole
                                && (name == "php"
                                    || is_attribute_directive(name)
                                    || (!is_leaf(name, arguments)
                                        && inline_directive(blocks, directive, index)))
                        }
                        Site::AttributeWithValue => {
                            text.starts_with(MARKER)
                                && rest.len() > self.padding[index]
                                && !arguments.is_empty()
                                && block_opener(name, arguments).is_some()
                                && inline_directive(blocks, directive, index)
                        }
                        _ => false,
                    }
                }
                _ => false,
            };
            if !supported || !allowed() || std::mem::replace(present, true) {
                return false;
            }
        }
        true
    }
}

fn comment_fragment(fragment: &Fragment<'_>) -> bool {
    matches!(fragment, Fragment::Comment(_) | Fragment::ScriptPhp(_))
}

fn inline_directive<'a>(
    blocks: &mut Directives<'a>,
    directive: &Directive<'a>,
    index: usize,
) -> bool {
    let name = &directive.keyword;
    let arguments = directive.arguments;
    if arguments.contains(['\r', '\n']) {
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

#[derive(Default)]
struct ScriptExpressions<'a> {
    markers: Vec<(&'a str, Site)>,
}

impl<'a> Visit<'a> for ScriptExpressions<'a> {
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
}

pub(super) fn script_type(
    element: &Element<'_>,
    source: &str,
    allow_src: bool,
) -> Option<SourceType> {
    let attribute = |name: &str| {
        element.attributes.iter().find_map(|attribute| {
            attribute
                .name
                .slice(source)
                .eq_ignore_ascii_case(name)
                .then_some(attribute.value?)
                .map(|value| value.span.slice(source))
        })
    };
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
