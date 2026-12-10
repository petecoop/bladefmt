//! Parse Blade boundaries and mixed chunks before assigning formatter layout.

use super::{
    DirectiveBlock, DirectiveHeader, DirectiveTransition, Directives, Echo, RelatedDirective,
    comments::{is_html_ignored_directive, mentions_ignore_marker, standalone_comment},
    custom::CustomEnds,
    grammar::{
        Directive, block_opener, directive_head, is_alternate, is_attribute_directive,
        is_condition, is_custom_leaf, is_custom_name, is_leaf, split_directive,
        starts_inline_directive,
    },
    inline::{self, Fragment, InlineChunk, InlineParser},
};
use crate::php::{block_end, condition_end, has_multiple_arguments};

#[derive(Clone, Copy)]
pub(crate) enum BoundaryKind {
    Open,
    OpenCase { switch: usize },
    Switch(RelatedDirective),
    Close(RelatedDirective),
    Literal,
}

pub(crate) struct SyntaxBoundary<'a> {
    pub(crate) line: Option<usize>,
    pub(crate) kind: BoundaryKind,
    pub(crate) text: BoundaryText<'a>,
    pub(crate) followed_by_case: bool,
}

pub(crate) enum BoundaryText<'a> {
    Line(&'a str),
    Comment {
        source: &'a str,
        body: &'a str,
    },
    BareCustomDirective(&'a str),
    Omitted,
    Protected {
        opening: &'a str,
        separator: &'a str,
        body: &'a str,
        closing: Option<&'a str>,
        last_separator: &'a str,
        allow_terminal_tag: bool,
    },
    Directive {
        leading: Option<Directive<'a>>,
        source: &'a str,
        directive: Directive<'a>,
        suffix: &'a str,
    },
    Echo(Echo<'a>),
    Php {
        open: &'a str,
        code: &'a str,
        close: &'a str,
    },
    AdjacentPhp(Vec<PhpTag<'a>>),
}

pub(crate) struct PhpTag<'a> {
    pub(crate) gap: &'a str,
    pub(crate) open: &'a str,
    pub(crate) code: &'a str,
    pub(crate) close: &'a str,
}

pub(crate) enum BodyPart<'a> {
    Chunk {
        source: &'a str,
        line: Option<usize>,
        kind: ChunkKind<'a>,
    },
    Literal(usize),
}

pub(crate) enum ChunkKind<'a> {
    Opaque,
    Inline(InlineChunk<'a>),
    Style(Vec<(usize, &'a str)>),
}

#[derive(Debug)]
pub(crate) struct ParseError {
    pub(crate) message: String,
    pub(crate) line: Option<usize>,
}

pub(crate) struct ParsedTemplate<'a> {
    pub(crate) source: &'a str,
    pub(crate) tree: Directives<'a, BodyPart<'a>>,
    pub(crate) boundaries: Vec<SyntaxBoundary<'a>>,
    pub(crate) fragments: Vec<Fragment<'a>>,
}

impl<'a> ParsedTemplate<'a> {
    pub(crate) fn parse(
        source: &'a str,
        adjacent_sections_are_declarations: bool,
    ) -> Result<Self, ParseError> {
        let source_lines = SourceLines::new(source);
        let mut tree = Directives::default();
        let mut boundaries = Vec::new();
        let mut inline = InlineParser::default();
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
            let issue = |message: String| ParseError {
                message,
                line: location,
            };
            if tree.current().is_some_and(|chain| chain.name == "case")
                && starts_case_boundary(content)
            {
                let related = tree
                    .close(DirectiveHeader {
                        source: &content[..0],
                        boundary: boundaries.len(),
                    })
                    .ok_or_else(|| issue("unexpected case boundary".into()))?;
                boundaries.push(SyntaxBoundary {
                    line: None,
                    kind: BoundaryKind::Close(related),
                    text: BoundaryText::Omitted,
                    followed_by_case: false,
                });
            }
            if !tag.inside
                && let Some(parts) = shorthand_parts(content, tree.current(), &custom_ends)
            {
                pending.push(next_line);
                pending.extend(parts.into_iter().rev());
                continue;
            }
            let html_ignore = is_html_ignored_directive(content);
            if !has_blade_syntax_in_tag(line, tag.inside) && !html_ignore {
                tag.consume(line);
                tree.content(BodyPart::Chunk {
                    source: &unprocessed[..unprocessed.len() - next_line.len()],
                    line: location,
                    kind: ChunkKind::Opaque,
                });
                pending.push(next_line);
                continue;
            }

            if (tag.raw_text == Some("style") || custom_ends.closing(content).is_none())
                && let Some(rules) = style_rules(line)
            {
                tag.consume(line);
                tree.content(BodyPart::Chunk {
                    source: &unprocessed[..unprocessed.len() - next_line.len()],
                    line: location,
                    kind: ChunkKind::Style(rules),
                });
                pending.push(next_line);
                continue;
            }

            if !tag.inside
                && let Some(block) = standalone_verbatim(unprocessed)
            {
                let opening = boundaries.len();
                tree.open(
                    "verbatim".into(),
                    vec!["endverbatim".into()],
                    DirectiveHeader {
                        source: block.opening,
                        boundary: opening,
                    },
                );
                boundaries.push(SyntaxBoundary {
                    line: location,
                    kind: BoundaryKind::Open,
                    text: BoundaryText::Line(block.opening),
                    followed_by_case: false,
                });
                let mut body = block.body;
                while !body.is_empty() {
                    let (line, rest) = split_line(body);
                    tag.consume(line);
                    tree.content(BodyPart::Chunk {
                        source: &body[..body.len() - rest.len()],
                        line: source_lines.line(line.trim()),
                        kind: ChunkKind::Opaque,
                    });
                    body = rest;
                }
                let related = tree
                    .close(DirectiveHeader {
                        source: block.closing,
                        boundary: boundaries.len(),
                    })
                    .ok_or_else(|| issue("unmatched @endverbatim".into()))?;
                boundaries.push(SyntaxBoundary {
                    line: source_lines.line(block.closing),
                    kind: BoundaryKind::Close(related),
                    text: BoundaryText::Line(block.closing),
                    followed_by_case: false,
                });
                pending.push(block.remaining);
                continue;
            }

            let index = boundaries.len();
            let mut followed_by_case = false;
            let (kind, text) = if !tag.inside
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
                && ((tag.raw_text != Some("script")
                    && content.starts_with("@@")
                    && escaped_directive(content))
                    || opaque_inline_directive(content))
            {
                unprocessed = next_line;
                (BoundaryKind::Literal, BoundaryText::Line(content))
            } else if !tag.inside
                && (content.starts_with("{{--") || html_ignore)
                && let Some((text, remaining)) = standalone_comment(unprocessed)
            {
                unprocessed = remaining;
                (BoundaryKind::Literal, text)
            } else if html_ignore
                || content.starts_with("{{--")
                    && content
                        .strip_prefix("{{--")
                        .and_then(|comment| comment.split_once("--}}"))
                        .is_some_and(|(body, _)| mentions_ignore_marker(body))
            {
                return Err(issue(
                    "unterminated or unsupported Blade comment or ignore region".into(),
                ));
            } else if !tag.inside
                && content.starts_with('@')
                && !content.starts_with("@@")
                && !(tag.in_style_body() && starts_css_at_rule(content))
                && verbatim_end(unprocessed.trim_start_matches([' ', '\t'])).is_none()
                && (!starts_inline_directive(content) || leading_directive(content).is_some())
            {
                let (content, remainder) =
                    multiline_directive(unprocessed).unwrap_or((content, next_line));
                unprocessed = remainder;
                let (leading, content) = leading_directive(content)
                    .map_or((None, content), |(leading, rest)| (Some(leading), rest));
                let (head, suffix) = inline_section_text(content).unwrap_or((
                    closing_directive_with_text(content, tree.current()).unwrap_or(content),
                    "",
                ));
                let directive = Directive::parse(head).ok_or_else(|| {
                    issue("malformed Blade directive or unterminated arguments".into())
                })?;
                let name = directive.name;
                let keyword = &directive.keyword;
                let arguments = directive.arguments;
                let section_declaration = adjacent_sections_are_declarations
                    && keyword == "section"
                    && is_condition(arguments)
                    && starts_section(unprocessed);
                let mut bare_custom = false;
                let kind = if keyword == "case" || keyword == "default" {
                    let chain = tree
                        .current_mut()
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
                    let switch = chain.opening().boundary;
                    tree.open(
                        "case".into(),
                        vec!["break".into()],
                        DirectiveHeader {
                            source: head,
                            boundary: index,
                        },
                    );
                    BoundaryKind::OpenCase { switch }
                } else if keyword == "break"
                    && arguments.is_empty()
                    && tree.current().is_some_and(|chain| chain.name == "case")
                {
                    let related = tree
                        .close(DirectiveHeader {
                            source: head,
                            boundary: index,
                        })
                        .ok_or_else(|| issue("unexpected case boundary".into()))?;
                    let after = following(unprocessed, &pending);
                    followed_by_case = starts_case_label(after.trim_start())
                        && !split_line(after).0.trim().is_empty();
                    BoundaryKind::Close(related)
                } else if is_leaf(keyword, arguments) || section_declaration {
                    BoundaryKind::Literal
                } else if let Some((ends, optional)) = block_opener(keyword, arguments)
                    .map(|(ends, optional)| {
                        (ends.iter().map(|end| (*end).into()).collect(), optional)
                    })
                    .or_else(|| {
                        custom_ends
                            .closing(head)
                            .map(|end| (vec![end.to_owned()], true))
                    })
                {
                    if !(optional && arguments.is_empty() || is_condition(arguments)) {
                        return Err(issue(format!("invalid or missing arguments for @{name}")));
                    }
                    tree.open(
                        keyword.clone(),
                        ends,
                        DirectiveHeader {
                            source: head,
                            boundary: index,
                        },
                    );
                    BoundaryKind::Open
                } else if let Some(transition) = tree.transition(&directive, index) {
                    match transition {
                        DirectiveTransition::Close(related) => BoundaryKind::Close(related),
                        DirectiveTransition::Alternate(related) => BoundaryKind::Switch(related),
                    }
                } else if is_custom_leaf(keyword, arguments) {
                    BoundaryKind::Literal
                } else if arguments.is_empty() && is_custom_name(keyword) {
                    bare_custom = true;
                    BoundaryKind::Literal
                } else {
                    return Err(issue(format!("unmatched or unsupported directive @{name}")));
                };
                let text = if bare_custom {
                    BoundaryText::BareCustomDirective(content)
                } else {
                    BoundaryText::Directive {
                        leading,
                        source: content,
                        directive,
                        suffix,
                    }
                };
                (kind, text)
            } else {
                let (chunk, remaining) =
                    inline.parse_line(unprocessed, &mut tag).ok_or_else(|| {
                        let (fragment, message) = inline.failure.unwrap_or((
                            unprocessed,
                            "unterminated or unsupported inline Blade syntax",
                        ));
                        ParseError {
                            message: message.into(),
                            line: source_lines.line(fragment),
                        }
                    })?;
                tree.content(BodyPart::Chunk {
                    source: &unprocessed[..unprocessed.len() - remaining.len()],
                    line: location,
                    kind: ChunkKind::Inline(chunk),
                });
                pending.push(remaining);
                continue;
            };

            if matches!(kind, BoundaryKind::Literal) {
                tree.content(BodyPart::Literal(index));
            }
            boundaries.push(SyntaxBoundary {
                line: location,
                kind,
                text,
                followed_by_case,
            });
            pending.push(unprocessed);
        }

        if let Some(chain) = tree.first_unclosed() {
            let opening = chain.opening().source;
            let mut message = format!(
                "unclosed @{} block; expected {}",
                chain.name,
                chain
                    .ends
                    .iter()
                    .map(|end| format!("@{end}"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            );
            if let Some(after) = source_lines
                .offset(opening)
                .map(|start| start + opening.len())
                && let Some(hidden) = hidden_closer(source, after, &chain.ends)
            {
                message.push_str(&format!(
                    "; @{} on line {} is inside a tag or quoted value that starts on line {}",
                    hidden.name,
                    source_lines.line_at(hidden.offset),
                    hidden.since
                ));
            }
            return Err(ParseError {
                message,
                line: source_lines.line(opening),
            });
        }
        Ok(Self {
            source,
            tree,
            boundaries,
            fragments: inline.fragments,
        })
    }
}

// Syntax slices borrow the original source. Synthetic boundaries (such as
// an implicit @break) have no source location. Index once for large templates.
pub(crate) struct SourceLines<'a> {
    source: &'a str,
    starts: Vec<usize>,
}

impl<'a> SourceLines<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = vec![0];
        let mut offset = 0;
        while let Some(pos) = memchr::memchr2(b'\n', b'\r', &bytes[offset..]) {
            let index = offset + pos;
            if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                starts.push(index + 2);
                offset = index + 2;
            } else {
                starts.push(index + 1);
                offset = index + 1;
            }
        }
        Self { source, starts }
    }

    pub(crate) fn offset(&self, fragment: &str) -> Option<usize> {
        let offset = (fragment.as_ptr() as usize).checked_sub(self.source.as_ptr() as usize)?;
        (offset.checked_add(fragment.len())? <= self.source.len()).then_some(offset)
    }

    pub(crate) fn line_at(&self, offset: usize) -> usize {
        self.starts.partition_point(|start| *start <= offset)
    }

    pub(crate) fn line(&self, fragment: &str) -> Option<usize> {
        let offset = (fragment.as_ptr() as usize).checked_sub(self.source.as_ptr() as usize)?;
        if offset.checked_add(fragment.len())? > self.source.len() {
            return None;
        }
        Some(self.starts.partition_point(|start| *start <= offset))
    }
}

