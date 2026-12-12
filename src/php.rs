use std::borrow::Cow;
use std::cell::RefCell;

use mago_allocator::{LocalArena, vec_in};
use mago_database::file::{File, FileId};
use mago_formatter::{
    Formatter,
    document::Document,
    settings::{EndOfLine, FormatSettings},
};
use mago_php_version::PHPVersion;
use mago_syntax::{
    lexer::Lexer, parser::parse_file_with_settings, settings::LexerSettings,
    settings::ParserSettings, token::TokenKind,
};
use mago_syntax_core::input::Input;
use rustc_hash::FxHashMap;

const UNBOUNDED_PRINT_WIDTH: usize = u16::MAX as usize;

#[derive(Clone)]
pub struct PhpFormatter {
    pub version: PHPVersion,
    pub settings: FormatSettings,
}

impl PhpFormatter {
    pub fn arguments(
        &self,
        directive: &str,
        source: &str,
        indent: &str,
        newline: &str,
    ) -> Option<String> {
        let control = crate::ast::grammar::php_control(directive);
        let depth = self.depth(indent);
        let placeholder_width = directive.len() + 1;
        if control.is_none()
            && source
                .strip_prefix('(')
                .and_then(|arguments| arguments.strip_suffix(')'))
                .is_some_and(|argument| self.prints_unchanged(argument))
            && self.fits_at_depth(placeholder_width + source.len() + 1, depth)
        {
            return Some(source.to_owned());
        }
        // A Blade directive can take a comma-separated argument list even
        // when the directive name has no PHP equivalent.
        let placeholder;
        let (wrapped, prefix) = if let Some(control) = control {
            (format!("{control} {source} {{}}"), control)
        } else {
            // Match the Blade directive's width, including its leading @.
            placeholder = "_".repeat(placeholder_width);
            (format!("{placeholder}{source};"), placeholder.as_str())
        };
        let formatted = self.block(&wrapped, depth, newline)?;
        let contents = formatted
            .strip_prefix(&self.indent(depth))?
            .strip_prefix(prefix)?;
        let contents = if control.is_some() {
            let (arguments, body) = contents.rsplit_once('{')?;
            (body.trim() == "}").then_some(arguments)?
        } else {
            contents.strip_suffix(';')?
        };
        let contents = contents.trim();
        if control.is_none()
            && !source.strip_suffix(')')?.trim_end().ends_with(',')
            && let Some(body) = contents.strip_suffix(')')
            && let Some(body_without_comma) = body.trim_end().strip_suffix(',')
        {
            return Some(format!(
                "{body_without_comma}{})",
                &body[body.trim_end().len()..]
            ));
        }
        Some(contents.to_owned())
    }

    pub fn arguments_on_one_line(&self, directive: &str, source: &str) -> Option<String> {
        let mut unbounded = self.clone();
        unbounded.settings.print_width = UNBOUNDED_PRINT_WIDTH;
        unbounded
            .arguments(directive, source, "", "\n")
            .filter(|formatted| !formatted.contains(['\r', '\n']))
    }

    pub fn echo_at(&self, source: &str, indent: &str, newline: &str) -> Option<String> {
        let source = source.trim();
        if source.is_empty() {
            return Some(String::new());
        }
        let expression = source.strip_suffix(';').unwrap_or(source);
        let depth = self.depth(indent);
        if self.prints_unchanged(expression) && self.fits_at_depth(expression.len() + 1, depth) {
            return Some(expression.to_owned());
        }
        let indent = self.indent(depth);
        // A parenthesized expression statement gives Mago the Blade expression
        // without adding an artificial echo indentation or consuming line width.
        let wrapped = format!("({expression});");
        if let Some(formatted) = self.block(&wrapped, depth, newline) {
            return Some(
                formatted
                    .strip_prefix(&indent)?
                    .strip_suffix(';')?
                    .to_owned(),
            );
        }
        let wrapped = format!("echo {expression};");
        let formatted = self.block(&wrapped, depth, newline)?;
        let expression = formatted
            .strip_prefix(&indent)?
            .strip_prefix("echo")?
            .strip_suffix(';')?;
        Some(
            expression
                .strip_prefix(' ')
                .unwrap_or(expression)
                .to_owned(),
        )
    }

