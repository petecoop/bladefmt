//! Parse Blade boundaries and mixed chunks before assigning formatter layout.

use super::{
    DirectiveBlock, DirectiveHeader, DirectiveTransition, Directives, Echo, RelatedDirective,
    comments::{is_trimmed_html_ignored_directive, mentions_ignore_marker, standalone_comment},
    custom::CustomEnds,
    grammar::{
        ArgumentPolicy, Directive, block_opener, directive_head, is_alternate,
        is_attribute_directive, is_branch_or_closer, is_condition, is_custom_leaf, is_custom_name,
        is_leaf, split_directive, starts_inline_directive,
    },
    inline::{self, Fragment, InlineChunk, InlineParser},
};
use crate::php::{block_end, condition_end, has_multiple_arguments};
use crate::source::{SourceLines, span_in};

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

#[derive(PartialEq, Eq)]
enum SectionPolicy {
    Nested,
    Declarations,
}

impl<'a> ParsedTemplate<'a> {
    pub(crate) fn parse(source: &'a str) -> Result<Self, ParseError> {
        let mut parser = TemplateParser::new(source, SectionPolicy::Nested);
        if let Err(error) = parser.parse() {
            if !parser.saw_adjacent_sections {
                return Err(error);
            }
            parser = TemplateParser::new(source, SectionPolicy::Declarations);
            parser.parse()?;
        }
        Ok(Self {
            source,
            tree: parser.tree,
            boundaries: parser.boundaries,
            fragments: parser.inline.fragments,
        })
    }
}

struct TemplateParser<'a> {
    source: &'a str,
    tree: Directives<'a, BodyPart<'a>>,
    boundaries: Vec<SyntaxBoundary<'a>>,
    inline: InlineParser<'a>,
    custom_ends: CustomEnds<'a>,
    policy: SectionPolicy,
    saw_adjacent_sections: bool,
}

impl<'a> TemplateParser<'a> {
    fn new(source: &'a str, policy: SectionPolicy) -> Self {
        Self {
            source,
            tree: Directives::default(),
            boundaries: Vec::new(),
            inline: InlineParser::default(),
            custom_ends: CustomEnds::from_source(source),
            policy,
            saw_adjacent_sections: false,
        }
    }

