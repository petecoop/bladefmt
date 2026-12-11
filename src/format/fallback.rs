use std::cell::RefCell;

use std::io;
use std::rc::Rc;

use oxc_allocator::Allocator;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    FormatResult, SkipReason, component, dynamic_tags, format_template, html_repair, paired_tags,
    raw_markup,
};
use crate::engine::Engine;

#[derive(Clone, Copy)]
enum Kind {
    RawMarkup,
    SlotTags,
    DynamicTags,
    PairedTags,
    RestartedTags,
    QuotedBindings,
    HtmlRepair,
}

const KINDS: [Kind; 7] = [
    Kind::RawMarkup,
    Kind::SlotTags,
    Kind::DynamicTags,
    Kind::PairedTags,
    Kind::RestartedTags,
    Kind::QuotedBindings,
    Kind::HtmlRepair,
];

enum Projection<'a> {
    RawMarkup(raw_markup::Projection<'a>),
    SlotTags(component::SlotTags<'a>),
    DynamicTags(dynamic_tags::Projection),
    PairedTags(paired_tags::Projection<'a>),
    QuotedBindings(component::QuotedBindings<'a>),
    HtmlRepair(html_repair::Projection),
}

impl Kind {
    fn project<'a>(self, source: &'a str, engine: &Engine) -> Option<Projection<'a>> {
        match self {
            Self::RawMarkup => {
                raw_markup::Projection::from_source(source).map(Projection::RawMarkup)
            }
            Self::SlotTags => component::SlotTags::project(source).map(Projection::SlotTags),
            Self::DynamicTags => {
                dynamic_tags::Projection::project(source, engine).map(Projection::DynamicTags)
            }
            Self::PairedTags => paired_tags::project(source).map(Projection::PairedTags),
            Self::RestartedTags => paired_tags::restart(source).map(Projection::PairedTags),
            Self::QuotedBindings => {
                component::QuotedBindings::project(source, engine).map(Projection::QuotedBindings)
            }
            Self::HtmlRepair => {
                html_repair::Projection::project(source).map(Projection::HtmlRepair)
            }
        }
    }
}

impl Projection<'_> {
    fn source(&self) -> &str {
        match self {
            Self::RawMarkup(projection) => &projection.source,
            Self::SlotTags(projection) => &projection.source,
            Self::DynamicTags(projection) => &projection.source,
            Self::PairedTags(projection) => &projection.source,
            Self::QuotedBindings(projection) => &projection.source,
            Self::HtmlRepair(projection) => &projection.source,
        }
    }

    fn restore(&self, formatted: &str) -> Option<String> {
        match self {
            Self::RawMarkup(projection) => projection.restore(formatted),
            Self::SlotTags(projection) => projection.restore(formatted),
            Self::DynamicTags(projection) => projection.restore(formatted),
            Self::PairedTags(projection) => projection.restore(formatted),
            Self::QuotedBindings(projection) => projection.restore(formatted),
            Self::HtmlRepair(projection) => projection.restore(formatted),
        }
    }
}

/// Format through the fallback projections, or explain the furthest failure.
pub(super) fn format(
    source: &str,
    engine: &Engine,
    reason: SkipReason,
) -> io::Result<FormatResult> {
    let arena = Allocator::default();
    let search = Search {
        engine,
        arena: &arena,
        original: source,
        projections: RefCell::default(),
        tried: RefCell::default(),
        furthest: RefCell::new(reason),
    };
    // Try each original fallback before combining them. A structural repair
    // can make a second projection possible, such as masking a <pre> body
    // once a named slot's tags match.
    for count in 1..=KINDS.len() {
        if let Some(formatted) = search.run(source, count, [false; KINDS.len()], &Some)? {
            return Ok(FormatResult::Formatted(formatted));
        }
    }
    Ok(FormatResult::Skipped(search.furthest.into_inner()))
}

struct Projected<'a> {
    projection: Projection<'a>,
    source: &'a str,
}

type CachedProjection<'a> = Option<Rc<Projected<'a>>>;

// Deeper passes revisit the same projections, so build each one once.
struct Search<'a> {
    engine: &'a Engine,
    arena: &'a Allocator,
    original: &'a str,
    furthest: RefCell<SkipReason>,
    projections: RefCell<FxHashMap<(usize, &'a str), CachedProjection<'a>>>,
    tried: RefCell<FxHashSet<&'a str>>,
}

impl<'a> Search<'a> {
    fn project(&self, index: usize, source: &'a str) -> Option<Rc<Projected<'a>>> {
        if let Some(cached) = self.projections.borrow().get(&(index, source)) {
            return cached.clone();
        }
        let projected = KINDS[index].project(source, self.engine).map(|projection| {
            Rc::new(Projected {
                source: self.arena.alloc_str(projection.source()),
                projection,
            })
        });
        self.projections
            .borrow_mut()
            .insert((index, source), projected.clone());
        projected
    }

    // A projection that fails later in the file has repaired everything before
    // that point, so its reason names the construct that actually blocks formatting.
    fn record_failure(&self, projected: &str, reason: SkipReason) {
        let Some(line) = reason
            .line
            .and_then(|line| original_line(self.original, projected, line))
        else {
            return;
        };
        let mut furthest = self.furthest.borrow_mut();
        if furthest.line.is_none_or(|furthest| line > furthest) {
            *furthest = SkipReason::new(reason.message, Some(line));
        }
    }

    fn run(
        &self,
        source: &'a str,
        count: usize,
        used: [bool; KINDS.len()],
        restore: &dyn Fn(String) -> Option<String>,
    ) -> io::Result<Option<String>> {
        if count == 0 {
            if !self.tried.borrow_mut().insert(source) {
                return Ok(None);
            }
            return match format_template(source, self.engine)? {
                FormatResult::Formatted(formatted) => Ok(restore(formatted)),
                FormatResult::Skipped(reason) => {
                    self.record_failure(source, reason);
                    Ok(None)
                }
            };
        }

        for index in 0..KINDS.len() {
            if used[index] {
                continue;
            }
            let Some(projected) = self.project(index, source) else {
                continue;
            };
            let mut used = used;
            used[index] = true;
            let restore = |formatted: String| restore(projected.projection.restore(&formatted)?);
            if let Some(formatted) = self.run(projected.source, count - 1, used, &restore)? {
                return Ok(Some(formatted));
            }
        }
        Ok(None)
    }
}

// Projections can add or remove lines, so locate the failing line by its text.
fn original_line(original: &str, projected: &str, line: usize) -> Option<usize> {
    let text = projected.lines().nth(line.checked_sub(1)?)?.trim();
    if text.is_empty() {
        return None;
    }
    original
        .lines()
        .enumerate()
        .filter(|(_, candidate)| candidate.trim() == text)
        .map(|(index, _)| index + 1)
        .min_by_key(|candidate| candidate.abs_diff(line))
}
