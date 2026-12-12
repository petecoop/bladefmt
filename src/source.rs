use std::ops::Range;

pub(crate) fn span_in(source: &str, fragment: &str) -> Option<Range<usize>> {
    let start = (fragment.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
    let end = start.checked_add(fragment.len())?;
    (end <= source.len()).then_some(start..end)
}

pub(crate) fn source_newline(source: &str) -> &'static str {
    if source.contains("\r\n") {
        "\r\n"
    } else if source.contains('\r') {
        "\r"
    } else {
        "\n"
    }
}

// Syntax slices borrow the original source. Synthetic boundaries (such as
// an implicit @break) have no source location. Index once for large templates.
pub(crate) struct SourceLines<'a> {
    source: &'a str,
    starts: Vec<usize>,
}

impl<'a> SourceLines<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = vec![0];
        let mut offset = 0;
        while let Some(pos) = memchr::memchr2(b'\n', b'\r', &bytes[offset..]) {
            let index = offset + pos;
            if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                starts.push(index + 2);
                offset = index + 2;
            } else {
                starts.push(index + 1);
                offset = index + 1;
            }
        }
        Self { source, starts }
    }

    pub(crate) fn offset(&self, fragment: &str) -> Option<usize> {
        Some(span_in(self.source, fragment)?.start)
    }

    pub(crate) fn line_at(&self, offset: usize) -> usize {
        self.starts.partition_point(|start| *start <= offset)
    }

    pub(crate) fn line(&self, fragment: &str) -> Option<usize> {
        Some(self.line_at(self.offset(fragment)?))
    }
}

pub(crate) struct EditedSource {
    pub(crate) text: String,
    changes: Vec<(Range<usize>, Range<usize>)>,
}

impl EditedSource {
    pub(crate) fn apply(
        source: &str,
        edits: impl IntoIterator<Item = (Range<usize>, String)>,
    ) -> Option<Self> {
        let mut text = String::with_capacity(source.len());
        let mut changes = Vec::new();
        let mut copied = 0;
        for (original, replacement) in edits {
            text.push_str(source.get(copied..original.start)?);
            source.get(original.clone())?;
            let start = text.len();
            text.push_str(&replacement);
            copied = original.end;
            changes.push((start..text.len(), original));
        }
        text.push_str(&source[copied..]);
        Some(Self { text, changes })
    }

    fn original_offset(&self, offset: usize) -> usize {
        let Some((projected, original)) = self
            .changes
            .iter()
            .rev()
            .find(|(projected, _)| projected.start <= offset)
        else {
            return offset;
        };
        if projected.contains(&offset) {
            original.start
        } else {
            original.end + (offset - projected.end)
        }
    }

    pub(crate) fn original_line(&self, source: &str, line: usize) -> Option<usize> {
        let projected = SourceLines::new(&self.text);
        let offset = *projected.starts.get(line.checked_sub(1)?)?;
        Some(SourceLines::new(source).line_at(self.original_offset(offset)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_repeated_lines_through_multiline_edits() {
        let source = "α\r\n@endif\r\n@endif\r\n@endif";
        let edited = EditedSource::apply(source, [(4..20, "x\r\n".into())]).unwrap();
        assert_eq!(edited.text, "α\r\nx\r\n@endif");
        assert_eq!(edited.original_line(source, 3), Some(4));
        assert_eq!(edited.original_line(source, 0), None);
    }

    #[test]
    fn rejects_overlapping_and_invalid_edits() {
        assert!(
            EditedSource::apply("abc", [(0..2, String::new()), (1..3, String::new())]).is_none()
        );
        assert!(EditedSource::apply("α", [(0..1, String::new())]).is_none());
        assert!(span_in("abc", "different").is_none());
    }
}