    fn parse(&mut self) -> Result<(), ParseError> {
        let mut pending = vec![(self.source, 1usize)];
        let mut tag = OpenTag::default();
        while let Some((mut unprocessed, mut line_number)) = pending.pop() {
            while !unprocessed.is_empty() {
                let (line, next_line) = split_line(unprocessed);
                let location = Some(line_number);
                let content = trim_fast(line);
                let has_at = memchr::memchr(b'@', line.as_bytes()).is_some();
                let issue = |message: String| ParseError {
                    message,
                    line: location,
                };
                if self
                    .tree
                    .current()
                    .is_some_and(|chain| chain.name == "case")
                    && has_at
                    && starts_case_boundary(content)
                {
                    let related = self
                        .tree
                        .close(DirectiveHeader {
                            source: &content[..0],
                            boundary: self.boundaries.len(),
                        })
                        .ok_or_else(|| issue("unexpected case boundary".into()))?;
                    self.boundaries.push(SyntaxBoundary {
                        line: None,
                        kind: BoundaryKind::Close(related),
                        text: BoundaryText::Omitted,
                        followed_by_case: false,
                    });
                }
                if tag.inside
                    && has_at
                    && let Some((prefix, after)) = split_closed_tag_shorthand(
                        line,
                        tag,
                        self.tree.current(),
                        &self.custom_ends,
                    )
                {
                    pending.push((next_line, line_number + 1));
                    pending.push((after, line_number));
                    pending.push((prefix, line_number));
                    break;
                }
                if !tag.inside
                    && has_at
                    && let Some(parts) =
                        shorthand_parts(content, self.tree.current(), &self.custom_ends)
                {
                    pending.push((next_line, line_number + 1));
                    pending.extend(parts.into_iter().rev().map(|part| (part, line_number)));
                    break;
                }
                let html_ignore = is_trimmed_html_ignored_directive(content);
                let has_custom_block =
                    !tag.inside && has_at && self.custom_ends.closing(content).is_some();
                let has_blade = has_echo_or_php_opener(line.as_bytes())
                    || (has_at && has_at_directive_with_tag(line, tag));
                if !has_blade && !html_ignore && !has_custom_block {
                    tag.consume(line);
                    self.tree.content(BodyPart::Chunk {
                        source: &unprocessed[..unprocessed.len() - next_line.len()],
                        line: location,
                        kind: ChunkKind::Opaque,
                    });
                    unprocessed = next_line;
                    line_number += 1;
                    continue;
                }

                if has_at
                    && (tag.raw_text == Some("style") || self.custom_ends.closing(content).is_none())
                    && let Some(rules) = style_rules(line)
                {
                    tag.consume(line);
                    self.tree.content(BodyPart::Chunk {
                        source: &unprocessed[..unprocessed.len() - next_line.len()],
                        line: location,
                        kind: ChunkKind::Style(rules),
                    });
                    unprocessed = next_line;
                    line_number += 1;
                    continue;
                }

                if !tag.inside
                    && let Some(block) = standalone_verbatim(unprocessed)
                {
                    let consumed = &unprocessed[..unprocessed.len() - block.remaining.len()];
                    self.verbatim(&block, &mut tag, line_number)?;
                    unprocessed = block.remaining;
                    line_number += count_line_breaks(consumed);
                    continue;
                }
                let text = if !tag.inside
                    && let Some((tags, remainder)) = adjacent_php(unprocessed)
                {
                    line_number +=
                        count_line_breaks(&unprocessed[..unprocessed.len() - remainder.len()]);
                    unprocessed = remainder;
                    BoundaryText::AdjacentPhp(tags)
                } else if !tag.inside
                    && let Some((text, remainder)) = standalone_php(unprocessed)
                {
                    line_number +=
                        count_line_breaks(&unprocessed[..unprocessed.len() - remainder.len()]);
                    unprocessed = remainder;
                    text
                } else if !tag.inside
                    && tag.raw_text != Some("title")
                    && let Some((echo, remainder)) = standalone_echo(unprocessed)
                {
                    line_number +=
                        count_line_breaks(&unprocessed[..unprocessed.len() - remainder.len()]);
                    unprocessed = remainder;
                    BoundaryText::Echo(echo)
                } else if !tag.inside
                    && ((tag.raw_text != Some("script")
                        && content.starts_with("@@")
                        && escaped_directive(content))
                        || opaque_inline_directive(content))
                {
                    unprocessed = next_line;
                    line_number += 1;
                    BoundaryText::Line(content)
                } else if !tag.inside
                    && (content.starts_with("{{--") || html_ignore)
                    && let Some((text, remaining)) = standalone_comment(unprocessed)
                {
                    line_number +=
                        count_line_breaks(&unprocessed[..unprocessed.len() - remaining.len()]);
                    unprocessed = remaining;
                    text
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
                    line_number +=
                        count_line_breaks(&unprocessed[..unprocessed.len() - remainder.len()]);
                    unprocessed = remainder;

                    self.directive(content, unprocessed, &pending, location)?;
                    continue;
                } else {
                    let (chunk, remaining) = self
                        .inline
                        .parse_line(unprocessed, &mut tag)
                        .ok_or_else(|| {
                            let (fragment, message) = self.inline.failure.unwrap_or((
                                unprocessed,
                                "unterminated or unsupported inline Blade syntax",
                            ));
                            ParseError {
                                message: message.into(),
                                line: SourceLines::new(self.source).line(fragment),
                            }
                        })?;
                    let consumed = &unprocessed[..unprocessed.len() - remaining.len()];
                    self.tree.content(BodyPart::Chunk {
                        source: consumed,
                        line: location,
                        kind: ChunkKind::Inline(chunk),
                    });
                    line_number += count_line_breaks(consumed);
                    unprocessed = remaining;
                    continue;
                };

                self.push_boundary(SyntaxBoundary {
                    line: location,
                    kind: BoundaryKind::Literal,
                    text,
                    followed_by_case: false,
                });
            }
        }
        self.check_closed()
    }

    fn push_boundary(&mut self, boundary: SyntaxBoundary<'a>) {
        if matches!(boundary.kind, BoundaryKind::Literal) {
            self.tree.content(BodyPart::Literal(self.boundaries.len()));
        }
        self.boundaries.push(boundary);
    }

