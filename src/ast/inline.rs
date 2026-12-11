//! Source-backed Blade tokens inside a mixed-language chunk.

use super::{
    Echo,
    comments::mentions_ignore_marker,
    grammar::{Directive, directive_head},
    template::{
        OpenTag, directive_with_tag, is_statement_start, split_line, verbatim_end,
    },
};
use crate::php::{block_end, is_script_setup};

#[derive(Default)]
pub(super) struct InlineParser<'a> {
    pub(super) fragments: Vec<Fragment<'a>>,
    pub(super) failure: Option<(&'a str, &'static str)>,
}

/// A mixed-language leaf. The language text stays opaque and Blade parts
/// refer to the typed fragments collected by the same template parser.
pub(crate) struct InlineChunk<'a> {
    pub(crate) parts: Vec<InlinePart<'a>>,
}

pub(crate) enum InlinePart<'a> {
    Text(&'a str),
    Blade(usize),
}

pub(crate) enum Fragment<'a> {
    Echo(Echo<'a>),
    RawPhp(&'a str),
    ScriptPhp(&'a str),
    Verbatim(&'a str),
    Escaped(&'a str),
    ScriptEscape(&'a str),
    Comment(&'a str),
    TagComment(&'a str),
    Directive(Directive<'a>),
}

impl<'a> Fragment<'a> {
    pub(crate) fn source(&self) -> &'a str {
        match self {
            Self::Echo(echo) => echo.source,
            Self::Directive(directive) => directive.source,
            Self::RawPhp(source)
            | Self::ScriptPhp(source)
            | Self::Verbatim(source)
            | Self::Escaped(source)
            | Self::ScriptEscape(source)
            | Self::Comment(source)
            | Self::TagComment(source) => source,
        }
    }
}

impl<'a> InlineParser<'a> {
    pub(super) fn parse_line(
        &mut self,
        mut source: &'a str,
        tag: &mut OpenTag,
    ) -> Option<(InlineChunk<'a>, &'a str)> {
        let mut parts = Vec::new();
        self.failure = None;
        loop {
            let (line, next_line) = split_line(source);
            let Some(start) = find_inline_opener(line, *tag) else {
                if parts.is_empty() {
                    return None;
                }
                if !line.is_empty() {
                    parts.push(InlinePart::Text(line));
                }
                tag.consume(line);
                return Some((InlineChunk { parts }, next_line));
            };
            let (before, fragment) = line.split_at(start);
            let message = if fragment.starts_with("{{--") {
                "unterminated or unsupported Blade comment"
            } else if fragment.starts_with("{{") {
                "unterminated or unsupported Blade echo; to show a literal `{{`, write `{{ '{{' }}` or `@verbatim{{@endverbatim`"
            } else if fragment.starts_with("@{{")
                || fragment.starts_with("@{!!")
                || fragment.starts_with("{!!")
            {
                "unterminated or unsupported Blade echo"
            } else if fragment.starts_with("<?") || fragment.starts_with("@php") {
                "unterminated or unsupported PHP block"
            } else {
                "malformed or unsupported inline Blade directive"
            };
            self.failure = Some((&source[start..], message));
            let literal_at = before.ends_with('@') && escapes_client_echo(&line[start - 1..]);
            if before.ends_with('@') && !literal_at {
                return None;
            }
            if !before.is_empty() {
                parts.push(InlinePart::Text(before));
            }
            tag.consume(before);
            let index = self.fragments.len();
            let (node, len) = if fragment.starts_with("{{--") {
                let comment = &source[start + 4..];
                let end = comment.find("--}}")?;
                if mentions_ignore_marker(&comment[..end]) {
                    return None;
                }
                let len = end + 8;
                let comment_source = &source[start..start + len];
                let node = if tag.inside && tag.quote.is_none() {
                    Fragment::TagComment(comment_source)
                } else {
                    Fragment::Comment(comment_source)
                };
                (node, len)
            } else if fragment.starts_with('@')
                && !fragment.starts_with("@{{")
                && !fragment.starts_with("@{!!")
            {
                let directive = &source[start..];
                if tag.in_script_body() && directive.starts_with("@@") {
                    let len = directive.bytes().take_while(|&byte| byte == b'@').count();
                    let following = &directive[len..];
                    if following.starts_with("{{") || following.starts_with("{!!") {
                        return None;
                    }
                    (Fragment::ScriptEscape(&directive[..len]), len)
                } else if let Some((_, end)) = verbatim_end(directive) {
                    (Fragment::Verbatim(&directive[..end]), end)
                } else if let Some(end) = blade_php_end(directive) {
                    let source = &directive[..end];
                    let following = directive[end..].trim_start_matches([' ', '\t']);
                    let node = if tag.raw_text == Some("script")
                        && !tag.inside
                        && directive_head(following).is_some_and(|directive| {
                            matches!(directive.keyword.as_str(), "json" | "js")
                                && !directive.arguments.is_empty()
                        })
                        && is_script_setup(&source["@php".len()..source.len() - "@endphp".len()])
                    {
                        Fragment::ScriptPhp(source)
                    } else {
                        Fragment::RawPhp(source)
                    };
                    (node, end)
                } else if directive.starts_with("@@") {
                    let len = directive_head(&directive[1..])?.source.len() + 1;
                    let text = &directive[..len];
                    if text.contains(['\r', '\n']) {
                        return None;
                    }
                    (Fragment::Escaped(text), len)
                } else {
                    let directive = directive_head(directive)?;
                    let len = directive.source.len();
                    if directive.prefix().contains(['\r', '\n']) {
                        return None;
                    }
                    (Fragment::Directive(directive), len)
                }
            } else if fragment.starts_with("<?") {
                let php = &source[start..];
                let end = raw_php_end(php)?;
                (Fragment::RawPhp(&php[..end]), end)
            } else {
                let (echo, len) = Echo::parse(&source[start..])?;
                (Fragment::Echo(echo), len)
            };
            self.fragments.push(node);
            parts.push(InlinePart::Blade(index));
            tag.consume("_");
            source = &source[start + len..];
        }
    }
}

fn find_inline_opener(line: &str, initial_tag: OpenTag) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut context = initial_tag;
    let mut consumed = 0;
    let mut cursor = 0;
    while let Some(pos) = memchr::memchr3(b'@', b'{', b'?', &bytes[cursor..]) {
        let index = cursor + pos;
        cursor = index + 1;
        match bytes[index] {
            b'@' => {
                let tail = &line[index..];
                if tail.starts_with("@{{") || tail.starts_with("@{!!") {
                    return Some(index);
                }
                if escapes_client_echo(tail) {
                    continue;
                }
                let starts_double_at = tail.starts_with("@@");
                let starts_stmt = is_statement_start(line, index);
                if starts_double_at || starts_stmt {
                    context.consume(&line[consumed..index]);
                    consumed = index;
                    if (starts_double_at && context.in_script_body())
                        || (starts_stmt && directive_with_tag(line, index, context))
                    {
                        return Some(index);
                    }
                }
            }
            b'{' => {
                let tail = &bytes[index..];
                if tail.starts_with(b"{{") || tail.starts_with(b"{!!") {
                    return Some(index);
                }
            }
            b'?' => {
                if index > 0 && bytes[index - 1] == b'<' {
                    return Some(index - 1);
                }
            }
            _ => unreachable!(),
        }
    }
    None
}

// Laravel reads `@@{{ x }}` as a literal `@` before the client echo `@{{ x }}`.
fn escapes_client_echo(source: &str) -> bool {
    source
        .strip_prefix('@')
        .is_some_and(|rest| rest.starts_with("@{{") || rest.starts_with("@{!!"))
}

pub(super) fn raw_php_end(source: &str) -> Option<usize> {
    let source = source.strip_prefix("<?")?;
    let open = if source.starts_with('=') {
        1
    } else if source
        .as_bytes()
        .get(..3)
        .is_some_and(|tag| tag.eq_ignore_ascii_case(b"php"))
        && source[3..].starts_with(char::is_whitespace)
    {
        3
    } else if source.starts_with(char::is_whitespace) {
        0
    } else {
        return None;
    };
    Some(2 + open + block_end(&source[open..], false)? + 2)
}

pub(crate) fn blade_php_end(source: &str) -> Option<usize> {
    if !source.as_bytes().get(..4)?.eq_ignore_ascii_case(b"@php") {
        return None;
    }
    let code = &source[4..];
    if !code.starts_with(char::is_whitespace) || code.trim_start().starts_with('(') {
        return None;
    }
    Some(4 + block_end(code, true)? + "@endphp".len())
}
