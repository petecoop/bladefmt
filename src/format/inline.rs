use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ObjectProperty};
use oxc_ast_visit::{Visit, walk};
use oxc_htmlish_parser::ast::{Element, NodeKind, Quote, Root};
use oxc_parser::Parser;
use oxc_span::SourceType;

use super::{
    condition_end, has_blade_syntax, is_component, is_leaf, normal_html_context, split_directive,
    split_line,
};
use crate::php::{PhpFormatter, block_end};

pub(super) const MARKER: &str = "bladefmt_inline_";

#[derive(Default)]
pub(super) struct InlineProjection<'a> {
    fragments: Vec<Fragment<'a>>,
}

enum Fragment<'a> {
    Echo(String),
    RawPhp(String),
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
    AttributeName,
    QuotedValue,
    QuotedDataValue,
    QuotedComponentBinding,
    ScriptExpression,
}

impl<'a> InlineProjection<'a> {
    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    pub fn project_line(
        &mut self,
        mut source: &'a str,
        php: &PhpFormatter,
    ) -> Option<(String, &'a str)> {
        let mut html = String::new();
        loop {
            let (line, next_line) = split_line(source);
            let Some(start) = ["{{", "{!!", "<?=", "@"]
                .into_iter()
                .filter_map(|opening| {
                    line.match_indices(opening)
                        .find(|(index, _)| {
                            opening != "@"
                                || line.as_bytes().get(index + 1).is_some_and(|byte| {
                                    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'@')
                                })
                        })
                        .map(|(index, _)| index)
                })
                .min()
            else {
                if has_blade_syntax(line) || html.is_empty() {
                    return None;
                }
                html.push_str(line);
                return Some((html, next_line));
            };
            let (before, fragment) = line.split_at(start);
            if has_blade_syntax(before) || before.ends_with('@') || fragment.starts_with("{{--") {
                return None;
            }
            html.push_str(before);
            let marker = format!("{MARKER}{}_", self.fragments.len());
            html.push_str(&marker);
            let (replacement, len) = if fragment.starts_with('@') {
                let directive = &source[start..];
                let (name, arguments) = split_directive(directive)?;
                let prefix = &directive[..directive.len() - arguments.len()];
                let name = name.to_ascii_lowercase();
                let arguments = &arguments[..condition_end(arguments)?];
                if (!is_leaf(&name, arguments) && name != "env") || prefix.contains(['\r', '\n']) {
                    return None;
                }
                let preview = php.arguments(&name, arguments, "", "\n")?;
                let (first_line, _) = split_line(&preview);
                let padding = (prefix.len() + first_line.len()).saturating_sub(marker.len());
                html.extend(std::iter::repeat_n('_', padding));
                let len = prefix.len() + arguments.len();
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
            } else if let Some(code) = fragment.strip_prefix("<?=") {
                let end = block_end(code, false)? + 5;
                (Fragment::RawPhp(fragment.get(..end)?.to_owned()), end)
            } else {
                let (open, code, close, len) = echo(&source[start..])?;
                (Fragment::Echo(format_echo(open, code, close, php)?), len)
            };
            self.fragments.push(replacement);
            source = &source[start + len..];
        }
    }

    pub fn validate(&self, root: &Root<'_>, source: &str, prefixes: &[String]) -> bool {
        let mut found = vec![false; self.fragments.len()];
        for node in &root.nodes {
            match &node.kind {
                NodeKind::Text(_) => {
                    let text = node.span.slice(source);
                    if !text.contains(MARKER) {
                        continue;
                    }
                    let parent = node.parent.unwrap();
                    let script_type = match &root[parent].kind {
                        NodeKind::Element(element) if element.key == "script" => {
                            script_type(element, source)
                        }
                        _ => None,
                    };
                    let valid = if let Some(script_type) = script_type {
                        self.validate_script(text, script_type, &mut found)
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
                    for attribute in &element.attributes {
                        let name = attribute.name.slice(source);
                        if !self.record_fragments(name, Site::AttributeName, &mut found, || {
                            attribute.value.is_none()
                                && normal_html_context(root, node.parent.unwrap(), true)
                        }) {
                            return false;
                        }
                        if let Some(value) = attribute.value
                            && !self.record_fragments(
                                value.span.slice(source),
                                if name == "x-data" && value.quote == Quote::Double {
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
                                || {
                                    value.quote != Quote::None
                                        && normal_html_context(root, node.parent.unwrap(), true)
                                },
                            )
                        {
                            return false;
                        }
                    }
                }
                _ => {}
            }
        }
        found.into_iter().all(|present| present)
    }

    pub fn restore(&self, mut html: &str, php: &PhpFormatter, newline: &str) -> Option<String> {
        let mut blade = String::with_capacity(html.len());
        let mut found = vec![false; self.fragments.len()];
        while let Some((before, marker)) = html.split_once(MARKER) {
            let (index, rest) = fragment_index(marker)?;
            if std::mem::replace(found.get_mut(index)?, true) {
                return None;
            }
            blade.push_str(before);
            html = rest;
            match &self.fragments[index] {
                Fragment::Echo(value) | Fragment::RawPhp(value) => blade.push_str(value),
                Fragment::Directive {
                    prefix,
                    name,
                    arguments,
                    padding,
                    ..
                } => {
                    let line = blade.rsplit(['\r', '\n']).next()?;
                    let indent = line.trim_start_matches([' ', '\t']);
                    let indent = &line[..line.len() - indent.len()];
                    let formatted = php.arguments(name, arguments, indent, newline)?;
                    if name == "env" && formatted.contains(['"', '\r', '\n']) {
                        return None;
                    }
                    blade.push_str(prefix);
                    blade.push_str(&formatted);
                    let (filler, remaining) = rest.split_at_checked(*padding)?;
                    if !filler.bytes().all(|byte| byte == b'_') {
                        return None;
                    }
                    html = remaining;
                }
            }
        }
        if found.into_iter().any(|present| !present) {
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
        // There must be one full identifier expression for each marker,
        // including markers the JS parser sees as string or comment content.
        visitor.markers.len() == source.matches(MARKER).count()
            && visitor
                .markers
                .into_iter()
                .all(|marker| self.record_fragments(marker, Site::ScriptExpression, found, || true))
    }

    fn record_fragments(
        &self,
        text: &str,
        site: Site,
        found: &mut [bool],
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
                    Fragment::Echo(_) | Fragment::RawPhp(_),
                    Site::Text
                    | Site::QuotedValue
                    | Site::QuotedDataValue
                    | Site::QuotedComponentBinding,
                ) => true,
                (Fragment::Echo(_), Site::ScriptExpression) => {
                    text.starts_with(MARKER) && rest.is_empty()
                }
                (Fragment::Directive { name, .. }, Site::Text) => name != "env",
                (Fragment::Directive { name, padding, .. }, Site::QuotedComponentBinding) => {
                    name == "env" && text.starts_with(MARKER) && rest.len() == *padding
                }
                (
                    Fragment::Directive { name, padding, .. },
                    Site::ScriptExpression | Site::QuotedDataValue,
                ) => {
                    is_script_directive(name) && text.starts_with(MARKER) && rest.len() == *padding
                }
                (
                    Fragment::Directive {
                        at_attribute: true,
                        padding,
                        ..
                    },
                    Site::AttributeName,
                ) => text.starts_with(MARKER) && rest.len() == *padding,
                _ => false,
            };
            if !supported || !allowed() || std::mem::replace(present, true) {
                return false;
            }
        }
        true
    }
}

