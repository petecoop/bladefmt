use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;

use oxc_allocator::Allocator;
use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_formatter_htmlish::{HtmlishFormatOptions, parse_for_format};
use oxc_htmlish_parser::ast::{Content, Namespace, NodeId, NodeKind, Root};

use crate::engine::Engine;
use crate::php::{PhpFormatter, block_end, has_multiple_arguments};

mod comments;
mod component;
use comments::standalone_comment;
mod inline;
mod paired_tags;
use component::{component_bindings, component_closers, is_component, is_variable_name};
use inline::InlineProjection;

pub enum FormatResult {
    Formatted(String),
    Skipped(&'static str),
}

pub fn format(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    let result = format_template(source, engine)?;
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
        TemplateProjection::from_source(source, engine, component, false).or_else(|| {
            if source.lines().any(starts_section) {
                TemplateProjection::from_source(source, engine, component, true)
            } else {
                None
            }
        });
    let Some(projection) = projection else {
        return Ok(FormatResult::Skipped(
            "unsupported or ambiguous Blade syntax",
        ));
    };
    let formatted = match engine.format_html(&projection.html) {
        Ok(formatted) => formatted,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(FormatResult::Skipped(
                "template could not be parsed as independent HTML fragments",
            ));
        }
        Err(error) => return Err(error),
    };
    let restored = if projection.component_closers == 0 {
        Some(Cow::Borrowed(formatted.as_str()))
    } else {
        component_closers(&formatted, &engine.component_prefixes, false)
            .filter(|(_, count)| *count == projection.component_closers)
            .map(|(html, _)| html)
    };
    match restored.and_then(|html| projection.restore(&html, &engine.php)) {
        Some(restored) => Ok(with_preamble(restored)),
        None => Ok(FormatResult::Skipped(
            "could not restore the original Blade syntax boundaries",
        )),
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
    source.contains("{{")
        || source.contains("{!!")
        || source.contains("<?")
        || source.as_bytes().windows(2).any(|pair| {
            pair[0] == b'@' && (pair[1].is_ascii_alphabetic() || matches!(pair[1], b'_' | b'@'))
        })
}

const MARKER: &str = "blade-oxc-boundary";
const END_CASE: &str = "@blade-oxc-boundary-case-end";
const STYLE_RULE_MARKER: &str = "<!--blade-oxc-boundary-css-";

enum BoundaryKind {
    Open,
    OpenCase { switch: usize },
    Switch { previous: usize },
    Close { previous: usize },
    Literal,
}

struct Boundary<'a> {
    kind: BoundaryKind,
    text: BoundaryText<'a>,
    marker: String,
}

enum BoundaryText<'a> {
    Line(Cow<'a, str>),
    Omitted,
    Protected {
        opening: &'a str,
        separator: &'a str,
        body: &'a str,
        closing: Option<&'a str>,
        last_separator: &'a str,
    },
    Directive {
        prefix: Cow<'a, str>,
        name: String,
        arguments: &'a str,
    },
    Php {
        open: &'a str,
        code: &'a str,
        close: &'a str,
    },
}

struct Chain {
    name: String,
    ends: &'static [&'static str],
    branch: usize,
    saw_else: bool,
}

struct TemplateProjection<'a> {
    html: String,
    boundaries: Vec<Boundary<'a>>,
    inline: InlineProjection<'a>,
    style_rules: usize,
    component_closers: usize,
}

