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

const PHP_CACHE_LIMIT: usize = 2048;
const PHP_CACHE_MAX_LEN: usize = 512;

struct PhpCache {
    outer: (PHPVersion, FormatSettings),
    entries: FxHashMap<(usize, u8, usize), FxHashMap<String, Option<String>>>,
    flat_entries: FxHashMap<(usize, u8), FxHashMap<String, Option<String>>>,
    count: usize,
}

thread_local! {
    static PHP_ARENA: RefCell<LocalArena> = const { RefCell::new(LocalArena::new()) };
    static PHP_CACHE: RefCell<Option<PhpCache>> = const { RefCell::new(None) };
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
        let formatted = format_simple_expr(expression, &self.settings)?;
        (depth * self.settings.tab_width + formatted.len() + 6 <= self.settings.print_width)
            .then_some(formatted)
    }

    fn fast_arguments(
        &self,
        directive: &str,
        control: Option<&str>,
        source: &str,
        depth: usize,
    ) -> Option<String> {
        let inner = source.strip_prefix('(')?.strip_suffix(')')?.trim();
        if inner.is_empty() || inner.ends_with(',') {
            return None;
        }
        let overhead = directive.len() + 4;
        let formatted = match control {
            None => format_simple_arg_list(inner, &self.settings)?,
            Some("foreach") => {
                let (iter, binding) = inner.split_once(" as ")?;
                let iter = format_simple_atom(iter.trim_end(), &self.settings, 0)?;
                let binding = binding.trim_start();
                if let Some((key, value)) = binding.split_once("=>") {
                    let key = key.trim_end();
                    let value = value.trim_start();
                    (is_simple_var(key) && is_simple_var(value))
                        .then(|| format!("{iter} as {key} => {value}"))?
                } else {
                    is_simple_var(binding).then(|| format!("{iter} as {binding}"))?
                }
            }
            _ => return None,
        };
        (depth * self.settings.tab_width + formatted.len() + overhead <= self.settings.print_width)
            .then(|| format!("({formatted})"))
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
        if format_simple_expr(code.trim(), &self.settings).is_some() {
            return true;
        }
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
        if source.len() <= PHP_CACHE_MAX_LEN {
            let mut base_settings = self.settings;
            base_settings.print_width = 0;
            base_settings.end_of_line = EndOfLine::Lf;
            let outer = (self.version, base_settings);
            let flat_meta = (self.settings.print_width, self.settings.end_of_line as u8);
            let meta = (flat_meta.0, flat_meta.1, depth);
            let hit = PHP_CACHE.with_borrow(|slot| {
                let cache = slot.as_ref().filter(|cache| cache.outer == outer)?;
                if let Some(exact) = cache
                    .entries
                    .get(&meta)
                    .and_then(|map| map.get(source.as_str()))
                {
                    return Some(exact.clone());
                }
                let flat = cache
                    .flat_entries
                    .get(&flat_meta)
                    .and_then(|map| map.get(source.as_str()))?;
                match flat {
                    None => Some(None),
                    Some(body) => {
                        if depth * self.settings.tab_width + body.len() + 2
                            <= self.settings.print_width
                        {
                            if body.is_empty() || depth == 0 {
                                Some(Some(body.clone()))
                            } else {
                                let mut out = self.indent(depth);
                                out.push_str(body);
                                Some(Some(out))
                            }
                        } else {
                            None
                        }
                    }
                }
            });
            if let Some(cached) = hit {
                return cached;
            }
            let result = self.format_indented_uncached(source.clone(), depth);
            let flat_body = match &result {
                None => Some(None),
                Some(formatted) => {
                    let stripped = if depth == 0 {
                        Some(formatted.as_str())
                    } else if formatted.is_empty() {
                        Some("")
                    } else {
                        formatted.strip_prefix(&self.indent(depth))
                    };
                    stripped
                        .filter(|body| !body.contains(['\r', '\n', '\t']) && body.is_ascii())
                        .map(|body| Some(body.to_owned()))
                }
            };
            PHP_CACHE.with_borrow_mut(|slot| {
                let cache = slot.get_or_insert_with(|| PhpCache {
                    outer,
                    entries: FxHashMap::default(),
                    flat_entries: FxHashMap::default(),
                    count: 0,
                });
                if cache.outer != outer || cache.count >= PHP_CACHE_LIMIT {
                    cache.outer = outer;
                    cache.entries.clear();
                    cache.flat_entries.clear();
                    cache.count = 0;
                }
                if let Some(flat) = flat_body {
                    cache
                        .flat_entries
                        .entry(flat_meta)
                        .or_default()
                        .insert(source, flat);
                } else {
                    cache
                        .entries
                        .entry(meta)
                        .or_default()
                        .insert(source, result.clone());
                }
                cache.count += 1;
            });
            return result;
        }
        self.format_indented_uncached(source, depth)
    }

    fn format_indented_uncached(&self, source: String, depth: usize) -> Option<String> {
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

fn is_php_keyword_ident(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "exit"
            | "die"
            | "eval"
            | "array"
            | "list"
            | "match"
            | "fn"
            | "function"
            | "clone"
            | "print"
            | "include"
            | "include_once"
            | "require"
            | "require_once"
            | "declare"
            | "switch"
            | "if"
            | "elseif"
            | "for"
            | "foreach"
            | "while"
            | "catch"
            | "return"
            | "yield"
            | "throw"
            | "new"
            | "echo"
            | "unset"
            | "isset"
            | "empty"
            | "class"
            | "interface"
            | "trait"
            | "enum"
            | "namespace"
            | "use"
            | "const"
            | "var"
            | "public"
            | "private"
            | "protected"
            | "static"
            | "abstract"
            | "final"
            | "readonly"
            | "extends"
            | "implements"
            | "global"
            | "goto"
            | "try"
            | "finally"
            | "default"
            | "case"
            | "break"
            | "continue"
            | "do"
            | "else"
            | "endif"
            | "endfor"
            | "endforeach"
            | "endwhile"
            | "endswitch"
            | "enddeclare"
            | "and"
            | "or"
            | "xor"
            | "instanceof"
            | "insteadof"
            | "as"
            | "callable"
            | "iterable"
            | "self"
            | "parent"
            | "true"
            | "false"
            | "null"
    )
}

