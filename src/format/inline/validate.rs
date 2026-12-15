use super::{
    InlineProjection, MARKER, Site, ValidatedFragments, contains_marker, fragment_index,
    marker_kind, script_json_variant, script_type, split_once_marker,
};
use crate::ast::grammar::{
    BlockRole, Directive, block_opener, is_attribute_directive, is_condition, is_custom_leaf,
    is_leaf, is_script_directive,
};
use crate::ast::inline::Fragment;
use crate::ast::{Alpine, AttributeKind, DirectiveHeader, Directives, ElementKind};
use crate::engine::with_allocator;
use crate::format::script::{self, CodeFragment};
use crate::format::{embedded, normal_markup_context};
use oxc_css_parser::ast::Statement;
use oxc_formatter_css::{CssFormatOptions, CssRoot, CssVariant};
use oxc_formatter_json::{JsonFormatOptions, JsonVariant};
use oxc_htmlish_parser::ast::{Namespace, NodeId, NodeKind, Quote, Root};
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::HashSet;

#[derive(Clone)]
struct FragmentChecks {
    seen: Vec<bool>,
    arguments_on_one_line: Vec<bool>,
    alpine: Vec<(usize, CodeFragment)>,
}

impl FragmentChecks {
    fn new(count: usize) -> Self {
        Self {
            seen: vec![false; count],
            arguments_on_one_line: vec![false; count],
            alpine: Vec::new(),
        }
    }

