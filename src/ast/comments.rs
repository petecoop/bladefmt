use std::ops::Range;

use super::template::{BoundaryText, split_line};

const IGNORE_NEXT_LINE: [&str; 4] = [
    "bladefmt-ignore",
    "oxfmt-ignore",
    "prettier-ignore",
    "blade-formatter-disable-next-line",
];

const IGNORE_REGIONS: [(&str, &str); 3] = [
    ("bladefmt-ignore-start", "bladefmt-ignore-end"),
    ("prettier-ignore-start", "prettier-ignore-end"),
    ("blade-formatter-disable", "blade-formatter-enable"),
];

const IGNORE_FILE: &str = "bladefmt-ignore-file";
static IGNORE_FILE_MARKER: crate::source::Needle = crate::source::Needle::new(IGNORE_FILE);

pub(crate) fn has_ignore_file_marker(source: &str) -> bool {
    if !IGNORE_FILE_MARKER.contains(source) {
        return false;
    }
    [("{{--", "--}}"), ("<!--", "-->")]
        .iter()
        .any(|(open, close)| {
            source.match_indices(open).any(|(start, _)| {
                source[start + open.len()..]
                    .split_once(close)
                    .is_some_and(|(body, _)| body.trim() == IGNORE_FILE)
            })
        })
}

pub(crate) fn ignored_spans(source: &str) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut rest = source;
    while !rest.is_empty() {
        let (line, next) = split_line(rest);
        lines.push((source.len() - rest.len(), line));
        rest = next;
    }
    let mut spans = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let (start, line) = lines[index];
        let marker = marker_comment(line);
        let region_end = IGNORE_REGIONS
            .iter()
            .find(|(start, _)| Some(*start) == marker)
            .map(|&(_, end)| end);
        let last = if marker.is_some_and(|marker| IGNORE_NEXT_LINE.contains(&marker)) {
            index + 1
        } else if let Some(end) = region_end {
            lines[index + 1..]
                .iter()
                .position(|(_, line)| marker_comment(line) == Some(end))
                .map_or(lines.len(), |offset| index + 1 + offset)
        } else {
            index += 1;
            continue;
        };
        let (last_start, last_line) = lines[last.min(lines.len() - 1)];
        spans.push(start..last_start + last_line.len());
        index = last + 1;
    }
    spans
}

fn marker_comment(line: &str) -> Option<&str> {
    let line = line.trim();
    [("{{--", "--}}"), ("<!--", "-->")]
        .iter()
        .find_map(|(open, close)| line.strip_prefix(open)?.strip_suffix(close))
        .map(str::trim)
}

pub(crate) fn mentions_ignore_marker(body: &str) -> bool {
    let body = body.trim_start();
    [
        "bladefmt-ignore",
        "oxfmt-ignore",
        "prettier-ignore",
        "blade-formatter-",
    ]
    .iter()
    .any(|prefix| body.starts_with(prefix))
}

pub(crate) fn is_ignore_marker(body: &str) -> bool {
    let body = body.trim();
    IGNORE_NEXT_LINE.contains(&body)
        || IGNORE_REGIONS
            .iter()
            .any(|&(start, end)| body == start || body == end)
}

pub(super) fn standalone_comment(source: &str) -> Option<(BoundaryText<'_>, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (open, close) = if source.starts_with("{{--") {
        ("{{--", "--}}")
    } else if is_html_ignored_directive(split_line(source).0) {
        ("<!--", "-->")
    } else {
        return None;
    };
    let comment = source.strip_prefix(open)?;
    let end = comment.find(close)?;
    let body = &comment[..end];
    let (trailing, remaining) = split_line(&comment[end + close.len()..]);
    if !trailing.trim().is_empty() {
        return None;
    }

    let opening = &source[..open.len() + end + close.len()];
    let separator = &source[opening.len() + trailing.len()..source.len() - remaining.len()];
    let mut closing = None;
    let mut last_separator = "";
    let marker = body.trim();
    let (protected, rest) = if IGNORE_NEXT_LINE.contains(&marker) {
        if remaining.is_empty() {
            return None;
        }
        let (line, rest) = split_line(remaining);
        last_separator = &remaining[line.len()..remaining.len() - rest.len()];
        (line, rest)
    } else if let Some(&(_, end_marker)) = IGNORE_REGIONS.iter().find(|(start, _)| *start == marker)
    {
        let mut rest = remaining;
        loop {
            if rest.is_empty() {
                return None;
            }
            let (line, next) = split_line(rest);
            if line
                .trim()
                .strip_prefix(open)
                .and_then(|text| text.strip_suffix(close))
                .is_some_and(|text| text.trim() == end_marker)
            {
                closing = Some(line.trim());
                break (&remaining[..remaining.len() - rest.len()], next);
            }
            rest = next;
        }
    } else if is_ignore_marker(marker) {
        return None;
    } else {
        return Some((
            BoundaryText::Comment {
                source: opening,
                body,
            },
            remaining,
        ));
    };
    let allow_terminal_tag = IGNORE_NEXT_LINE.contains(&marker)
        && (rest.is_empty()
            || rest
                .trim_start()
                .strip_prefix("{{--")
                .and_then(|text| text.split_once("--}}"))
                .is_some_and(|(text, _)| text.trim() == marker));
    Some((
        BoundaryText::Protected {
            opening,
            separator,
            body: protected,
            closing,
            last_separator,
            allow_terminal_tag,
        },
        rest,
    ))
}

pub(super) fn is_html_ignored_directive(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed
        .strip_prefix("<!--")
        .and_then(|body| body.strip_suffix("-->"))
        .is_some_and(is_ignore_marker)
}

pub(super) fn is_trimmed_html_ignored_directive(trimmed: &str) -> bool {
    trimmed.starts_with("<!--")
        && trimmed
            .strip_prefix("<!--")
            .and_then(|body| body.strip_suffix("-->"))
            .is_some_and(is_ignore_marker)
}
