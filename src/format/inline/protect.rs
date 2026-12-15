use super::{
    ATTRIBUTE_PREFIX, InlineProjection, JSON_PREFIX, MARKER, Preserved, STRING_PREFIX,
    ScriptEscapes, comment_fragment, contains_marker, fragment_index, script_json_variant,
    script_type, split_once_marker,
};
use crate::ast::inline::Fragment;
use crate::engine::with_allocator;
use crate::format::script;
use crate::source::Needle;
use std::borrow::Cow;

use oxc_htmlish_parser::ast::{NodeKind, Quote, Root};
use oxc_parser::Parser;

static STRING_PREFIXES: Needle = Needle::new(STRING_PREFIX);
static JSON_PREFIXES: Needle = Needle::new(JSON_PREFIX);
static ATTRIBUTE_PREFIXES: Needle = Needle::new(ATTRIBUTE_PREFIX);

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    // Keep source attributes for the ambiguous-quote fallback, and hide each
    // JS literal whose delimiter and escapes depend on unknown echo output.
    pub fn check_protected_markers(&self, html: &str) -> bool {
        let reserved = |text: &str| {
            STRING_PREFIXES.contains(text)
                || JSON_PREFIXES.contains(text)
                || ATTRIBUTE_PREFIXES.contains(text)
        };
        !reserved(html)
            && !self
                .fragments
                .iter()
                .any(|fragment| reserved(fragment.source()))
    }

    fn needs_quote_preservation(&self, value: &str, quote: Quote) -> Option<bool> {
        if quote == Quote::None {
            return Some(true);
        }
        let mut remaining = value;
        while let Some((_, tail)) = split_once_marker(remaining) {
            let (index, rest) = fragment_index(tail)?;
            let fragment = self.fragments.get(index)?;
            let has_quotes = memchr::memchr2(b'"', b'\'', fragment.source().as_bytes()).is_some();
            let single_quoted_json = quote == Quote::Single
                && matches!(
                    fragment,
                    Fragment::Directive(directive) if directive.keyword == "json"
                );
            if has_quotes || single_quoted_json {
                return Some(true);
            }
            let (padding, next) = rest.split_at_checked(self.padding[index])?;
            if !padding.bytes().all(|byte| byte == b'_') {
                return None;
            }
            remaining = next;
        }
        Some(false)
    }

    pub fn protect_literals<'html>(
        &mut self,
        html: &'html str,
        parsed: &Root<'_>,
    ) -> Option<Cow<'html, str>> {
        if !self.check_protected_markers(html) {
            return None;
        }
        if self.is_empty() {
            return Some(Cow::Borrowed(html));
        }
        enum LiteralSpan {
            JsString(usize, usize),
            JsonDirective(usize, usize),
        }
        let mut spans = Vec::new();
        for node in &parsed.nodes {
            if let NodeKind::Element(element) = &node.kind
                && contains_marker(element.start_tag.slice(html))
            {
                for attribute in &element.attributes {
                    if let Some(value) = attribute.value {
                        let value_text = value.span.slice(html);
                        if contains_marker(value_text)
                            && self.needs_quote_preservation(value_text, value.quote)?
                        {
                            let text = attribute.span().slice(html);
                            let marker = format!("{ATTRIBUTE_PREFIX}{}__", self.attributes.len());
                            let preserved = Preserved {
                                unquoted: value.quote == Quote::None,
                                single_quoted: value.quote == Quote::Single,
                                ..self.preserve(text, marker)?
                            };
                            self.attributes.push(preserved);
                        }
                    }
                }
            }
            let NodeKind::Text(_) = &node.kind else {
                continue;
            };
            let Some(parent) = node.parent else { continue };
            let NodeKind::Element(element) = &parsed[parent].kind else {
                continue;
            };
            if element.key != "script" {
                continue;
            }
            let body = node.span.slice(html);
            if !contains_marker(body) {
                continue;
            }
            if let Some(source_type) = script_type(element, html, false) {
                with_allocator(|js_allocator| {
                    let script = Parser::new(js_allocator, body, source_type).parse();
                    for (start, end) in script::marker_strings(&script.program) {
                        spans.push(LiteralSpan::JsString(
                            node.span.start as usize + start,
                            node.span.start as usize + end,
                        ));
                    }
                });
            } else if script_json_variant(element, html).is_some() {
                for (start, end, _) in self.bare_json_directive_spans(body) {
                    spans.push(LiteralSpan::JsonDirective(
                        node.span.start as usize + start,
                        node.span.start as usize + end,
                    ));
                }
            }
        }
        let has_escapes = self
            .fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::ScriptEscape(_)));
        if spans.is_empty() && !has_escapes {
            return Some(Cow::Borrowed(html));
        }
        spans.sort_unstable_by_key(|span| match *span {
            LiteralSpan::JsString(start, end) | LiteralSpan::JsonDirective(start, end) => {
                (start, end)
            }
        });
        let mut protected = String::new();
        let mut copied = 0;
        for span in spans {
            match span {
                LiteralSpan::JsString(start, end) => {
                    let mut marker = format!("{STRING_PREFIX}{}__", self.strings.len());
                    marker.extend(std::iter::repeat_n(
                        '_',
                        (end - start).saturating_sub(marker.len() + 2),
                    ));
                    let literal = self.preserve(&html[start..end], marker)?;
                    if literal
                        .fragments
                        .iter()
                        .all(|&index| matches!(self.fragments[index], Fragment::ScriptEscape(_)))
                    {
                        continue;
                    }
                    protected.push_str(&html[copied..start]);
                    protected.push('\'');
                    protected.push_str(&literal.marker);
                    protected.push('\'');
                    self.strings.push(literal);
                    copied = end;
                }
                LiteralSpan::JsonDirective(start, end) => {
                    let mut marker = format!("{JSON_PREFIX}{}__", self.json_directives.len());
                    marker.extend(std::iter::repeat_n(
                        '_',
                        (end - start).saturating_sub(marker.len() + 2),
                    ));
                    protected.push_str(&html[copied..start]);
                    protected.push('"');
                    protected.push_str(&marker);
                    protected.push('"');
                    self.json_directives
                        .push((marker, html[start..end].to_owned()));
                    copied = end;
                }
            }
        }
        if copied == 0 {
            return self.expose_script_escapes(html.to_owned()).map(Cow::Owned);
        }
        protected.push_str(&html[copied..]);
        self.expose_script_escapes(protected).map(Cow::Owned)
    }

    fn expose_script_escapes(&mut self, html: String) -> Option<String> {
        if !self
            .fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::ScriptEscape(_)))
        {
            return Some(html);
        }
        let mut projected = String::with_capacity(html.len());
        let mut remaining = html.as_str();
        let mut fragments = Vec::new();
        while let Some((before, marker)) = remaining.split_once(MARKER) {
            let (index, rest) = fragment_index(marker)?;
            projected.push_str(before);
            if let Fragment::ScriptEscape(original) = self.fragments.get(index)? {
                projected.push_str(original);
                fragments.push(index);
            } else {
                projected.push_str(MARKER);
                projected.push_str(&marker[..marker.len() - rest.len()]);
            }
            remaining = rest;
        }
        projected.push_str(remaining);
        self.script_escapes = Some(ScriptEscapes {
            count: projected.matches("@@").count(),
            fragments,
        });
        Some(projected)
    }

    pub fn check_script_escapes(&self, html: &str) -> Option<()> {
        self.script_escapes
            .as_ref()
            .is_none_or(|escapes| html.matches("@@").count() == escapes.count)
            .then_some(())
    }

    pub(super) fn preserve(&self, mut text: &str, marker: String) -> Option<Preserved> {
        let mut source = String::new();
        let mut fragments = Vec::new();
        while let Some((before, tail)) = text.split_once(MARKER) {
            let (index, rest) = fragment_index(tail)?;
            let fragment = self.fragments.get(index)?;
            let (before, rest) = if comment_fragment(fragment) {
                (before.strip_suffix("/*")?, rest.strip_prefix("*/")?)
            } else {
                (before, rest)
            };
            source.push_str(before);
            source.push_str(fragment.source());
            let (padding, rest) = rest.split_at_checked(self.padding[index])?;
            if !padding.bytes().all(|byte| byte == b'_') {
                return None;
            }
            fragments.push(index);
            text = rest;
        }
        source.push_str(text);
        Some(Preserved {
            marker,
            source,
            fragments,
            unquoted: false,
            single_quoted: false,
        })
    }
}
