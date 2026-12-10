use std::cmp::Ordering as CmpOrdering;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use memchr::memmem;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentTarget, ExportDefaultDeclarationKind, Expression, ObjectExpression,
    ObjectPropertyKind, Statement,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashMap;
use rustywind_core::class_parser::parse_class;
use rustywind_core::pattern_sorter::{PatternSorter, SortKey};
use rustywind_core::{PlainClassList, RustyWind};
use serde::Deserialize;

use crate::format::INLINE_MARKER;

static NEXT_SORTER_ID: AtomicU64 = AtomicU64::new(1);
static INLINE_MARKER_FINDER: LazyLock<memmem::Finder<'static>> =
    LazyLock::new(|| memmem::Finder::new(INLINE_MARKER));

const CLASS_CACHE_LIMIT: usize = 4096;
const TOKEN_CACHE_LIMIT: usize = 8192;

struct CachedTokenKey {
    sort_key: Option<SortKey>,
    legacy_rank: (u8, u64),
}

struct TokenCache {
    sorter_id: u64,
    index: FxHashMap<String, usize>,
    keys: Vec<CachedTokenKey>,
}

thread_local! {
    static CLASS_CACHE: RefCell<(u64, FxHashMap<String, String>)> =
        RefCell::new((0, FxHashMap::default()));
    static TOKEN_CACHE: RefCell<TokenCache> = RefCell::new(TokenCache {
        sorter_id: 0,
        index: FxHashMap::default(),
        keys: Vec::new(),
    });
}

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
    id: u64,
    sorter: RustyWind,
    pattern_sorter: PatternSorter,
    legacy: Option<LegacyOrder>,
}

struct LegacyOrder {
    screens: HashMap<String, u64>,
}

impl Sorter {
    pub fn new(config: Option<Config>) -> Self {
        let sorter = RustyWind {
            tailwind_prefix: config.as_ref().and_then(|options| options.prefix.clone()),
            ..RustyWind::default()
        };
        let pattern_sorter =
            PatternSorter::new_with_tailwind_prefix(sorter.tailwind_prefix.as_deref());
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
            LegacyOrder { screens }
        });
        Self {
            id: NEXT_SORTER_ID.fetch_add(1, Ordering::Relaxed),
            sorter,
            pattern_sorter,
            legacy,
        }
    }

    fn compute_token_key(&self, class: &str) -> CachedTokenKey {
        let sort_key = self.pattern_sorter.get_sort_key(class);
        let legacy_rank = match &self.legacy {
            None => (0, 0),
            Some(legacy) => {
                let utility = self
                    .sorter
                    .tailwind_prefix
                    .as_deref()
                    .and_then(|prefix| class.strip_prefix(prefix))
                    .unwrap_or(class);
                if sort_key.is_none() {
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
            }
        };
        CachedTokenKey {
            sort_key,
            legacy_rank,
        }
    }

    fn sort_static_uncached(&self, value: &str) -> String {
        let Ok(list) = PlainClassList::parse(value) else {
            return value.to_owned();
        };
        if self.sorter.tailwind_prefix.is_some() || has_whitespace_in_brackets(value) {
            return self.sort_static_fallback(list);
        }
        let has_legacy = self.legacy.is_some();
        TOKEN_CACHE.with_borrow_mut(|cache| {
            if cache.sorter_id != self.id || cache.keys.len() >= TOKEN_CACHE_LIMIT {
                cache.sorter_id = self.id;
                cache.index.clear();
                cache.keys.clear();
            }
            let mut indexed: Vec<(usize, &str)> = value
                .split_ascii_whitespace()
                .map(|class| {
                    let key_idx = if let Some(&idx) = cache.index.get(class) {
                        idx
                    } else {
                        let idx = cache.keys.len();
                        cache.keys.push(self.compute_token_key(class));
                        cache.index.insert(class.to_owned(), idx);
                        idx
                    };
                    (key_idx, class)
                })
                .collect();
            if indexed.len() <= 1 {
                return indexed.first().map_or_else(String::new, |(_, c)| (*c).to_owned());
            }
            let keys = &cache.keys;
            indexed.sort_by(|&(a_idx, a_class), &(b_idx, b_class)| {
                let a = &keys[a_idx];
                let b = &keys[b_idx];
                if has_legacy {
                    let legacy_cmp = a.legacy_rank.cmp(&b.legacy_rank);
                    if legacy_cmp != CmpOrdering::Equal {
                        return legacy_cmp;
                    }
                }
                compare_token_keys(a, a_class, b, b_class)
            });
            let mut out = String::with_capacity(value.len());
            let mut written: Vec<&str> = Vec::with_capacity(indexed.len());
            for (_, class) in indexed {
                if !is_ellipsis_class(class) && written.contains(&class) {
                    continue;
                }
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(class);
                written.push(class);
            }
            out
        })
    }

    fn sort_static_fallback(&self, list: PlainClassList<'_>) -> String {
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
            if self.pattern_sorter.get_sort_key(class).is_none() {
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

    fn sort_static(&self, value: &str) -> String {
        if is_single_ascii_token(value) {
            return value.to_owned();
        }
        CLASS_CACHE.with_borrow_mut(|(cached_id, map)| {
            if *cached_id != self.id {
                map.clear();
                *cached_id = self.id;
            }
            if let Some(sorted) = map.get(value) {
                return sorted.clone();
            }
            let sorted = self.sort_static_uncached(value);
            if map.len() >= CLASS_CACHE_LIMIT {
                map.clear();
            }
            map.insert(value.to_owned(), sorted.clone());
            sorted
        })
    }

    pub fn sort_class_list(&self, value: String) -> String {
        if value.is_empty() {
            return value;
        }
        if INLINE_MARKER_FINDER.find(value.as_bytes()).is_none() {
            if is_single_ascii_token(&value) {
                return value;
            }
            return self.sort_static(&value);
        }
        let mut chunks = Vec::new();
        let mut run = Vec::new();
        let tokens: Vec<_> = value.split_ascii_whitespace().collect();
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

fn is_single_ascii_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte > b' ' && byte < 0x7f)
}

fn is_ellipsis_class(class: &str) -> bool {
    class == "..." || class == "…"
}

fn has_whitespace_in_brackets(value: &str) -> bool {
    let bytes = value.as_bytes();
    if memchr::memchr(b'[', bytes).is_none() {
        return false;
    }
    let mut depth = 0u32;
    for &byte in bytes {
        match byte {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b if depth > 0 && b.is_ascii_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn compare_token_keys(
    a: &CachedTokenKey,
    a_class: &str,
    b: &CachedTokenKey,
    b_class: &str,
) -> CmpOrdering {
    match (&a.sort_key, &b.sort_key) {
        (Some(ka), Some(kb)) => ka.cmp(kb),
        (Some(_), None) if is_ellipsis_class(b_class) => CmpOrdering::Less,
        (Some(_), None) => CmpOrdering::Greater,
        (None, Some(_)) if is_ellipsis_class(a_class) => CmpOrdering::Greater,
        (None, Some(_)) => CmpOrdering::Less,
        (None, None) => match (is_ellipsis_class(a_class), is_ellipsis_class(b_class)) {
            (true, false) => CmpOrdering::Greater,
            (false, true) => CmpOrdering::Less,
            _ => CmpOrdering::Equal,
        },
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