    pub fn depth(&self, indent: &str) -> usize {
        if self.settings.use_tabs {
            indent.len()
        } else {
            indent
                .len()
                .checked_div(self.settings.tab_width)
                .unwrap_or(0)
        }
    }

    pub(crate) fn indent(&self, depth: usize) -> String {
        if self.settings.use_tabs {
            "\t".repeat(depth)
        } else {
            " ".repeat(depth * self.settings.tab_width)
        }
    }

    pub fn block(&self, source: &str, depth: usize, newline: &str) -> Option<String> {
        self.statements(source, depth, newline).or_else(|| {
            // The closing tag ends the last statement, so `@php $x = 1 @endphp` is valid.
            let code = source.trim_end();
            self.can_parse(&format!("<?php\n{code}\n?>"))
                .then(|| self.statements(&format!("{code}\n;"), depth, newline))?
        })
    }

    pub(crate) fn is_valid_expression(&self, code: &str) -> bool {
        self.can_parse(&format!("<?php\nreturn ({code});\n"))
    }

    fn can_parse(&self, source: &str) -> bool {
        let file = File::ephemeral(
            Cow::Borrowed(b"blade.php"),
            Cow::Owned(source.as_bytes().to_vec()),
        );
        with_arena(|arena| {
            parse_file_with_settings(arena, &file, ParserSettings::default())
                .errors
                .is_empty()
        })
    }

    fn statements(&self, source: &str, depth: usize, newline: &str) -> Option<String> {
        let mut formatter = self.clone();
        formatter.settings.end_of_line = match newline {
            "\r" => EndOfLine::Cr,
            "\r\n" => EndOfLine::Crlf,
            _ => EndOfLine::Lf,
        };
        let print = |code: &str| formatter.format_indented(format!("<?php\n{code}\n"), depth);
        let formatted = print(source)?;
        // Mago attaches comments to the lines of the newly wrapped block.
        if formatted.trim() != source.trim()
            && formatted.contains(['\r', '\n'])
            && has_comment(source)
        {
            print(&formatted)
        } else {
            Some(formatted)
        }
    }

    fn format_indented(&self, source: String, depth: usize) -> Option<String> {
        if source.len() > CACHED_SOURCE_LIMIT {
            return self.format_indented_uncached(source, depth);
        }
        let style = (self.version, self.settings);
        let cached = FORMAT_CACHE
            .with_borrow(|cache| cache.results(&style)?.get(&source)?.at_depth(self, depth));
        if let Some(formatted) = cached {
            return formatted;
        }
        let formatted = self.format_indented_uncached(source.clone(), depth);
        FORMAT_CACHE.with_borrow_mut(|cache| {
            cache.results_mut(style).entry(source).or_default().insert(
                self,
                depth,
                formatted.clone(),
            );
        });
        formatted
    }

    fn fits_at_depth(&self, width: usize, depth: usize) -> bool {
        depth * self.settings.tab_width + width <= self.settings.print_width
    }

    /// A variable or property read, which Mago prints as written.
    fn prints_unchanged(&self, expression: &str) -> bool {
        let path = match expression.strip_prefix('!') {
            Some(_) if self.settings.space_after_logical_not_unary_prefix_operator => return false,
            Some(negated) => negated,
            None => expression,
        };
        path.strip_prefix('$')
            .is_some_and(|path| path.split("->").all(is_identifier))
    }

    fn format_indented_uncached(&self, source: String, depth: usize) -> Option<String> {
        let file = File::ephemeral(Cow::Borrowed(b"blade.php"), Cow::Owned(source.into_bytes()));
        with_arena(|arena| {
            let program = parse_file_with_settings(arena, &file, ParserSettings::default());
            if !program.errors.is_empty() {
                return None;
            }
            let formatter = Formatter::new(arena, self.version, self.settings);
            let mut document = formatter.build(&file, program);
            for _ in 0..depth {
                document = Document::Indent(vec_in![arena; document]);
            }
            let formatted = formatter.print(document, Some(file.size as usize));
            let php = std::str::from_utf8(formatted).ok()?.strip_prefix("<?php")?;
            let body = if depth == 0 {
                php.trim_start_matches(['\n', '\r', ' '])
            } else {
                php.trim_start_matches(['\n', '\r'])
            };
            Some(body.trim_end().to_owned())
        })
    }
}

