use super::{
    InlineProjection, MARKER, contains_marker, fragment_index, has_ignore_marker, marker_kind,
    split_once_marker,
};
use crate::ast::grammar::{block_opener, space_before_arguments};
use crate::ast::inline::Fragment;
use crate::ast::{AttributeKind, Echo, ElementKind};
use crate::engine::Engine;
use crate::format::{element_depth, layout::Layout, normal_markup_context, split_line};
use crate::php::PhpFormatter;
use oxc_htmlish_parser::ast::{Namespace, NodeId, NodeKind, Quote, Root};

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
        let render_value = |wrap: bool| {
            let mut value = String::new();
            let mut fragments = Vec::new();
            for part in &self.parts {
                match part {
                    AttributePart::Text(text) => value.push_str(text),
                    AttributePart::Echo { fragment, node, .. } => {
                        let single = || single_line_echo(node, engine, indent);
                        let echo = if wrap {
                            let prefix = self.name.len() + 2 + value.chars().count();
                            multiline_echo(node, engine, attribute_indent, prefix)
                                .or_else(single)?
                        } else {
                            single()?
                        };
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
        let (value, fragments) = render_value(false)
            .filter(|(value, _)| fits_on_broken_tag_line(value))
            .or_else(|| render_value(true))?;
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

fn multiline_echo(echo: &Echo<'_>, engine: &Engine, indent: &str, prefix: usize) -> Option<String> {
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
                if raw_preview.contains(['\r', '\n']) && block_opener(name, arguments).is_some() {
                    php.settings.print_width
                } else {
                    prefix_width + first_line.len()
                }
            }
        }
        Fragment::TagComment(source) => {
            if source.contains(['\r', '\n']) {
                php.settings.print_width
            } else {
                source.len()
            }
        }
        _ => return 0,
    };
    let digits = index.checked_ilog10().unwrap_or(0) as usize + 1;
    let marker_len = MARKER.len() + marker_kind(fragment).len() + digits + 1;
    width.saturating_sub(marker_len)
}

fn conservative_indent(root: &Root<'_>, parent: Option<NodeId>, engine: &Engine) -> String {
    // Include room for a wrapped start tag and any root/document indentation.
    engine.php.indent(3 + element_depth(root, parent))
}

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    pub(in crate::format) fn measure_at_depth(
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
            padding[index] = preview_padding(
                fragment,
                index,
                php,
                &php.indent(depth),
                self.arguments_on_one_line[index],
            );
            remaining_masked = &rest[self.padding[index]..];
        }
        if padding == self.padding {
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
        Some(output)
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
                        let Some((printed, fragments)) =
                            attribute_node.render(engine, indent, attribute_indent, original)
                        else {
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
}
