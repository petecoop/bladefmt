use super::{FormatResult, SkipReason, format_template, split_line};
use crate::ast::{
    grammar::{directive_head, is_setup_directive, space_before_arguments},
    ignored_spans,
    inline::{Fragment, blade_php_end, raw_php_end},
    markup::after_comment,
    template::markup_chunks,
};
use crate::engine::Engine;
use crate::source::{source_newline, span_in};
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::{Component, Path};

// CommonMark HTML block type 6: these tags open a raw HTML block that ends at a blank line.
const HTML_BLOCK_TAGS: [&str; 62] = [
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextTemplate {
    Script,
    Markdown,
}

static MAIL_MESSAGE: crate::source::Needle = crate::source::Needle::new("mail::message");

pub(super) fn detect(source: &str, engine: &Engine) -> Option<TextTemplate> {
    engine.text_template.or_else(|| {
        (MAIL_MESSAGE.contains(source) && has_mail_layout(source))
            .then_some(TextTemplate::Markdown)
    })
}

fn after_setup(source: &str) -> Option<&str> {
    if let Some(rest) = after_comment(source) {
        return Some(rest);
    }
    if let Some(end) = blade_php_end(source).or_else(|| raw_php_end(source)) {
        return source.get(end..);
    }
    let directive = directive_head(source)?;
    (!directive.arguments.is_empty() && is_setup_directive(&directive.keyword))
        .then(|| &source[directive.source.len()..])
}

fn has_mail_layout(source: &str) -> bool {
    let (_, body) = super::front_matter_prefix(source).unwrap_or(("", source));
    let mut body = body.trim_start_matches('\u{feff}').trim_start();
    while let Some(rest) = after_setup(body) {
        body = rest.trim_start();
    }
    if let Some(tail) = body.strip_prefix("<x-mail::message") {
        return tail.starts_with(char::is_whitespace) || tail.starts_with(['/', '>']);
    }
    let Some(layout) = directive_head(body) else {
        return false;
    };
    layout.keyword == "component"
        && layout.arguments.strip_prefix('(').is_some_and(|args| {
            let args = args.trim_start();
            ["'mail::message'", "\"mail::message\""].iter().any(|name| {
                args.strip_prefix(name)
                    .is_some_and(|rest| rest.trim_start().starts_with([',', ')']))
            })
        })
}

pub(crate) fn text_template_for_path(path: &Path) -> Option<TextTemplate> {
    if path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("envoy.blade.php"))
    {
        return Some(TextTemplate::Script);
    }
    let mut prev2 = None;
    let mut prev1 = None;
    for component in path.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        if (prev1 == Some(std::ffi::OsStr::new(".ai")) && part == "guidelines")
            || (prev2 == Some(std::ffi::OsStr::new("resources"))
                && prev1 == Some(std::ffi::OsStr::new("boost"))
                && part == "guidelines")
        {
            return Some(TextTemplate::Markdown);
        }
        prev2 = prev1;
        prev1 = Some(part);
    }
    None
}

