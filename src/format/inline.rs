use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ObjectProperty, StringLiteral};
use oxc_ast_visit::{Visit, walk};
use oxc_htmlish_parser::{
    Dialect, Parser as HtmlParser,
    ast::{Content, Element, Namespace, NodeId, NodeKind, Quote, Root},
};
use oxc_parser::Parser;
use oxc_span::SourceType;

use super::{
    block_opener, directive_at_in_tag, directive_head, has_blade_syntax_in_tag, is_alternate,
    is_component, is_custom_leaf, is_leaf, normal_html_context, space_before_arguments, split_line,
};
use crate::engine::Engine;
use crate::php::{PhpFormatter, block_end, echo_end};

pub(crate) const MARKER: &str = "bFmt_";

#[derive(Default)]
pub(super) struct InlineProjection<'a> {
    fragments: Vec<Fragment<'a>>,
    pub(super) failure: Option<(&'a str, &'static str)>,
    strings: Vec<Preserved>,
    attributes: Vec<Preserved>,
}

struct Preserved {
    marker: String,
    source: String,
    fragments: Vec<usize>,
}

type DirectiveBlocks<'a> = Vec<(&'a str, &'static [&'static str], bool)>;

enum Fragment<'a> {
    Echo(Echo<'a>, usize),
    RawPhp(&'a str),
    Escaped(&'a str),
    Comment(&'a str),
    Directive {
        prefix: &'a str,
        name: String,
        arguments: &'a str,
        at_attribute: bool,
        padding: usize,
    },
}

#[derive(Clone, Copy)]
enum Site {
    Text,
    TitleText,
    AttributeName,
    AttributeWithValue,
    SvgAttributeName,
    SvgQuotedValue,
    QuotedValue,
    QuotedDataValue,
    QuotedComponentBinding,
    ScriptExpression,
    ScriptString,
    ScriptComment,
}

impl<'a> InlineProjection<'a> {
    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    pub fn separate_attribute_names(&self, source: &str) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, source, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut output = String::new();
        let mut copied = 0;
        for node in &parsed.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            for attribute in &element.attributes {
                let name = attribute.name.slice(source);
                let Some((index, suffix)) = name.strip_prefix(MARKER).and_then(fragment_index)
                else {
                    continue;
                };
                let fragment = self.fragments.get(index)?;
                if !matches!(fragment, Fragment::Directive { .. })
                    || attribute.value.is_none()
                    || suffix.len() <= fragment.padding()
                {
                    continue;
                }
                let start = attribute.name.end as usize - suffix.len() + fragment.padding();
                output.push_str(&source[copied..start]);
                output.push(' ');
                copied = start;
            }
        }
        if copied == 0 {
            return None;
        }
        output.push_str(&source[copied..]);
        Some(output)
    }

    pub fn project_line(
        &mut self,
        mut source: &'a str,
        php: &PhpFormatter,
        inside_tag: bool,
    ) -> Option<(String, &'a str)> {
        let mut html = String::new();
        self.failure = None;
        loop {
            let (line, next_line) = split_line(source);
            let Some(start) = ["@{{", "{{", "{!!", "<?", "@"]
                .into_iter()
                .filter_map(|opening| {
                    line.match_indices(opening)
                        .find(|(index, _)| {
                            opening != "@" || directive_at_in_tag(line, *index, inside_tag)
                        })
                        .map(|(index, _)| index)
                })
                .min()
            else {
                if has_blade_syntax_in_tag(line, inside_tag) || html.is_empty() {
                    return None;
                }
                html.push_str(line);
                return Some((html, next_line));
            };
            let (before, fragment) = line.split_at(start);
            let message = if fragment.starts_with("{{--") {
                "unterminated or unsupported Blade comment"
            } else if fragment.starts_with("{{")
                || fragment.starts_with("@{{")
                || fragment.starts_with("{!!")
            {
                "unterminated or unsupported Blade echo"
            } else if fragment.starts_with("<?") || fragment.starts_with("@php") {
                "unterminated or unsupported PHP block"
            } else {
                "malformed or unsupported inline Blade directive"
            };
            self.failure = Some((&source[start..], message));
            if has_blade_syntax_in_tag(before, inside_tag) || before.ends_with('@') {
                return None;
            }
            html.push_str(before);
            let kind = marker_kind(&source[start..]);
            let marker = format!("{MARKER}{kind}{}_", self.fragments.len());
            let comment = fragment.starts_with("{{--");
            if comment {
                html.push_str("/*");
            }
            html.push_str(&marker);
            let (replacement, len) = if comment {
                let comment = &source[start + 4..];
                let end = comment.find("--}}")?;
                if comment[..end].trim().starts_with("blade-formatter-")
                    || comment[..end].trim().starts_with("prettier-ignore")
                {
                    return None;
                }
                let len = end + 8;
                html.push_str("*/");
                (Fragment::Comment(&source[start..start + len]), len)
            } else if fragment.starts_with('@') && !fragment.starts_with("@{{") {
                let directive = &source[start..];
                if let Some(end) = blade_php_end(directive) {
                    (Fragment::RawPhp(&directive[..end]), end)
                } else if directive.starts_with("@@") {
                    let (_, _, len) = directive_head(&directive[1..])?;
                    let len = len + 1;
                    let text = &directive[..len];
                    if text.contains(['\r', '\n']) {
                        return None;
                    }
                    (Fragment::Escaped(text), len)
                } else {
                    let (name, arguments, len) = directive_head(directive)?;
                    let prefix = &directive[..len - arguments.len()];
                    if prefix.contains(['\r', '\n']) {
                        return None;
                    }
                    let preview = if arguments.is_empty() {
                        String::new()
                    } else {
                        php.arguments(&name, arguments, "", "\n")
                            .unwrap_or_else(|| arguments.to_owned())
                    };
                    let (first_line, _) = split_line(&preview);
                    let prefix_width = if !arguments.is_empty() && space_before_arguments(&name) {
                        prefix.trim_end().len() + 1
                    } else {
                        prefix.len()
                    };
                    let padding = (prefix_width + first_line.len()).saturating_sub(marker.len());
                    html.extend(std::iter::repeat_n('_', padding));
                    let at_attribute = name == "php" || is_attribute_directive(&name);
                    (
                        Fragment::Directive {
                            prefix,
                            name,
                            arguments,
                            at_attribute,
                            padding,
                        },
                        len,
                    )
                }
            } else if fragment.starts_with("<?") {
                let php = &source[start..];
                let end = raw_php_end(php)?;
                (Fragment::RawPhp(&php[..end]), end)
            } else {
                let (echo, len) = Echo::parse(&source[start..])?;
                let padding = echo.preview_width(php).saturating_sub(marker.len());
                html.extend(std::iter::repeat_n('_', padding));
                (Fragment::Echo(echo, padding), len)
            };
            self.fragments.push(replacement);
            source = &source[start + len..];
        }
    }

    pub fn validate(
        &self,
        root: &Root<'_>,
        source: &str,
        prefixes: &[String],
        scripts: &[(NodeId, String)],
    ) -> bool {
        let mut found = vec![false; self.fragments.len()];
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    if !text.contains(MARKER) {
                        continue;
                    }
                    let parent = node.parent.unwrap();
                    let projected = scripts.iter().find(|(id, _)| *id == parent);
                    let script_type = match &root[parent].kind {
                        NodeKind::Element(element) if element.key == "script" => {
                            script_type(element, source, projected.is_some())
                        }
                        _ => None,
                    };
                    let valid = if let Some(script_type) = script_type {
                        let text = projected.map_or(text, |(_, projected)| projected);
                        self.validate_script(text, script_type, &mut found)
                    } else if let NodeKind::Element(element) = &root[parent].kind
                        && element.key == "title"
                    {
                        self.record_fragments(text, Site::TitleText, &mut found, || {
                            normal_html_context(root, root[parent].parent.unwrap(), true)
                        })
                    } else {
                        self.record_fragments(text, Site::Text, &mut found, || {
                            normal_html_context(root, parent, true)
                        })
                    };
                    if !valid {
                        return false;
                    }
                }
                NodeKind::Element(element) => {
                    if !element.start_tag.slice(source).contains(MARKER) {
                        continue;
                    }
                    let parent = node.parent.unwrap();
                    let html_context = normal_html_context(root, parent, true);
                    let svg_context = !html_context
                        && element.namespace == Namespace::Svg
                        && element.content == Content::Normal
                        && svg_attribute_context(root, parent);
                    let mut blocks = Vec::new();
                    for attribute in &element.attributes {
                        let name = attribute.name.slice(source);
                        if !self.record_fragments_in(
                            name,
                            match (attribute.value.is_some(), svg_context) {
                                (true, _) => Site::AttributeWithValue,
                                (false, true) => Site::SvgAttributeName,
                                (false, false) => Site::AttributeName,
                            },
                            &mut found,
                            &mut blocks,
                            || html_context || (svg_context && attribute.value.is_none()),
                        ) {
                            return false;
                        }
                        if let Some(value) = attribute.value
                            && !self.record_fragments(
                                value.span.slice(source),
                                if svg_context {
                                    Site::SvgQuotedValue
                                } else if name == "x-data" && value.quote == Quote::Double {
                                    Site::QuotedDataValue
                                } else if name.starts_with(':')
                                    && !name.starts_with("::")
                                    && value.quote == Quote::Double
                                    && is_component(element.name.slice(source), prefixes)
                                {
                                    Site::QuotedComponentBinding
                                } else {
                                    Site::QuotedValue
                                },
                                &mut found,
                                || value.quote != Quote::None && (html_context || svg_context),
                            )
                        {
                            return false;
                        }
                    }
                    if !blocks.is_empty() {
                        return false;
                    }
                }
                _ => {}
            }
        }
        found.into_iter().all(|present| present)
    }

    // Keep source attributes for the ambiguous-quote fallback, and hide each
    // JS literal whose delimiter and escapes depend on unknown echo output.
    pub fn protect_literals(&mut self, html: &str) -> Option<String> {
        const PREFIX: &str = "__bFs";
        let original = self.preserve(html, String::new())?;
        if original.source.contains(PREFIX) || original.source.contains("__bladefmt_attribute_") {
            return None;
        }
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, html, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut spans = Vec::new();
        for node in &parsed.nodes {
            if let NodeKind::Element(element) = &node.kind {
                for attribute in &element.attributes {
                    if attribute
                        .value
                        .is_some_and(|value| value.span.slice(html).contains(MARKER))
                    {
                        let text = attribute.span().slice(html);
                        let marker = format!("__bladefmt_attribute_{}__", self.attributes.len());
                        self.attributes.push(self.preserve(text, marker)?);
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
            let Some(source_type) = script_type(element, html, false) else {
                continue;
            };
            let body = node.span.slice(html);
            let script = Parser::new(&allocator, body, source_type).parse();
            let mut strings = LiteralStrings::default();
            strings.visit_program(&script.program);
            for (start, end) in strings.spans {
                spans.push((
                    node.span.start as usize + start,
                    node.span.start as usize + end,
                ));
            }
        }
        spans.sort_unstable();
        let mut protected = String::new();
        let mut copied = 0;
        for (start, end) in spans {
            protected.push_str(&html[copied..start]);
            let mut marker = format!("{PREFIX}{}__", self.strings.len());
            marker.extend(std::iter::repeat_n(
                '_',
                (end - start).saturating_sub(marker.len() + 2),
            ));
            protected.push('\'');
            protected.push_str(&marker);
            protected.push('\'');
            self.strings.push(self.preserve(&html[start..end], marker)?);
            copied = end;
        }
        protected.push_str(&html[copied..]);
        Some(protected)
    }

    fn preserve(&self, mut text: &str, marker: String) -> Option<Preserved> {
        let mut source = String::new();
        let mut fragments = Vec::new();
        while let Some((before, tail)) = text.split_once(MARKER) {
            let (index, rest) = fragment_index(tail)?;
            let fragment = self.fragments.get(index)?;
            let (before, rest) = if matches!(fragment, Fragment::Comment(_)) {
                (before.strip_suffix("/*")?, rest.strip_prefix("*/")?)
            } else {
                (before, rest)
            };
            source.push_str(before);
            match fragment {
                Fragment::Echo(echo, _) => {
                    source.push_str(echo.open);
                    source.push_str(echo.code);
                    source.push_str(echo.close);
                }
                Fragment::RawPhp(raw) | Fragment::Escaped(raw) | Fragment::Comment(raw) => {
                    source.push_str(raw)
                }
                Fragment::Directive {
                    prefix, arguments, ..
                } => {
                    source.push_str(prefix);
                    source.push_str(arguments);
                }
            }
            let (padding, rest) = rest.split_at_checked(fragment.padding())?;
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
        })
    }

    pub fn restore(&self, html: &str, engine: &Engine, newline: &str) -> Option<String> {
        let mut consumed = Vec::new();
        let mut preserved = Vec::new();
        for item in self.strings.iter().chain(&self.attributes) {
            let count = html.matches(&item.marker).count();
            if count > 1 || (count == 0 && self.strings.iter().any(|s| s.marker == item.marker)) {
                return None;
            }
            if count == 1 {
                consumed.extend_from_slice(&item.fragments);
                preserved.push(item);
            }
        }
        let mut restored = self.restore_fragments(html, engine, newline, true, &consumed)?;
        for item in preserved {
            // Oxc may change string quotes or unquote a property name.
            let single = format!("'{}'", item.marker);
            let double = format!("\"{}\"", item.marker);
            let marker = if restored.contains(&single) {
                &single
            } else if restored.contains(&double) {
                &double
            } else {
                &item.marker
            };
            restored = restored.replace(marker, &item.source);
        }
        Some(restored)
    }

    pub fn restore_quotes(&self, html: &str, engine: &Engine, newline: &str) -> Option<String> {
        let mut html = html.to_owned();
        // Inspect values after restoring PHP, before committing to the HTML
        // printer's delimiter. A placeholder alone cannot inform this choice.
        let allocator = Allocator::default();
        let parsed = HtmlParser::new(&allocator, &html, Dialect::Xhtml)
            .parse()
            .ok()?;
        let mut quotes = Vec::new();
        for node in &parsed.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            for attribute in &element.attributes {
                let Some(value) = attribute.value else {
                    continue;
                };
                let text = value.span.slice(&html);
                if value.quote == Quote::None || !text.contains(MARKER) {
                    continue;
                }
                let restored = self.restore_fragments(text, engine, newline, false, &[])?;
                let preferred = if value.quote == Quote::Single {
                    '\''
                } else {
                    '"'
                };
                let alternate = if preferred == '"' { '\'' } else { '"' };
                let quote = if !restored.contains(preferred) {
                    preferred
                } else if !restored.contains(alternate) {
                    alternate
                } else {
                    let original = self.preserve(attribute.span().slice(&html), String::new())?;
                    let item = self
                        .attributes
                        .iter()
                        .find(|item| item.fragments == original.fragments)?;
                    quotes.push((
                        attribute.span().start as usize,
                        attribute.span().end as usize,
                        item.marker.clone(),
                    ));
                    continue;
                };
                quotes.push((
                    value.span.start as usize - 1,
                    value.span.start as usize,
                    quote.to_string(),
                ));
                quotes.push((
                    value.span.end as usize,
                    value.span.end as usize + 1,
                    quote.to_string(),
                ));
            }
        }
        for (start, end, replacement) in quotes.into_iter().rev() {
            html.replace_range(start..end, &replacement);
        }
        Some(html)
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
        while let Some((before, marker)) = html.split_once(MARKER) {
            let (index, rest) = fragment_index(marker)?;
            if std::mem::replace(found.get_mut(index)?, true) {
                return None;
            }
            let fragment = &self.fragments[index];
            let (before, rest) = if matches!(fragment, Fragment::Comment(_)) {
                (before.strip_suffix("/*")?, rest.strip_prefix("*/")?)
            } else {
                (before, rest)
            };
            blade.push_str(before);
            let line = blade.rsplit(['\r', '\n']).next()?;
            let indent = line.trim_start_matches([' ', '\t']);
            let indent = &line[..line.len() - indent.len()];
            let padding = fragment.padding();
            let (filler, remaining) = rest.split_at_checked(padding)?;
            if !filler.bytes().all(|byte| byte == b'_') {
                return None;
            }
            html = remaining;
            match fragment {
                Fragment::Echo(echo, _) => blade.push_str(&echo.format(engine, indent, newline)?),
                Fragment::RawPhp(value) | Fragment::Escaped(value) | Fragment::Comment(value) => {
                    blade.push_str(value)
                }
                Fragment::Directive {
                    prefix,
                    name,
                    arguments,
                    ..
                } => {
                    let formatted = if arguments.is_empty() {
                        String::new()
                    } else if let Some(formatted) = php.arguments(name, arguments, indent, newline)
                    {
                        formatted
                    } else if !php.no_syntax_check && arguments.contains(['\r', '\n']) {
                        return None;
                    } else {
                        (*arguments).to_owned()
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

    fn validate_script(&self, source: &str, source_type: SourceType, found: &mut [bool]) -> bool {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, source_type).parse();
        if !parsed.diagnostics.is_empty() {
            return false;
        }
        let mut visitor = ScriptExpressions::default();
        visitor.visit_program(&parsed.program);
        visitor
            .markers
            .extend(parsed.program.comments.iter().filter_map(|comment| {
                let text = comment.span.source_text(source);
                text.contains(MARKER).then_some((text, Site::ScriptComment))
            }));
        // There must be one full identifier expression for each marker,
        // including markers the JS parser sees as string or comment content.
        visitor
            .markers
            .iter()
            .map(|(marker, _)| marker.matches(MARKER).count())
            .sum::<usize>()
            == source.matches(MARKER).count()
            && visitor
                .markers
                .into_iter()
                .all(|(marker, site)| self.record_fragments(marker, site, found, || true))
    }

    fn record_fragments(
        &self,
        text: &str,
        site: Site,
        found: &mut [bool],
        allowed: impl Fn() -> bool,
    ) -> bool {
        let mut blocks = Vec::new();
        self.record_fragments_in(text, site, found, &mut blocks, allowed) && blocks.is_empty()
    }

    fn record_fragments_in<'b>(
        &'b self,
        text: &str,
        site: Site,
        found: &mut [bool],
        blocks: &mut DirectiveBlocks<'b>,
        allowed: impl Fn() -> bool,
    ) -> bool {
        for marker in text.split(MARKER).skip(1) {
            let Some((index, rest)) = fragment_index(marker) else {
                return false;
            };
            let Some(present) = found.get_mut(index) else {
                return false;
            };
            let supported = match (&self.fragments[index], site) {
                (
                    Fragment::Echo(..)
                    | Fragment::RawPhp(_)
                    | Fragment::Escaped(_)
                    | Fragment::Comment(_),
                    Site::Text
                    | Site::QuotedValue
                    | Site::QuotedDataValue
                    | Site::QuotedComponentBinding,
                ) => true,
                (Fragment::Echo(..), Site::SvgQuotedValue) => true,
                (Fragment::Echo(..), Site::SvgAttributeName)
                | (Fragment::Echo(..) | Fragment::RawPhp(_), Site::AttributeName) => {
                    text.starts_with(MARKER) && rest.len() == self.fragments[index].padding()
                }
                (Fragment::Echo(_, padding), Site::AttributeWithValue) => {
                    text.starts_with(MARKER) && rest.len() == *padding
                }
                (Fragment::Echo(echo, padding), Site::ScriptExpression) => {
                    echo.open != "@{{" && text.starts_with(MARKER) && rest.len() == *padding
                }
                (Fragment::Echo(echo, _), Site::ScriptString) => echo.open != "@{{",
                (Fragment::Echo(echo, _), Site::TitleText) => echo.open == "{{",
                (Fragment::Comment(_), Site::ScriptComment) => {
                    text.starts_with(&format!("/*{MARKER}")) && rest == "*/"
                }
                (
                    Fragment::Directive {
                        name, arguments, ..
                    },
                    Site::Text,
                ) => is_leaf(name, arguments) || is_custom_leaf(name, arguments),
                (
                    Fragment::Directive {
                        name, arguments, ..
                    },
                    Site::QuotedValue | Site::QuotedDataValue | Site::QuotedComponentBinding,
                ) if name != "env"
                    && !is_attribute_directive(name)
                    && (!matches!(site, Site::QuotedDataValue | Site::QuotedComponentBinding)
                        || !is_script_directive(name)) =>
                {
                    (is_leaf(name, arguments) || !text.contains(['\r', '\n']))
                        && inline_directive(blocks, name, arguments)
                }
                (Fragment::Directive { name, padding, .. }, Site::QuotedComponentBinding) => {
                    name == "env" && text.starts_with(MARKER) && rest.len() == *padding
                }
                (Fragment::Directive { name, padding, .. }, Site::ScriptExpression) => {
                    is_script_directive(name) && text.starts_with(MARKER) && rest.len() == *padding
                }
                (Fragment::Directive { name, .. }, Site::QuotedDataValue) => {
                    is_script_directive(name)
                }
                (
                    Fragment::Directive {
                        at_attribute: true,
                        padding,
                        ..
                    },
                    Site::AttributeName,
                ) => text.starts_with(MARKER) && rest.len() == *padding,
                (
                    Fragment::Directive {
                        name,
                        arguments,
                        padding,
                        ..
                    },
                    Site::AttributeName,
                ) => {
                    text.starts_with(MARKER)
                        && rest.len() == *padding
                        && !is_leaf(name, arguments)
                        && inline_directive(blocks, name, arguments)
                }
                (
                    Fragment::Directive {
                        name,
                        arguments,
                        padding,
                        ..
                    },
                    Site::AttributeWithValue,
                ) => {
                    text.starts_with(MARKER)
                        && rest.len() > *padding
                        && !arguments.is_empty()
                        && block_opener(name, arguments).is_some()
                        && inline_directive(blocks, name, arguments)
                }
                _ => false,
            };
            if !supported || !allowed() || std::mem::replace(present, true) {
                return false;
            }
        }
        true
    }
}

fn svg_attribute_context(root: &Root<'_>, mut parent: NodeId) -> bool {
    while let NodeKind::Element(element) = &root[parent].kind {
        if element.namespace != Namespace::Svg || element.content != Content::Normal {
            break;
        }
        parent = root[parent].parent.unwrap();
    }
    normal_html_context(root, parent, true)
}

impl Fragment<'_> {
    fn padding(&self) -> usize {
        match self {
            Self::Echo(_, padding) | Self::Directive { padding, .. } => *padding,
            Self::RawPhp(_) | Self::Escaped(_) | Self::Comment(_) => 0,
        }
    }
}

fn inline_directive<'a>(blocks: &mut DirectiveBlocks<'a>, name: &'a str, arguments: &str) -> bool {
    if arguments.contains(['\r', '\n']) {
        return false;
    }
    if is_leaf(name, arguments) {
        return true;
    }
    if let Some((opener, ends, saw_else)) = blocks.last_mut() {
        if ends.contains(&name) && arguments.is_empty() {
            blocks.pop();
            return true;
        }
        if !*saw_else && is_alternate(opener, name, arguments) {
            *saw_else = arguments.is_empty();
            return true;
        }
    }
    if let Some((ends, optional)) = block_opener(name, arguments)
        && (optional || !arguments.is_empty())
    {
        blocks.push((name, ends, false));
        return true;
    }
    false
}

#[derive(Default)]
struct ScriptExpressions<'a> {
    markers: Vec<(&'a str, Site)>,
}

impl<'a> Visit<'a> for ScriptExpressions<'a> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if let Expression::Identifier(identifier) = expression
            && identifier.name.starts_with(MARKER)
        {
            self.markers
                .push((identifier.name.as_str(), Site::ScriptExpression));
        }
        walk::walk_expression(self, expression);
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if !property.shorthand {
            walk::walk_object_property(self, property);
        }
    }

    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        if let Some(value) = literal.value.as_str()
            && value.contains(MARKER)
        {
            self.markers.push((value, Site::ScriptString));
        }
    }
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

