use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

use super::split_line;
use crate::{
    ast::{Echo, EchoKind},
    engine::Engine,
    php::PhpFormatter,
};

impl Echo<'_> {
    pub(super) fn can_format(&self) -> bool {
        self.kind != EchoKind::Client
            || self.expression.trim().is_empty()
            || Parser::new(&Allocator::default(), self.expression, SourceType::mjs())
                .parse_expression()
                .is_ok()
    }

    pub(crate) fn preview_width(&self, php: &PhpFormatter, depth: usize) -> usize {
        let (open, close) = self.kind.delimiters();
        if self.expression.is_empty() {
            return open.len() + close.len();
        }
        let trimmed = self.expression.trim();
        let expression = trimmed.strip_suffix(';').unwrap_or(trimmed);
        if !self.kind.is_client()
            && php.fits_single_line_at_depth(expression, 1, depth)
            && php.prints_unchanged(expression)
        {
            return open.len() + expression.len() + close.len() + 2;
        }
        let formatted = (!self.kind.is_client())
            .then(|| php.echo_at_depth(self.expression, depth, "\n"))
            .flatten();
        let code = formatted.as_deref().unwrap_or(trimmed);
        let (first, rest) = split_line(code);
        open.len() + first.len() + if rest.is_empty() { close.len() + 2 } else { 1 }
    }

    pub fn format(&self, engine: &Engine, indent: &str, newline: &str) -> Option<String> {
        let code = self.expression;
        let (open, close) = self.kind.delimiters();
        if code.is_empty() {
            return Some(format!("{open}{close}"));
        }
        if self.kind == EchoKind::EscapedRaw {
            return Some(self.source.to_owned());
        }
        if self.kind == EchoKind::Client {
            return Some(engine.format_interpolation(code, indent).map_or_else(
                || format!("{open}{code}{close}"),
                |js| format!("{open} {js} {close}"),
            ));
        }
        let php = &engine.php;
        match php.echo_at(code, indent, newline) {
            Some(formatted) if formatted.is_empty() => Some(format!("{open} {close}")),
            Some(formatted) if formatted.starts_with(newline) => {
                Some(format!("{open}{formatted}{newline}{indent}{close}"))
            }
            Some(formatted) => Some(format!("{open} {formatted} {close}")),
            None if code.contains(['\r', '\n']) => None,
            None => Some(format!("{open}{code}{close}")),
        }
    }
}
