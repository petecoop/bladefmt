use super::template::{BoundaryText, split_line};

pub(super) fn standalone_comment(source: &str) -> Option<(BoundaryText<'_>, &str)> {
    let source = source.trim_start_matches([' ', '\t']);
    let (open, close) = if source.starts_with("{{--") {
        ("{{--", "--}}")
    } else if is_html_ignored_directive(split_line(source).0) {
        ("<!--", "-->")
    } else {
        return None;
    };
    let comment = source.strip_prefix(open)?;
    let end = comment.find(close)?;
    let body = &comment[..end];
    let (trailing, remaining) = split_line(&comment[end + close.len()..]);
    if !trailing.trim().is_empty() {
        return None;
    }

    let opening = &source[..open.len() + end + close.len()];
    let separator = &source[opening.len() + trailing.len()..source.len() - remaining.len()];
    let mut closing = None;
    let mut last_separator = "";
    let (protected, rest) = match body.trim() {
        "blade-formatter-disable-next-line" | "prettier-ignore" => {
            if remaining.is_empty() {
                return None;
            }
            let (line, rest) = split_line(remaining);
            last_separator = &remaining[line.len()..remaining.len() - rest.len()];
            (line, rest)
        }
        "blade-formatter-disable" | "prettier-ignore-start" => {
            let end_marker = if body.trim() == "prettier-ignore-start" {
                "prettier-ignore-end"
            } else {
                "blade-formatter-enable"
            };
            let mut rest = remaining;
            loop {
                if rest.is_empty() {
                    return None;
                }
                let (line, next) = split_line(rest);
                if line
                    .trim()
                    .strip_prefix(open)
                    .and_then(|text| text.strip_suffix(close))
                    .is_some_and(|text| text.trim() == end_marker)
                {
                    closing = Some(line.trim());
                    break (&remaining[..remaining.len() - rest.len()], next);
                }
                rest = next;
            }
        }
        "blade-formatter-enable" | "prettier-ignore-end" => {
            return None;
        }
        _ => {
            return Some((
                BoundaryText::Comment {
                    source: opening,
                    body,
                },
                remaining,
            ));
        }
    };
    let allow_terminal_tag = body.trim() == "prettier-ignore"
        && (rest.is_empty() || rest.trim_start().starts_with("{{-- prettier-ignore --}}"));
    Some((
        BoundaryText::Protected {
            opening,
            separator,
            body: protected,
            closing,
            last_separator,
            allow_terminal_tag,
        },
        rest,
    ))
}

pub(super) fn is_html_ignored_directive(line: &str) -> bool {
    line.trim()
        .strip_prefix("<!--")
        .and_then(|body| body.strip_suffix("-->"))
        .is_some_and(|body| {
            matches!(
                body.trim(),
                "prettier-ignore" | "prettier-ignore-start" | "prettier-ignore-end"
            )
        })
}