pub(super) fn blade_php_end(source: &str) -> Option<usize> {
    if !source.as_bytes().get(..4)?.eq_ignore_ascii_case(b"@php") {
        return None;
    }
    let code = &source[4..];
    if !code.starts_with(char::is_whitespace) || code.trim_start().starts_with('(') {
        return None;
    }
    Some(4 + block_end(code, true)? + "@endphp".len())
}

pub(super) fn script_type(
    element: &Element<'_>,
    source: &str,
    allow_src: bool,
) -> Option<SourceType> {
    let attribute = |name: &str| {
        element.attributes.iter().find_map(|attribute| {
            attribute
                .name
                .slice(source)
                .eq_ignore_ascii_case(name)
                .then_some(attribute.value?)
                .map(|value| value.span.slice(source))
        })
    };
    if !allow_src && attribute("src").is_some() {
        return None;
    }
    let language = match (attribute("lang"), attribute("type")) {
        (Some("js" | "javascript"), _)
        | (None, None | Some("module" | "text/javascript" | "application/javascript")) => "js",
        (Some("ts" | "typescript"), _) | (None, Some("application/x-typescript")) => "ts",
        (Some("jsx"), _) | (None, Some("text/babel" | "text/jsx")) => "jsx",
        (Some("tsx"), _) => "tsx",
        _ => return None,
    };
    SourceType::from_extension(language).ok()
}

