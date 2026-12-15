use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentTarget, ExportDefaultDeclarationKind, Expression, ObjectExpression,
    ObjectPropertyKind, Statement,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashMap;
use rustywind_core::class_parser::parse_class;
use rustywind_core::pattern_sorter::PatternSorter;
use rustywind_core::{PlainClassList, RustyWind};
use serde::Deserialize;

use crate::format::{INLINE_MARKER, INLINE_MARKERS};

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
    id: usize,
    sorter: RustyWind,
    legacy: Option<LegacyOrder>,
}

static NEXT_SORTER_ID: AtomicUsize = AtomicUsize::new(0);
const SORTED_CACHE_CAPACITY: usize = 4096;
const MAX_CACHED_CLASS_LIST_BYTES: usize = 512;

thread_local! {
    // Templates repeat the same class lists, so remember each sorter's recent results.
    static SORTED: RefCell<(usize, FxHashMap<String, String>)> = RefCell::default();
}

struct LegacyOrder {
    pattern_sorter: PatternSorter,
    screens: HashMap<String, u64>,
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
            LegacyOrder {
                pattern_sorter: PatternSorter::new_with_tailwind_prefix(
                    sorter.tailwind_prefix.as_deref(),
                ),
                screens,
            }
        });
        Self {
            id: NEXT_SORTER_ID.fetch_add(1, Ordering::Relaxed),
            sorter,
            legacy,
        }
    }

    fn sort_static(&self, value: &str) -> String {
        if !value.contains(char::is_whitespace) {
            return value.to_owned();
        }
        if value.len() > MAX_CACHED_CLASS_LIST_BYTES {
            return self.sort_uncached(value);
        }
        SORTED.with_borrow_mut(|(sorter_id, sorted)| {
            if *sorter_id != self.id {
                *sorter_id = self.id;
                sorted.clear();
            }
            if let Some(hit) = sorted.get(value) {
                return hit.clone();
            }
            let result = self.sort_uncached(value);
            if sorted.len() >= SORTED_CACHE_CAPACITY {
                sorted.clear();
            }
            sorted.insert(value.to_owned(), result.clone());
            result
        })
    }

    fn sort_uncached(&self, value: &str) -> String {
        let Ok(list) = PlainClassList::parse(value) else {
            return value.to_owned();
        };
        let sorted = self.sorter.sort_class_list(list);
        let Some(legacy) = &self.legacy else {
            return sorted;
        };
        let Some(mut classes) = class_tokens(&sorted) else {
            return sorted;
        };
        classes.sort_by_cached_key(|class| {
            let utility = self
                .sorter
                .tailwind_prefix
                .as_deref()
                .and_then(|prefix| class.strip_prefix(prefix))
                .unwrap_or(class);
            if legacy.pattern_sorter.get_sort_key(class).is_none() {
                (0, 0)
            } else if utility == "container" {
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

    pub fn sort_class_list(&self, value: &str) -> String {
        if !INLINE_MARKERS.contains(value) {
            return self.sort_static(value);
        }
        let mut chunks = Vec::new();
        let mut run = Vec::new();
        let Some(tokens) = class_tokens(value) else {
            return value.to_owned();
        };
        let mut cursor = 0;
        while let Some(&token) = tokens.get(cursor) {
            if !token.contains(INLINE_MARKER) {
                run.push(token);
                cursor += 1;
                continue;
            }
            if !run.is_empty() {
                chunks.push(self.sort_static(&run.join(" ")));
                run.clear();
            }
            let end = if isolated_marker(token) == Some('o') {
                conditional_end(&tokens, cursor).unwrap_or(cursor + 1)
            } else {
                cursor + 1
            };
            chunks.push(tokens[cursor..end].join(" "));
            cursor = end;
        }
        if !run.is_empty() {
            chunks.push(self.sort_static(&run.join(" ")));
        }
        chunks.join(" ")
    }
}

// A space can occur inside a quoted arbitrary value. Let RustyWind decide
// when the current class is complete before applying Blade or legacy ordering.
fn class_tokens(value: &str) -> Option<Vec<&str>> {
    let mut tokens = Vec::new();
    let mut remaining = value.trim_ascii();
    while !remaining.is_empty() {
        let end = remaining
            .match_indices(|ch: char| ch.is_ascii_whitespace())
            .map(|(index, _)| index)
            .chain([remaining.len()])
            .find(|&end| PlainClassList::parse(&remaining[..end]).is_ok())?;
        tokens.push(&remaining[..end]);
        remaining = remaining[end..].trim_ascii_start();
    }
    Some(tokens)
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
        (!entry.key.is_computed() && entry.key.static_name().is_some_and(|key| key == name))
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
            if entry.key.is_computed() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_class_lists_are_sorted_without_caching() {
        let sorter = Sorter::new(None);
        let value = "md:block flex ".repeat(50);
        assert_eq!(sorter.sort_static(&value), sorter.sort_uncached(&value));
        SORTED.with_borrow(|(_, sorted)| assert!(!sorted.contains_key(&value)));
    }

    #[test]
    fn legacy_order_keeps_arbitrary_values_intact() {
        let sorter = Sorter::new(Some(Config::default()));
        let value = "lg:block md:content-['hello  world'] container flex";
        let sorted = sorter.sort_class_list(value);
        assert!(sorted.contains("content-['hello  world']"), "{sorted}");
        assert!(sorted.ends_with("lg:block"), "{sorted}");
        assert_eq!(sorter.sort_class_list(&sorted), sorted);
    }
}
