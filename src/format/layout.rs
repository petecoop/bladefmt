//! Bridge from typed Blade nodes to Oxc's HTML layout document.
//!
//! Oxc parses its HTML input internally at the pinned revision. An anchor
//! locates a node in the document IR. The printer receives the rendered Blade
//! node with its actual width, and no anchor appears in the printed source.

use std::ops::Range;

use oxc_allocator::{Allocator, ArenaVec};
use oxc_formatter_core::{FormatElement, IndentWidth, LineMode};

const ANCHOR: &str = "bFmtAst_";
static ANCHORS: crate::source::Needle = crate::source::Needle::new(ANCHOR);

#[derive(Default)]
pub(crate) struct Layout {
    nodes: Vec<(Range<usize>, String)>,
    pub(crate) fragments: Vec<usize>,
}

impl Layout {
    pub(crate) fn add(&mut self, span: Range<usize>, output: String, fragments: Vec<usize>) {
        self.nodes.push((span, output));
        self.fragments.extend(fragments);
    }

    pub(crate) fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn source(&self, source: &str) -> Option<String> {
        if self.nodes.is_empty() || ANCHORS.contains(source) {
            return None;
        }
        let mut edits: Vec<_> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, (span, _))| (span.clone(), format!("{ANCHOR}{index}_")))
            .collect();
        edits.sort_by_key(|(span, _)| span.start);
        Some(crate::source::EditedSource::apply(source, edits)?.text)
    }

    pub(crate) fn try_insert_text<'a>(
        &self,
        text: &str,
        allocator: &'a Allocator,
        indent_width: IndentWidth,
        found: &mut [bool],
        invalid: &mut bool,
        out: &mut ArenaVec<'a, FormatElement<'a>>,
    ) -> bool {
        if text.len() < ANCHOR.len() || !ANCHORS.contains(text) {
            return false;
        }
        let mut remaining = text;
        let mut rendered = String::new();
        while let Some(pos) = ANCHORS.find(remaining) {
            let before = &remaining[..pos];
            let marker = &remaining[pos + ANCHOR.len()..];
            let Some((index, next)) = marker.split_once('_') else {
                *invalid = true;
                return false;
            };
            let Some(index) = index.parse::<usize>().ok().filter(|&i| i < found.len()) else {
                *invalid = true;
                return false;
            };
            if std::mem::replace(&mut found[index], true) {
                *invalid = true;
                return false;
            }
            rendered.push_str(before);
            rendered.push_str(&self.nodes[index].1);
            remaining = next;
        }
        rendered.push_str(remaining);
        for (index, line) in rendered.split('\n').enumerate() {
            if index > 0 {
                out.push(FormatElement::Line(LineMode::Hard));
            }
            out.push(FormatElement::text(allocator.alloc_str(line), indent_width));
        }
        true
    }
}