pub(super) fn is_attribute_directive(name: &str) -> bool {
    matches!(
        name,
        "class" | "style" | "checked" | "selected" | "disabled" | "readonly" | "required"
    )
}

fn is_script_directive(name: &str) -> bool {
    matches!(name, "js" | "json" | "true" | "false" | "entangle" | "this")
}

pub(super) fn starts_inline_directive(source: &str) -> bool {
    directive_head(source).is_some_and(|(name, arguments, end)| {
        (!arguments.is_empty() && (is_attribute_directive(&name) || is_script_directive(&name)))
            || (end < source.len()
                && (is_leaf(&name, arguments) || is_custom_leaf(&name, arguments)))
    })
}

fn fragment_index(marker: &str) -> Option<(usize, &str)> {
    let (index, rest) = marker.split_once('_')?;
    let index = index.strip_prefix(['e', 'o', 'c']).unwrap_or(index);
    Some((index.parse().ok()?, rest))
}

fn marker_kind(fragment: &str) -> &str {
    if ["{{", "{!!", "@{{"]
        .iter()
        .any(|open| fragment.starts_with(open))
    {
        return "e";
    }
    let Some((name, arguments, _)) = directive_head(fragment) else {
        return "";
    };
    if is_leaf(&name, arguments) {
        ""
    } else if block_opener(&name, arguments)
        .is_some_and(|(_, optional)| optional || !arguments.is_empty())
    {
        "o"
    } else if name.starts_with("end") {
        "c"
    } else {
        ""
    }
}

