//! Candidate spans for the Blade scanner. Oxc validates the projected markup.

pub(crate) fn tag_name(after_lt: &str) -> &str {
    let end = after_lt.find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | '>'));
    &after_lt[..end.unwrap_or(after_lt.len())]
}

pub(crate) fn is_raw_container(name: &str) -> bool {
    ["textarea", "pre", "listing", "xmp", "script", "style"]
        .iter()
        .any(|tag| name.eq_ignore_ascii_case(tag))
}

pub(crate) fn after_close_name<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    source.match_indices("</").find_map(|(index, _)| {
        let tail = &source[index + 2..];
        let (tag, rest) = tail.split_at_checked(name.len())?;
        (tag.eq_ignore_ascii_case(name)
            && (rest.is_empty() || rest.starts_with('>') || rest.starts_with(char::is_whitespace)))
        .then_some(rest)
    })
}

pub(crate) fn raw_container_end(source: &str, body_start: usize, name: &str) -> usize {
    after_close_name(&source[body_start..], name)
        .and_then(|rest| rest.split_once('>'))
        .map_or(source.len(), |(_, tail)| source.len() - tail.len())
}

pub(crate) fn after_comment(source: &str) -> Option<&str> {
    [("{{--", "--}}"), ("<!--", "-->")]
        .into_iter()
        .find_map(|(open, close)| {
            let body = source.strip_prefix(open)?;
            Some(body.split_once(close).map_or("", |(_, tail)| tail))
        })
}
