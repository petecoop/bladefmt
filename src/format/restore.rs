use super::{MARKER, PrintedMarkup, SCRIPT_SOURCE_MARKER, TemplateProjection, end_marker, inline};
use crate::ast::{
    RelatedDirective,
    grammar::space_before_arguments,
    template::{BoundaryKind, BoundaryText},
};
use crate::engine::Engine;
use crate::source::{Needle, source_newline};
use std::fmt::Write as _;

static MARKERS: Needle = Needle::new(MARKER);

impl TemplateProjection<'_, '_> {
    pub(super) fn restore(&self, printed: PrintedMarkup<'_>, engine: &Engine) -> Option<String> {
        let html = printed.html.as_str();
        let rendered = printed.rendered;
        let projection = &self.validated;
        projection.inline.check_script_escapes(html)?;
        let newline = source_newline(html);
        let html = projection
            .inline
            .restore_quotes(html, engine, newline, rendered)?;
        if projection.boundaries.is_empty() {
            if MARKERS.contains(&html) {
                return None;
            }
            if projection.script_sources.is_empty() {
                return projection.inline.restore(&html, engine, newline, rendered);
            }
            let mut blade = html.into_owned();
            restore_script_sources(&mut blade, &projection.script_sources)?;
            return projection.inline.restore(&blade, engine, newline, rendered);
        }
        let mut rest = html.as_ref();
        let mut blade = String::with_capacity(html.len());
        let mut wrappers = Vec::new();

        for boundary in &projection.boundaries {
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
            write_boundary(&mut blade, boundary.text, indent, newline, engine)?;
        }
        if !rest.is_empty() {
            if MARKERS.contains(rest) {
                return None;
            }
            blade.push_str(rest);
        } else if !html.ends_with(newline) && blade.ends_with(['\r', '\n']) {
            let ending = if blade.ends_with("\r\n") { 2 } else { 1 };
            blade.truncate(blade.len() - ending);
        }
        if !projection.script_sources.is_empty() {
            restore_script_sources(&mut blade, &projection.script_sources)?;
        }
        if projection.inline.is_empty() && !inline::contains_marker(&blade) {
            return Some(blade);
        }
        projection.inline.restore(&blade, engine, newline, rendered)
    }
}

fn write_boundary(
    blade: &mut String,
    text: &BoundaryText<'_>,
    indent: &str,
    newline: &str,
    engine: &Engine,
) -> Option<()> {
    let php = &engine.php;
    blade.push_str(indent);
    let mut last_separator = newline;
    match text {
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
                    let formatted =
                        php.arguments(&leading.keyword, leading.arguments, indent, newline)?;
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
                return Some(());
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
    Some(())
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

fn take_line<'a>(rest: &mut &'a str, newline: &str) -> Option<&'a str> {
    if rest.is_empty() {
        return None;
    }
    match rest.find(newline) {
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
    let offset = MARKERS.find(rest)?;
    let pos = offset.checked_sub(MARKERS.find(marker)?)?;
    let after = rest.get(pos..)?.strip_prefix(marker)?;
    let next_rest = if after.is_empty() {
        ""
    } else {
        after.strip_prefix(newline)?
    };
    let line_start = rest[..pos]
        .rfind(newline)
        .map_or(0, |nl| nl + newline.len());
    let marker_indent = &rest[line_start..pos];
    if !marker_indent
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t'))
    {
        return None;
    }
    let (prefix_end, wrapper_indent) = if let Some(open) = wrapper_open {
        let prev_end = line_start.checked_sub(newline.len())?;
        let prev_start = rest[..prev_end]
            .rfind(newline)
            .map_or(0, |nl| nl + newline.len());
        let prev_line = &rest[prev_start..prev_end];
        (prev_start, Some(prev_line.strip_suffix(open)?))
    } else {
        (line_start, None)
    };
    let mut prefix = &rest[..prefix_end];
    if trim_trailing_blank {
        while !prefix.is_empty() {
            let without_nl = &prefix[..prefix.len() - newline.len()];
            let last_start = without_nl.rfind(newline).map_or(0, |nl| nl + newline.len());
            if without_nl[last_start..].trim().is_empty() {
                prefix = &prefix[..last_start];
            } else {
                break;
            }
        }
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