fn is_simple_var(text: &str) -> bool {
    text.strip_prefix('$').is_some_and(is_php_ident)
}

fn is_simple_uint(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.len() == 1 && bytes[0].is_ascii_digit())
        || (bytes.len() > 1
            && bytes.len() <= 18
            && matches!(bytes[0], b'1'..=b'9')
            && bytes[1..].iter().all(u8::is_ascii_digit))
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

fn split_top_level_commas(text: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let bytes = text.as_bytes();
    let mut in_quote = false;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if in_quote {
            if byte == b'\\' {
                return None;
            }
            if byte == b'\'' {
                in_quote = false;
            }
            continue;
        }
        match byte {
            b'\'' => in_quote = true,
            b'"' | b'{' | b'}' => return None,
            b'(' => paren += 1,
            b')' => paren = paren.checked_sub(1)?,
            b'[' => bracket += 1,
            b']' => bracket = bracket.checked_sub(1)?,
            b',' if paren == 0 && bracket == 0 => {
                parts.push(text[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    if in_quote || paren != 0 || bracket != 0 {
        return None;
    }
    parts.push(text[start..].trim());
    Some(parts)
}

fn format_simple_arg_list(text: &str, settings: &FormatSettings) -> Option<String> {
    let parts = split_top_level_commas(text)?;
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    for (index, part) in parts.into_iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&format_simple_expr(part, settings)?);
    }
    Some(out)
}

fn format_call_args(args: &str, settings: &FormatSettings, depth: usize) -> Option<String> {
    let args = args.trim();
    if args.is_empty() {
        return Some(String::new());
    }
    if depth >= 2 || args.ends_with(',') {
        return None;
    }
    let parts = split_top_level_commas(args)?;
    if parts.len() > 4 {
        return None;
    }
    let mut out = String::with_capacity(args.len());
    for (index, part) in parts.into_iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&format_simple_atom(part, settings, depth + 1)?);
    }
    Some(out)
}

fn format_simple_atom(text: &str, settings: &FormatSettings, depth: usize) -> Option<String> {
    if text.is_empty() || text.contains(['\r', '\n', '\t', '"', '\\', '/', '#']) {
        return None;
    }
    if let Some(rest) = text.strip_prefix('!') {
        if settings.space_after_logical_not_unary_prefix_operator || rest.starts_with('!') {
            return None;
        }
        let inner = format_simple_chain(rest, settings, depth)?;
        return Some(format!("!{inner}"));
    }
    if settings.single_quote && is_simple_single_quoted_string(text) {
        return Some(text.to_owned());
    }
    if is_simple_uint(text) {
        return Some(text.to_owned());
    }
    if !settings.uppercase_literal_keyword && matches!(text, "true" | "false" | "null") {
        return Some(text.to_owned());
    }
    if text.starts_with('[') && text.ends_with(']') {
        return format_simple_array(text, settings, depth);
    }
    format_simple_chain(text, settings, depth)
}