impl<'a> TemplateProjection<'a> {
    fn from_source(
        source: &'a str,
        engine: &Engine,
        component: bool,
        adjacent_sections_are_declarations: bool,
    ) -> Option<Self> {
        let php = &engine.php;
        if source.contains(MARKER)
            || source.contains(inline::MARKER)
            || split_line(source.trim_start_matches('\u{feff}'))
                .0
                .trim()
                .strip_prefix("{{--")
                .and_then(|line| line.strip_suffix("--}}"))
                .is_some_and(|body| body.trim() == "blade-formatter-disable")
        {
            return None;
        }

        let mut projection = Self {
            html: String::with_capacity(source.len()),
            boundaries: Vec::new(),
            inline: InlineProjection::default(),
            style_rules: 0,
            component_closers: 0,
        };
        let mut masked = String::with_capacity(source.len());
        let mut chains = Vec::new();
        let mut pending = vec![source];
        while let Some(mut unprocessed) = pending.pop() {
            if unprocessed.is_empty() {
                continue;
            }
            let (line, next_line) = split_line(unprocessed);
            let content = line.trim();
            if chains
                .last()
                .is_some_and(|chain: &Chain| chain.name == "case")
                && starts_case_boundary(content)
            {
                pending.push(unprocessed);
                pending.push(END_CASE);
                continue;
            }
            if let Some(parts) = shorthand_parts(content, chains.last()) {
                pending.push(next_line);
                pending.extend(parts.into_iter().rev());
                continue;
            }
            if !has_blade_syntax(line) {
                writeln!(masked, "{line}").unwrap();
                writeln!(projection.html, "{line}").unwrap();
                pending.push(next_line);
                continue;
            }

            if let Some((masked_line, count)) = mask_style_rules(line) {
                writeln!(masked, "{masked_line}").unwrap();
                writeln!(projection.html, "{line}").unwrap();
                projection.style_rules += count;
                pending.push(next_line);
                continue;
            }

            let index = projection.boundaries.len();
            let mut add_blank_line = false;
            let (kind, text) = if content == END_CASE {
                let previous = chains.pop()?.branch;
                unprocessed = next_line;
                (BoundaryKind::Close { previous }, BoundaryText::Omitted)
            } else if let Some((text, remainder)) = standalone_php(unprocessed) {
                unprocessed = remainder;
                (BoundaryKind::Literal, text)
            } else if let Some((text, remainder)) = standalone_echo(unprocessed, php) {
                unprocessed = remainder;
                (BoundaryKind::Literal, BoundaryText::Line(Cow::Owned(text)))
            } else if content.starts_with("{{--") {
                let (text, remaining) = standalone_comment(unprocessed, php)?;
                unprocessed = remaining;
                (BoundaryKind::Literal, text)
            } else if content.starts_with('@') && !inline::starts_inline_directive(content) {
                let (content, remainder) =
                    multiline_directive(unprocessed).unwrap_or((content, next_line));
                unprocessed = remainder;
                let (name, arguments) = split_directive(content)?;
                let keyword = name.to_ascii_lowercase();
                let section_declaration = adjacent_sections_are_declarations
                    && keyword == "section"
                    && is_condition(arguments)
                    && starts_section(unprocessed);
                let kind = if keyword == "case" || keyword == "default" {
                    let chain = chains.last_mut()?;
                    let valid = match keyword.as_str() {
                        "case" => is_condition(arguments),
                        _ => arguments.is_empty() && !chain.saw_else,
                    };
                    if chain.name != "switch" || !valid {
                        return None;
                    }
                    if keyword == "default" {
                        chain.saw_else = true;
                    }
                    let switch = chain.branch;
                    chains.push(Chain {
                        name: "case".into(),
                        ends: &["break"],
                        branch: index,
                        saw_else: false,
                    });
                    BoundaryKind::OpenCase { switch }
                } else if keyword == "break"
                    && arguments.is_empty()
                    && chains.last().is_some_and(|chain| chain.name == "case")
                {
                    let previous = chains.pop()?.branch;
                    add_blank_line = starts_case_label(unprocessed.trim_start());
                    BoundaryKind::Close { previous }
                } else if is_leaf(&keyword, arguments) || section_declaration {
                    BoundaryKind::Literal
                } else if let Some((ends, optional)) = block_opener(&keyword, arguments) {
                    if !(optional && arguments.is_empty() || is_condition(arguments)) {
                        return None;
                    }
                    chains.push(Chain {
                        name: keyword.clone(),
                        ends,
                        branch: index,
                        saw_else: false,
                    });
                    BoundaryKind::Open
                } else {
                    let chain = chains.last_mut()?;
                    let previous = chain.branch;
                    if chain.ends.contains(&keyword.as_str()) && arguments.is_empty() {
                        let next = unprocessed.trim_start();
                        add_blank_line = keyword == "endswitch"
                            && next.starts_with('<')
                            && !next.starts_with("</");
                        chains.pop();
                        BoundaryKind::Close { previous }
                    } else if !chain.saw_else && is_alternate(&chain.name, &keyword, arguments) {
                        chain.branch = index;
                        chain.saw_else = arguments.is_empty();
                        BoundaryKind::Switch { previous }
                    } else {
                        return None;
                    }
                };
                let prefix = if matches!(
                    keyword.as_str(),
                    "if" | "unless" | "elseif" | "for" | "foreach" | "while"
                ) {
                    Cow::Owned(format!("@{name} "))
                } else if content[..content.len() - arguments.len()].contains(['\r', '\n']) {
                    Cow::Owned(format!("@{name}"))
                } else {
                    Cow::Borrowed(&content[..content.len() - arguments.len()])
                };
                let text = if arguments.is_empty() {
                    BoundaryText::Line(Cow::Borrowed(content))
                } else {
                    BoundaryText::Directive {
                        prefix,
                        name: keyword,
                        arguments,
                    }
                };
                (kind, text)
            } else {
                let (html, remaining) = projection.inline.project_line(unprocessed, php)?;
                writeln!(masked, "{html}").unwrap();
                writeln!(projection.html, "{html}").unwrap();
                pending.push(remaining);
                continue;
            };

            let marker = format!("<!--{MARKER}-{index}-->");
            writeln!(masked, "{marker}").unwrap();
            match kind {
                BoundaryKind::Open | BoundaryKind::OpenCase { .. } => {
                    writeln!(projection.html, "<div>\n{marker}").unwrap()
                }
                BoundaryKind::Switch { previous } => {
                    writeln!(
                        projection.html,
                        "<!--{MARKER}-end-{previous}-->\n</div>\n<div>\n{marker}"
                    )
                    .unwrap();
                }
                BoundaryKind::Close { .. } => {
                    writeln!(projection.html, "{marker}\n</div>").unwrap();
                }
                BoundaryKind::Literal => writeln!(projection.html, "{marker}").unwrap(),
            }
            if add_blank_line && !split_line(unprocessed).0.trim().is_empty() {
                projection.html.push('\n');
            }
            projection.boundaries.push(Boundary { kind, text, marker });
            pending.push(unprocessed);
        }

        let masked = if component {
            let prefixes = &engine.component_prefixes;
            let (masked, count) = component_closers(&masked, prefixes, true)?;
            if count > 0 {
                let (html, projected_count) = component_closers(&projection.html, prefixes, true)?;
                if count != projected_count {
                    return None;
                }
                projection.html = html.into_owned();
                projection.component_closers = count;
            }
            masked
        } else {
            Cow::Borrowed(masked.as_str())
        };
        if (projection.boundaries.is_empty()
            && projection.inline.is_empty()
            && projection.style_rules == 0
            && !component)
            || !chains.is_empty()
            || !projection.has_supported_contexts(&masked, &engine.component_prefixes)
        {
            return None;
        }
        if component && let Some(html) = component_bindings(&projection.html, engine) {
            projection.html = html;
        }
        Some(projection)
    }