pub(super) struct Echo<'a> {
    open: &'static str,
    code: &'a str,
    close: &'static str,
}

impl<'a> Echo<'a> {
    pub fn parse(source: &'a str) -> Option<(Self, usize)> {
        let (open, close) = if source.starts_with("@{{") {
            ("@{{", "}}")
        } else if source.starts_with("{{") && !source.starts_with("{{--") {
            ("{{", "}}")
        } else if source.starts_with("{!!") {
            ("{!!", "!!}")
        } else {
            return None;
        };
        let tail = &source[open.len()..];
        let end = echo_end(tail, close)?;
        let code = &tail[..end];
        if open == "@{{"
            && !code.trim().is_empty()
            && Parser::new(&Allocator::default(), code, SourceType::mjs())
                .parse_expression()
                .is_err()
        {
            return None;
        }
        Some((Self { open, code, close }, open.len() + end + close.len()))
    }

    fn preview_width(&self, php: &PhpFormatter) -> usize {
        if self.code.is_empty() {
            return self.open.len() + self.close.len();
        }
        let formatted = (self.open != "@{{")
            .then(|| php.echo_at(self.code, "", "\n"))
            .flatten();
        let code = formatted.as_deref().unwrap_or_else(|| self.code.trim());
        let (first, rest) = split_line(code);
        self.open.len()
            + first.len()
            + if rest.is_empty() {
                self.close.len() + 2
            } else {
                1
            }
    }

