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

    let Some(block) = OuterIf::parse(source) else {
        return Ok(FormatResult::Skipped(
            "Blade syntax outside the supported outer @if",
        ));
    };
    let projected = block.project();
    let formatted = match engine.format_html(&projected) {
        Ok(formatted) => formatted,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(FormatResult::Skipped(
                "conditional branches could not be parsed as independent HTML",
            ));
        }
        Err(error) => return Err(error),
    };
    match block.restore(&formatted) {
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
    body: Vec<&'a str>,
}

struct OuterIf<'a> {
    branches: Vec<Branch<'a>>,
    end: &'a str,
}

impl<'a> OuterIf<'a> {
    // This projection only accepts a whole-template conditional with Blade-free branches.
    fn parse(source: &'a str) -> Option<Self> {
        if source.contains(MARKER) || source.trim_start().starts_with('\u{feff}') {
            return None;
        }

        let mut lines = source
            .trim_matches([' ', '\t', '\r', '\n'])
            .split_terminator(if source.contains('\n') { '\n' } else { '\r' })
            .map(|line| line.trim_end_matches('\r'));
        let first = lines.next()?.trim_start();
        let end = lines.next_back()?.trim_start();
        if !is_condition(first, "@if") || end != "@endif" {
            return None;
        }

        let mut branches = vec![Branch {
            directive: first,
            body: Vec::new(),
        }];
        let mut saw_else = false;
        for line in lines {
            let directive = line.trim_start();
            if !saw_else && (directive.trim_end() == "@else" || is_condition(directive, "@elseif"))
            {
                saw_else = directive.trim_end() == "@else";
                branches.push(Branch {
                    directive,
                    body: Vec::new(),
                });
            } else if has_blade_syntax(line) {
                return None;
            } else {
                branches.last_mut()?.body.push(line);
            }
        }
        Some(Self { branches, end })
    }

    fn project(&self) -> String {
        let mut html = String::new();
        for (index, branch) in self.branches.iter().enumerate() {
            let open = format!("<div {MARKER}=\"{index}\">");
            let start = format!("<!--{MARKER}-start-{index}-->");
            let end = format!("<!--{MARKER}-end-{index}-->");
            writeln!(html, "{open}\n{start}").unwrap();
            for line in &branch.body {
                writeln!(html, "{line}").unwrap();
            }
            writeln!(html, "{end}\n</div>").unwrap();
        }
        html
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
        let mut blade = String::new();
        for (index, branch) in self.branches.iter().enumerate() {
            let open = format!("<div {MARKER}=\"{index}\">");
            let start = format!("<!--{MARKER}-start-{index}-->");
            let end = format!("<!--{MARKER}-end-{index}-->");
            if lines.next()? != open {
                return None;
            }
            let indent = lines.next()?.strip_suffix(&start)?;
            if indent.is_empty() || !indent.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
                return None;
            }
            blade.push_str(branch.directive);
            blade.push_str(newline);
            loop {
                let line = lines.next()?;
                if line.strip_prefix(indent) == Some(&end) {
                    break;
                }
                if line.contains(MARKER) {
                    return None;
                }
                blade.push_str(line);
                blade.push_str(newline);
            }
            if lines.next()? != "</div>" {
                return None;
            }
        }
        if lines.next().is_some() {
            return None;
        }
        blade.push_str(self.end);
        if html.ends_with(newline) {
            blade.push_str(newline);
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