    fn has_supported_contexts(&self, masked: &str, prefixes: &[String]) -> bool {
        let allocator = Allocator::default();
        let Ok(parsed) = parse_for_format(&allocator, masked, &HtmlishFormatOptions::default())
        else {
            return false;
        };
        // Every sentinel must be a whole HTML comment in normal markup. In
        // particular, a sentinel in an attribute, comment, script, or style
        // will not be a comment node of its own.
        let mut parents = Vec::with_capacity(self.boundaries.len());
        let mut style_rules = 0;
        for node in &parsed.root.nodes {
            if matches!(node.kind, NodeKind::Text(_))
                && let Some(parent) = node.parent
                && let NodeKind::Element(element) = &parsed.root[parent].kind
                && element.namespace == Namespace::Html
                && element.key == "style"
            {
                style_rules += node
                    .span
                    .slice(parsed.source)
                    .matches(STYLE_RULE_MARKER)
                    .count();
            }
            if let NodeKind::Element(element) = &node.kind
                && is_component(element.name.slice(parsed.source), prefixes)
            {
                let ambiguous_binding = element.attributes.iter().any(|attribute| {
                    let name = attribute.name.slice(parsed.source);
                    if let Some(variable) = name.strip_prefix(":$") {
                        return attribute.value.is_some() || !is_variable_name(variable);
                    }
                    name.starts_with(':') && !name.starts_with("::") && attribute.value.is_none()
                });
                if ambiguous_binding {
                    return false;
                }
            }
            if !matches!(node.kind, NodeKind::Comment(_)) {
                continue;
            }
            let comment = node.span.slice(parsed.source);
            if !comment.contains(MARKER) {
                continue;
            }
            let Some(boundary) = self.boundaries.get(parents.len()) else {
                return false;
            };
            let Some(parent) = node.parent else {
                return false;
            };
            if comment != boundary.marker {
                return false;
            }
            if !normal_html_context(
                parsed.root,
                parent,
                matches!(boundary.kind, BoundaryKind::Literal),
            ) {
                return false;
            }

            // An opening directive and its next boundary must be siblings.
            // This also detects crossings accepted via HTML's optional end tags.
            let related = match boundary.kind {
                BoundaryKind::Switch { previous } | BoundaryKind::Close { previous } => {
                    Some(previous)
                }
                BoundaryKind::OpenCase { switch } => Some(switch),
                _ => None,
            };
            if related.is_some_and(|index| parents[index] != parent) {
                return false;
            }
            parents.push(parent);
        }
        parents.len() == self.boundaries.len()
            && style_rules == self.style_rules
            && self.inline.validate(parsed.root, parsed.source, prefixes)
    }