    pub fn format(&self, engine: &Engine, indent: &str, newline: &str) -> Option<String> {
        let Self { open, code, close } = *self;
        if code.is_empty() {
            return Some(format!("{open}{close}"));
        }
        if open == "@{{" {
            return Some(engine.format_interpolation(code, indent).map_or_else(
                || format!("{open}{code}{close}"),
                |js| format!("{open} {js} {close}"),
            ));
        }
        let php = &engine.php;
        match php.echo_at(code, indent, newline) {
            Some(formatted) if formatted.is_empty() => Some(format!("{open} {close}")),
            Some(formatted) if formatted.starts_with(newline) => {
                Some(format!("{open}{formatted}{newline}{indent}{close}"))
            }
            Some(formatted) => Some(format!("{open} {formatted} {close}")),
            None if code.contains(['\r', '\n']) => None,
            None if php.no_syntax_check => Some(format!("{open} {} {close}", code.trim())),
            None => Some(format!("{open}{code}{close}")),
        }
    }
}

#[derive(Default)]
struct LiteralStrings {
    spans: Vec<(usize, usize)>,
}

impl<'a> Visit<'a> for LiteralStrings {
    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        if literal
            .value
            .as_str()
            .is_some_and(|value| value.contains(MARKER))
        {
            self.spans
                .push((literal.span.start as usize, literal.span.end as usize));
        }
    }
}
