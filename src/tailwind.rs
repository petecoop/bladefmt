use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentTarget, ExportDefaultDeclarationKind, Expression, ObjectExpression,
    ObjectPropertyKind, Statement,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustywind_core::class_parser::parse_class;
use rustywind_core::pattern_sorter::PatternSorter;
use rustywind_core::{PlainClassList, RustyWind};
use serde::Deserialize;

use crate::format::INLINE_MARKER;

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    prefix: Option<String>,
    theme: Theme,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Theme {
    screens: HashMap<String, Screen>,
    extend: Option<Box<Theme>>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Screen {
    Width(String),
    Range { min: Option<String> },
}

pub struct Sorter {
    sorter: RustyWind,
    legacy: Option<LegacyOrder>,
}

struct LegacyOrder {
    screens: HashMap<String, u64>,
    keys: PatternSorter,
}

impl Sorter {
    pub fn new(config: Option<Config>) -> Self {
        let sorter = RustyWind {
            tailwind_prefix: config.as_ref().and_then(|options| options.prefix.clone()),
            ..RustyWind::default()
        };
        let legacy = config.map(|options| {
            let mut screens = HashMap::from([
                ("sm".to_owned(), 640_f64.to_bits()),
                ("md".to_owned(), 768_f64.to_bits()),
                ("lg".to_owned(), 1024_f64.to_bits()),
                ("xl".to_owned(), 1280_f64.to_bits()),
                ("2xl".to_owned(), 1536_f64.to_bits()),
            ]);
            for (name, screen) in options.theme.screens.into_iter().chain(
                options
                    .theme
                    .extend
                    .into_iter()
                    .flat_map(|theme| theme.screens),
            ) {
                let width = match screen {
                    Screen::Width(width) => Some(width),
                    Screen::Range { min } => min,
                };
                if let Some(width) = width.as_deref().and_then(screen_width) {
                    screens.insert(name, width.to_bits());
                }
            }
            let keys = PatternSorter::new_with_tailwind_prefix(sorter.tailwind_prefix.as_deref());
            LegacyOrder { screens, keys }
        });
        Self { sorter, legacy }
    }

    fn sort_static(&self, value: &str) -> String {
        let Ok(list) = PlainClassList::parse(value) else {
            return value.to_owned();
        };
        let sorted = self.sorter.sort_class_list(list);
        let Some(legacy) = &self.legacy else {
            return sorted;
        };
        let mut classes: Vec<_> = sorted.split_ascii_whitespace().collect();
        classes.sort_by_cached_key(|class| {
            let utility = self
                .sorter
                .tailwind_prefix
                .as_deref()
                .and_then(|prefix| class.strip_prefix(prefix))
                .unwrap_or(class);
            if legacy.keys.get_sort_key(class).is_none() {
                (0, 0)
            } else if utility == "container" {
                // Tailwind v3 emits container before utilities.
                (1, 0)
            } else if let Some(width) = parse_class(utility).and_then(|candidate| {
                candidate
                    .variants
                    .into_iter()
                    .filter_map(|name| legacy.screens.get(name))
                    .max()
            }) {
                (3, *width)
            } else {
                (2, 0)
            }
        });
        classes.join(" ")
    }

    pub fn sort_class_list(&self, value: String) -> String {
        if !value.contains(INLINE_MARKER) {
            return self.sort_static(&value);
        }
        // A complete expression or conditional can move as an opaque class
        // token. A marker joined to static text must stay where it is.
        let mut chunks = Vec::new();
        let mut run = Vec::new();
        let mut groups = HashMap::new();
        let tokens: Vec<_> = value.split_ascii_whitespace().collect();
        let mut cursor = 0;
        while let Some(&token) = tokens.get(cursor) {
            let kind = isolated_marker(token);
            if kind == Some('o')
                && let Some(end) = conditional_end(&tokens, cursor)
            {
                groups.insert(token, tokens[cursor..end].join(" "));
                run.push(token);
                cursor = end;
                continue;
            }
            if token.contains(INLINE_MARKER) && kind != Some('e') {
                if !run.is_empty() {
                    chunks.push(self.sort_static(&run.join(" ")));
                    run.clear();
                }
                chunks.push(token.to_owned());
            } else {
                run.push(token);
            }
            cursor += 1;
        }
        if !run.is_empty() {
            chunks.push(self.sort_static(&run.join(" ")));
        }
        let sorted = chunks.join(" ");
        if groups.is_empty() {
            sorted
        } else {
            sorted
                .split_ascii_whitespace()
                .map(|token| groups.get(token).map_or(token, String::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

fn isolated_marker(token: &str) -> Option<char> {
    let token = token.strip_prefix(INLINE_MARKER)?;
    let (prefix, suffix) = token.split_once('_')?;
    let kind = prefix.chars().next()?;
    (matches!(kind, 'e' | 'o' | 'c')
        && prefix.len() > 1
        && prefix[1..].bytes().all(|byte| byte.is_ascii_digit())
        && suffix.bytes().all(|byte| byte == b'_'))
    .then_some(kind)
}

fn conditional_end(tokens: &[&str], start: usize) -> Option<usize> {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        match isolated_marker(token) {
            Some('o') => depth += 1,
            Some('c') => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            None if token.contains(INLINE_MARKER) => return None,
            _ => {}
        }
    }
    None
}

fn screen_width(value: &str) -> Option<f64> {
    let (number, multiplier) = if let Some(value) = value.strip_suffix("px") {
        (value, 1.0)
    } else if let Some(value) = value
        .strip_suffix("rem")
        .or_else(|| value.strip_suffix("em"))
    {
        (value, 16.0)
    } else if value == "0" {
        (value, 1.0)
    } else {
        return None;
    };
    let width = number.parse::<f64>().ok()? * multiplier;
    (width.is_finite() && width >= 0.0).then_some(width.abs())
}

impl Config {
    pub fn find(source: &Path) -> io::Result<Option<Self>> {
        let source = std::path::absolute(source)?;
        for directory in source.ancestors().skip(1) {
            for name in [
                "tailwind.config.js",
                "tailwind.config.cjs",
                "tailwind.config.mjs",
                "tailwind.config.json",
            ] {
                let path = directory.join(name);
                if path.try_exists()? {
                    return match Self::from_path(&path) {
                        // Automatically discovered configs can contain executable JavaScript.
                        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(None),
                        result => result.map(Some),
                    };
                }
            }
        }
        Ok(None)
    }

    pub fn from_path(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let options = if path.extension().and_then(|name| name.to_str()) == Some("json") {
            serde_json::from_str(&text).ok()
        } else {
            Self::from_javascript(&text)
        };
        options.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: expected a static Tailwind config object",
                    path.display()
                ),
            )
        })
    }

    fn from_javascript(source: &str) -> Option<Self> {
        let arena = Allocator::default();
        let parsed = Parser::new(&arena, source, SourceType::mjs()).parse();
        if !parsed.diagnostics.is_empty() {
            return None;
        }
        let object = parsed.program.body.iter().find_map(|statement| match statement {
            Statement::ExportDefaultDeclaration(statement) => {
                if let ExportDefaultDeclarationKind::ObjectExpression(object) = &statement.declaration {
                    Some(object.as_ref())
                } else {
                    None
                }
            }
            Statement::ExpressionStatement(statement) => {
                let Expression::AssignmentExpression(assignment) = &statement.expression else {
                    return None;
                };
                let AssignmentTarget::StaticMemberExpression(left) = &assignment.left else {
                    return None;
                };
                if left.property.name != "exports"
                    || !matches!(&left.object, Expression::Identifier(object) if object.name == "module")
                {
                    return None;
                }
                object_expression(&assignment.right)
            }
            _ => None,
        })?;
        let prefix = property(object, "prefix")
            .and_then(string_literal)
            .map(str::to_owned);
        let theme = property(object, "theme")
            .and_then(object_expression)
            .map_or_else(Theme::default, |theme| {
                let screens = screen_properties(theme);
                let extend = property(theme, "extend")
                    .and_then(object_expression)
                    .map(|extend| {
                        Box::new(Theme {
                            screens: screen_properties(extend),
                            extend: None,
                        })
                    });
                Theme { screens, extend }
            });
        Some(Self { prefix, theme })
    }
}

fn object_expression<'a, 'b>(value: &'b Expression<'a>) -> Option<&'b ObjectExpression<'a>> {
    match value {
        Expression::ObjectExpression(object) => Some(object.as_ref()),
        _ => None,
    }
}

fn string_literal<'a>(value: &Expression<'a>) -> Option<&'a str> {
    match value {
        Expression::StringLiteral(string) => string.value.as_str(),
        _ => None,
    }
}

fn property<'a, 'b>(object: &'b ObjectExpression<'a>, name: &str) -> Option<&'b Expression<'a>> {
    object.properties.iter().rev().find_map(|entry| {
        let ObjectPropertyKind::ObjectProperty(entry) = entry else {
            return None;
        };
        (!entry.computed && entry.key.static_name().is_some_and(|key| key == name))
            .then_some(&entry.value)
    })
}

fn screen_properties(theme: &ObjectExpression<'_>) -> HashMap<String, Screen> {
    property(theme, "screens")
        .and_then(object_expression)
        .into_iter()
        .flat_map(|screens| screens.properties.iter())
        .filter_map(|entry| {
            let ObjectPropertyKind::ObjectProperty(entry) = entry else {
                return None;
            };
            if entry.computed {
                return None;
            }
            let width = string_literal(&entry.value).or_else(|| {
                property(object_expression(&entry.value)?, "min").and_then(string_literal)
            })?;
            Some((
                entry.key.static_name()?.into_cow_str()?.into_owned(),
                Screen::Width(width.to_owned()),
            ))
        })
        .collect()
}
