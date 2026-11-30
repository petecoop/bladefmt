use std::borrow::Cow;

use mago_allocator::LocalArena;
use mago_database::file::FileId;
use mago_formatter::{
    Formatter,
    settings::{EndOfLine, FormatSettings},
};
use mago_php_version::PHPVersion;
use mago_syntax::{lexer::Lexer, settings::LexerSettings, token::TokenKind};
use mago_syntax_core::input::Input;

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
        let depth = self.depth(indent);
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
            self.format(&format!("<?php\n{code}\n?>"))?;
            self.statements(&format!("{code}\n;"), depth, newline)
        })
    }

    fn statements(&self, source: &str, depth: usize, newline: &str) -> Option<String> {
        // Let the PHP printer apply the surrounding indentation so it can
        // distinguish code lines from newlines within multiline strings.
        let mut wrapped = String::from("<?php\n");
        for _ in 0..depth {
            wrapped.push_str("{\n");
        }
        wrapped.push_str(source);
        wrapped.push('\n');
        for _ in 0..depth {
            wrapped.push_str("}\n");
        }

        let mut formatter = self.clone();
        formatter.settings.end_of_line = match newline {
            "\r" => EndOfLine::Cr,
            "\r\n" => EndOfLine::Crlf,
            _ => EndOfLine::Lf,
        };
        let mut formatted = formatter.format(&wrapped)?;
        if formatted.lines().any(|line| {
            let line = line.trim_start_matches([' ', '\t']);
            line.starts_with(')') && line.trim_start_matches(')').starts_with("//")
        }) {
            formatted = formatter.format(&format!("<?php\n{formatted}"))?;
        }
        if depth == 0 {
            return Some(formatted);
        }
        let mut lines: Vec<_> = formatted.split(newline).collect();
        let end = lines.len().checked_sub(depth)?;
        if end < depth || lines[end..].iter().any(|line| line.trim() != "}") {
            return None;
        }
        lines.truncate(end);
        if lines[..depth].iter().any(|line| line.trim() != "{") {
            return None;
        }
        Some(lines[depth..].join(newline))
    }

    fn format(&self, source: &str) -> Option<String> {
        let arena = LocalArena::new();
        let formatter = Formatter::new(&arena, self.version, self.settings);
        let formatted = formatter
            .format_code(
                Cow::Borrowed(b"blade.php"),
                Cow::Owned(source.as_bytes().to_vec()),
            )
            .ok()?;
        let php = std::str::from_utf8(formatted).ok()?.strip_prefix("<?php")?;
        Some(
            php.trim_start_matches(['\n', '\r', ' '])
                .trim_end()
                .to_owned(),
        )
    }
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