#[derive(Default)]
struct ScriptExpressions<'a> {
    markers: Vec<&'a str>,
}

impl<'a> Visit<'a> for ScriptExpressions<'a> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if let Expression::Identifier(identifier) = expression
            && identifier.name.starts_with(MARKER)
        {
            self.markers.push(identifier.name.as_str());
        }
        walk::walk_expression(self, expression);
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if !property.shorthand {
            walk::walk_object_property(self, property);
        }
    }
}

fn script_type(element: &Element<'_>, source: &str) -> Option<SourceType> {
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
    if attribute("src").is_some() {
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

fn is_attribute_directive(name: &str) -> bool {
    matches!(
        name,
        "class" | "style" | "checked" | "selected" | "disabled" | "readonly" | "required"
    )
}

fn is_script_directive(name: &str) -> bool {
    matches!(name, "js" | "json")
}

pub(super) fn starts_inline_directive(source: &str) -> bool {
    split_directive(source).is_some_and(|(name, _)| {
        let name = name.to_ascii_lowercase();
        is_attribute_directive(&name) || is_script_directive(&name)
    })
}

fn fragment_index(marker: &str) -> Option<(usize, &str)> {
    let (index, rest) = marker.split_once('_')?;
    Some((index.parse().ok()?, rest))
}

pub(super) fn echo(source: &str) -> Option<(&'static str, &str, &'static str, usize)> {
    let (open, close) = if source.starts_with("{{") && !source.starts_with("{{--") {
        ("{{", "}}")
    } else if source.starts_with("{!!") {
        ("{!!", "!!}")
    } else {
        return None;
    };
    let tail = source.strip_prefix(open)?;
    let end = tail.find(close)?;
    Some((open, &tail[..end], close, open.len() + end + close.len()))
}

pub(super) fn format_echo(
    open: &str,
    code: &str,
    close: &str,
    php: &PhpFormatter,
) -> Option<String> {
    if code.is_empty() {
        return Some(format!("{open}{close}"));
    }
    match php.echo(code) {
        Some(formatted) if formatted.is_empty() => Some(format!("{open} {close}")),
        Some(formatted) => Some(format!("{open} {formatted} {close}")),
        None if code.contains(['\r', '\n']) => None,
        None if php.no_syntax_check => Some(format!("{open} {} {close}", code.trim())),
        None => Some(format!("{open}{code}{close}")),
    }
}
