use std::fmt::Write as _;
use std::io;

use crate::engine::Engine;

pub enum FormatResult {
    Formatted(String),
    Skipped(&'static str),
}

pub fn format(source: &str, engine: &Engine) -> io::Result<FormatResult> {
    if !has_blade_syntax(source) {
        return engine.format_html(source).map(FormatResult::Formatted);
    }

    let Some(projection) = ConditionalProjection::from_source(source) else {
        return Ok(FormatResult::Skipped(
            "Blade syntax outside supported @if branches",
        ));
    };
    let formatted = match engine.format_html(&projection.html) {
        Ok(formatted) => formatted,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(FormatResult::Skipped(
                "conditional branches could not be parsed as independent HTML",
            ));
        }
        Err(error) => return Err(error),
    };
    match projection.restore(&formatted) {
        Some(restored) => Ok(FormatResult::Formatted(restored)),
        None => Ok(FormatResult::Skipped(
            "the HTML printer could not preserve the directive boundaries",
        )),
    }
}

fn has_blade_syntax(source: &str) -> bool {
    source.contains("{{")
        || source.contains("{!!")
        || source.contains("<?")
        || source.contains("<x-")
        || source.contains("</x-")
        || source.as_bytes().windows(2).any(|pair| {
            pair[0] == b'@' && (pair[1].is_ascii_alphabetic() || matches!(pair[1], b'_' | b'@'))
        })
}

const MARKER: &str = "blade-oxc-boundary";

struct Branch<'a> {
    directive: &'a str,
    closing_directive: Option<&'a str>,
    open_tag: String,
    start_marker: String,
    end_marker: String,
}

struct ConditionalProjection<'a> {
    html: String,
    branches: Vec<Branch<'a>>,
}

impl<'a> ConditionalProjection<'a> {
    fn from_source(source: &'a str) -> Option<Self> {
        if source.contains(MARKER) {
            return None;
        }

        let mut projection = Self {
            html: String::with_capacity(source.len()),
            branches: Vec::new(),
        };
        // None outside a chain. Inside one, remember whether @else was already seen.
        let mut saw_else = None;
        let delimiter = if source.contains('\n') { '\n' } else { '\r' };
        for line in source.split_terminator(delimiter) {
            let line = line.trim_end_matches('\r');
            let directive = line.trim();
            if saw_else.is_none() && is_condition(directive, "@if") {
                projection.open_branch(directive);
                saw_else = Some(false);
            } else if saw_else == Some(false)
                && (directive == "@else" || is_condition(directive, "@elseif"))
            {
                projection.close_branch(None);
                projection.open_branch(directive);
                saw_else = Some(directive == "@else");
            } else if saw_else.is_some() && directive == "@endif" {
                projection.close_branch(Some(directive));
                saw_else = None;
            } else if has_blade_syntax(line) {
                return None;
            } else {
                writeln!(projection.html, "{line}").unwrap();
            }
        }

        if saw_else.is_some() || projection.branches.is_empty() {
            return None;
        }
        Some(projection)
    }

    fn open_branch(&mut self, directive: &'a str) {
        let index = self.branches.len();
        let branch = Branch {
            directive,
            closing_directive: None,
            open_tag: format!("<div {MARKER}=\"{index}\">"),
            start_marker: format!("<!--{MARKER}-start-{index}-->"),
            end_marker: format!("<!--{MARKER}-end-{index}-->"),
        };
        writeln!(self.html, "{}\n{}", branch.open_tag, branch.start_marker).unwrap();
        self.branches.push(branch);
    }

    fn close_branch(&mut self, directive: Option<&'a str>) {
        let branch = self.branches.last_mut().expect("branch is open");
        branch.closing_directive = directive;
        writeln!(self.html, "{}\n</div>", branch.end_marker).unwrap();
    }

    fn restore(&self, html: &str) -> Option<String> {
        let newline = if html.contains("\r\n") {
            "\r\n"
        } else if html.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        let mut lines = html.split_terminator(newline);
        let mut blade = String::with_capacity(html.len());

        for branch in &self.branches {
            let indent = loop {
                let line = lines.next()?;
                let content = line.trim_start_matches([' ', '\t']);
                if content == branch.open_tag {
                    break line.get(..line.len() - content.len())?;
                }
                if line.contains(MARKER) {
                    return None;
                }
                blade.push_str(line);
                blade.push_str(newline);
            };
            let body_indent = lines.next()?.strip_suffix(&branch.start_marker)?;
            let extra_indent = body_indent.strip_prefix(indent)?;
            if extra_indent.is_empty()
                || !extra_indent
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t'))
            {
                return None;
            }

            blade.push_str(indent);
            blade.push_str(branch.directive);
            blade.push_str(newline);
            loop {
                let line = lines.next()?;
                if line.strip_prefix(body_indent) == Some(&branch.end_marker) {
                    break;
                }
                if line.contains(MARKER) {
                    return None;
                }
                blade.push_str(line);
                blade.push_str(newline);
            }
            if lines.next()?.strip_prefix(indent) != Some("</div>") {
                return None;
            }
            if let Some(directive) = branch.closing_directive {
                blade.push_str(indent);
                blade.push_str(directive);
                blade.push_str(newline);
            }
        }
        for line in lines {
            if line.contains(MARKER) {
                return None;
            }
            blade.push_str(line);
            blade.push_str(newline);
        }
        if !html.ends_with(newline) {
            blade.truncate(blade.len() - newline.len());
        }
        Some(blade)
    }
}

fn is_condition(line: &str, name: &str) -> bool {
    let Some(expression) = line.strip_prefix(name).map(str::trim_start) else {
        return false;
    };
    if !expression.starts_with('(') {
        return false;
    }

    // Recognize the argument boundary without rewriting PHP.
    let mut depth = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut chars = expression.char_indices().peekable();
    while let Some((position, character)) = chars.next() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == delimiter {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return expression[position + 1..].trim().is_empty();
                }
            }
            // These forms require PHP-aware scanning.
            '#' | '`' | '<' if character != '<' || expression[position..].starts_with("<<<") => {
                return false;
            }
            '/' if chars
                .peek()
                .is_some_and(|(_, next)| matches!(next, '/' | '*')) =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}