    fn inline_directive<'a>(
        &mut self,
        blocks: &mut Directives<'a>,
        directive: &Directive<'a>,
        index: usize,
    ) -> bool {
        self.arguments_on_one_line[index] = true;
        inline_directive(blocks, directive, index, false)
    }

    fn attribute_directive<'a>(
        &mut self,
        blocks: &mut Directives<'a>,
        directive: &Directive<'a>,
        index: usize,
    ) -> bool {
        let multiline = directive.arguments.contains(['\r', '\n']);
        if !multiline {
            self.arguments_on_one_line[index] = true;
        }
        inline_directive(blocks, directive, index, true)
    }

    fn into_validated(self) -> Result<ValidatedFragments, usize> {
        if let Some(missing) = self.seen.iter().position(|&seen| !seen) {
            return Err(missing);
        }
        Ok(ValidatedFragments {
            arguments_on_one_line: self.arguments_on_one_line,
            alpine: self.alpine,
        })
    }
}

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    pub fn validate(
        &self,
        root: &Root<'_>,
        source: &str,
        embedded_bodies: &[(NodeId, String)],
    ) -> Result<ValidatedFragments, (Option<usize>, &'static str)> {
        if self.is_empty() {
            return Ok(ValidatedFragments::default());
        }
        let mut checks = FragmentChecks::new(self.fragments.len());
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    let Some(first) = super::MARKERS.find(text) else {
                        continue;
                    };
                    let offset = node.span.start as usize + first;
                    let parent = node.parent.unwrap();
                    let projected = embedded_bodies.iter().find(|(id, _)| *id == parent);
                    let script_type = match &root[parent].kind {
                        NodeKind::Element(element) if element.key == "script" => {
                            script_type(element, source, projected.is_some())
                        }
                        _ => None,
                    };
                    let (valid, reason) = if let Some(script_type) = script_type {
                        let text = projected.map_or(text, |(_, projected)| projected);
                        (
                            self.validate_script(text, script_type, &mut checks),
                            "Blade syntax is in an unsupported <script> context",
                        )
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "script"
                        && let Some(variant) = script_json_variant(element, source)
                    {
                        (
                            self.validate_json(text, variant, &mut checks),
                            "Blade syntax is in an unsupported JSON <script> context",
                        )
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "title"
                    {
                        (
                            self.record_fragments(text, Site::TitleText, &mut checks, || {
                                normal_markup_context(root, root[parent].parent.unwrap(), true)
                            }),
                            "Blade syntax is in an unsupported <title> context",
                        )
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "style"
                        && matches!(element.namespace, Namespace::Html | Namespace::Svg)
                    {
                        (
                            embedded::style_variant(element, source).is_some_and(|variant| {
                                if let Some((_, body)) = projected {
                                    self.validate_style(body, variant, &mut checks)
                                } else {
                                    embedded::restore_at_rules(text).is_some_and(|css| {
                                        self.validate_style(&css, variant, &mut checks)
                                    })
                                }
                            }),
                            "Blade syntax is in an unsupported <style> context",
                        )
                    } else {
                        (
                            self.record_fragments(text, Site::Text, &mut checks, || {
                                normal_markup_context(root, parent, true)
                            }),
                            "Blade syntax is in an unsupported HTML, attribute, script, or style context",
                        )
                    };
                    if !valid {
                        return Err((Some(offset), reason));
                    }
                }
                NodeKind::Element(element) => {
                    if !contains_marker(element.start_tag.slice(source)) {
                        continue;
                    }
                    let parent = node.parent.unwrap();
                    let markup_context = normal_markup_context(root, parent, true);
                    let owner = ElementKind::classify(element.name.slice(source));
                    let mut blocks = Directives::default();
                    for attribute in &element.attributes {
                        let name = attribute.name.slice(source);
                        if !self.record_fragments_in(
                            name,
                            match attribute.value {
                                Some(_) => Site::AttributeWithValue,
                                None => Site::AttributeName,
                            },
                            &mut checks,
                            &mut blocks,
                            || markup_context,
                        ) {
                            return Err((
                                Some(attribute.name.start as usize),
                                "Blade syntax is in an unsupported HTML attribute context",
                            ));
                        }
                        let kind = owner.attribute(name);
                        let checked_as_code = match (kind, attribute.value) {
                            (AttributeKind::Alpine(kind), Some(value))
                                if value.quote != Quote::None =>
                            {
                                self.validate_alpine(value.span.slice(source), kind, &mut checks)
                            }
                            _ => false,
                        };
                        if let Some(value) = attribute.value
                            && !checked_as_code
                            && !self.record_fragments(
                                value.span.slice(source),
                                if name == "x-data" && value.quote == Quote::Double {
                                    Site::QuotedDataValue
                                } else if value.quote == Quote::Double
                                    && kind == AttributeKind::BladeBinding
                                {
                                    Site::QuotedComponentBinding
                                } else if value.quote != Quote::None
                                    && matches!(kind, AttributeKind::Alpine(_))
                                {
                                    Site::QuotedAlpineValue
                                } else {
                                    Site::QuotedValue
                                },
                                &mut checks,
                                || markup_context,
                            )
                        {
                            return Err((
                                Some(value.span.start as usize),
                                "Blade syntax is in an unsupported HTML attribute value context",
                            ));
                        }
                    }
                    if blocks.current().is_some() {
                        return Err((
                            Some(element.start_tag.start as usize),
                            "unclosed Blade directive inside HTML start tag",
                        ));
                    }
                }
                _ => {}
            }
        }
        checks.into_validated().map_err(|missing| {
            let needle = format!(
                "{MARKER}{}{missing}_",
                marker_kind(&self.fragments[missing])
            );
            (
                source.find(&needle),
                "Blade syntax is in an unsupported HTML, attribute, script, or style context",
            )
        })
    }

    fn validate_script(
        &self,
        source: &str,
        source_type: SourceType,
        checks: &mut FragmentChecks,
    ) -> bool {
        with_allocator(|allocator| {
            let parsed = Parser::new(allocator, source, source_type).parse();
            parsed.diagnostics.is_empty()
                && self.validate_script_markers(
                    source,
                    script::markers(&parsed.program, source),
                    checks,
                )
        })
    }

    /// The start of an unquoted attribute value whose Blade block the HTML parser splits.
    pub fn unquoted_block_directive(&self, root: &Root<'_>, source: &str) -> Option<usize> {
        root.nodes.iter().find_map(|node| {
            let NodeKind::Element(element) = &node.kind else {
                return None;
            };
            element.attributes.iter().find_map(|attribute| {
                let value = attribute.value.filter(|value| value.quote == Quote::None)?;
                value
                    .span
                    .slice(source)
                    .split(MARKER)
                    .skip(1)
                    .filter_map(|marker| self.fragments.get(fragment_index(marker)?.0))
                    .any(|fragment| {
                        matches!(fragment, Fragment::Directive(directive)
                            if !is_leaf(&directive.keyword, directive.arguments))
                    })
                    .then_some(attribute.name.start as usize)
            })
        })
    }

    /// Validate Alpine code with Blade like a script body. Unsupported code is
    /// left to the attribute rules, which keep the value as written.
    fn validate_alpine(&self, value: &str, kind: Alpine, checks: &mut FragmentChecks) -> bool {
        if kind == Alpine::For || !value.contains(MARKER) {
            return false;
        }
        let Some(code) = crate::alpine::code_of(value) else {
            return false;
        };
        let Some(wrapped) = script::wrap_blocks(&code, |marker| self.block_role(marker)) else {
            return false;
        };
        with_allocator(|allocator| {
            let statements = matches!(kind, Alpine::Handler | Alpine::Statements);
            let Some((source, program, offset)) =
                script::parse_alpine(allocator, &wrapped.code, statements)
            else {
                return false;
            };
            let spans: Vec<_> = wrapped
                .spans
                .iter()
                .map(|(start, end)| (start + offset, end + offset))
                .collect();
            let comments = source.matches(&format!("/*{MARKER}")).count();
            if !spans.is_empty()
                && !script::wrappers_are_blocks(
                    source,
                    SourceType::mjs(),
                    &spans,
                    (MARKER, comments),
                    false,
                )
            {
                return false;
            }
            let block_comments: Vec<_> = wrapped
                .blocks
                .iter()
                .map(|marker| script::comment(marker))
                .collect();
            let mut markers: Vec<_> = script::markers(&program, source)
                .into_iter()
                .filter(|(text, _)| !block_comments.iter().any(|comment| comment == text))
                .collect();
            markers.extend(
                wrapped
                    .blocks
                    .iter()
                    .map(|marker| (marker.as_str(), Site::ScriptBlock)),
            );
            if markers
                .iter()
                .map(|(marker, _)| marker.matches(MARKER).count())
                .sum::<usize>()
                != super::MARKERS.count(&code)
            {
                return false;
            }
            let mut trial = checks.clone();
            let mut blocks = Directives::default();
            if !markers.iter().all(|(marker, site)| {
                self.record_fragments_in(marker, *site, &mut trial, &mut blocks, || true)
            }) || blocks.current().is_some()
            {
                return false;
            }
            for marker in code.split(MARKER).skip(1) {
                let Some((index, _)) = fragment_index(marker) else {
                    return false;
                };
                let end = marker
                    .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                    .unwrap_or(marker.len());
                let role = self.block_role(&format!("{MARKER}{}", &marker[..end]));
                if matches!(self.fragments[index], Fragment::Directive(_)) {
                    trial.arguments_on_one_line[index] = true;
                }
                trial
                    .alpine
                    .push((index, role.map_or(CodeFragment::Value, CodeFragment::Block)));
            }
            *checks = trial;
            true
        })
    }

    fn block_role(&self, marker: &str) -> Option<BlockRole> {
        let (index, padding) = fragment_index(marker.strip_prefix(MARKER)?)?;
        if !padding.bytes().all(|byte| byte == b'_') {
            return None;
        }
        let Fragment::Directive(directive) = self.fragments.get(index)? else {
            return None;
        };
        directive.control_role()
    }

    pub(super) fn bare_json_directive_spans(&self, source: &str) -> Vec<(usize, usize, usize)> {
        let bytes = source.as_bytes();
        let mut spans = Vec::new();
        let mut i = 0;
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        while i < bytes.len() {
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if bytes[i] == b'\\' {
                    escaped = true;
                } else if bytes[i] == delimiter {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                i = source[i + 2..]
                    .find('\n')
                    .map_or(bytes.len(), |end| i + 2 + end + 1);
                continue;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = source[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| i + 2 + end + 2);
                continue;
            }
            if matches!(bytes[i], b'"' | b'\'') {
                quote = Some(bytes[i]);
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(MARKER.as_bytes())
                && let Some((index, rest)) = fragment_index(&source[i + MARKER.len()..])
                && let Some(Fragment::Directive(directive)) = self.fragments.get(index)
                && directive.keyword == "json"
                && is_condition(directive.arguments)
            {
                let pad = self.padding[index];
                if let Some(filler) = rest.get(..pad)
                    && filler.bytes().all(|byte| byte == b'_')
                {
                    let end = source.len() - rest.len() + pad;
                    let after_ident = bytes
                        .get(end)
                        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
                    if !after_ident {
                        spans.push((i, end, index));
                        i = end;
                        continue;
                    }
                }
            }
            i += 1;
        }
        spans
    }

    fn validate_json(
        &self,
        source: &str,
        variant: JsonVariant,
        checks: &mut FragmentChecks,
    ) -> bool {
        let bare_spans = self.bare_json_directive_spans(source);
        let wrapped_source;
        let mut wrapped_indices = HashSet::new();
        let parse_source = if bare_spans.is_empty() {
            source
        } else {
            let mut out = String::with_capacity(source.len() + bare_spans.len() * 2);
            let mut copied = 0;
            for (start, end, index) in bare_spans {
                out.push_str(&source[copied..start]);
                out.push('"');
                out.push_str(&source[start..end]);
                out.push('"');
                wrapped_indices.insert(index);
                copied = end;
            }
            out.push_str(&source[copied..]);
            wrapped_source = out;
            &wrapped_source
        };
        with_allocator(|allocator| {
            let options = JsonFormatOptions {
                variant,
                ..JsonFormatOptions::default()
            };
            let Ok(parsed) =
                oxc_formatter_json::parse_for_format(allocator, parse_source, options)
            else {
                return false;
            };
            let Some(expression) = parsed.expression else {
                return false;
            };
            let mut markers = Vec::new();
            for (value, in_object_key) in script::json_expression_markers(expression) {
                let is_wrapped = value
                    .strip_prefix(MARKER)
                    .and_then(fragment_index)
                    .is_some_and(|(index, rest)| {
                        wrapped_indices.contains(&index) && rest.len() == self.padding[index]
                    });
                if is_wrapped {
                    if in_object_key {
                        return false;
                    }
                    markers.push((value, Site::JsonValue));
                } else {
                    markers.push((value, Site::JsonString));
                }
            }
            self.validate_script_markers(parse_source, markers, checks)
        })
    }

    fn validate_script_markers(
        &self,
        source: &str,
        markers: Vec<(&str, Site)>,
        checks: &mut FragmentChecks,
    ) -> bool {
        markers
            .iter()
            .map(|(marker, _)| marker.matches(MARKER).count())
            .sum::<usize>()
            == super::MARKERS.count(source)
            && markers
                .into_iter()
                .all(|(marker, site)| self.record_fragments(marker, site, checks, || true))
    }

    fn validate_style(
        &self,
        source: &str,
        variant: CssVariant,
        checks: &mut FragmentChecks,
    ) -> bool {
        with_allocator(|allocator| {
            let options = CssFormatOptions {
                variant,
                ..CssFormatOptions::default()
            };
            let Ok(parsed) =
                oxc_formatter_css::parse_for_format(allocator, source, options, CssRoot::Fragment)
            else {
                return false;
            };
            let mut count = 0;
            let mut pending = vec![parsed.stylesheet.statements.as_slice()];
            while let Some(statements) = pending.pop() {
                for statement in statements {
                    match statement {
                        Statement::AtRule(rule) => {
                            let prelude_end = rule
                                .block
                                .as_ref()
                                .map_or(rule.span.end, |block| block.span.start);
                            let prelude = &source[rule.name.span.end as usize..prelude_end as usize];
                            count += prelude.matches(MARKER).count();
                            if !self.record_fragments(prelude, Site::StyleValue, checks, || true) {
                                return false;
                            }
                            if let Some(block) = &rule.block {
                                pending.push(&block.statements);
                            }
                        }
                        Statement::QualifiedRule(rule) => pending.push(&rule.block.statements),
                        Statement::KeyframeBlock(rule) => pending.push(&rule.block.statements),
                        Statement::Declaration(declaration) => {
                            let value = &source[declaration.colon_span.end as usize
                                ..declaration.span.end as usize];
                            count += value.matches(MARKER).count();
                            if !self.record_fragments(value, Site::StyleValue, checks, || true) {
                                return false;
                            }
                        }
                        _ => {}
                    }
                }
            }
            count == super::MARKERS.count(source)
        })
    }

    fn record_fragments(
        &self,
        text: &str,
        site: Site,
        checks: &mut FragmentChecks,
        allowed: impl Fn() -> bool,
    ) -> bool {
        let mut blocks = Directives::default();
        self.record_fragments_in(text, site, checks, &mut blocks, allowed)
            && blocks.current().is_none()
    }

    fn record_fragments_in<'b>(
        &'b self,
        text: &str,
        site: Site,
        checks: &mut FragmentChecks,
        blocks: &mut Directives<'b>,
        allowed: impl Fn() -> bool,
    ) -> bool {
        let Some((_, markers)) = split_once_marker(text) else {
            return true;
        };
        for marker in markers.split(MARKER) {
            let Some((index, rest)) = fragment_index(marker) else {
                return false;
            };
            if index >= checks.seen.len() {
                return false;
            }
            let supported = match (&self.fragments[index], site) {
                (Fragment::Echo(echo), _) if !echo.can_format() => false,
                (
                    Fragment::Echo(..)
                    | Fragment::RawPhp(_)
                    | Fragment::Verbatim(_)
                    | Fragment::Escaped(_)
                    | Fragment::Comment(_),
                    Site::Text
                    | Site::QuotedValue
                    | Site::QuotedAlpineValue
                    | Site::QuotedDataValue
                    | Site::QuotedComponentBinding,
                ) => true,
                (
                    Fragment::RawPhp(_)
                    | Fragment::Verbatim(_)
                    | Fragment::Escaped(_)
                    | Fragment::Comment(_),
                    Site::TitleText,
                ) => true,
                (Fragment::RawPhp(_) | Fragment::TagComment(_), Site::AttributeName) => {
                    text.starts_with(MARKER) && rest.len() == self.padding[index]
                }
                (Fragment::Echo(echo), Site::AttributeName | Site::AttributeWithValue) => {
                    (text.starts_with(MARKER) && rest.len() == self.padding[index])
                        || (!echo.kind.is_client()
                            && text.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || b"_:-.".contains(&byte)
                            }))
                }
                (Fragment::Echo(echo), Site::ScriptExpression) => {
                    !echo.kind.is_client()
                        && text.starts_with(MARKER)
                        && rest.len() == self.padding[index]
                }
                (Fragment::Echo(echo), Site::ScriptString) => !echo.kind.is_client(),
                (
                    Fragment::ScriptEscape(_),
                    Site::ScriptString | Site::ScriptTemplate | Site::JsonString,
                ) => true,
                (Fragment::Echo(echo), Site::TitleText | Site::StyleValue) => {
                    !echo.kind.is_client()
                }
                (Fragment::Comment(_) | Fragment::ScriptPhp(_), Site::ScriptComment) => {
                    text.starts_with(&format!("/*{MARKER}")) && rest == "*/"
                }
                (Fragment::Directive(directive), _) => {
                    let name = &directive.keyword;
                    let arguments = directive.arguments;
                    let whole = text.starts_with(MARKER) && rest.len() == self.padding[index];
                    match site {
                        Site::Text | Site::TitleText => {
                            is_leaf(name, arguments) || is_custom_leaf(name, arguments)
                        }
                        Site::JsonValue => name == "json" && is_condition(arguments) && whole,
                        Site::QuotedValue
                        | Site::QuotedAlpineValue
                        | Site::QuotedDataValue
                        | Site::QuotedComponentBinding
                            if name != "env"
                                && !is_attribute_directive(name)
                                && (!matches!(
                                    site,
                                    Site::QuotedDataValue | Site::QuotedComponentBinding
                                ) || !is_script_directive(name)) =>
                        {
                            // Alpine code that is not valid JavaScript keeps its lines as written.
                            let multiline_code =
                                matches!(site, Site::QuotedAlpineValue | Site::QuotedDataValue);
                            (is_leaf(name, arguments)
                                || multiline_code
                                || !text.contains(['\r', '\n']))
                                && checks.inline_directive(blocks, directive, index)
                        }
                        Site::QuotedComponentBinding => name == "env" && whole,
                        Site::ScriptExpression => is_script_directive(name) && whole,
                        Site::ScriptBlock => {
                            whole
                                && directive.control_role().is_some()
                                && checks.inline_directive(blocks, directive, index)
                        }
                        Site::QuotedDataValue => is_script_directive(name),
                        Site::AttributeName => {
                            whole
                                && (name == "php"
                                    || is_attribute_directive(name)
                                    || (!is_leaf(name, arguments)
                                        && checks.attribute_directive(blocks, directive, index)))
                        }
                        Site::AttributeWithValue => {
                            text.starts_with(MARKER)
                                && rest.len() > self.padding[index]
                                && !arguments.is_empty()
                                && block_opener(name, arguments).is_some()
                                && checks.inline_directive(blocks, directive, index)
                        }
                        _ => false,
                    }
                }
                _ => false,
            };
            if !supported || !allowed() || std::mem::replace(&mut checks.seen[index], true) {
                return false;
            }
        }
        true
    }
}
fn inline_directive<'a>(
    blocks: &mut Directives<'a>,
    directive: &Directive<'a>,
    index: usize,
    allow_multiline: bool,
) -> bool {
    let name = &directive.keyword;
    let arguments = directive.arguments;
    if !allow_multiline && arguments.contains(['\r', '\n']) {
        return false;
    }
    if is_leaf(name, arguments) {
        return true;
    }
    if blocks.transition(directive, index).is_some() {
        return true;
    }
    if let Some(spec) = block_opener(name, arguments)
        && spec.accepts(arguments)
    {
        blocks.open(
            name.clone(),
            spec.closers(),
            DirectiveHeader {
                source: directive.source,
                boundary: index,
            },
        );
        return true;
    }
    false
}