// A stray quote or unterminated tag can hide the closing directive from the
// parser. Report the closer and the line where the hiding context began.
struct HiddenCloser<'e> {
    name: &'e str,
    offset: usize,
    since: usize,
}

fn hidden_closer<'e>(source: &str, after: usize, ends: &'e [String]) -> Option<HiddenCloser<'e>> {
    let (name, offset) = ends.iter().find_map(|end| {
        let offset = after + source[after..].find(&format!("@{end}"))?;
        Some((end.as_str(), offset))
    })?;
    let mut tag = OpenTag::default();
    let mut hidden_since = None;
    let mut line_start = 0;
    for (index, line) in source[..offset].split_inclusive('\n').enumerate() {
        let consumed = &line[..line.len().min(offset - line_start)];
        let was_hidden = tag.inside;
        tag.consume(consumed);
        if tag.inside && !was_hidden {
            hidden_since = Some(index + 1);
        }
        line_start += line.len();
    }
    tag.inside.then_some(HiddenCloser {
        name,
        offset,
        since: hidden_since?,
    })
}

pub(crate) fn has_blade_syntax(source: &str) -> bool {
    has_blade_syntax_in_tag(source, false)
}

/// Like [`has_blade_syntax`] for embedded code, where CSS at-rules are text.
pub(crate) fn has_blade_syntax_in_code(source: &str) -> bool {
    let bytes = source.as_bytes();
    if memchr::memchr3(b'{', b'?', b'@', bytes).is_none() {
        return false;
    }
    if source.contains("{{") || source.contains("{!!") || source.contains("<?") {
        return true;
    }
    let mut tag = OpenTag::default();
    let mut consumed = 0;
    let mut offset = 0;
    while let Some(pos) = memchr::memchr(b'@', &bytes[offset..]) {
        let index = offset + pos;
        offset = index + 1;
        if !starts_css_at_rule(&source[index..]) && is_statement_start(source, index) {
            tag.consume(&source[consumed..index]);
            consumed = index;
            if directive_with_tag(source, index, tag) {
                return true;
            }
        }
    }
    false
}