pub(super) fn format(
    original: &str,
    kind: TextTemplate,
    engine: &Engine,
) -> io::Result<FormatResult> {
    let source = &mask(original, &ignored_spans(original));
    let Some((_, fragments)) = markup_chunks(source) else {
        return Ok(FormatResult::Skipped(SkipReason::new(
            "Blade syntax in this text template could not be parsed",
            None,
        )));
    };
    let newline = source_newline(source);
    let fragments: Vec<(Range<usize>, &Fragment<'_>)> = fragments
        .iter()
        .map(|fragment| {
            (
                span_in(source, fragment.source())
                    .expect("inline fragments borrow the masked source"),
                fragment,
            )
        })
        .collect();
    let mut edits = Vec::new();
    let html_blocks = match kind {
        TextTemplate::Markdown => html_blocks(source, original, &fragments),
        TextTemplate::Script => Vec::new(),
    };
    for block in &html_blocks {
        if let Some(formatted) = format_html_block(&original[block.clone()], engine, newline)? {
            edits.push((block.clone(), formatted));
        }
    }
    let inside_html_block = |offset: usize| html_blocks.iter().any(|block| block.contains(&offset));
    let tags: Vec<_> = component_tags(source, &fragments)
        .into_iter()
        .filter(|tag| !inside_html_block(tag.start))
        .collect();
    for tag in &tags {
        if let Some(formatted) = format_component_tag(source, tag.clone(), engine, newline)? {
            edits.push((tag.clone(), formatted));
        }
    }
    for (span, fragment) in &fragments {
        let inside_component_tag = tags.iter().any(|tag| tag.contains(&span.start));
        if !inside_component_tag
            && !inside_html_block(span.start)
            && let Some(formatted) =
                format_fragment(source, span.clone(), fragment, engine, newline)
        {
            edits.push((span.clone(), formatted));
        }
    }
    edits.sort_by_key(|(span, _)| span.start);

    let Some(edited) = crate::source::EditedSource::apply(original, edits) else {
        return Ok(FormatResult::Skipped(SkipReason::new(
            "overlapping Blade fragments in text template",
            None,
        )));
    };
    let mut output = edited.text;
    if !output.ends_with(['\r', '\n']) {
        output.push_str(newline);
    }
    Ok(FormatResult::Formatted(output))
}

fn mask(source: &str, spans: &[Range<usize>]) -> String {
    let mut bytes = source.as_bytes().to_vec();
    for span in spans {
        for byte in &mut bytes[span.clone()] {
            if !matches!(byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).expect("masking replaces whole characters with spaces")
}

fn component_tags(source: &str, fragments: &[(Range<usize>, &Fragment<'_>)]) -> Vec<Range<usize>> {
    let fragment_ends: HashMap<usize, usize> = fragments
        .iter()
        .map(|(span, _)| (span.start, span.end))
        .collect();
    let inside_fragment = |offset: usize| fragments.iter().any(|(span, _)| span.contains(&offset));
    let mut tags: Vec<Range<usize>> = Vec::new();
    for (start, _) in source.match_indices('<') {
        let opens_component =
            source[start + 1..].starts_with("x-") || source[start + 1..].starts_with("x:");
        let after_previous_tag = tags.last().is_none_or(|tag| tag.end <= start);
        if opens_component
            && after_previous_tag
            && !inside_fragment(start)
            && let Some(end) = tag_end(source, start, &fragment_ends)
        {
            tags.push(start..end);
        }
    }
    tags
}

fn html_blocks(
    source: &str,
    original: &str,
    fragments: &[(Range<usize>, &Fragment<'_>)],
) -> Vec<Range<usize>> {
    let fragment_ends: HashMap<usize, usize> = fragments
        .iter()
        .map(|(span, _)| (span.start, span.end))
        .collect();
    let inside_fragment = |offset: usize| fragments.iter().any(|(span, _)| span.contains(&offset));
    let mut blocks = Vec::new();
    let mut fence: Option<&str> = None;
    let mut rest = source;
    while !rest.is_empty() {
        let start = source.len() - rest.len();
        let (line, next) = split_line(rest);
        rest = next;
        if let Some(open) = fence {
            let marker = line.trim_start_matches(' ');
            let closes = marker.starts_with(open)
                && marker
                    .trim_start_matches(open.as_bytes()[0] as char)
                    .trim()
                    .is_empty();
            if closes {
                fence = None;
            }
            continue;
        }
        if let Some(open) = opening_fence(line) {
            fence = Some(open);
            continue;
        }
        let Some(name) = html_block_tag(line) else {
            continue;
        };
        if inside_fragment(start) {
            continue;
        }
        if let Some(end) = matching_close_end(source, start, name, &fragment_ends) {
            let (last_line, after) = split_line(&source[end..]);
            let block = start..end + last_line.len();
            let has_blank_line = original[block.clone()]
                .lines()
                .any(|line| line.trim().is_empty());
            if last_line.trim().is_empty() && !has_blank_line {
                blocks.push(block);
                rest = after;
            }
        }
    }
    blocks
}

fn opening_fence(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let marker = &line[indent..];
    let fence_char = marker.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = marker.len() - marker.trim_start_matches(fence_char).len();
    let info_has_backtick = fence_char == '`' && marker[len..].contains('`');
    (indent <= 3 && len >= 3 && !info_has_backtick).then_some(&marker[..len])
}

fn html_block_tag(line: &str) -> Option<&str> {
    let after_open = line.strip_prefix('<')?;
    let name_len = after_open
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(after_open.len());
    let (name, after_name) = after_open.split_at(name_len);
    let ends_name = after_name.is_empty() || after_name.starts_with([' ', '\t', '>', '/']);
    let is_block_tag = HTML_BLOCK_TAGS
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case(name));
    (ends_name && is_block_tag).then_some(name)
}

fn matching_close_end(
    source: &str,
    start: usize,
    name: &str,
    fragment_ends: &HashMap<usize, usize>,
) -> Option<usize> {
    let names_tag = |offset: usize| {
        let after_name = source.get(offset..offset + name.len())?;
        let boundary = source[offset + name.len()..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == '>' || c == '/');
        Some(after_name.eq_ignore_ascii_case(name) && boundary)
    };
    let mut depth = 0usize;
    let mut index = start;
    while let Some(offset) = source[index..].find(['<', '{', '@']) {
        let at = index + offset;
        if let Some(&end) = fragment_ends.get(&at) {
            index = end;
            continue;
        }
        index = at + 1;
        if !source[at..].starts_with('<') {
            continue;
        }
        if source[at + 1..].starts_with('/') {
            if names_tag(at + 2) == Some(true) {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + source[at..].find('>')? + 1);
                }
            }
        } else if names_tag(at + 1) == Some(true) {
            depth += 1;
        }
    }
    None
}

fn format_html_block(block: &str, engine: &Engine, newline: &str) -> io::Result<Option<String>> {
    let FormatResult::Formatted(formatted) = format_template(block, engine)? else {
        return Ok(None);
    };
    let lines: Vec<_> = formatted.trim_end_matches(['\r', '\n']).lines().collect();
    if lines.iter().any(|line| line.trim().is_empty()) {
        return Ok(None);
    }
    Ok(Some(lines.join(newline)))
}

fn tag_end(source: &str, start: usize, fragment_ends: &HashMap<usize, usize>) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut index = start + 1;
    let mut quote = None;
    while index < bytes.len() {
        if let Some(&end) = fragment_ends.get(&index) {
            index = end;
            continue;
        }
        let byte = bytes[index];
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if matches!(byte, b'"' | b'\'') => quote = Some(byte),
            None if byte == b'>' => return Some(index + 1),
            None if byte == b'<' => return None,
            None => {}
        }
        index += 1;
    }
    None
}

fn line_indent(source: &str, offset: usize) -> Option<&str> {
    let line_start = source[..offset]
        .rfind(['\r', '\n'])
        .map_or(0, |end| end + 1);
    let before = &source[line_start..offset];
    before
        .trim_start_matches([' ', '\t'])
        .is_empty()
        .then_some(before)
}

fn format_component_tag(
    source: &str,
    span: Range<usize>,
    engine: &Engine,
    newline: &str,
) -> io::Result<Option<String>> {
    let tag = &source[span.clone()];
    let Some(name_len) = tag[1..].find(|c: char| c.is_whitespace() || c == '/' || c == '>') else {
        return Ok(None);
    };
    let name = &tag[1..1 + name_len];
    let self_closing = tag.ends_with("/>");
    let closing_tag = format!("</{name}>");
    let element = if self_closing {
        tag.to_owned()
    } else {
        format!("{tag}{closing_tag}")
    };
    let FormatResult::Formatted(formatted) = format_template(&element, engine)? else {
        return Ok(None);
    };
    let formatted = formatted.trim_end_matches(['\r', '\n']);
    let Some(formatted) = (if self_closing {
        Some(formatted)
    } else {
        formatted.strip_suffix(closing_tag.as_str())
    }) else {
        return Ok(None);
    };
    let indent = line_indent(source, span.start).unwrap_or("");
    let continuation = format!("{newline}{indent}");
    Ok(Some(
        formatted.lines().collect::<Vec<_>>().join(&continuation),
    ))
}

fn format_fragment(
    source: &str,
    span: Range<usize>,
    fragment: &Fragment<'_>,
    engine: &Engine,
    newline: &str,
) -> Option<String> {
    let single_line = |text: &str| !text.contains(['\r', '\n']);
    match fragment {
        Fragment::Echo(echo) if !echo.kind.is_client() && single_line(echo.source) => echo
            .format(engine, "", newline)
            .filter(|formatted| single_line(formatted)),
        Fragment::Directive(directive)
            if !directive.arguments.is_empty() && single_line(directive.source) =>
        {
            let arguments = engine
                .php
                .arguments(&directive.keyword, directive.arguments, "", newline)
                .filter(|formatted| single_line(formatted))?;
            let prefix = if space_before_arguments(&directive.keyword) {
                format!("@{} ", directive.name)
            } else {
                directive.prefix().to_owned()
            };
            Some(format!("{prefix}{arguments}"))
        }
        Fragment::RawPhp(block) => format_php_block(source, span, block, engine, newline),
        _ => None,
    }
}

fn format_php_block(
    source: &str,
    span: Range<usize>,
    block: &str,
    engine: &Engine,
    newline: &str,
) -> Option<String> {
    let opens_with_directive = block.get(..4)?.eq_ignore_ascii_case("@php");
    let (open, rest) = block.split_at(4);
    let (code, close) = rest.split_at(rest.len().checked_sub("@endphp".len())?);
    if !opens_with_directive || !code.contains(['\r', '\n']) {
        return None;
    }
    let indent = line_indent(source, span.start)?;
    let php = &engine.php;
    let body = if code.trim().is_empty() {
        String::new()
    } else {
        php.block(code, php.depth(indent) + 1, newline)?
    };
    if body.is_empty() {
        return Some(format!("{open}{newline}{indent}{close}"));
    }
    Some(format!("{open}{newline}{body}{newline}{indent}{close}"))
}
