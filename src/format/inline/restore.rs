use super::{
    ATTRIBUTE_PREFIX, InlineProjection, JSON_PREFIX, MARKER, STRING_PREFIX, comment_fragment,
    contains_marker, fragment_index, split_once_marker,
};
use crate::ast::grammar::space_before_arguments;
use crate::ast::inline::Fragment;
use crate::engine::{Engine, with_allocator};
use oxc_htmlish_parser::ast::{NodeKind, Quote};
use oxc_htmlish_parser::{Dialect, Parser as HtmlParser};
use std::borrow::Cow;

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    pub fn restore_raw(&self, mut text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        while let Some((before, marker)) = split_once_marker(text) {
            let Some((index, rest)) = fragment_index(marker) else {
                out.push_str(before);
                out.push_str(MARKER);
                text = marker;
                continue;
            };
            let Some(fragment) = self.fragments.get(index) else {
                out.push_str(before);
                out.push_str(MARKER);
                text = marker;
                continue;
            };
            let (before, rest) = if comment_fragment(fragment) {
                match (before.strip_suffix("/*"), rest.strip_prefix("*/")) {
                    (Some(b), Some(r)) => (b, r),
                    _ => (before, rest),
                }
            } else {
                (before, rest)
            };
            out.push_str(before);
            out.push_str(fragment.source());
            let pad = self.padding.get(index).copied().unwrap_or(0);
            text = rest
                .get(..pad)
                .filter(|filler| filler.bytes().all(|byte| byte == b'_'))
                .map_or(rest, |_| &rest[pad..]);
        }
        out.push_str(text);
        out
    }

    pub fn restore(
        &self,
        html: &str,
        engine: &Engine,
        newline: &str,
        rendered: &[usize],
    ) -> Option<String> {
        let mut consumed = rendered.to_vec();
        if let Some(escapes) = &self.script_escapes {
            consumed.extend_from_slice(&escapes.fragments);
        }
        for item in &self.strings {
            consumed.extend_from_slice(&item.fragments);
        }
        let mut preserved = Vec::new();
        if !self.attributes.is_empty() && html.contains(ATTRIBUTE_PREFIX) {
            preserved.resize(self.attributes.len(), false);
            for tail in html.split(ATTRIBUTE_PREFIX).skip(1) {
                let index = tail.split_once('_')?.0.parse::<usize>().ok()?;
                if std::mem::replace(preserved.get_mut(index)?, true) {
                    return None;
                }
                consumed.extend_from_slice(&self.attributes[index].fragments);
            }
        }
        let html = if !self.json_directives.is_empty() {
            Cow::Owned(Self::restore_tokens(
                html,
                JSON_PREFIX,
                vec![true; self.json_directives.len()],
                |index| {
                    let (marker, source) = &self.json_directives[index];
                    (marker, source)
                },
            )?)
        } else {
            Cow::Borrowed(html)
        };
        let mut restored = self.restore_fragments(&html, engine, newline, true, &consumed)?;
        if !self.strings.is_empty() {
            restored = Self::restore_tokens(
                &restored,
                STRING_PREFIX,
                vec![true; self.strings.len()],
                |index| {
                    let item = &self.strings[index];
                    (&item.marker, &item.source)
                },
            )?;
        }
        if !preserved.is_empty() {
            restored = Self::restore_tokens(&restored, ATTRIBUTE_PREFIX, preserved, |index| {
                let item = &self.attributes[index];
                (&item.marker, &item.source)
            })?;
        }
        Some(restored)
    }

    fn restore_tokens<'source>(
        mut remaining: &str,
        prefix: &str,
        mut pending: Vec<bool>,
        token: impl Fn(usize) -> (&'source str, &'source str),
    ) -> Option<String> {
        let mut restored = String::with_capacity(remaining.len());
        while let Some(offset) = remaining.find(prefix) {
            let (before, marker) = remaining.split_at(offset);
            let (digits, _) = marker[prefix.len()..].split_once('_')?;
            let index = digits.parse::<usize>().ok()?;
            if !std::mem::take(pending.get_mut(index)?) {
                return None;
            }
            let (placeholder, source) = token(index);
            let after = marker.strip_prefix(placeholder)?;
            let (before, after) = match before.as_bytes().last() {
                Some(&quote @ (b'\'' | b'"')) if after.as_bytes().first() == Some(&quote) => {
                    (&before[..before.len() - 1], &after[1..])
                }
                _ if prefix == JSON_PREFIX => return None,
                _ => (before, after),
            };
            restored.push_str(before);
            restored.push_str(source);
            remaining = after;
        }
        restored.push_str(remaining);
        (!pending.contains(&true)).then_some(restored)
    }

    pub fn restore_quotes<'h>(
        &self,
        html: &'h str,
        engine: &Engine,
        newline: &str,
        rendered: &[usize],
    ) -> Option<Cow<'h, str>> {
        if self.attributes.iter().all(|attribute| {
            !attribute.unquoted
                && attribute.fragments.iter().all(|&fragment| {
                    rendered.contains(&fragment)
                        || (memchr::memchr2(
                            b'"',
                            b'\'',
                            self.fragments[fragment].source().as_bytes(),
                        )
                        .is_none()
                            && !(attribute.single_quoted
                                && matches!(
                                    &self.fragments[fragment],
                                    Fragment::Directive(directive) if directive.keyword == "json"
                                )))
                })
        }) {
            return Some(Cow::Borrowed(html));
        }
        // Inspect values after restoring PHP, before committing to the HTML
        // printer's delimiter. A placeholder alone cannot inform this choice.
        let quotes = with_allocator(|allocator| {
            let parsed = HtmlParser::new(allocator, html, Dialect::Xhtml)
                .parse()
                .ok()?;
            let mut by_fragment = vec![None; self.fragments.len()];
            for item in &self.attributes {
                by_fragment[*item.fragments.first()?] = Some(item);
            }
            let mut quotes = Vec::new();
            for node in &parsed.nodes {
                let NodeKind::Element(element) = &node.kind else {
                    continue;
                };
                if !contains_marker(element.start_tag.slice(html)) {
                    continue;
                }
                for attribute in &element.attributes {
                    let Some(value) = attribute.value else {
                        continue;
                    };
                    let text = value.span.slice(html);
                    if value.quote == Quote::None || !contains_marker(text) {
                        continue;
                    }
                    let preserved_attr = self
                        .preserve(attribute.span().slice(html), String::new())
                        .and_then(|value| {
                            by_fragment[*value.fragments.first()?]
                                .filter(|item| item.fragments == value.fragments)
                        });
                    // Quoting an unquoted echo can change how its output splits into attributes.
                    if let Some(original) = preserved_attr
                        && original.unquoted
                    {
                        quotes.push((
                            attribute.span().start as usize,
                            attribute.span().end as usize,
                            Cow::Borrowed(original.marker.as_str()),
                        ));
                        continue;
                    }
                    let restored = self.restore_fragments(text, engine, newline, false, &[])?;
                    let preferred = if value.quote == Quote::Single {
                        '\''
                    } else {
                        '"'
                    };
                    let alternate = if preferred == '"' { '\'' } else { '"' };
                    let keep_single_for_json = preferred == '"'
                        && !restored.contains('\'')
                        && preserved_attr.is_some_and(|original| {
                            original.single_quoted
                                && original.fragments.iter().any(|&fragment| {
                                    matches!(
                                        &self.fragments[fragment],
                                        Fragment::Directive(directive) if directive.keyword == "json"
                                    )
                                })
                        });
                    let quote = if keep_single_for_json {
                        alternate
                    } else if !restored.contains(preferred) {
                        continue;
                    } else if !restored.contains(alternate) {
                        alternate
                    } else {
                        let item = preserved_attr?;
                        quotes.push((
                            attribute.span().start as usize,
                            attribute.span().end as usize,
                            Cow::Borrowed(item.marker.as_str()),
                        ));
                        continue;
                    };
                    let quote_str = if quote == '"' { "\"" } else { "'" };
                    quotes.push((
                        value.span.start as usize - 1,
                        value.span.start as usize,
                        Cow::Borrowed(quote_str),
                    ));
                    quotes.push((
                        value.span.end as usize,
                        value.span.end as usize + 1,
                        Cow::Borrowed(quote_str),
                    ));
                }
            }
            Some(quotes)
        })?;
        if quotes.is_empty() {
            return Some(Cow::Borrowed(html));
        }
        let mut out = String::with_capacity(html.len());
        let mut copied = 0;
        for (start, end, replacement) in quotes {
            out.push_str(&html[copied..start]);
            out.push_str(&replacement);
            copied = end;
        }
        out.push_str(&html[copied..]);
        Some(Cow::Owned(out))
    }

    fn restore_fragments(
        &self,
        mut html: &str,
        engine: &Engine,
        newline: &str,
        complete: bool,
        consumed: &[usize],
    ) -> Option<String> {
        let php = &engine.php;
        let mut blade = String::with_capacity(html.len());
        let mut found = vec![false; self.fragments.len()];
        for &index in consumed {
            if std::mem::replace(found.get_mut(index)?, true) {
                return None;
            }
        }
        while let Some((before, marker)) = split_once_marker(html) {
            let (index, rest) = fragment_index(marker)?;
            if std::mem::replace(found.get_mut(index)?, true) {
                return None;
            }
            let fragment = &self.fragments[index];
            let (before, rest) = if comment_fragment(fragment) {
                (before.strip_suffix("/*")?, rest.strip_prefix("*/")?)
            } else {
                (before, rest)
            };
            blade.push_str(before);
            let line = blade.rsplit(['\r', '\n']).next()?;
            let indent = line.trim_start_matches([' ', '\t']);
            let indent = &line[..line.len() - indent.len()];
            let padding = self.padding[index];
            let (filler, remaining) = rest.split_at_checked(padding)?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            html = remaining;
            match fragment {
                Fragment::Echo(echo) => {
                    blade.push_str(&echo.format(engine, indent, newline)?);
                }
                Fragment::RawPhp(value)
                | Fragment::ScriptPhp(value)
                | Fragment::Verbatim(value)
                | Fragment::Escaped(value)
                | Fragment::ScriptEscape(value)
                | Fragment::Comment(value)
                | Fragment::TagComment(value) => blade.push_str(value),
                Fragment::Directive(directive) => {
                    let name = &directive.keyword;
                    let arguments = directive.arguments;
                    let prefix = directive.prefix();
                    let formatted = if arguments.is_empty() {
                        String::new()
                    } else if self.arguments_on_one_line[index] {
                        php.arguments_on_one_line(name, arguments)
                            .unwrap_or_else(|| arguments.to_owned())
                    } else if let Some(formatted) = php.arguments(name, arguments, indent, newline)
                    {
                        formatted
                    } else if arguments.contains(['\r', '\n']) {
                        return None;
                    } else {
                        arguments.to_owned()
                    };
                    if name == "env" && formatted.contains(['"', '\r', '\n']) {
                        return None;
                    }
                    if !arguments.is_empty() && space_before_arguments(name) {
                        blade.push_str(prefix.trim_end());
                        blade.push(' ');
                    } else {
                        blade.push_str(prefix);
                    }
                    blade.push_str(&formatted);
                }
            }
        }
        if complete && found.into_iter().any(|present| !present) {
            return None;
        }
        blade.push_str(html);
        Some(blade)
    }
}