    fn verbatim(
        &mut self,
        block: &VerbatimBlock<'a>,
        tag: &mut OpenTag,
        opening_line: usize,
    ) -> Result<(), ParseError> {
        let location = Some(opening_line);
        let issue = |message| ParseError {
            message,
            line: location,
        };
        let opening = self.boundaries.len();
        self.tree.open(
            "verbatim".into(),
            vec!["endverbatim".into()],
            DirectiveHeader {
                source: block.opening,
                boundary: opening,
            },
        );
        self.boundaries.push(SyntaxBoundary {
            line: location,
            kind: BoundaryKind::Open,
            text: BoundaryText::Line(block.opening),
            followed_by_case: false,
        });
        let mut body = block.body;
        let mut body_line = opening_line + 1;
        while !body.is_empty() {
            let (line, rest) = split_line(body);
            tag.consume(line);
            self.tree.content(BodyPart::Chunk {
                source: &body[..body.len() - rest.len()],
                line: Some(body_line),
                kind: ChunkKind::Opaque,
            });
            body = rest;
            body_line += 1;
        }
        let related = self
            .tree
            .close(DirectiveHeader {
                source: block.closing,
                boundary: self.boundaries.len(),
            })
            .ok_or_else(|| issue("unmatched @endverbatim".into()))?;
        self.boundaries.push(SyntaxBoundary {
            line: Some(body_line),
            kind: BoundaryKind::Close(related),
            text: BoundaryText::Line(block.closing),
            followed_by_case: false,
        });

        Ok(())
    }

