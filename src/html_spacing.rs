use std::fmt::Write as _;
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_formatter_core::spec::{parse_front_matter, split_bom};
use oxc_htmlish_parser::{Dialect, Parser, ast::NodeKind};
use regex::Regex;

use crate::format::normal_html_context;

const MARKER: &str = "<!--bladefmt-blank-lines-";
static BREAKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:[ \t]*(?:\r\n|\r|\n)){2,}").unwrap());

pub struct BlankLines {
    pub html: String,
    counts: Vec<usize>,
}

impl BlankLines {
    pub fn project(source: &str, collapse: bool) -> Option<Self> {
        if source.contains(MARKER)
            || source.contains("prettier-ignore")
            || source.contains("oxfmt-ignore")
            || !BREAKS.is_match(source)
            || parse_front_matter(split_bom(source).1).is_some()
        {
            return None;
        }
        let allocator = Allocator::default();
        let root = Parser::new(&allocator, source, Dialect::Html)
            .parse()
            .ok()?;
        let first = source.len() - source.trim_start().len();
        let last = source.trim_end().len();
        let mut html = String::with_capacity(source.len());
        let mut counts = Vec::new();
        let mut copied = 0;
        for node in &root.nodes {
            if !matches!(node.kind, NodeKind::Text(_))
                || !normal_html_context(&root, node.parent?, true)
            {
                continue;
            }
            for run in BREAKS.find_iter(node.span.slice(source)) {
                let start = node.span.start as usize + run.start();
                let end = node.span.start as usize + run.end();
                if start <= first || end >= last {
                    continue;
                }
                let breaks = run.as_str().matches(['\r', '\n']).count()
                    - run.as_str().matches("\r\n").count();
                html.push_str(&source[copied..start]);
                write!(html, "\n{MARKER}{}-->\n", counts.len()).unwrap();
                counts.push(if collapse { 1 } else { breaks - 1 });
                copied = end;
            }
        }
        if counts.is_empty() {
            return None;
        }
        html.push_str(&source[copied..]);
        Some(Self { html, counts })
    }

    pub fn restore(&self, output: &str) -> Option<String> {
        let newline = if output.contains("\r\n") {
            "\r\n"
        } else if output.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        let mut result = String::with_capacity(output.len());
        let mut next = 0;
        for line in output.split_inclusive(newline) {
            if !line.contains(MARKER) {
                result.push_str(line);
                continue;
            }
            if line.trim() != format!("{MARKER}{next}-->") {
                return None;
            }
            for _ in 0..*self.counts.get(next)? {
                result.push_str(newline);
            }
            next += 1;
        }
        (next == self.counts.len()).then_some(result)
    }
}