pub(super) fn has_blade_syntax_in_tag(source: &str, inside_tag: bool) -> bool {
    let bytes = source.as_bytes();
    if memchr::memchr3(b'{', b'?', b'@', bytes).is_none() {
        return false;
    }
    if source.contains("{{") || source.contains("{!!") || source.contains("<?") {
        return true;
    }
    let mut tag = OpenTag {
        inside: inside_tag,
        ..OpenTag::default()
    };
    let mut consumed = 0;
    let mut offset = 0;
    while let Some(pos) = memchr::memchr(b'@', &bytes[offset..]) {
        let index = offset + pos;
        offset = index + 1;
        if is_statement_start(source, index) {
            tag.consume(&source[consumed..index]);
            consumed = index;
            if directive_with_tag(source, index, tag) {
                return true;
            }
        }
    }
    false
}

pub(super) fn is_statement_start(source: &str, index: usize) -> bool {
    if !source
        .as_bytes()
        .get(index + 1)
        .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'_' | b'@'))
    {
        return false;
    }
    let Some(&prev) = source.as_bytes().get(index.wrapping_sub(1)) else {
        return true;
    };
    if prev.is_ascii() {
        return !(prev.is_ascii_alphanumeric() || prev == b'_');
    }
    static WORD_END: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\w$").unwrap());
    let last_char = source[..index].chars().next_back().unwrap();
    let start = index - last_char.len_utf8();
    !WORD_END.is_match(&source[start..index])
}