    fn directive(
        &mut self,
        content: &'a str,
        unprocessed: &'a str,
        pending: &[(&'a str, usize)],
        location: Option<usize>,
    ) -> Result<(), ParseError> {
        let issue = |message| ParseError {
            message,
            line: location,
        };
        let index = self.boundaries.len();
        let mut followed_by_case = false;
        let (leading, content) = leading_directive(content)
            .map_or((None, content), |(leading, rest)| (Some(leading), rest));
        let (head, suffix) = inline_section_text(content).unwrap_or((
            closing_directive_with_text(content, self.tree.current()).unwrap_or(content),
            "",
        ));
        let directive = Directive::parse(head)
            .ok_or_else(|| issue("malformed Blade directive or unterminated arguments".into()))?;
        let name = directive.name;
        let keyword = &directive.keyword;
        let arguments = directive.arguments;
        let consecutive = keyword == "section"
            && is_condition(arguments)
            && !has_multiple_arguments(arguments)
            && starts_section(unprocessed);
        self.saw_adjacent_sections |= consecutive;
        let section_declaration = consecutive && self.policy == SectionPolicy::Declarations;
        let mut bare_custom = false;
        let kind = if keyword == "case" || keyword == "default" {
            let chain = self
                .tree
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
            self.tree.open(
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
            && self
                .tree
                .current()
                .is_some_and(|chain| chain.name == "case")
        {
            let related = self
                .tree
                .close(DirectiveHeader {
                    source: head,
                    boundary: index,
                })
                .ok_or_else(|| issue("unexpected case boundary".into()))?;
            let after = following(unprocessed, pending);
            followed_by_case =
                starts_case_label(after.trim_start()) && !split_line(after).0.trim().is_empty();
            BoundaryKind::Close(related)
        } else if is_leaf(keyword, arguments) || section_declaration {
            BoundaryKind::Literal
        } else if let Some((ends, accepts_arguments)) = block_opener(keyword, arguments)
            .map(|spec| (spec.closers(), spec.accepts(arguments)))
            .or_else(|| {
                self.custom_ends
                    .closing(head)
                    .map(|end| (vec![end.to_owned()], true))
            })
        {
            if !accepts_arguments || !(arguments.is_empty() || is_condition(arguments)) {
                return Err(issue(format!("invalid or missing arguments for @{name}")));
            }
            self.tree.open(
                keyword.clone(),
                ends,
                DirectiveHeader {
                    source: head,
                    boundary: index,
                },
            );
            BoundaryKind::Open
        } else if let Some(transition) = self.tree.transition(&directive, index) {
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
            return Err(issue(unmatched_directive_message(
                name,
                keyword,
                self.tree.current(),
                &self.boundaries,
            )));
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

        self.push_boundary(SyntaxBoundary {
            line: location,
            kind,
            text,
            followed_by_case,
        });
        Ok(())
    }

    fn check_closed(&self) -> Result<(), ParseError> {
        if let Some(chain) = self.tree.first_unclosed() {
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
            let lines = SourceLines::new(self.source);
            if let Some(after) = lines.offset(opening).map(|start| start + opening.len())
                && let Some(hidden) = hidden_closer(self.source, after, &chain.ends)
            {
                message.push_str(&format!(
                    "; @{} on line {} is inside a tag or quoted value that starts on line {}",
                    hidden.name,
                    lines.line_at(hidden.offset),
                    hidden.since
                ));
            }
            return Err(ParseError {
                message,
                line: lines.line(opening),
            });
        }

        Ok(())
    }
}

fn unmatched_directive_message(
    name: &str,
    keyword: &str,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
    boundaries: &[SyntaxBoundary<'_>],
) -> String {
    let Some(chain) = active else {
        return format!("unmatched or unsupported directive @{name}");
    };
    if !is_branch_or_closer(keyword) {
        return format!("unmatched or unsupported directive @{name}");
    }
    let open_line = boundaries
        .get(chain.opening().boundary)
        .and_then(|boundary| boundary.line);
    if chain.saw_else && keyword.starts_with("else") {
        return match open_line {
            Some(line) => format!(
                "unexpected @{name} after @else in @{} block (opened on line {line})",
                chain.name
            ),
            None => format!("unexpected @{name} after @else in @{} block", chain.name),
        };
    }
    let expected = chain
        .ends
        .iter()
        .map(|end| format!("@{end}"))
        .collect::<Vec<_>>()
        .join(" or ");
    match open_line {
        Some(line) => format!(
            "unexpected @{name} inside @{} block (opened on line {line}; expected {expected} first)",
            chain.name
        ),
        None => format!(
            "unexpected @{name} inside @{} block (expected {expected} first)",
            chain.name
        ),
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
    has_blade_syntax_with_tag(source, OpenTag::default())
}

pub(crate) fn has_blade_syntax_in_code(source: &str) -> bool {
    has_blade_syntax_with_tag(
        source,
        OpenTag {
            raw_text: Some("script"),
            ..OpenTag::default()
        },
    )
}

pub(super) fn has_blade_syntax_with_tag(source: &str, tag: OpenTag) -> bool {
    has_echo_or_php_opener(source.as_bytes()) || has_at_directive_with_tag(source, tag)
}

fn has_at_directive_with_tag(source: &str, mut tag: OpenTag) -> bool {
    let bytes = source.as_bytes();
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

fn trim_fast(s: &str) -> &str {
    let trimmed = s.trim_ascii();
    if trimmed.as_bytes().first().is_some_and(|b| !b.is_ascii())
        || trimmed.as_bytes().last().is_some_and(|b| !b.is_ascii())
    {
        trimmed.trim()
    } else {
        trimmed
    }
}

fn has_echo_or_php_opener(bytes: &[u8]) -> bool {
    memchr::memchr2_iter(b'{', b'?', bytes).any(|index| match bytes[index] {
        b'{' => {
            let next = &bytes[index + 1..];
            next.starts_with(b"{") || next.starts_with(b"!!")
        }
        _ => index > 0 && bytes[index - 1] == b'<',
    })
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

pub(super) fn directive_with_tag(source: &str, index: usize, tag: OpenTag) -> bool {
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
            || directive_head(directive).is_some_and(|head| head.is_unknown_bare())
        {
            return false;
        }
    } else if tag.in_script_body() {
        let directive = &source[index..];
        let line = split_line(directive).0;
        // Bare custom directives can stand alone in scripts. Leave scoped
        // imports and documentation tags to the JavaScript parser.
        if directive_head(directive).is_some_and(|head| head.is_unknown_bare()) {
            let prefix = source[..index]
                .rsplit(['\r', '\n'])
                .next()
                .unwrap_or_default();
            return prefix.trim().is_empty()
                && directive_head(line).is_some_and(|head| head.source == line.trim_end());
        }
        if split_directive(directive)
            .is_some_and(|(name, _)| tail[name.len()..].starts_with(['-', '/']))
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

fn count_line_breaks(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0;
    for index in memchr::memchr2_iter(b'\n', b'\r', bytes) {
        let ends_crlf = bytes[index] == b'\n' && index > 0 && bytes[index - 1] == b'\r';
        if !ends_crlf {
            count += 1;
        }
    }
    count
}

fn following<'a>(remainder: &'a str, pending: &[(&'a str, usize)]) -> &'a str {
    if remainder.is_empty() {
        pending
            .iter()
            .rev()
            .map(|&(part, _)| part)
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
    let (first_line, rest_after_first) = split_line(source);
    if let Some(open) = memchr::memchr(b'(', first_line.as_bytes()) {
        if !line_has_unclosed_paren(&first_line[open..]) {
            return None;
        }
    } else if !rest_after_first.trim_start().starts_with('(') {
        return None;
    }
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

fn line_has_unclosed_paren(line: &str) -> bool {
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for &byte in line.as_bytes() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == q {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'/' | b'#' => return true,
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth > 0 || quote.is_some()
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

pub(crate) fn verbatim_end(source: &str) -> Option<(usize, usize)> {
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

fn split_closed_tag_shorthand<'a>(
    line: &'a str,
    tag: OpenTag,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
    custom_ends: &CustomEnds,
) -> Option<(&'a str, &'a str)> {
    let bytes = line.as_bytes();
    if memchr::memchr(b'>', bytes).is_none() || memchr::memchr(b'@', bytes).is_none() {
        return None;
    }
    let close_end = tag_close_end(line, tag)?;
    let (prefix, after) = line.split_at(close_end);
    let after_trimmed = after.trim();
    if after_trimmed.is_empty() {
        return None;
    }
    let has_boundary = shorthand_parts(after_trimmed, active, custom_ends).is_some()
        || starts_standalone_block_boundary(after_trimmed, active, custom_ends);
    has_boundary.then_some((prefix, after))
}

fn tag_close_end(line: &str, tag: OpenTag) -> Option<usize> {
    if !tag.inside || tag.raw_text.is_some() {
        return None;
    }
    let bytes = line.as_bytes();
    let mut pos = 0;
    let mut quote = tag.quote.map(|ch| ch as u8);
    while pos < bytes.len() {
        let byte = bytes[pos];
        if !byte.is_ascii() {
            pos += 1;
            continue;
        }
        let rest = &line[pos..];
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
            b'>' => return Some(pos + 1),
            _ => pos += 1,
        }
    }
    None
}

fn starts_standalone_block_boundary(
    text: &str,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
    custom_ends: &CustomEnds,
) -> bool {
    if !text.starts_with('@') || text.starts_with("@@") {
        return false;
    }
    let Some(directive) = directive_head(text) else {
        return false;
    };
    directive.source.len() == text.len() && is_block_boundary(&directive, active, custom_ends)
}

fn is_block_boundary(
    directive: &Directive<'_>,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
    custom_ends: &CustomEnds,
) -> bool {
    let name = &directive.keyword;
    let arguments = directive.arguments;
    let active_boundary = active.is_some_and(|chain| {
        (arguments.is_empty() && chain.ends.contains(name))
            || is_alternate(&chain.name, name, arguments)
            || is_switch_shorthand(&chain.name, name, arguments)
    });
    let opens = !is_leaf(name, arguments)
        && (block_opener(name, arguments).is_some_and(|spec| spec.accepts(arguments))
            || custom_ends.closing(directive.source).is_some());
    opens || active_boundary
}

// Split one recognized boundary at a time so nested shorthand is handled by
// the same stack as standalone directives. HTML parsing still checks that the
// resulting boundaries occupy complete nodes with the same parent.
fn shorthand_parts<'a>(
    line: &'a str,
    active: Option<&DirectiveBlock<'_, BodyPart<'_>>>,
    custom_ends: &CustomEnds,
) -> Option<Vec<&'a str>> {
    memchr::memchr(b'@', line.as_bytes())?;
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
    while let Some(offset) = memchr::memchr3(b'@', b'{', b'<', &line.as_bytes()[cursor..]) {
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
        let end = directive.source.len();
        cursor = offset + end;
        if is_block_boundary(&directive, active, custom_ends) {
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
    pub(super) quote: Option<char>,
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
                let Some(end) = super::markup::after_close_name(text, raw) else {
                    return;
                };
                self.raw_text = None;
                self.inside = true;
                text = end;
                continue;
            }
            if !self.inside {
                let Some(offset) = memchr::memchr(b'<', text.as_bytes()) else {
                    return;
                };
                let after_lt = &text[offset + 1..];
                let bytes = after_lt.as_bytes();
                if bytes.starts_with(b"!--") {
                    self.comment = true;
                    text = &after_lt[3..];
                    continue;
                }
                if let Some(&first) = bytes.first()
                    && first.is_ascii_alphabetic()
                {
                    self.inside = true;
                    let name = super::markup::tag_name(after_lt);
                    self.raw_text = ["style", "title", "script", "textarea"]
                        .into_iter()
                        .find(|tag| tag.eq_ignore_ascii_case(name));
                }
                text = after_lt;
                continue;
            }
            if let Some(delimiter) = self.quote {
                let Some(offset) = memchr::memchr(delimiter as u8, text.as_bytes()) else {
                    return;
                };
                self.quote = None;
                text = &text[offset + 1..];
                continue;
            }
            let Some(index) = memchr::memchr3(b'\'', b'"', b'>', text.as_bytes()) else {
                return;
            };
            match text.as_bytes()[index] {
                b'>' => {
                    self.inside = false;
                    if text[..index].ends_with('/') {
                        self.raw_text = None;
                    }
                }
                quote => self.quote = Some(quote as char),
            }
            let i = index + 1;
            text = &text[i..];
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
    let (name, _) = split_directive(line)?;
    if !is_attribute_directive(&name.to_ascii_lowercase()) {
        return None;
    }
    let leading = directive_head(line)?;
    if leading.arguments.is_empty() {
        return None;
    }
    let rest = line[leading.source.len()..].trim_start();
    let opener = directive_head(rest)?;
    if !is_leaf(&opener.keyword, opener.arguments)
        && block_opener(&opener.keyword, opener.arguments)
            .is_some_and(|spec| spec.accepts(opener.arguments))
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
    let Some(spec) =
        block_opener(&name, body).filter(|spec| spec.arguments == ArgumentPolicy::Required)
    else {
        return false;
    };
    let Some((text, close)) = body.rsplit_once('@') else {
        return false;
    };
    !text.trim().is_empty()
        && !has_blade_syntax(text)
        && spec.ends.iter().any(|end| close.eq_ignore_ascii_case(end))
}

fn style_rules(line: &str) -> Option<Vec<(usize, &str)>> {
    let mut rules = Vec::new();
    let mut copied = 0;
    for offset in memchr::memchr_iter(b'@', line.as_bytes()) {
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
    let name = rule.get(..name_len)?;
    let tail = &rule[name_len..];
    if name.is_empty() || tail.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    // Bare rules and interpolated or multiline preludes can lack a parseable
    // header until their Blade fragments have been projected.
    const KNOWN_AT_RULES: [&str; 11] = [
        "font-face",
        "page",
        "starting-style",
        "view-transition",
        "layer",
        "media",
        "supports",
        "container",
        "scope",
        "keyframes",
        "-webkit-keyframes",
    ];
    let known = KNOWN_AT_RULES
        .iter()
        .any(|rule| name.eq_ignore_ascii_case(rule));
    (known || has_css_prelude(rule)).then_some(name_len)
}

fn has_css_prelude(rule: &str) -> bool {
    use oxc_css_parser::{
        Parser, Syntax,
        ast::{AtRule, AtRulePrelude},
    };

    let Some(end) = rule.find(['{', ';']) else {
        return false;
    };
    let terminator = if rule.as_bytes()[end] == b';' {
        ";"
    } else {
        "{}"
    };
    let header = format!("@{}{terminator}", &rule[..end]);
    crate::engine::with_allocator(|allocator| {
        let mut parser = Parser::new(allocator, &header, Syntax::Css);
        parser
            .parse::<AtRule>()
            .is_ok_and(|rule| !matches!(rule.prelude, None | Some(AtRulePrelude::Unknown(_))))
    })
}

pub(super) fn starts_css_at_rule(source: &str) -> bool {
    source
        .strip_prefix('@')
        .is_some_and(|rule| css_at_rule_name_len(rule).is_some())
}

pub(crate) fn mask_blade(source: &str) -> Option<std::borrow::Cow<'_, str>> {
    let (_, fragments) = markup_chunks(source)?;
    mask_fragments(source, &fragments)
}

pub(crate) fn mask_fragments<'a>(
    source: &'a str,
    fragments: &[Fragment<'a>],
) -> Option<std::borrow::Cow<'a, str>> {
    if fragments.is_empty() {
        return Some(std::borrow::Cow::Borrowed(source));
    }
    let mut masked = source.as_bytes().to_vec();
    for fragment in fragments {
        let text = fragment.source();
        masked[span_in(source, text)?].fill(b'_');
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
        if has_blade_syntax_with_tag(line, tag) {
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
