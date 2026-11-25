use std::io;

use super::{FormatResult, component, format_template, html_repair, paired_tags, raw_markup};
use crate::engine::Engine;

#[derive(Clone, Copy)]
enum Kind {
    RawMarkup,
    SlotTags,
    PairedTags,
    RestartedTags,
    QuotedBindings,
    HtmlRepair,
}

const KINDS: [Kind; 6] = [
    Kind::RawMarkup,
    Kind::SlotTags,
    Kind::PairedTags,
    Kind::RestartedTags,
    Kind::QuotedBindings,
    Kind::HtmlRepair,
];

enum Projection<'a> {
    RawMarkup(raw_markup::Projection<'a>),
    SlotTags(component::SlotTags<'a>),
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
            Self::SlotTags => component::SlotTags::project(source, &engine.component_prefixes)
                .map(Projection::SlotTags),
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
            Self::PairedTags(projection) => &projection.source,
            Self::QuotedBindings(projection) => &projection.source,
            Self::HtmlRepair(projection) => &projection.source,
        }
    }

    fn restore(&self, formatted: &str) -> Option<String> {
        match self {
            Self::RawMarkup(projection) => projection.restore(formatted),
            Self::SlotTags(projection) => projection.restore(formatted),
            Self::PairedTags(projection) => projection.restore(formatted),
            Self::QuotedBindings(projection) => projection.restore(formatted),
            Self::HtmlRepair(projection) => projection.restore(formatted),
        }
    }
}

pub(super) fn format(source: &str, engine: &Engine) -> io::Result<Option<String>> {
    // Try each original fallback before combining them. A structural repair
    // can make a second projection possible, such as masking a <pre> body
    // once a named slot's tags match.
    for count in 1..=KINDS.len() {
        if let Some(formatted) =
            try_projections(source, engine, count, [false; KINDS.len()], &Some)?
        {
            return Ok(Some(formatted));
        }
    }
    Ok(None)
}

fn try_projections(
    source: &str,
    engine: &Engine,
    count: usize,
    used: [bool; KINDS.len()],
    restore: &dyn Fn(String) -> Option<String>,
) -> io::Result<Option<String>> {
    if count == 0 {
        return match format_template(source, engine)? {
            FormatResult::Formatted(formatted) => Ok(restore(formatted)),
            FormatResult::Skipped(_) => Ok(None),
        };
    }

    for (index, kind) in KINDS.into_iter().enumerate() {
        if used[index] {
            continue;
        }
        let Some(projection) = kind.project(source, engine) else {
            continue;
        };
        let mut used = used;
        used[index] = true;
        let restore = |formatted: String| restore(projection.restore(&formatted)?);
        if let Some(formatted) =
            try_projections(projection.source(), engine, count - 1, used, &restore)?
        {
            return Ok(Some(formatted));
        }
    }
    Ok(None)
}