fn format_simple_array(text: &str, settings: &FormatSettings, depth: usize) -> Option<String> {
    if depth >= 2 {
        return None;
    }
    let inner = text[1..text.len() - 1].trim();
    if inner.is_empty() {
        return Some("[]".to_owned());
    }
    if inner.ends_with(',') {
        return None;
    }
    let parts = split_top_level_commas(inner)?;
    if parts.len() > 4 {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    out.push('[');
    for (index, part) in parts.into_iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        if index > 0 {
            out.push_str(", ");
        }
        if let Some((key, value)) = split_top_level_arrow(part) {
            let key = format_simple_atom(key, settings, depth + 1)?;
            let value = format_simple_atom(value, settings, depth + 1)?;
            out.push_str(&key);
            out.push_str(" => ");
            out.push_str(&value);
        } else {
            out.push_str(&format_simple_atom(part, settings, depth + 1)?);
        }
    }
    out.push(']');
    Some(out)
}

fn split_top_level_arrow(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut in_quote = false;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut found = None;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_quote {
            if byte == b'\\' {
                return None;
            }
            if byte == b'\'' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        match byte {
            b'\'' => in_quote = true,
            b'(' => paren += 1,
            b')' => paren = paren.checked_sub(1)?,
            b'[' => bracket += 1,
            b']' => bracket = bracket.checked_sub(1)?,
            b'=' if paren == 0 && bracket == 0 && bytes.get(i + 1) == Some(&b'>') => {
                if found.is_some() {
                    return None;
                }
                found = Some(i);
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    let pos = found?;
    Some((text[..pos].trim_end(), text[pos + 2..].trim_start()))
}

fn format_simple_chain(text: &str, settings: &FormatSettings, depth: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor;
    let mut calls = 0usize;

    if bytes.first() == Some(&b'$') {
        let end = 1 + bytes[1..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count();
        let var = &text[..end];
        if !is_simple_var(var) {
            return None;
        }
        out.push_str(var);
        cursor = end;
    } else {
        let name_end = bytes
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count();
        let name = &text[..name_end];
        if !is_php_ident(name) || is_php_keyword_ident(name) {
            return None;
        }
        if bytes.get(name_end) == Some(&b'(') {
            let close = find_matching_paren(text, name_end)?;
            let args = format_call_args(&text[name_end + 1..close], settings, depth)?;
            out.push_str(name);
            out.push('(');
            out.push_str(&args);
            out.push(')');
            cursor = close + 1;
            calls += 1;
        } else if bytes[name_end..].starts_with(b"::") {
            let member_start = name_end + 2;
            let member_len = bytes[member_start..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            let member = &text[member_start..member_start + member_len];
            if !is_php_ident(member)
                || (member.eq_ignore_ascii_case("class") && member != "class")
            {
                return None;
            }
            out.push_str(name);
            out.push_str("::");
            out.push_str(member);
            cursor = member_start + member_len;
            if bytes.get(cursor) == Some(&b'(') {
                let close = find_matching_paren(text, cursor)?;
                let args = format_call_args(&text[cursor + 1..close], settings, depth)?;
                out.push('(');
                out.push_str(&args);
                out.push(')');
                cursor = close + 1;
                calls += 1;
            }
        } else {
            return None;
        }
    }

    while cursor < bytes.len() {
        let arrow = if bytes[cursor..].starts_with(b"->") {
            Some("->")
        } else if bytes[cursor..].starts_with(b"?->") {
            Some("?->")
        } else {
            None
        };
        if let Some(arrow) = arrow {
            let member_start = cursor + arrow.len();
            let member_len = bytes[member_start..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            let member = &text[member_start..member_start + member_len];
            if !is_php_ident(member) {
                return None;
            }
            out.push_str(arrow);
            out.push_str(member);
            cursor = member_start + member_len;
            if bytes.get(cursor) == Some(&b'(') {
                calls += 1;
                if calls > 2 {
                    return None;
                }
                let close = find_matching_paren(text, cursor)?;
                let args = format_call_args(&text[cursor + 1..close], settings, depth)?;
                out.push('(');
                out.push_str(&args);
                out.push(')');
                cursor = close + 1;
            }
        } else if bytes[cursor] == b'[' {
            let close = cursor + 1 + memchr::memchr(b']', &bytes[cursor + 1..])?;
            let key = &text[cursor + 1..close];
            if !(is_simple_var(key)
                || is_simple_uint(key)
                || (settings.single_quote && is_simple_single_quoted_string(key)))
            {
                return None;
            }
            out.push('[');
            out.push_str(key);
            out.push(']');
            cursor = close + 1;
        } else {
            return None;
        }
    }
    Some(out)
}

fn find_matching_paren(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_quote = false;
    for (index, &byte) in bytes.iter().enumerate().skip(open) {
        if in_quote {
            if byte == b'\\' {
                return None;
            }
            if byte == b'\'' {
                in_quote = false;
            }
            continue;
        }
        match byte {
            b'\'' => in_quote = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_top_level_binary_op(text: &str) -> Option<(usize, &'static str)> {
    const OPS: &[&str] = &[
        "===", "!==", "==", "!=", ">=", "<=", "??", "&&", "||", ">", "<",
    ];
    let bytes = text.as_bytes();
    let mut in_quote = false;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut found = None;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_quote {
            if byte == b'\\' {
                return None;
            }
            if byte == b'\'' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        match byte {
            b'\'' => {
                in_quote = true;
                i += 1;
            }
            b'"' | b'{' | b'}' => return None,
            b'(' => {
                paren += 1;
                i += 1;
            }
            b')' => {
                paren = paren.checked_sub(1)?;
                i += 1;
            }
            b'[' => {
                bracket += 1;
                i += 1;
            }
            b']' => {
                bracket = bracket.checked_sub(1)?;
                i += 1;
            }
            _ if paren == 0 && bracket == 0 => {
                if bytes[i..].starts_with(b"?->") {
                    i += 3;
                    continue;
                }
                if bytes[i..].starts_with(b"->")
                    || bytes[i..].starts_with(b"=>")
                    || bytes[i..].starts_with(b"::")
                {
                    i += 2;
                    continue;
                }
                if byte == b'.'
                    && bytes.get(i + 1).is_none_or(|&n| n != b'.' && n != b'=')
                    && i > 0
                    && !bytes[i - 1].is_ascii_digit()
                    && bytes.get(i + 1).is_some_and(|n| !n.is_ascii_digit())
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((i, "."));
                    i += 1;
                    continue;
                }
                if let Some(&op) = OPS.iter().find(|op| bytes[i..].starts_with(op.as_bytes())) {
                    if found.is_some() {
                        return None;
                    }
                    // Reject `<=>`, `<>`, `<<`, `>>`, `?.`, etc.
                    if matches!(op, ">" | "<")
                        && bytes
                            .get(i + 1)
                            .is_some_and(|&next| matches!(next, b'=' | b'>' | b'<'))
                    {
                        return None;
                    }
                    found = Some((i, op));
                    i += op.len();
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    if in_quote || paren != 0 || bracket != 0 {
        return None;
    }
    found
}

fn find_top_level_ternary(text: &str) -> Option<(usize, Option<usize>)> {
    let bytes = text.as_bytes();
    let mut in_quote = false;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut q_pos = None;
    let mut colon_pos = None;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_quote {
            if byte == b'\\' {
                return None;
            }
            if byte == b'\'' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        match byte {
            b'\'' => in_quote = true,
            b'"' | b'{' | b'}' => return None,
            b'(' => paren += 1,
            b')' => paren = paren.checked_sub(1)?,
            b'[' => bracket += 1,
            b']' => bracket = bracket.checked_sub(1)?,
            b'?' if paren == 0 && bracket == 0 => {
                if bytes[i..].starts_with(b"?->") {
                    i += 3;
                    continue;
                }
                if bytes[i..].starts_with(b"??") {
                    i += 2;
                    continue;
                }
                if q_pos.is_some() {
                    return None;
                }
                q_pos = Some(i);
                if bytes.get(i + 1) == Some(&b':') {
                    return Some((i, None));
                }
            }
            b':' if paren == 0 && bracket == 0 => {
                if bytes[i..].starts_with(b"::") {
                    i += 2;
                    continue;
                }
                if q_pos.is_none() || colon_pos.is_some() {
                    return None;
                }
                colon_pos = Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    if in_quote || paren != 0 || bracket != 0 {
        return None;
    }
    Some((q_pos?, Some(colon_pos?)))
}

fn format_simple_binary_or_atom(
    text: &str,
    settings: &FormatSettings,
    allow_coalesce: bool,
) -> Option<String> {
    if let Some((op_pos, op)) = find_top_level_binary_op(text) {
        if !allow_coalesce && op == "??" {
            return None;
        }
        let lhs = text[..op_pos].trim_end();
        let rhs = text[op_pos + op.len()..].trim_start();
        let lhs = format_simple_atom(lhs, settings, 0)?;
        let rhs = format_simple_atom(rhs, settings, 0)?;
        if op == "." && !settings.space_around_concatenation_binary_operator {
            return Some(format!("{lhs}.{rhs}"));
        }
        return Some(format!("{lhs} {op} {rhs}"));
    }
    format_simple_atom(text, settings, 0)
}

fn format_simple_expr(text: &str, settings: &FormatSettings) -> Option<String> {
    if text.is_empty() || text.contains(['\r', '\n', '\t', '"', '\\', '/', '#']) {
        return None;
    }
    if memchr::memchr(b'?', text.as_bytes()).is_some()
        && let Some((q_pos, colon_pos)) = find_top_level_ternary(text)
    {
        return match colon_pos {
            None => {
                let left = format_simple_binary_or_atom(text[..q_pos].trim_end(), settings, false)?;
                let right = format_simple_atom(text[q_pos + 2..].trim_start(), settings, 0)?;
                Some(format!("{left} ?: {right}"))
            }
            Some(colon_pos) => {
                let cond = format_simple_binary_or_atom(text[..q_pos].trim_end(), settings, false)?;
                let then_expr = format_simple_atom(
                    text[q_pos + 1..colon_pos].trim(),
                    settings,
                    0,
                )?;
                let else_expr =
                    format_simple_atom(text[colon_pos + 1..].trim_start(), settings, 0)?;
                Some(format!("{cond} ? {then_expr} : {else_expr}"))
            }
        };
    }
    format_simple_binary_or_atom(text, settings, true)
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
    if let Some(fast) = fast_delimiter(source, close) {
        return fast;
    }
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

fn fast_delimiter(source: &str, close: &str) -> Option<Option<usize>> {
    let bytes = source.as_bytes();
    let close_bytes = close.as_bytes();
    let is_paren = close == ")";
    let mut stack = [0u8; 32];
    let mut depth = 0usize;
    let mut i = if is_paren {
        stack[0] = b')';
        depth = 1;
        1
    } else {
        0
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'\'' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            if i > bytes.len() {
                return None;
            }
            continue;
        }
        if b == b'"' {
            i += 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'$' | b'{' => return None,
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            if i > bytes.len() {
                return None;
            }
            continue;
        }
        match b {
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => return None,
            b'#' | b'`' => return None,
            b'<' if bytes[i..].starts_with(b"<<<") => return None,
            b'?' if bytes.get(i + 1) == Some(&b'>') => return None,
            b'(' => {
                if depth >= stack.len() {
                    return None;
                }
                stack[depth] = b')';
                depth += 1;
            }
            b'[' => {
                if depth >= stack.len() {
                    return None;
                }
                stack[depth] = b']';
                depth += 1;
            }
            b'{' => {
                if depth >= stack.len() {
                    return None;
                }
                stack[depth] = b'}';
                depth += 1;
            }
            b')' => {
                if is_paren && depth == 1 {
                    return Some(Some(i));
                }
                if depth == 0 || stack[depth - 1] != b')' {
                    return Some(None);
                }
                depth -= 1;
            }
            b']' => {
                if depth == 0 || stack[depth - 1] != b']' {
                    return Some(None);
                }
                depth -= 1;
            }
            b'}' => {
                if !is_paren && depth == 0 && bytes[i..].starts_with(close_bytes) {
                    return Some(Some(i));
                }
                if depth == 0 || stack[depth - 1] != b'}' {
                    return Some(None);
                }
                depth -= 1;
            }
            b'!' if !is_paren && depth == 0 && bytes[i..].starts_with(close_bytes) => {
                return Some(Some(i));
            }
            _ => {}
        }
        i += 1;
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
