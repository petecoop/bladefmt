use crate::ast::grammar::{block_opener, is_leaf};
use crate::ast::inline::{Fragment, InlineChunk, InlinePart};
use crate::format::script::CodeFragment;
use crate::source::{self, Needle};

use oxc_formatter_json::JsonVariant;
use oxc_htmlish_parser::ast::Element;
use oxc_span::SourceType;
use std::fmt::Write as _;

mod layout;
mod protect;
mod restore;
mod validate;

pub(crate) const MARKER: &str = "bFmt_";
const STRING_PREFIX: &str = "__bFs";
const JSON_PREFIX: &str = "__bFj";
const ATTRIBUTE_PREFIX: &str = "__bladefmt_attribute_";

pub(crate) static MARKERS: Needle = Needle::new(MARKER);
static IGNORE_SUFFIX: Needle = Needle::new("-ignore");

pub(super) fn contains_marker(text: &str) -> bool {
    MARKERS.contains(text)
}

fn split_once_marker(text: &str) -> Option<(&str, &str)> {
    let offset = MARKERS.find(text)?;
    Some((&text[..offset], &text[offset + MARKER.len()..]))
}

fn has_ignore_marker(text: &str) -> bool {
    IGNORE_SUFFIX.contains(text)
        && ["bladefmt-ignore", "prettier-ignore", "oxfmt-ignore"]
            .iter()
            .any(|marker| source::contains(text, marker))
}

pub(super) struct InlineProjection<'parsed, 'a> {
    fragments: &'parsed [Fragment<'a>],
    padding: Vec<usize>,
    arguments_on_one_line: Vec<bool>,
    strings: Vec<Preserved>,
    json_directives: Vec<(String, String)>,
    attributes: Vec<Preserved>,
    script_escapes: Option<ScriptEscapes>,
    alpine: Vec<(usize, CodeFragment)>,
}

#[derive(Default)]
pub(super) struct ValidatedFragments {
    arguments_on_one_line: Vec<bool>,
    alpine: Vec<(usize, CodeFragment)>,
}

struct Preserved {
    marker: String,
    source: String,
    fragments: Vec<usize>,
    unquoted: bool,
    single_quoted: bool,
}

struct ScriptEscapes {
    fragments: Vec<usize>,
    count: usize,
}

#[derive(Clone, Copy)]
pub(super) enum Site {
    Text,
    TitleText,
    StyleValue,
    AttributeName,
    AttributeWithValue,
    QuotedValue,
    QuotedAlpineValue,
    QuotedDataValue,
    QuotedComponentBinding,
    ScriptExpression,
    ScriptString,
    ScriptTemplate,
    ScriptComment,
    ScriptBlock,
    JsonString,
    JsonValue,
}

impl<'parsed, 'a> InlineProjection<'parsed, 'a> {
    pub(super) fn new(fragments: &'parsed [Fragment<'a>]) -> Self {
        Self {
            fragments,
            padding: vec![0; fragments.len()],
            arguments_on_one_line: vec![false; fragments.len()],
            strings: Vec::new(),
            json_directives: Vec::new(),
            attributes: Vec::new(),
            script_escapes: None,
            alpine: Vec::new(),
        }
    }

    pub(super) fn write_chunk(&self, chunk: &InlineChunk<'_>, output: &mut String) {
        for part in &chunk.parts {
            match part {
                InlinePart::Text(text) => output.push_str(text),
                InlinePart::Blade(index) => {
                    let fragment = &self.fragments[*index];
                    let comment = comment_fragment(fragment);
                    if comment {
                        output.push_str("/*");
                    }
                    write!(output, "{MARKER}{}{index}_", marker_kind(fragment)).unwrap();
                    output.extend(std::iter::repeat_n('_', self.padding[*index]));
                    if comment {
                        output.push_str("*/");
                    }
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    pub fn has_echoes(&self) -> bool {
        self.fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::Echo(_)))
    }

    pub fn has_directives(&self) -> bool {
        self.fragments
            .iter()
            .any(|fragment| matches!(fragment, Fragment::Directive(_)))
    }

    pub fn use_validated(&mut self, mut validated: ValidatedFragments) {
        self.arguments_on_one_line = validated.arguments_on_one_line;
        validated.alpine.sort_unstable_by_key(|(index, _)| *index);
        self.alpine = validated.alpine;
    }

    /// Fragments that Alpine code validated like a script body.
    pub fn alpine_fragments(&self) -> &[(usize, CodeFragment)] {
        &self.alpine
    }
}

fn comment_fragment(fragment: &Fragment<'_>) -> bool {
    matches!(fragment, Fragment::Comment(_) | Fragment::ScriptPhp(_))
}

fn script_attribute<'a>(element: &Element<'_>, source: &'a str, name: &str) -> Option<&'a str> {
    element.attributes.iter().find_map(|attribute| {
        attribute
            .name
            .slice(source)
            .eq_ignore_ascii_case(name)
            .then_some(attribute.value?)
            .map(|value| value.span.slice(source))
    })
}

fn script_json_variant(element: &Element<'_>, source: &str) -> Option<JsonVariant> {
    if script_attribute(element, source, "src").is_some() {
        return None;
    }
    Some(match script_attribute(element, source, "lang") {
        Some("json") => JsonVariant::Json,
        Some("jsonc") => JsonVariant::Jsonc,
        Some("json5") => JsonVariant::Json5,
        None if script_attribute(element, source, "type").is_some_and(|kind| {
            kind.ends_with("json") || kind.ends_with("importmap") || kind == "speculationrules"
        }) =>
        {
            JsonVariant::Json
        }
        _ => return None,
    })
}

pub(super) fn script_type(
    element: &Element<'_>,
    source: &str,
    allow_src: bool,
) -> Option<SourceType> {
    let attribute = |name| script_attribute(element, source, name);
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

pub(crate) fn fragment_index(marker: &str) -> Option<(usize, &str)> {
    let (index, rest) = marker.split_once('_')?;
    let index = index.strip_prefix(['e', 'o', 'c']).unwrap_or(index);
    Some((index.parse().ok()?, rest))
}

fn marker_kind(fragment: &Fragment<'_>) -> &'static str {
    match fragment {
        Fragment::Echo(_) => "e",
        Fragment::Directive(directive) if !is_leaf(&directive.keyword, directive.arguments) => {
            let name = &directive.keyword;
            let arguments = directive.arguments;
            if block_opener(name, arguments).is_some_and(|spec| spec.accepts(arguments)) {
                "o"
            } else if name.starts_with("end") {
                "c"
            } else {
                ""
            }
        }
        _ => "",
    }
}
