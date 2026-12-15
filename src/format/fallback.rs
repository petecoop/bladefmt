use std::{io, ops::Range};

use super::{
    FormatResult, SkipReason, component, dynamic_tags, format_template, html_repair, paired_tags,
    raw_markup,
};
use crate::{engine::Engine, source::EditedSource};

pub(super) trait Restore {
    fn restore(&self, formatted: &str) -> Option<String>;
}

pub(super) struct Projection {
    pub source: EditedSource,
    pub restoration: Box<dyn Restore>,
}

impl Projection {
    pub fn new(
        source: &str,
        edits: impl IntoIterator<Item = (Range<usize>, String)>,
        restoration: impl Restore + 'static,
    ) -> Option<Self> {
        let edited = EditedSource::apply(source, edits)?;
        (edited.text != source).then(|| Self {
            source: edited,
            restoration: Box::new(restoration),
        })
    }
}

type Transform = fn(&str, &Engine) -> Option<Projection>;

const TRANSFORMS: &[Transform] = &[
    // Normalize slot names before masking raw content. Both can expose
    // directive pairs that require a parseable HTML shell.
    |source, _| component::SlotTags::project(source),
    |source, _| raw_markup::RawMarkup::project(source),
    dynamic_tags::DynamicTags::project,
    |source, _| paired_tags::project(source),
    component::QuotedBindings::project,
    |source, _| html_repair::HtmlRepair::project(source),
];

struct Pipeline<'a> {
    original: &'a str,
    steps: Vec<Projection>,
}

impl Pipeline<'_> {
    fn source(&self) -> &str {
        self.steps
            .last()
            .map_or(self.original, |step| &step.source.text)
    }

    fn restore(&self, formatted: String) -> Option<String> {
        self.steps
            .iter()
            .rev()
            .try_fold(formatted, |text, step| step.restoration.restore(&text))
    }

    fn original_line(&self, line: usize) -> Option<usize> {
        self.steps
            .iter()
            .enumerate()
            .rev()
            .try_fold(line, |line, (index, step)| {
                let input = self.steps[..index]
                    .last()
                    .map_or(self.original, |previous| &previous.source.text);
                step.source.original_line(input, line)
            })
    }
}

pub(super) fn format(
    original: &str,
    engine: &Engine,
    reason: SkipReason,
) -> io::Result<FormatResult> {
    let pipeline = Pipeline {
        original,
        steps: Vec::new(),
    };
    run_transforms(pipeline, TRANSFORMS, engine, reason)
}

pub(super) fn format_after_slot_tags(
    original: &str,
    engine: &Engine,
    slot_tags: Projection,
    failure: SkipReason,
) -> io::Result<FormatResult> {
    let line = failure
        .line
        .and_then(|line| slot_tags.source.original_line(original, line));
    let reason = SkipReason::new(failure.message, line);
    let pipeline = Pipeline {
        original,
        steps: vec![slot_tags],
    };
    run_transforms(pipeline, &TRANSFORMS[1..], engine, reason)
}

fn run_transforms(
    mut pipeline: Pipeline<'_>,
    transforms: &[Transform],
    engine: &Engine,
    mut reason: SkipReason,
) -> io::Result<FormatResult> {
    for transform in transforms {
        let Some(step) = transform(pipeline.source(), engine) else {
            continue;
        };
        pipeline.steps.push(step);
        match format_template(pipeline.source(), engine)? {
            FormatResult::Formatted(formatted) => {
                if let Some(restored) = pipeline.restore(formatted) {
                    return Ok(FormatResult::Formatted(restored));
                }
            }
            FormatResult::Skipped(failure) => {
                let line = failure.line.and_then(|line| pipeline.original_line(line));
                if line > reason.line {
                    reason = SkipReason::new(failure.message, line);
                }
            }
        }
    }
    Ok(FormatResult::Skipped(reason))
}
