use std::borrow::Cow;
use std::collections::HashSet;

use oxc_allocator::Allocator;
use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_htmlish_parser::{Dialect, Parser, ast::NodeKind};
use regex::RegexSet;
use serde::Deserialize;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortHtmlAttributes {
    #[default]
    None,
    Alphabetical,
    Idiomatic,
    CodeGuide,
    Custom,
}

#[derive(Clone)]
pub enum AttributeOrder {
    AsWritten,
    Alphabetical,
    Priority(RegexSet),
}

impl SortHtmlAttributes {
    pub fn compile(self, custom: Option<Vec<String>>) -> Result<AttributeOrder, String> {
        let patterns: &[&str] = match self {
            Self::None => return Ok(AttributeOrder::AsWritten),
            Self::Alphabetical => return Ok(AttributeOrder::Alphabetical),
            Self::Idiomatic => &["class", "id", "data-.+"],
            Self::CodeGuide => &[
                "class", "id", "name", "data-.+", "ng-.+", "src", "for", "type", "href", "value",
                "values", "title", "alt", "role", "aria-.+", "tabindex", "style",
            ],
            Self::Custom => {
                let custom =
                    custom.ok_or("customHtmlAttributesOrder is required for custom sorting")?;
                return compile_priority(custom.iter().map(String::as_str));
            }
        };
        compile_priority(patterns.iter().copied())
    }
}

fn compile_priority<'a>(patterns: impl Iterator<Item = &'a str>) -> Result<AttributeOrder, String> {
    RegexSet::new(patterns.map(|pattern| format!("^(?:{pattern})")))
        .map(AttributeOrder::Priority)
        .map_err(|error| error.to_string())
}

impl AttributeOrder {
    pub fn apply<'a>(&self, source: &'a str) -> Cow<'a, str> {
        if matches!(self, Self::AsWritten)
            || source.contains("prettier-ignore")
            || source.contains("oxfmt-ignore")
            || parse_front_matter(split_bom(source).1).is_some()
        {
            return Cow::Borrowed(source);
        }

        let allocator = Allocator::default();
        let Ok(root) = Parser::new(&allocator, source, Dialect::Html).parse() else {
            return Cow::Borrowed(source);
        };
        let mut output = String::new();
        let mut copied = 0;
        for node in &root.nodes {
            let NodeKind::Element(element) = &node.kind else {
                continue;
            };
            if element.attributes.len() < 2 {
                continue;
            }
            // Duplicate attributes may change meaning if their order changes.
            let mut names = HashSet::with_capacity(element.attributes.len());
            if element.attributes.iter().any(|attribute| {
                let name = attribute.name.slice(source);
                name.contains(crate::format::INLINE_MARKER)
                    || !names.insert(name.to_ascii_lowercase())
            }) {
                continue;
            }
            let mut sorted: Vec<_> = element.attributes.iter().collect();
            match self {
                Self::AsWritten => unreachable!(),
                Self::Alphabetical => {
                    sorted.sort_by_key(|attribute| attribute.name.slice(source));
                }
                Self::Priority(patterns) => {
                    sorted.sort_by_cached_key(|attribute| {
                        patterns
                            .matches(attribute.name.slice(source))
                            .iter()
                            .next()
                            .unwrap_or(patterns.len())
                    });
                }
            }
            for (original, sorted) in element.attributes.iter().zip(sorted) {
                if original.name == sorted.name {
                    continue;
                }
                let span = original.span();
                output.push_str(&source[copied..span.start as usize]);
                output.push_str(sorted.span().slice(source));
                copied = span.end as usize;
            }
        }
        if copied == 0 {
            Cow::Borrowed(source)
        } else {
            output.push_str(&source[copied..]);
            Cow::Owned(output)
        }
    }
}

// Oxc handles the normal forced layout for two or more attributes. A custom
// threshold can also select start tags that Oxc chose to keep on one line.
pub fn expand_attributes(
    source: &str,
    minimum: usize,
    indent: &str,
    bracket_same_line: bool,
) -> Option<String> {
    if source.contains("prettier-ignore")
        || source.contains("oxfmt-ignore")
        || parse_front_matter(split_bom(source).1).is_some()
    {
        return None;
    }
    let allocator = Allocator::default();
    let root = Parser::new(&allocator, source, Dialect::Html)
        .parse()
        .ok()?;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else if source.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    let mut output = String::new();
    let mut copied = 0;
    for node in &root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        if element.attributes.len() < minimum
            || (element.attributes.len() == 1
                && matches!(element.key, "script" | "style" | "pre" | "textarea"))
            || element.start_tag.slice(source).contains(['\r', '\n'])
        {
            continue;
        }
        let tag_start = element.start_tag.start as usize;
        let line = source[..tag_start].rsplit(['\r', '\n']).next()?;
        let leading = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        output.push_str(&source[copied..element.name.end as usize]);
        for attribute in &element.attributes {
            output.push_str(newline);
            output.push_str(leading);
            output.push_str(indent);
            output.push_str(attribute.span().slice(source));
        }
        if !bracket_same_line {
            output.push_str(newline);
            output.push_str(leading);
        } else if element.self_closing {
            output.push(' ');
        }
        output.push_str(if element.self_closing { "/>" } else { ">" });
        copied = element.start_tag.end as usize;
    }
    if copied == 0 {
        return None;
    }
    output.push_str(&source[copied..]);
    Some(output)
}

pub fn align_attributes(
    source: &str,
    minimum: usize,
    force: bool,
    width: usize,
    tab_width: usize,
) -> Option<String> {
    if source.contains("prettier-ignore")
        || source.contains("oxfmt-ignore")
        || parse_front_matter(split_bom(source).1).is_some()
    {
        return None;
    }
    let allocator = Allocator::default();
    let root = Parser::new(&allocator, source, Dialect::Html)
        .parse()
        .ok()?;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else if source.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    let columns = |text: &str| {
        text.chars().fold(0, |column, character| {
            if character == '\t' {
                column + tab_width - column % tab_width
            } else {
                column + 1
            }
        })
    };
    let mut output = String::new();
    let mut copied = 0;
    for node in &root.nodes {
        let NodeKind::Element(element) = &node.kind else {
            continue;
        };
        if element.attributes.len() < minimum
            || element
                .attributes
                .iter()
                .any(|attribute| attribute.span().slice(source).contains(['\r', '\n']))
        {
            continue;
        }
        let name_end = element.name.end as usize;
        let prefix = source[..name_end].rsplit(['\r', '\n']).next()?;
        let aligned_column = columns(prefix) + 1;
        let indentation = prefix.trim_start_matches([' ', '\t']);
        let indentation = &prefix[..prefix.len() - indentation.len()];
        let alignment = " ".repeat(aligned_column - columns(indentation));
        let close = if element.self_closing { " />" } else { ">" };

        output.push_str(&source[copied..name_end]);
        let mut column = aligned_column - 1;
        for (index, attribute) in element.attributes.iter().enumerate() {
            let attribute = attribute.span().slice(source);
            let length = columns(attribute);
            let closing_width = if index + 1 == element.attributes.len() {
                close.len()
            } else {
                0
            };
            if index > 0 && (force || column + 1 + length + closing_width > width) {
                output.push_str(newline);
                output.push_str(indentation);
                output.push_str(&alignment);
                column = aligned_column;
            } else {
                output.push(' ');
                column += 1;
            }
            output.push_str(attribute);
            column += length;
        }
        output.push_str(close);
        copied = element.start_tag.end as usize;
    }
    if copied == 0 {
        return None;
    }
    output.push_str(&source[copied..]);
    Some(output)
}