    fn restore(&self, html: &str, php: &PhpFormatter) -> Option<String> {
        let newline = if html.contains("\r\n") {
            "\r\n"
        } else if html.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        let lines: Vec<_> = html.split_terminator(newline).collect();
        let mut lines = lines.as_slice();
        let mut blade = String::with_capacity(html.len());
        let mut wrappers = Vec::new();

        for boundary in &self.boundaries {
            let preceding_indent = if let BoundaryKind::Switch { previous } = boundary.kind {
                let marker = format!("<!--{MARKER}-end-{previous}-->");
                let (body_indent, _) =
                    copy_to_marker(&mut lines, &marker, false, newline, &mut blade)?;
                let (indent, expected_body_indent) = wrappers.pop()?;
                if body_indent != expected_body_indent
                    || take_line(&mut lines)?.strip_prefix(indent) != Some("</div>")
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
            let (marker_indent, wrapper_indent) =
                copy_to_marker(&mut lines, &boundary.marker, opens, newline, &mut blade)?;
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
                        || take_line(&mut lines)?.strip_prefix(indent) != Some("</div>")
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
                    prefix,
                    name,
                    arguments,
                } => {
                    blade.push_str(prefix);
                    match php.arguments(name, arguments, indent, newline) {
                        Some(formatted) => blade.push_str(&formatted),
                        None if arguments.contains(['\r', '\n']) => return None,
                        None => blade.push_str(arguments),
                    }
                }
                BoundaryText::Php { open, code, close } => {
                    blade.push_str(open);
                    blade.push_str(newline);
                    let depth = php.depth(indent) + usize::from(open.starts_with('@'));
                    if !code.trim().is_empty() {
                        let body = php.block(code, depth, newline)?;
                        blade.push_str(&body);
                        blade.push_str(newline);
                    }
                    blade.push_str(indent);
                    blade.push_str(close);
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
        self.inline.restore(&blade, php, newline)
    }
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
        write!(masked, "{STYLE_RULE_MARKER}{count}-->").unwrap();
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

fn normal_html_context(root: &Root<'_>, mut ancestor: NodeId, allow_paragraph: bool) -> bool {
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
    if !trailing.trim().is_empty() || (!directive && !body[..end].contains(['\r', '\n'])) {
        return None;
    }
    Some((BoundaryText::Php { open, code, close }, remaining))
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
    opens: bool,
    newline: &str,
    output: &mut String,
) -> Option<(&'a str, Option<&'a str>)> {
    let index = lines
        .iter()
        .position(|line| line.trim_start_matches([' ', '\t']) == marker)?;
    let before = index.checked_sub(usize::from(opens))?;
    for line in &lines[..before] {
        append_html_line(output, line, newline)?;
    }
    let indent = lines[index].strip_suffix(marker)?;
    let wrapper_indent = if opens {
        Some(lines[before].strip_suffix("<div>")?)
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

fn standalone_echo<'a>(source: &'a str, php: &PhpFormatter) -> Option<(String, &'a str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (open, code, close, end) = inline::echo(source)?;
    let (trailing, remainder) = split_line(&source[end..]);
    if !trailing.trim().is_empty() {
        return None;
    }
    Some((inline::format_echo(open, code, close, php)?, remainder))
}

fn split_directive(line: &str) -> Option<(&str, &str)> {
    let directive = line.strip_prefix('@')?;
    let end = directive
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(directive.len());
    Some((&directive[..end], directive[end..].trim_start()))
}

// Promote a block opener or an active branch at the start of a line. The
// projected comments must still be siblings in the HTML tree.
fn shorthand_parts<'a>(line: &'a str, active: Option<&Chain>) -> Option<Vec<&'a str>> {
    let (name, arguments, end) = directive_head(line)?;
    let body = &line[end..];
    if body.trim().is_empty() || is_leaf(&name, arguments) {
        return None;
    }
    let (opener, ends) = if let Some((ends, optional)) = block_opener(&name, arguments)
        && (optional || !arguments.is_empty())
    {
        (name.as_str(), ends)
    } else {
        let chain = active?;
        if !is_alternate(&chain.name, &name, arguments)
            && !is_switch_shorthand(&chain.name, &name, arguments)
        {
            return None;
        }
        (chain.name.as_str(), chain.ends)
    };

    let mut parts = vec![&line[..end]];
    let mut rest = body;
    let mut cursor = 0;
    while let Some(offset) = rest[cursor..].find(['@', '{']) {
        let offset = cursor + offset;
        let token = &rest[offset..];
        if let Some(comment) = token.strip_prefix("{{--") {
            let close = "--}}";
            let after = &comment[comment.find(close)? + close.len()..];
            cursor = offset + token.len() - after.len();
            continue;
        }
        if let Some((_, _, _, len)) = inline::echo(token) {
            cursor = offset + len;
            continue;
        }
        cursor = offset + 1;
        if rest[..offset].ends_with('@') {
            continue;
        }
        let Some((keyword, arguments, end)) = directive_head(token) else {
            continue;
        };
        cursor = offset + end;
        if (ends.contains(&keyword.as_str()) && arguments.is_empty())
            || is_alternate(opener, &keyword, arguments)
            || is_switch_shorthand(opener, &keyword, arguments)
        {
            parts.push(&rest[..offset]);
            parts.push(&token[..end]);
            rest = &token[end..];
            cursor = 0;
        }
    }
    parts.push(rest);
    parts.retain(|part| !part.trim().is_empty());
    Some(parts)
}

fn directive_head(source: &str) -> Option<(String, &str, usize)> {
    let (name, arguments) = split_directive(source)?;
    let name_end = name.len() + 1;
    if name.is_empty()
        || !(source[name_end..].is_empty() || source[name_end..].starts_with([' ', '\t', '(']))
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
        "isset" => (&["endisset"], false),
        "empty" if !arguments.is_empty() => (&["endempty"], false),
        "auth" => (&["endauth"], true),
        "guest" => (&["endguest"], true),
        "production" => (&["endproduction"], true),
        "env" => (&["endenv"], false),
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
        _ => false,
    }
}

fn is_leaf(name: &str, arguments: &str) -> bool {
    match name {
        "csrf" => arguments.is_empty(),
        "section" => is_condition(arguments) && has_multiple_arguments(arguments),
        "break" | "continue" => arguments.is_empty() || is_condition(arguments),
        "extends" | "include" | "includeif" | "includewhen" | "includeunless" | "includefirst"
        | "includeisolated" | "yield" | "stack" | "lang" | "choice" | "json" | "js" | "method"
        | "props" | "aware" | "php" | "class" | "style" | "checked" | "selected" | "disabled"
        | "readonly" | "required" => is_condition(arguments),
        _ => false,
    }
}

fn is_condition(expression: &str) -> bool {
    condition_end(expression).is_some_and(|end| expression[end..].trim().is_empty())
}

fn condition_end(expression: &str) -> Option<usize> {
    if !expression.starts_with('(') {
        return None;
    }

    // Recognize the argument boundary without rewriting PHP.
    let mut depth = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut chars = expression.char_indices().peekable();
    while let Some((position, character)) = chars.next() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == delimiter {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(position + 1);
                }
            }
            // These forms require PHP-aware scanning.
            '#' | '`' | '<' if character != '<' || expression[position..].starts_with("<<<") => {
                return None;
            }
            '/' if chars
                .peek()
                .is_some_and(|(_, next)| matches!(next, '/' | '*')) =>
            {
                return None;
            }
            _ => {}
        }
    }
    None
}