const CACHED_SOURCE_LIMIT: usize = 512;
const CACHE_CAPACITY: usize = 4096;

type Style = (PHPVersion, FormatSettings);

// Keyed by style first: hashing every setting on each lookup costs more than a short scan.
#[derive(Default)]
struct FormatCache {
    by_style: Vec<(Style, FxHashMap<String, CachedResults>)>,
}

impl FormatCache {
    fn results(&self, style: &Style) -> Option<&FxHashMap<String, CachedResults>> {
        self.by_style
            .iter()
            .find(|(cached, _)| cached == style)
            .map(|(_, results)| results)
    }

    fn results_mut(&mut self, style: Style) -> &mut FxHashMap<String, CachedResults> {
        let len: usize = self.by_style.iter().map(|(_, results)| results.len()).sum();
        if len >= CACHE_CAPACITY {
            self.by_style.clear();
        }
        let index = match self
            .by_style
            .iter()
            .position(|(cached, _)| *cached == style)
        {
            Some(index) => index,
            None => {
                self.by_style.push((style, FxHashMap::default()));
                self.by_style.len() - 1
            }
        };
        &mut self.by_style[index].1
    }
}

#[derive(Default)]
struct CachedResults {
    // Parse failures and output that fits on one line do not depend on indentation.
    depth_independent: Option<Option<String>>,
    by_depth: FxHashMap<usize, Option<String>>,
}

impl CachedResults {
    fn at_depth(&self, php: &PhpFormatter, depth: usize) -> Option<Option<String>> {
        if let Some(formatted) = self.by_depth.get(&depth) {
            return Some(formatted.clone());
        }
        match self.depth_independent.as_ref()? {
            None => Some(None),
            Some(line) if php.fits_at_depth(line.len(), depth) => {
                Some(Some(format!("{}{line}", php.indent(depth))))
            }
            Some(_) => None,
        }
    }

    fn insert(&mut self, php: &PhpFormatter, depth: usize, formatted: Option<String>) {
        match &formatted {
            None => self.depth_independent = Some(None),
            Some(formatted) => {
                let line = formatted
                    .strip_prefix(&php.indent(depth))
                    .unwrap_or(formatted);
                if line.is_ascii() && !line.contains(['\r', '\n', '\t']) {
                    self.depth_independent = Some(Some(line.to_owned()));
                }
            }
        }
        self.by_depth.insert(depth, formatted);
    }
}

thread_local! {
    static ARENA: RefCell<LocalArena> = const { RefCell::new(LocalArena::new()) };
    // Layout previews and restoration format the same Blade expressions at several depths.
    static FORMAT_CACHE: RefCell<FormatCache> = RefCell::default();
}

fn with_arena<T>(parse: impl FnOnce(&LocalArena) -> T) -> T {
    ARENA.with_borrow_mut(|arena| {
        arena.reset();
        parse(arena)
    })
}

fn lexer(source: &str) -> Lexer<'_> {
    Lexer::scripting(
        Input::new(FileId::new(b"template.php"), source.as_bytes()),
        LexerSettings {
            enable_short_tags: false,
        },
    )
}

