//! Infer the boundaries of locally registered Blade directives.

use std::collections::HashMap;

use super::{
    Echo,
    comments::standalone_comment,
    grammar::{directive_head, is_custom_name},
    inline::{blade_php_end, raw_php_end},
    template::{OpenTag, is_statement_start, markup_end, split_line, verbatim_end},
};

// Infer a block from a matching closer in template source. Each closer consumes
// one candidate, so a standalone use after a block stays a leaf. Closure
// ownership and host-language boundaries are checked independently afterwards.
pub(super) struct CustomEnds<'a> {
    source: &'a str,
    closers: HashMap<usize, String>,
}

impl<'a> CustomEnds<'a> {
    pub(super) fn from_source(source: &'a str) -> Self {
        let mut cursor = 0;
        let mut tag = OpenTag::default();
        let mut candidates: HashMap<String, Vec<usize>> = HashMap::new();
        let mut closers = HashMap::new();
        while let Some(next) = source[cursor..].find(['@', '{', '<']) {
            let offset = cursor + next;
            tag.consume(&source[cursor..offset]);
            let tail = &source[offset..];
            cursor = offset + 1;
            if let Some((_, rest)) = standalone_comment(tail)
                && source[..offset]
                    .rsplit(['\r', '\n'])
                    .next()
                    .is_some_and(|line| line.trim().is_empty())
            {
                cursor = source.len() - rest.len();
            } else if let Some(comment) = tail.strip_prefix("{{--") {
                cursor = comment
                    .find("--}}")
                    .map_or(source.len(), |end| offset + end + 8);
            } else if let Some(comment) = tail.strip_prefix("<!--") {
                cursor = comment
                    .find("-->")
                    .map_or(source.len(), |end| offset + end + 7);
            } else if let Some((_, width)) = Echo::parse(tail) {
                cursor = offset + width;
            } else if let Some(width) = raw_php_end(tail).or_else(|| blade_php_end(tail)) {
                cursor = offset + width;
            } else if tail.starts_with("@@") {
                cursor =
                    offset + directive_head(&tail[1..]).map_or(2, |head| head.source.len() + 1);
            } else if tail.starts_with('@')
                && is_statement_start(source, offset)
                && let Some(directive) = directive_head(tail)
            {
                cursor = offset + directive.source.len();
                let name = directive.keyword;
                let arguments = directive.arguments;
                if name == "verbatim"
                    && let Some((_, width)) = verbatim_end(tail)
                {
                    cursor = offset + width;
                } else if !tag.inside {
                    if let Some(family) = name.strip_prefix("end")
                        && arguments.is_empty()
                        && is_custom_name(family)
                    {
                        let inverse = format!("unless{family}");
                        let candidate = |name: &str| {
                            candidates.get(name).and_then(|stack| stack.last()).copied()
                        };
                        let key = if candidate(&inverse) > candidate(family) {
                            &inverse
                        } else {
                            family
                        };
                        if let Some(opener) = candidates.get_mut(key).and_then(Vec::pop) {
                            closers.insert(opener, name);
                        }
                    } else if is_custom_name(&name) {
                        candidates.entry(name).or_default().push(offset);
                    }
                }
            } else if let Some(name) = tail.strip_prefix('<') {
                // Keep the tag cursor on the complete start/end tag. Tokens
                // nested in attribute values are local to their own attribute.
                let (line, _) = split_line(tail);
                if !tag.inside
                    && tag.raw_text.is_none()
                    && let Some(width) = markup_end(line)
                    && line[..width].ends_with('>')
                {
                    tag.consume(&line[..width]);
                    cursor = offset + width;
                } else if !tag.inside && tag.raw_text.is_some() && tail.starts_with("</") {
                    let len = line.find('>').map_or(line.len(), |end| end + 1);
                    tag.consume(&line[..len]);
                    cursor = offset + len;
                } else if !tag.inside
                    && tag.raw_text.is_none()
                    && name.starts_with(|c: char| c.is_ascii_alphabetic())
                {
                    let name_len = name
                        .bytes()
                        .take_while(|c| !c.is_ascii_whitespace() && !matches!(c, b'>' | b'/'))
                        .count();
                    tag.consume(&tail[..1 + name_len]);
                    cursor = offset + 1 + name_len;
                } else {
                    tag.consume("<");
                }
            }
        }
        Self { source, closers }
    }

    pub(super) fn closing(&self, opener: &str) -> Option<&str> {
        let offset = (opener.as_ptr() as usize).checked_sub(self.source.as_ptr() as usize)?;
        self.closers.get(&offset).map(String::as_str)
    }
}
