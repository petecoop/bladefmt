use std::fmt::Write as _;
use std::sync::LazyLock;

use memchr::memmem;

use crate::ast::{
    Echo,
    grammar::directive_head,
    inline::blade_php_end,
    template::verbatim_end,
};
use crate::engine::Engine;

const TAG_MARKER: &str = "bladefmt-tag-";
static ECHO_OPEN: LazyLock<memmem::Finder<'static>> = LazyLock::new(|| memmem::Finder::new("{{"));
static RAW_ECHO_OPEN: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new("{!!"));

fn has_dynamic_tag_candidate(source: &str) -> bool {
    let bytes = source.as_bytes();
    let check_finder = |finder: &memmem::Finder<'static>, skip_comment: bool| {
        let mut offset = 0;
        while let Some(pos) = finder.find(&bytes[offset..]) {
            let start = offset + pos;
            offset = start + 2;
            if skip_comment && bytes.get(start..start + 4) == Some(b"{{--") {
                continue;
            }
            let mut back = start;
            while back > 0 {
                let b = bytes[back - 1];
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.') {
                    back -= 1;
                } else {
                    break;
                }
            }
            if back > 0 && bytes[back - 1] == b'/' {
                back -= 1;
            }
            if back > 0 && bytes[back - 1] == b'<' {
                return true;
            }
        }
        false
    };
    check_finder(&ECHO_OPEN, true) || check_finder(&RAW_ECHO_OPEN, false)
}

struct DynamicTag {
    placeholder: String,
    rendered: String,
    self_closing: bool,
}

pub(super) struct Projection {
    pub source: String,
    tags: Vec<DynamicTag>,
}

impl Projection {
    pub fn project(source: &str, engine: &Engine) -> Option<Self> {
        if source.contains(TAG_MARKER) || !has_dynamic_tag_candidate(source) {
            return None;
        }
        let bytes = source.as_bytes();
        let mut cursor = 0;
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let mut tags: Vec<DynamicTag> = Vec::new();
        let mut stack: Vec<(String, String)> = Vec::new();

        while let Some(pos) = memchr::memchr3(b'<', b'{', b'@', &bytes[cursor..]) {
            let start = cursor + pos;
            let tail = &source[start..];

            if tail.starts_with("<!--") {
                cursor = tail[4..]
                    .find("-->")
                    .map_or(source.len(), |end| start + 4 + end + 3);
                continue;
            }
            if tail.starts_with("{{--") {
                cursor = tail[4..]
                    .find("--}}")
                    .map_or(source.len(), |end| start + 4 + end + 4);
                continue;
            }
            if tail.starts_with("<?") {
                cursor = tail[2..]
                    .find("?>")
                    .map_or(source.len(), |end| start + 2 + end + 2);
                continue;
            }
            if tail.starts_with('@') {
                if let Some((_, end)) = verbatim_end(tail) {
                    cursor = start + end;
                } else if let Some(end) = blade_php_end(tail) {
                    cursor = start + end;
                } else {
                    cursor = start + 1;
                }
                continue;
            }
            if !tail.starts_with('<') {
                cursor = start + 1;
                continue;
            }

            let is_closing = bytes.get(start + 1) == Some(&b'/');
            let name_start = start + 1 + usize::from(is_closing);
            let Some(parsed_name) = parse_tag_name(source, name_start, is_closing, engine) else {
                cursor = start + 1;
                continue;
            };

            if !parsed_name.has_echo {
                let raw_name = &source[name_start..parsed_name.end];
                if !is_closing {
                    let Some((tag_end, self_closing)) = scan_start_tag_end(source, parsed_name.end)
                    else {
                        cursor = start + 1;
                        continue;
                    };
                    cursor = tag_end;
                    if !self_closing && is_raw_container(raw_name) {
                        cursor = skip_raw_container_body(source, cursor, raw_name);
                    }
                } else {
                    cursor = parsed_name.end;
                }
                continue;
            }

            if is_closing {
                let (open_key, open_placeholder) = stack.pop()?;
                if open_key != parsed_name.canonical_key {
                    return None;
                }
                edits.push((name_start, parsed_name.end, open_placeholder));
                cursor = parsed_name.end;
            } else {
                let (tag_end, self_closing) = scan_start_tag_end(source, parsed_name.end)?;
                let prefix = placeholder_prefix(&source[name_start..parsed_name.end]);
                let id = tags.len();
                let mut placeholder = format!("{prefix}{id}");
                if parsed_name.rendered.len() > placeholder.len() {
                    let pad = parsed_name.rendered.len() - placeholder.len();
                    placeholder.extend(std::iter::repeat_n('-', pad));
                }
                edits.push((name_start, parsed_name.end, placeholder.clone()));
                if !self_closing {
                    stack.push((parsed_name.canonical_key, placeholder.clone()));
                }
                tags.push(DynamicTag {
                    placeholder,
                    rendered: parsed_name.rendered,
                    self_closing,
                });
                cursor = tag_end;
            }
        }

        if !stack.is_empty() || tags.is_empty() {
            return None;
        }

        let mut projected = String::with_capacity(source.len());
        let mut copied = 0;
        for (start, end, replacement) in edits {
            projected.push_str(&source[copied..start]);
            projected.push_str(&replacement);
            copied = end;
        }
        projected.push_str(&source[copied..]);

        Some(Self {
            source: projected,
            tags,
        })
    }

