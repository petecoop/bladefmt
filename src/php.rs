use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::LazyLock;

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
        self.arguments_at_depth(directive, source, self.depth(indent), newline)
    }

    pub(crate) fn arguments_at_depth(
        &self,
        directive: &str,
        source: &str,
        depth: usize,
        newline: &str,
    ) -> Option<String> {
        let control = crate::ast::grammar::php_control(directive);
        let placeholder_width = directive.len() + 1;
        if let Some(inner) = source
            .strip_prefix('(')
            .and_then(|arguments| arguments.strip_suffix(')'))
        {
            if control.is_none()
                && self.fits_at_depth(placeholder_width + source.len() + 1, depth)
                && self.prints_unchanged(inner)
            {
                return Some(source.to_owned());
            }
            if control == Some("foreach")
                && self.fits_at_depth("foreach ".len() + source.len() + " {}".len(), depth)
                && self.prints_foreach_unchanged(inner)
            {
                return Some(source.to_owned());
            }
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
        let contents = self.strip_indent(&formatted, depth)?.strip_prefix(prefix)?;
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
        self.echo_at_depth(source, self.depth(indent), newline)
    }

    pub(crate) fn echo_at_depth(&self, source: &str, depth: usize, newline: &str) -> Option<String> {
        let source = source.trim();
        if source.is_empty() {
            return Some(String::new());
        }
        let expression = source.strip_suffix(';').unwrap_or(source);
        if self.fits_at_depth(expression.len() + 1, depth) && self.prints_unchanged(expression) {
            return Some(expression.to_owned());
        }
        // A parenthesized expression statement gives Mago the Blade expression
        // without adding an artificial echo indentation or consuming line width.
        let wrapped = format!("({expression});");
        if let Some(formatted) = self.block(&wrapped, depth, newline) {
            return Some(
                self.strip_indent(&formatted, depth)?
                    .strip_suffix(';')?
                    .to_owned(),
            );
        }
        let wrapped = format!("echo {expression};");
        let formatted = self.block(&wrapped, depth, newline)?;
        let expression = self
            .strip_indent(&formatted, depth)?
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

    fn strip_indent<'a>(&self, text: &'a str, depth: usize) -> Option<&'a str> {
        let (byte, count) = if self.settings.use_tabs {
            (b'\t', depth)
        } else {
            (b' ', depth * self.settings.tab_width)
        };
        let prefix = text.as_bytes().get(..count)?;
        prefix.iter().all(|&b| b == byte).then_some(&text[count..])
    }

    fn indented_line(&self, depth: usize, line: &str) -> String {
        let (ch, count) = if self.settings.use_tabs {
            ('\t', depth)
        } else {
            (' ', depth * self.settings.tab_width)
        };
        let mut output = String::with_capacity(count + line.len());
        output.extend(std::iter::repeat_n(ch, count));
        output.push_str(line);
        output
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
        let mut settings = self.settings;
        settings.end_of_line = match newline {
            "\r" => EndOfLine::Cr,
            "\r\n" => EndOfLine::Crlf,
            _ => EndOfLine::Lf,
        };
        let formatter = Self {
            version: self.version,
            settings,
        };
        let formatted = formatter.format_code(source, depth)?;
        // Mago attaches comments to the lines of the newly wrapped block.
        if formatted.trim() != source.trim()
            && formatted.contains(['\r', '\n'])
            && has_comment(source)
        {
            formatter.format_code(&formatted, depth)
        } else {
            Some(formatted)
        }
    }

    fn format_code(&self, code: &str, depth: usize) -> Option<String> {
        if code.len() > CACHED_SOURCE_LIMIT {
            return self.format_code_uncached(code, depth);
        }
        let style = (self.version, self.settings);
        FORMAT_CACHE.with_borrow_mut(|cache| {
            let results = cache.results_mut(style);
            if let Some(entry) = results.get_mut(code) {
                return self.resolve_cached(entry, code, depth);
            }
            let mut entry = CachedFormat::default();
            let result = self.resolve_cached(&mut entry, code, depth);
            results.insert(code.to_owned(), entry);
            result
        })
    }

    fn resolve_cached(
        &self,
        entry: &mut CachedFormat,
        code: &str,
        depth: usize,
    ) -> Option<String> {
        if depth == 0 {
            return entry
                .top
                .get_or_insert_with(|| self.format_code_uncached(code, 0))
                .clone();
        }
        if entry.top.is_none()
            && !code.contains(['\r', '\n'])
            && self.fits_at_depth(code.len(), depth)
        {
            entry.top = Some(self.format_code_uncached(code, 0));
        }
        // Mago builds the same document at every depth and only indents it while
        // printing, so a line that fits at the top level prints the same when nested.
        if let Some(top) = &entry.top {
            match top.as_deref() {
                None => return None,
                Some("") => return Some(String::new()),
                Some(line) if self.reprints_at_depth(line, depth) => {
                    return Some(self.indented_line(depth, line));
                }
                Some(_) => {}
            }
        }
        if let Some((_, cached)) = entry.by_depth.iter().find(|(d, _)| *d == depth) {
            return cached.clone();
        }
        let formatted = self.format_code_uncached(code, depth);
        entry.by_depth.push((depth, formatted.clone()));
        formatted
    }

    pub(crate) fn fits_single_line_at_depth(
        &self,
        text: &str,
        extra_width: usize,
        depth: usize,
    ) -> bool {
        text.is_ascii()
            && !text.contains(['\r', '\n', '\t'])
            && self.fits_at_depth(text.len() + extra_width, depth)
    }

    fn reprints_at_depth(&self, line: &str, depth: usize) -> bool {
        self.fits_single_line_at_depth(line, 0, depth)
    }

    fn fits_at_depth(&self, width: usize, depth: usize) -> bool {
        depth * self.settings.tab_width + width <= self.settings.print_width
    }

    /// A plain literal, or a variable or function read through properties and simple keys
    /// with one call at most, taking no argument or a simple value. Mago prints it as written.
    pub(crate) fn prints_unchanged(&self, expression: &str) -> bool {
        use TokenKind::{
            Identifier, LeftBracket, LiteralInteger, LiteralString, MinusGreaterThan, RightBracket,
            Variable,
        };
        let path = match expression.strip_prefix('!') {
            Some(_) if self.settings.space_after_logical_not_unary_prefix_operator => return false,
            Some(negated) => negated,
            None => expression,
        };
        if self.is_simple_plain_string(path)
            || is_simple_variable(path)
            || (!self.settings.uppercase_literal_keyword && matches!(path, "true" | "false" | "null"))
            || is_plain_decimal_integer(path.as_bytes())
        {
            return true;
        }
        let Some((kinds, len)) = self.tokens_with_plain_strings(path) else {
            return false;
        };
        let (mut rest, mut called) = match &kinds[..len] {
            [LiteralString] => return true,
            [Variable, rest @ ..] => (rest, false),
            [Identifier, rest @ ..] => match after_call(rest) {
                Some(rest) => (rest, true),
                None => return false,
            },
            _ => return false,
        };
        loop {
            rest = match rest {
                [] => return true,
                [LeftBracket, LiteralString | Variable | LiteralInteger, RightBracket, rest @ ..] => {
                    rest
                }
                [MinusGreaterThan, Identifier, rest @ ..] => match after_call(rest) {
                    Some(_) if called => return false,
                    Some(rest) => {
                        called = true;
                        rest
                    }
                    None => rest,
                },
                _ => return false,
            };
        }
    }

    fn prints_foreach_unchanged(&self, header: &str) -> bool {
        let Some((iterable, target)) = header.split_once(" as ") else {
            return false;
        };
        if !self.prints_unchanged(iterable) {
            return false;
        }
        if is_simple_variable(target) {
            return true;
        }
        target
            .split_once(" => ")
            .is_some_and(|(key, value)| is_simple_variable(key) && is_simple_variable(value))
    }

    fn is_simple_plain_string(&self, path: &str) -> bool {
        let bytes = path.as_bytes();
        self.settings.single_quote
            && bytes.len() >= 2
            && bytes[0] == b'\''
            && bytes[bytes.len() - 1] == b'\''
            && !bytes[1..bytes.len() - 1]
                .iter()
                .any(|byte| matches!(byte, b'\'' | b'\\' | b'\r' | b'\n'))
    }

    /// Token kinds of code whose string and integer literals Mago prints as written.
    fn tokens_with_plain_strings(&self, code: &str) -> Option<([TokenKind; 16], usize)> {
        let mut tokens = lexer(code);
        let mut kinds = [TokenKind::Whitespace; 16];
        let mut len = 0;
        while let Some(token) = tokens.advance() {
            let token = token.ok()?;
            if len == kinds.len()
                || (token.kind == TokenKind::LiteralString && !self.is_plain_string(token.value))
                || (token.kind == TokenKind::LiteralInteger
                    && !is_plain_decimal_integer(token.value))
            {
                return None;
            }
            kinds[len] = token.kind;
            len += 1;
        }
        Some((kinds, len))
    }

    fn is_plain_string(&self, literal: &[u8]) -> bool {
        self.settings.single_quote
            && literal.first() == Some(&b'\'')
            && !literal
                .iter()
                .any(|byte| matches!(byte, b'\\' | b'\r' | b'\n'))
    }

    fn format_code_uncached(&self, code: &str, depth: usize) -> Option<String> {
        let mut wrapped = Vec::with_capacity(code.len() + 7);
        wrapped.extend_from_slice(b"<?php\n");
        wrapped.extend_from_slice(code.as_bytes());
        wrapped.push(b'\n');
        self.format_bytes_uncached(wrapped, depth)
    }

    fn format_bytes_uncached(&self, source: Vec<u8>, depth: usize) -> Option<String> {
        let file = File::ephemeral(Cow::Borrowed(b"blade.php"), Cow::Owned(source));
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

#[derive(Default)]
struct CachedFormat {
    top: Option<Option<String>>,
    by_depth: Vec<(usize, Option<String>)>,
}

type Style = (PHPVersion, FormatSettings);
type FormatResults = FxHashMap<String, CachedFormat>;

// Keyed by style first: hashing every setting on each lookup costs more than a short scan.
#[derive(Default)]
struct FormatCache {
    by_style: Vec<(Style, FormatResults)>,
}

impl FormatCache {
    fn results_mut(&mut self, style: Style) -> &mut FormatResults {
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

thread_local! {
    static ARENA: RefCell<LocalArena> = const { RefCell::new(LocalArena::new()) };
    // Reuse results only when source, style and indentation match.
    static FORMAT_CACHE: RefCell<FormatCache> = RefCell::default();
}

fn with_arena<T>(parse: impl FnOnce(&LocalArena) -> T) -> T {
    ARENA.with_borrow_mut(|arena| {
        arena.reset();
        parse(arena)
    })
}

static TEMPLATE_FILE_ID: LazyLock<FileId> = LazyLock::new(|| FileId::new(b"template.php"));

fn is_simple_variable(path: &str) -> bool {
    let Some(rest) = path.as_bytes().strip_prefix(b"$") else {
        return false;
    };
    let Some((&first, tail)) = rest.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && tail
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn lexer(source: &str) -> Lexer<'_> {
    Lexer::scripting(
        Input::new(*TEMPLATE_FILE_ID, source.as_bytes()),
        LexerSettings {
            enable_short_tags: false,
        },
    )
}

fn is_plain_decimal_integer(bytes: &[u8]) -> bool {
    match bytes {
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => {
            bytes.len() <= 10 && rest.iter().all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

fn after_call(tokens: &[TokenKind]) -> Option<&[TokenKind]> {
    use TokenKind::{
        LeftParenthesis, LiteralInteger, LiteralString, RightParenthesis, Variable,
    };
    match tokens {
        [LeftParenthesis, RightParenthesis, rest @ ..]
        | [
            LeftParenthesis,
            LiteralString | Variable | LiteralInteger,
            RightParenthesis,
            rest @ ..,
        ] => Some(rest),
        _ => None,
    }
}

fn has_comment(source: &str) -> bool {
    if memchr::memchr2(b'/', b'#', source.as_bytes()).is_none() {
        return false;
    }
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
    if let Some(end) = fast_condition_end(source.as_bytes()) {
        return Some(end);
    }
    delimiter(source, ")").map(|offset| offset + 1)
}

fn fast_condition_end(bytes: &[u8]) -> Option<usize> {
    for (index, &byte) in bytes[1..].iter().enumerate() {
        if byte == b')' {
            return Some(index + 2);
        }
        if is_special_php_byte(byte) || byte == b'(' {
            return None;
        }
    }
    None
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
    if let Some(end) = fast_echo_end(source.as_bytes(), close.as_bytes()) {
        return Some(end);
    }
    delimiter(source, close)
}

fn fast_echo_end(bytes: &[u8], close: &[u8]) -> Option<usize> {
    let first_close = *close.first()?;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == first_close && bytes[index..].starts_with(close) {
            return Some(index);
        }
        if is_special_php_byte(byte) || matches!(byte, b'(' | b')') {
            return None;
        }
    }
    None
}

fn is_special_php_byte(byte: u8) -> bool {
    !byte.is_ascii()
        || (byte < b' ' && !matches!(byte, b'\t' | b'\n' | b'\r'))
        || byte == 0x7f
        || matches!(
            byte,
            b'\'' | b'"' | b'/' | b'#' | b'`' | b'<' | b'?' | b'\\' | b'[' | b']' | b'{' | b'}'
        )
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
    use mago_formatter::presets::FormatterPreset;

    use super::PhpFormatter;
    use crate::engine::Engine;

    #[test]
    fn embedded_expressions_match_mago_statements() {
        let mut php = Engine::with_defaults().php;
        for spaces in [false, true] {
            php.settings.space_around_concatenation_binary_operator = spaces;
            php.settings.space_after_logical_not_unary_prefix_operator = spaces;
            for single in [true, false] {
                php.settings.single_quote = single;
                for expression in [
                    "$user",
                    "$user->profile->name",
                    "!$user->active",
                    "1 . 2",
                    "$x . 2",
                    "1 . $x",
                    "foo('name',1)",
                    "$x??'missing'",
                    "$x?1:2",
                    "['a'=>1,'b'=>2]",
                ] {
                    for depth in [0, 2] {
                        let statement = format!("$result = {expression};");
                        let formatted = php.format_code_uncached(&statement, depth).unwrap();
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

    /// The bladefmt defaults and every Mago preset, each also with one flag flipped.
    fn styles() -> Vec<(String, PhpFormatter)> {
        let defaults = Engine::with_defaults().php;
        let presets = [
            FormatterPreset::Default,
            FormatterPreset::Psr12,
            FormatterPreset::Pint,
            FormatterPreset::Tempest,
            FormatterPreset::Hack,
            FormatterPreset::Drupal,
        ];
        let bases = std::iter::once(("bladefmt".to_owned(), defaults.settings))
            .chain(presets.map(|preset| (preset.name().to_owned(), preset.settings())));
        let mut styles = Vec::new();
        for (base, settings) in bases {
            let value = serde_json::to_value(settings).unwrap();
            let flags = value.as_object().unwrap().iter();
            let flipped = flags.filter_map(|(flag, enabled)| {
                let mut variant = value.clone();
                variant[flag] = (!enabled.as_bool()?).into();
                Some((format!("{base} with {flag} flipped"), variant))
            });
            for (name, variant) in std::iter::once((base.clone(), value.clone())).chain(flipped) {
                let settings = serde_json::from_value(variant).unwrap();
                styles.push((
                    name,
                    PhpFormatter {
                        settings,
                        ..defaults.clone()
                    },
                ));
            }
        }
        styles
    }

    #[test]
    fn expressions_printed_as_written_match_mago() {
        let accepted = [
            "$user",
            "!$user->active",
            "'plain text'",
            "true",
            "false",
            "null",
            "0",
            "42",
            "__('Save changes')",
            "csrf_token()",
            "count($items)",
            "$errors['email']",
            "$items[$index]",
            "$items[0]",
            "$user->profile['name']",
            "$user->posts()",
            "$user->can('edit')->label",
            "!auth()",
        ];
        let rejected = [
            "$user->posts()->first()",
            "isset($user)",
            "print('x')",
            "array('x')",
            "'it\\'s'",
            "\"double\"",
            "__( 'x' )",
            "01",
            "1_000",
            "TRUE",
        ];
        let php = Engine::with_defaults().php;
        for expression in rejected {
            assert!(!php.prints_unchanged(expression), "{expression}");
        }
        for (style, php) in styles() {
            for expression in accepted {
                if !php.prints_unchanged(expression) {
                    continue;
                }
                for depth in [0, 2] {
                    let indent = php.indent(depth);
                    let format = |code: &str| php.format_code_uncached(code, depth);
                    assert_eq!(
                        format(&format!("({expression});")),
                        Some(format!("{indent}{expression};")),
                        "echo {expression} at depth {depth} in {style}"
                    );
                    assert_eq!(
                        format(&format!("_____({expression});")),
                        Some(format!("{indent}_____({expression});")),
                        "argument {expression} at depth {depth} in {style}"
                    );
                }
            }
            for header in [
                "$items as $item",
                "$items as $key => $item",
                "$user->posts() as $post",
            ] {
                assert!(php.prints_foreach_unchanged(header), "{header}");
                for depth in [0, 2] {
                    let indent = php.indent(depth);
                    assert_eq!(
                        php.arguments("foreach", &format!("({header})"), &indent, "\n"),
                        Some(format!("({header})")),
                        "foreach {header} at depth {depth} in {style}"
                    );
                    let formatted = php
                        .format_code_uncached(&format!("foreach ({header}) {{}}"), depth)
                        .unwrap();
                    let expected = formatted
                        .strip_prefix(&indent)
                        .unwrap()
                        .strip_prefix("foreach")
                        .unwrap()
                        .rsplit_once('{')
                        .unwrap()
                        .0
                        .trim();
                    assert_eq!(
                        expected,
                        format!("({header})"),
                        "mago foreach {header} at depth {depth} in {style}"
                    );
                }
            }
        }
    }

    #[test]
    fn cached_results_match_mago_at_each_depth() {
        let mut php = Engine::with_defaults().php;
        php.settings.print_width = 40;
        for use_tabs in [false, true] {
            php.settings.use_tabs = use_tabs;
            for code in [
                "",
                "$total = 1;",
                "(foo($first, $second));",
                "(__('A sentence that nearly fills it'));",
                "($items->filter(fn ($item) => $item->active)->count());",
                "?><?php $bar=1;?>",
            ] {
                for depth in (0..8).rev().chain(0..8) {
                    assert_eq!(
                        php.format_code(code, depth),
                        php.format_code_uncached(code, depth),
                        "{code:?} at depth {depth}, tabs: {use_tabs}"
                    );
                }
            }
        }
    }
}