fn directive_at(source: &str, index: usize) -> bool {
    directive_at_in_tag(source, index, false)
}

pub(super) fn directive_at_in_tag(source: &str, index: usize, inside_tag: bool) -> bool {
    if !is_statement_start(source, index) {
        return false;
    }
    let mut tag = OpenTag {
        inside: inside_tag,
        ..OpenTag::default()
    };
    tag.consume(&source[..index]);
    directive_with_tag(source, index, tag)
}

fn directive_with_tag(source: &str, index: usize, tag: OpenTag) -> bool {
    let tail = &source[index + 1..];
    let in_code = tag.inside || tag.in_script_body() || tag.in_style_body();
    if in_code && starts_css_at_rule(&source[index..]) {
        return false;
    }
    if tag.inside {
        if let Some(quote) = tag.quote
            && let Some((_, value)) = source[..index].rsplit_once(quote)
            && (value.starts_with("https://") || value.starts_with("http://"))
            && value.ends_with('/')
            && let Some((scope, _)) = tail.split_once('/')
            && scope
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return false;
        }
        let directive = &source[index..];
        let after_name = split_directive(directive).map_or(tail, |(name, _)| &tail[name.len()..]);
        // Ignore Alpine event names and modifiers. Scoped Blade directives
        // can still be recognized by their arguments or matching boundaries.
        if after_name.starts_with(['.', ':', '-'])
            || after_name.trim_start().starts_with('=')
            || (directive_head(directive).is_some_and(|directive| {
                let name = &directive.keyword;
                directive.arguments.is_empty()
                    && !is_leaf(name, "")
                    && block_opener(name, "").is_none()
                    && !name.starts_with("end")
                    && !name.starts_with("else")
            }))
        {
            return false;
        }
    }
    true
}