fn is_identifier(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn has_comment(source: &str) -> bool {
    let mut tokens = lexer(source);
    while let Some(Ok(token)) = tokens.advance() {
        if token.kind.is_comment() {
            return true;
        }
    }
    false
}

pub fn condition_end(source: &str) -> Option<usize> {
    if !source.starts_with('(') {
        return None;
    }
    delimiter(source, ")").map(|offset| offset + 1)
}

pub(crate) fn is_script_setup(source: &str) -> bool {
    let mut tokens = lexer(source);
    while let Some(token) = tokens.advance() {
        let Ok(token) = token else { return false };
        if matches!(
            token.kind,
            TokenKind::Echo
                | TokenKind::Print
                | TokenKind::CloseTag
                | TokenKind::Include
                | TokenKind::IncludeOnce
                | TokenKind::Require
                | TokenKind::RequireOnce
                | TokenKind::Eval
                | TokenKind::Exit
        ) {
            return false;
        }
    }
    true
}

pub fn echo_end(source: &str, close: &str) -> Option<usize> {
    delimiter(source, close)
}

fn delimiter(source: &str, close: &str) -> Option<usize> {
    let mut delimiters = Vec::new();
    let mut tokens = if close == ")" {
        delimiters.push(TokenKind::RightParenthesis);
        lexer(&source[1..])
    } else {
        lexer(source)
    };
    while let Some(token) = tokens.advance() {
        let token = token.ok()?;
        let offset = token.start.offset as usize + usize::from(close == ")");
        let at_boundary = if close == ")" {
            delimiters.as_slice() == [TokenKind::RightParenthesis]
                && token.kind == TokenKind::RightParenthesis
        } else {
            delimiters.is_empty() && matches!(token.kind, TokenKind::RightBrace | TokenKind::Bang)
        };
        if at_boundary && source[offset..].starts_with(close) {
            return Some(offset);
        }
        match token.kind {
            TokenKind::LeftParenthesis => delimiters.push(TokenKind::RightParenthesis),
            TokenKind::LeftBracket | TokenKind::HashLeftBracket => {
                delimiters.push(TokenKind::RightBracket)
            }
            TokenKind::LeftBrace | TokenKind::DollarLeftBrace => {
                delimiters.push(TokenKind::RightBrace)
            }
            TokenKind::RightParenthesis | TokenKind::RightBracket | TokenKind::RightBrace => {
                if delimiters.pop() != Some(token.kind) {
                    return None;
                }
            }
            TokenKind::CloseTag | TokenKind::PartialLiteralString => return None,
            _ => {}
        }
    }
    None
}

pub fn block_end(source: &str, directive: bool) -> Option<usize> {
    let mut lexer = lexer(source);
    while let Some(token) = lexer.advance() {
        let token = token.ok()?;
        let offset = token.start.offset as usize;
        if token.kind == TokenKind::CloseTag {
            return (!directive).then_some(offset);
        }
        if directive && token.kind == TokenKind::At {
            let tail = source.get(offset..)?;
            if tail
                .as_bytes()
                .get(..7)
                .is_some_and(|marker| marker.eq_ignore_ascii_case(b"@endphp"))
                && tail[7..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_')
            {
                return Some(offset);
            }
        }
    }
    None
}

pub fn has_multiple_arguments(source: &str) -> bool {
    let Some(arguments) = source
        .strip_prefix('(')
        .and_then(|source| source.strip_suffix(')'))
    else {
        return false;
    };
    if memchr::memchr(b',', arguments.as_bytes()).is_none() {
        return false;
    }
    let mut tokens = lexer(arguments);
    let mut depth = 0;
    while let Some(Ok(token)) = tokens.advance() {
        match token.kind {
            TokenKind::LeftParenthesis
            | TokenKind::LeftBracket
            | TokenKind::LeftBrace
            | TokenKind::HashLeftBracket
            | TokenKind::DollarLeftBrace => depth += 1,
            TokenKind::RightParenthesis | TokenKind::RightBracket | TokenKind::RightBrace => {
                depth -= 1
            }
            TokenKind::Comma if depth == 0 => {
                return !arguments[token.start.offset as usize + 1..]
                    .trim()
                    .is_empty();
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::engine::Engine;

    #[test]
    fn embedded_expressions_match_mago_statements() {
        let mut php = Engine::with_defaults().php;
        for spaces in [false, true] {
            php.settings.space_around_concatenation_binary_operator = spaces;
            for single in [true, false] {
                php.settings.single_quote = single;
                for expression in [
                    "1 . 2",
                    "$x . 2",
                    "1 . $x",
                    "foo('name',1)",
                    "$x??'missing'",
                    "$x?1:2",
                    "['a'=>1,'b'=>2]",
                ] {
                    for depth in [0, 2] {
                        let statement = format!("<?php\n$result = {expression};\n");
                        let formatted = php.format_indented(statement, depth).unwrap();
                        let expected = formatted
                            .trim()
                            .strip_prefix("$result = ")
                            .unwrap()
                            .strip_suffix(';')
                            .unwrap();
                        let indent = php.indent(depth);
                        let echo = php.echo_at(expression, &indent, "\n").unwrap();
                        assert_eq!(echo, expected, "echo {expression}");
                        let args = php
                            .arguments("if", &format!("({expression})"), &indent, "\n")
                            .unwrap();
                        assert_eq!(args, format!("({expected})"), "directive {expression}");
                    }
                }
            }
        }
    }
}
