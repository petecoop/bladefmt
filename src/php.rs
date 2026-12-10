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

thread_local! {
    static PHP_ARENA: RefCell<LocalArena> = const { RefCell::new(LocalArena::new()) };
}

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
        let control = match directive {
            "foreach" | "forelse" => Some("foreach"),
            "for" => Some("for"),
            _ => None,
        };
        let depth = self.depth(indent);
        if let Some(fast) = self.fast_arguments(directive, control, source, depth) {
            return Some(fast);
        }
        // A Blade directive can take a comma-separated argument list even
        // when the directive name has no PHP equivalent.
        let placeholder;
        let (wrapped, prefix) = if let Some(control) = control {
            (format!("{control} {source} {{}}"), control)
        } else {
            // Match the Blade directive's width, including its leading @.
            placeholder = "_".repeat(directive.len() + 1);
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

    pub fn echo(&self, source: &str) -> Option<String> {
        let formatted = self.echo_at(source, "", "\n")?;
        (!formatted.contains(['\r', '\n'])).then_some(formatted)
    }

    pub fn echo_at(&self, source: &str, indent: &str, newline: &str) -> Option<String> {
        let source = source.trim();
        if source.is_empty() {
            return Some(String::new());
        }
        let expression = source.strip_suffix(';').unwrap_or(source);
        let depth = self.depth(indent);
        if let Some(fast) = self.fast_echo(expression, depth) {
            return Some(fast);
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

    fn fast_echo(&self, expression: &str, depth: usize) -> Option<String> {
        if depth * self.settings.tab_width + expression.len() + 6 > self.settings.print_width {
            return None;
        }
        is_simple_php_expr(expression, &self.settings).then(|| expression.to_owned())
    }

    fn fast_arguments(
        &self,
        directive: &str,
        control: Option<&str>,
        source: &str,
        depth: usize,
    ) -> Option<String> {
        let inner = source.strip_prefix('(')?.strip_suffix(')')?.trim();
        let overhead = directive.len() + 4;
        if depth * self.settings.tab_width + inner.len() + overhead > self.settings.print_width {
            return None;
        }
        match control {
            None => is_simple_php_expr(inner, &self.settings).then(|| format!("({inner})")),
            Some("foreach") => {
                let (iter, binding) = inner.split_once(" as ")?;
                let iter = iter.trim_end();
                let binding = binding.trim_start();
                if !is_simple_var_or_prop(iter) {
                    return None;
                }
                if let Some((key, value)) = binding.split_once("=>") {
                    let key = key.trim_end();
                    let value = value.trim_start();
                    (is_simple_var(key) && is_simple_var(value))
                        .then(|| format!("({iter} as {key} => {value})"))
                } else {
                    is_simple_var(binding).then(|| format!("({iter} as {binding})"))
                }
            }
            _ => None,
        }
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
        PHP_ARENA.with_borrow_mut(|arena| {
            arena.reset();
            let program = parse_file_with_settings(&*arena, &file, ParserSettings::default());
            program.errors.is_empty()
        })
    }

    fn statements(&self, source: &str, depth: usize, newline: &str) -> Option<String> {
        let mut wrapped = String::with_capacity(source.len() + 7);
        wrapped.push_str("<?php\n");
        wrapped.push_str(source);
        wrapped.push('\n');

        let mut formatter = self.clone();
        formatter.settings.end_of_line = match newline {
            "\r" => EndOfLine::Cr,
            "\r\n" => EndOfLine::Crlf,
            _ => EndOfLine::Lf,
        };
        let mut formatted = formatter.format_indented(wrapped, depth)?;
        if formatted.lines().any(|line| {
            let line = line.trim_start_matches([' ', '\t']);
            line.starts_with(')') && line.trim_start_matches(')').starts_with("//")
        }) {
            let mut rerun = String::with_capacity(formatted.len() + 7);
            rerun.push_str("<?php\n");
            rerun.push_str(&formatted);
            rerun.push('\n');
            formatted = formatter.format_indented(rerun, depth)?;
        }
        Some(formatted)
    }

    fn format_indented(&self, source: String, depth: usize) -> Option<String> {
        let file = File::ephemeral(Cow::Borrowed(b"blade.php"), Cow::Owned(source.into_bytes()));
        PHP_ARENA.with_borrow_mut(|arena| {
            arena.reset();
            let program = parse_file_with_settings(&*arena, &file, ParserSettings::default());
            if !program.errors.is_empty() {
                return None;
            }
            let formatter = Formatter::new(&*arena, self.version, self.settings);
            let mut document = formatter.build(&file, program);
            for _ in 0..depth {
                document = Document::Indent(vec_in![&*arena; document]);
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

fn is_php_ident(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes
        .first()
        .is_some_and(|&byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes[1..]
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_simple_var(text: &str) -> bool {
    text.strip_prefix('$').is_some_and(is_php_ident)
}

fn is_simple_var_or_prop(text: &str) -> bool {
    let mut parts = text.split("->");
    let Some(first) = parts.next() else {
        return false;
    };
    is_simple_var(first) && parts.all(is_php_ident)
}

fn is_simple_single_quoted_string(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2
        && bytes[0] == b'\''
        && bytes[bytes.len() - 1] == b'\''
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|&byte| (0x20..=0x7E).contains(&byte) && !matches!(byte, b'\'' | b'"' | b'\\'))
}

fn is_simple_php_expr(text: &str, settings: &FormatSettings) -> bool {
    is_simple_var_or_prop(text)
        || (!settings.space_after_logical_not_unary_prefix_operator
            && text.strip_prefix('!').is_some_and(is_simple_var_or_prop))
        || (settings.single_quote && is_simple_single_quoted_string(text))
}

fn lexer(source: &str) -> Lexer<'_> {
    Lexer::scripting(
        Input::new(FileId::new(b"template.php"), source.as_bytes()),
        LexerSettings {
            enable_short_tags: false,
        },
    )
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