    pub fn restore(&self, source: &str) -> Option<String> {
        let mut restored = source.to_owned();
        for tag in &self.tags {
            let expected = if tag.self_closing { 1 } else { 2 };
            let mut next = String::with_capacity(restored.len());
            let mut remaining = restored.as_str();
            let mut count = 0usize;
            while let Some((before, after)) = remaining.split_once(&tag.placeholder) {
                let valid_before = before.ends_with('<') || before.ends_with("</");
                let valid_after = after
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'));
                if !valid_before || !valid_after {
                    return None;
                }
                next.push_str(before);
                next.push_str(&tag.rendered);
                remaining = after;
                count += 1;
            }
            if count != expected {
                return None;
            }
            next.push_str(remaining);
            restored = next;
        }
        (!restored.contains(TAG_MARKER)).then_some(restored)
    }
}

struct ParsedTagName {
    end: usize,
    has_echo: bool,
    canonical_key: String,
    rendered: String,
}

fn parse_tag_name(
    source: &str,
    start: usize,
    is_closing: bool,
    engine: &Engine,
) -> Option<ParsedTagName> {
    let bytes = source.as_bytes();
    let mut pos = start;
    let mut has_echo = false;
    let mut canonical_key = String::new();
    let mut rendered = String::new();

    while pos < bytes.len() {
        let rest = &source[pos..];
        if let Some((echo, len)) = Echo::parse(rest) {
            if echo.kind.is_client()
                || !echo.can_format()
                || echo.source.contains(['\r', '\n'])
            {
                return None;
            }
            has_echo = true;
            let (open, close) = echo.kind.delimiters();
            let formatted_expr = engine
                .php
                .echo_at(echo.expression, "", "\n")
                .filter(|formatted| !formatted.contains(['\r', '\n']));
            let key_expr = formatted_expr
                .as_deref()
                .unwrap_or_else(|| echo.expression.trim());
            write!(canonical_key, "{open}{key_expr}{close}").unwrap();
            match formatted_expr {
                Some(expr) => write!(rendered, "{open} {expr} {close}").unwrap(),
                None => rendered.push_str(echo.source),
            }
            pos += len;
            continue;
        }
        let byte = bytes[pos];
        let valid_char = if pos == start {
            byte.is_ascii_alphabetic()
        } else {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
        };
        if !valid_char {
            break;
        }
        let ch = char::from(byte);
        canonical_key.push(ch.to_ascii_lowercase());
        rendered.push(ch);
        pos += 1;
    }

    if pos == start {
        return None;
    }
    let next = *bytes.get(pos)?;
    let valid_end = if is_closing {
        next.is_ascii_whitespace() || next == b'>'
    } else {
        next.is_ascii_whitespace() || matches!(next, b'/' | b'>')
    };
    valid_end.then_some(ParsedTagName {
        end: pos,
        has_echo,
        canonical_key,
        rendered,
    })
}

fn placeholder_prefix(raw_name: &str) -> &'static str {
    if raw_name
        .as_bytes()
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"x-"))
    {
        "x-bladefmt-tag-"
    } else if raw_name
        .as_bytes()
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"livewire:"))
    {
        "livewire:bladefmt-tag-"
    } else {
        TAG_MARKER
    }
}

fn scan_start_tag_end(source: &str, start: usize) -> Option<(usize, bool)> {
    let bytes = source.as_bytes();
    let mut pos = start;
    let mut quote: Option<u8> = None;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if !byte.is_ascii() {
            pos += 1;
            continue;
        }
        let rest = &source[pos..];
        if let Some(delimiter) = quote {
            if byte == b'{' && rest.starts_with("{{--") {
                pos = rest[4..].find("--}}").map(|end| pos + 4 + end + 4)?;
                continue;
            }
            if matches!(byte, b'{' | b'@')
                && let Some((_, len)) = Echo::parse(rest)
            {
                pos += len;
                continue;
            }
            if byte == delimiter {
                quote = None;
            }
            pos += 1;
            continue;
        }
        if byte == b'{' && rest.starts_with("{{--") {
            pos = rest[4..].find("--}}").map(|end| pos + 4 + end + 4)?;
            continue;
        }
        if matches!(byte, b'{' | b'@')
            && let Some((_, len)) = Echo::parse(rest)
        {
            pos += len;
            continue;
        }
        if byte == b'@'
            && let Some(directive) = directive_head(rest)
            && !directive.arguments.is_empty()
        {
            pos += directive.source.len();
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                pos += 1;
            }
            b'>' => {
                let self_closing = source[start..pos].trim_end().ends_with('/');
                return Some((pos + 1, self_closing));
            }
            _ => pos += 1,
        }
    }
    None
}

fn is_raw_container(name: &str) -> bool {
    name.eq_ignore_ascii_case("script")
        || name.eq_ignore_ascii_case("style")
        || name.eq_ignore_ascii_case("pre")
        || name.eq_ignore_ascii_case("textarea")
}

fn skip_raw_container_body(source: &str, body_start: usize, tag: &str) -> usize {
    let close = format!("</{tag}");
    let haystack = source.as_bytes();
    let needle = close.as_bytes();
    let mut offset = body_start;
    while let Some(pos) = memchr::memchr(b'<', &haystack[offset..]) {
        let start = offset + pos;
        if haystack
            .get(start..start + needle.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
            && haystack
                .get(start + needle.len())
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
        {
            return source[start + needle.len()..]
                .find('>')
                .map_or(source.len(), |gt| start + needle.len() + gt + 1);
        }
        offset = start + 1;
    }
    source.len()
}
