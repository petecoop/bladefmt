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

#[derive(Clone)]
pub struct PhpFormatter {
    pub version: PHPVersion,
    pub settings: FormatSettings,
    pub no_syntax_check: bool,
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
        let (wrapped, prefix, suffix) = if let Some(control) = control {
            (format!("{control} {source} {{}}"), control, "{}")
        } else {
            (format!("__bladefmt{source};"), "__bladefmt", ";")
        };
        let formatted = self.block(&wrapped, self.depth(indent), newline)?;
        let contents = formatted
            .strip_prefix(indent)?
            .strip_prefix(prefix)?
            .strip_suffix(suffix)?;
        Some(contents.trim().to_owned())
    }

    pub fn echo(&self, source: &str) -> Option<String> {
        let source = source.trim();
        if source.is_empty() {
            return Some(String::new());
        }
        let expression = source.strip_suffix(';').unwrap_or(source);
        let wrapped = format!("<?php echo {expression};");
        let formatted = self.single_line(&wrapped)?;
        Some(
            formatted
                .strip_prefix("echo ")?
                .strip_suffix(';')?
                .to_owned(),
        )
    }

    fn single_line(&self, source: &str) -> Option<String> {
        let php = self.format(source)?;
        (!php.contains(['\r', '\n'])).then_some(php)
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

    pub fn block(&self, source: &str, depth: usize, newline: &str) -> Option<String> {
        // Let the PHP printer apply the surrounding indentation so it can
        // distinguish code lines from newlines within multiline strings.
        let mut wrapped = String::from("<?php\n");
        for _ in 0..depth {
            wrapped.push_str("if (true) {\n");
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
        let formatted = formatter.format(&wrapped)?;
        if depth == 0 {
            return Some(formatted);
        }
        let mut lines: Vec<_> = formatted.split(newline).collect();
        let end = lines.len().checked_sub(depth)?;
        if end < depth || lines[end..].iter().any(|line| line.trim() != "}") {
            return None;
        }
        lines.truncate(end);
        if lines[..depth]
            .iter()
            .any(|line| line.trim() != "if (true) {")
        {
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
