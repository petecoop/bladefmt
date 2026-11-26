//! Bridge from typed Blade nodes to Oxc's HTML layout document.
//!
//! Oxc parses its HTML input internally at the pinned revision. An anchor
//! locates a node in the document IR. The printer receives the rendered Blade
//! node with its actual width, and no anchor appears in the printed source.

use std::{fmt::Write as _, ops::Range};

use oxc_allocator::{Allocator, ArenaVec};
use oxc_formatter_core::{FormatElement, IndentWidth, LineMode, map_text_in_ir};

pub(crate) const ANCHOR: &str = "bFmtAst_";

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

    pub(crate) fn source(&self, source: &str) -> Option<String> {
        if self.nodes.is_empty() || source.contains(ANCHOR) {
            return None;
        }
        let mut output = String::with_capacity(source.len());
        let mut sorted: Vec<_> = self.nodes.iter().enumerate().collect();
        sorted.sort_unstable_by_key(|(_, (span, _))| span.start);
        let mut copied = 0;
        for (index, (span, _)) in sorted {
            output.push_str(source.get(copied..span.start)?);
            write!(output, "{ANCHOR}{index}_").unwrap();
            copied = span.end;
        }
        output.push_str(&source[copied..]);
        Some(output)
    }

    pub(crate) fn insert<'a>(
        &self,
        ir: ArenaVec<'a, FormatElement<'a>>,
        allocator: &'a Allocator,
        indent_width: IndentWidth,
    ) -> Option<ArenaVec<'a, FormatElement<'a>>> {
        let mut found = vec![false; self.nodes.len()];
        let mut invalid = false;
        let ir = map_text_in_ir(ir, allocator, &mut |text, out| {
            if !text.contains(ANCHOR) {
                return false;
            }
            let mut remaining = text;
            let mut rendered = String::new();
            while let Some((before, marker)) = remaining.split_once(ANCHOR) {
                let Some((index, next)) = marker.split_once('_') else {
                    invalid = true;
                    return false;
                };
                let Some(index) = index.parse::<usize>().ok().filter(|&i| i < found.len()) else {
                    invalid = true;
                    return false;
                };
                if std::mem::replace(&mut found[index], true) {
                    invalid = true;
                    return false;
                }
                rendered.push_str(before);
                rendered.push_str(&self.nodes[index].1);
                remaining = next;
            }
            rendered.push_str(remaining);
            // A hard break indents each continuation line where the node is
            // printed and expands the enclosing groups.
            for (index, line) in rendered.split('\n').enumerate() {
                if index > 0 {
                    out.push(FormatElement::Line(LineMode::Hard));
                }
                out.push(FormatElement::text(allocator.alloc_str(line), indent_width));
            }
            true
        });
        (!invalid && found.into_iter().all(|seen| seen)).then_some(ir)
    }
}