pub(crate) fn split_line(source: &str) -> (&str, &str) {
    let Some(end) = memchr::memchr2(b'\r', b'\n', source.as_bytes()) else {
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
        return Some((BoundaryText::Line(raw), remaining));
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

fn standalone_echo(source: &str) -> Option<(Echo<'_>, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (echo, end) = Echo::parse(source)?;
    let (trailing, remainder) = split_line(&source[end..]);
    if !trailing.trim().is_empty() {
        return None;
    }
    Some((echo, remainder))
}

struct VerbatimBlock<'a> {
    opening: &'a str,
    body: &'a str,
    closing: &'a str,
    remaining: &'a str,
}

fn standalone_verbatim(source: &str) -> Option<VerbatimBlock<'_>> {
    let source = source.trim_start_matches([' ', '\t']);
    let (closing, width) = verbatim_end(source)?;
    let (trailing, remaining) = split_line(&source[width..]);
    let (opening_line, body) = split_line(source);
    let closing_start = closing - source[..closing].rsplit(['\r', '\n']).next()?.len();
    let (closing_line, _) = split_line(&source[closing_start..]);
    if !trailing.trim().is_empty()
        || closing_start <= opening_line.len()
        || !closing_line.trim().eq_ignore_ascii_case("@endverbatim")
    {
        return None;
    }
    Some(VerbatimBlock {
        opening: opening_line.trim_end(),
        body: &body[..closing_start - (source.len() - body.len())],
        closing: closing_line.trim(),
        remaining,
    })
}

pub(super) fn verbatim_end(source: &str) -> Option<(usize, usize)> {
    let (name, _) = split_directive(source)?;
    if !name.eq_ignore_ascii_case("verbatim") {
        return None;
    }
    let width = "@verbatim".len();
    // Laravel ends the raw block at the first @endverbatim spelling,
    // including when an extra @ precedes it.
    let closing = width + source[width..].find("@endverbatim")?;
    Some((closing, closing + "@endverbatim".len()))
}

// Split one recognized boundary at a time so nested shorthand is handled by
// the same stack as standalone directives. HTML parsing still checks that the
// resulting boundaries occupy complete nodes with the same parent.
fn shorthand_parts<'a>(
    line: &'a str,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
    custom_ends: &CustomEnds,
) -> Option<Vec<&'a str>> {
    if memchr::memchr(b'@', line.as_bytes()).is_none() {
        return None;
    }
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
    while let Some(offset) = memchr::memchr3(b'@', b'{', b'<', line[cursor..].as_bytes()) {
        let offset = cursor + offset;
        let token = &line[offset..];
        if let Some(comment) = token.strip_prefix("{{--") {
            cursor = offset + 8 + comment.find("--}}")?;
            continue;
        }
        if let Some((_, len)) = Echo::parse(token) {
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
        if let Some((_, end)) = verbatim_end(token) {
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
        let Some(directive) = directive_head(token) else {
            continue;
        };
        let name = &directive.keyword;
        let arguments = directive.arguments;
        let end = directive.source.len();
        cursor = offset + end;
        let active_boundary = active.is_some_and(|chain| {
            (arguments.is_empty() && chain.ends.contains(name))
                || is_alternate(&chain.name, name, arguments)
                || is_switch_shorthand(&chain.name, name, arguments)
        });
        let opens = !is_leaf(name, arguments)
            && (block_opener(name, arguments)
                .is_some_and(|(_, optional)| optional || !arguments.is_empty())
                || custom_ends.closing(token).is_some());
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

pub(super) fn markup_end(source: &str) -> Option<usize> {
    if let Some(comment) = source.strip_prefix("<!--") {
        return Some(7 + comment.find("-->")?);
    }
    let tag = source[1..].strip_prefix('/').unwrap_or(&source[1..]);
    if !tag.as_bytes().first()?.is_ascii_alphabetic() {
        return None;
    }
    let mut offset = source.len() - tag.len();
    let mut quote = None;
    while let Some(skipped) = source.as_bytes()[offset..]
        .iter()
        .position(|byte| matches!(byte, b'@' | b'{' | b'\'' | b'"' | b'>'))
    {
        offset += skipped;
        let character = char::from(source.as_bytes()[offset]);
        if let Some((_, len)) = Echo::parse(&source[offset..]) {
            offset += len;
            continue;
        }
        if let Some(directive) = directive_head(&source[offset..]) {
            offset += directive.source.len();
            continue;
        }
        offset += 1;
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

#[derive(Clone, Copy, Default)]
pub(super) struct OpenTag {
    pub(super) inside: bool,
    quote: Option<char>,
    comment: bool,
    pub(super) raw_text: Option<&'static str>,
}

impl OpenTag {
    pub(super) fn in_script_body(self) -> bool {
        !self.inside && self.raw_text == Some("script")
    }

    pub(super) fn in_style_body(self) -> bool {
        !self.inside && self.raw_text == Some("style")
    }

    // This cursor only selects candidates. The HTML tree checks the actual
    // attribute spans and rejects a chain that crosses an element or value.
    pub(super) fn consume(&mut self, mut text: &str) {
        while !text.is_empty() {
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
            let Some(offset) = self.next_significant_byte(text) else {
                return;
            };
            text = &text[offset..];
            let character = char::from(text.as_bytes()[0]);
            let rest = &text[1..];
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
            } else if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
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

    // Every byte the tag cursor reacts to is ASCII, so the offset is a char boundary.
    fn next_significant_byte(self, text: &str) -> Option<usize> {
        let bytes = text.as_bytes();
        match (self.inside, self.quote) {
            (false, _) => memchr::memchr(b'<', bytes),
            (true, Some(quote)) => memchr::memchr(quote as u8, bytes),
            (true, None) if self.raw_text.is_some() => bytes
                .iter()
                .position(|byte| matches!(byte, b'\'' | b'"' | b'>' | b'/')),
            (true, None) => memchr::memchr3(b'\'', b'"', b'>', bytes),
        }
    }
}

fn inline_section_text(line: &str) -> Option<(&str, &str)> {
    if !line
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"@section"))
    {
        return None;
    }
    let directive = directive_head(line)?;
    let name = &directive.keyword;
    let arguments = directive.arguments;
    let end = directive.source.len();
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

fn leading_directive(line: &str) -> Option<(Directive<'_>, &str)> {
    let (name, rest_args) = split_directive(line)?;
    if !rest_args.starts_with('(')
        || !(name.eq_ignore_ascii_case("class")
            || name.eq_ignore_ascii_case("style")
            || name.eq_ignore_ascii_case("checked")
            || name.eq_ignore_ascii_case("selected")
            || name.eq_ignore_ascii_case("disabled")
            || name.eq_ignore_ascii_case("readonly")
            || name.eq_ignore_ascii_case("required"))
    {
        return None;
    }
    let leading = directive_head(line)?;
    if !is_attribute_directive(&leading.keyword) || leading.arguments.is_empty() {
        return None;
    }
    let rest = line[leading.source.len()..].trim_start();
    let opener = directive_head(rest)?;
    if !is_leaf(&opener.keyword, opener.arguments)
        && block_opener(&opener.keyword, opener.arguments)
            .is_some_and(|(_, optional)| optional || !opener.arguments.is_empty())
    {
        Some((leading, rest))
    } else {
        None
    }
}

fn closing_directive_with_text<'a>(
    line: &'a str,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
) -> Option<&'a str> {
    let head = line.strip_suffix('>')?;
    let (name, arguments) = split_directive(head)?;
    let name = name.to_ascii_lowercase();
    (arguments.is_empty() && active?.ends.contains(&name)).then_some(head)
}

// Consecutive section declarations share an indentation level. The last
// declaration in the run owns the body and its closing directive.
pub(crate) fn starts_section(source: &str) -> bool {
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

fn escaped_directive(source: &str) -> bool {
    directive_head(&source[1..]).is_some_and(|directive| directive.source.len() + 1 == source.len())
}

fn opaque_inline_directive(source: &str) -> bool {
    let Some((name, body)) = split_directive(source) else {
        return false;
    };
    if body.starts_with('(') || body.contains(['<', '>']) {
        return false;
    }
    let name = name.to_ascii_lowercase();
    let Some((ends, false)) = block_opener(&name, body) else {
        return false;
    };
    let Some((text, close)) = body.rsplit_once('@') else {
        return false;
    };
    !text.trim().is_empty()
        && !has_blade_syntax(text)
        && ends.iter().any(|end| close.eq_ignore_ascii_case(end))
}

fn style_rules(line: &str) -> Option<Vec<(usize, &str)>> {
    let mut rules = Vec::new();
    let mut copied = 0;
    for (offset, _) in line.match_indices('@') {
        let rule = &line[offset + 1..];
        if !rule
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'@' | b'-'))
        {
            continue;
        }
        let name_len =
            css_at_rule_name_len(rule).filter(|_| !has_blade_syntax(&line[copied..offset]))?;
        rules.push((offset, &rule[..name_len]));
        copied = offset + name_len + 1;
    }
    let remaining = &line[copied..];
    (!rules.is_empty() && !has_blade_syntax(remaining)).then_some(rules)
}

fn css_at_rule_name_len(rule: &str) -> Option<usize> {
    let name_len = rule
        .bytes()
        .take_while(|byte| byte.is_ascii_alphabetic() || *byte == b'-')
        .count();
    let is_css_at_rule = matches!(
        rule[..name_len].to_ascii_lowercase().as_str(),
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
    );
    (is_css_at_rule && !rule[name_len..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        .then_some(name_len)
}

pub(super) fn starts_css_at_rule(source: &str) -> bool {
    source
        .strip_prefix('@')
        .is_some_and(|rule| css_at_rule_name_len(rule).is_some())
}

pub(super) fn directive_at_in_context(source: &str, index: usize, tag: OpenTag) -> bool {
    if starts_css_at_rule(&source[index..]) {
        let mut context = tag;
        context.consume(&source[..index]);
        if context.in_style_body() || context.in_script_body() {
            return false;
        }
    }
    directive_at_in_tag(source, index, tag.inside)
}

pub(super) fn has_blade_syntax_in_context(source: &str, tag: OpenTag) -> bool {
    let bytes = source.as_bytes();
    if memchr::memchr3(b'{', b'?', b'@', bytes).is_none() {
        return false;
    }
    if source.contains("{{") || source.contains("{!!") || source.contains("<?") {
        return true;
    }
    let mut context = tag;
    let mut consumed = 0;
    let mut offset = 0;
    while let Some(pos) = memchr::memchr(b'@', &bytes[offset..]) {
        let index = offset + pos;
        offset = index + 1;
        if !is_statement_start(source, index) {
            continue;
        }
        context.consume(&source[consumed..index]);
        consumed = index;
        if starts_css_at_rule(&source[index..])
            && (context.in_style_body() || context.in_script_body())
        {
            continue;
        }
        if directive_with_tag(source, index, context) {
            return true;
        }
    }
    false
}

pub(crate) fn mask_blade(source: &str) -> Option<std::borrow::Cow<'_, str>> {
    let (_, fragments) = markup_chunks(source)?;
    if fragments.is_empty() {
        return Some(std::borrow::Cow::Borrowed(source));
    }
    let mut masked = source.as_bytes().to_vec();
    for fragment in fragments {
        let text = fragment.source();
        let start = (text.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
        masked.get_mut(start..start + text.len())?.fill(b'_');
    }
    String::from_utf8(masked).ok().map(std::borrow::Cow::Owned)
}

pub(crate) fn markup_chunks(source: &str) -> Option<(Vec<InlineChunk<'_>>, Vec<Fragment<'_>>)> {
    use inline::InlinePart;
    let mut chunks = Vec::new();
    let mut parser = InlineParser::default();
    let mut rest = source;
    let mut tag = OpenTag::default();
    while !rest.is_empty() {
        let (line, next) = split_line(rest);
        if has_blade_syntax_in_tag(line, tag.inside) {
            let (chunk, remaining) = parser.parse_line(rest, &mut tag)?;
            chunks.push(chunk);
            rest = remaining;
        } else {
            tag.consume(line);
            chunks.push(InlineChunk {
                parts: vec![InlinePart::Text(line)],
            });
            rest = next;
        }
    }
    Some((chunks, parser.fragments))
}

#[cfg(test)]
mod tests;
