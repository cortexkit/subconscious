use std::ops::Range;

use crate::draw::width;
use crate::model::LogLine;

pub(super) const MESSAGE_X: i32 = 23;

pub(super) fn message_width(w: i32) -> usize {
    (w - MESSAGE_X - 3).max(0) as usize
}

fn columns(ch: &str) -> usize {
    // Canvas advances at least one cell for every character it draws.
    width(ch).max(1)
}

pub(super) fn row_width(text: &str) -> usize {
    text.char_indices()
        .map(|(at, ch)| columns(&text[at..at + ch.len_utf8()]))
        .sum()
}

/// Byte ranges into the original message, including the spaces at breaks.
fn wrap(text: &str, width: usize) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = 0;
    let mut empty = text.is_empty();
    std::iter::from_fn(move || {
        if start == text.len() {
            return std::mem::take(&mut empty).then_some(0..0);
        }
        let mut used = 0;
        let mut word_seen = false;
        let mut word_break = None;
        let mut end = text.len();
        for (i, ch) in text[start..].char_indices() {
            let at = start + i;
            let next = at + ch.len_utf8();
            used += columns(&text[at..next]);
            if ch.is_whitespace() && word_seen {
                word_break = Some(if used <= width { next } else { at });
            } else if !ch.is_whitespace() {
                word_seen = true;
            }
            if used > width {
                // Always advance, even if a single glyph is wider than the row.
                end = word_break.unwrap_or(if at == start { next } else { at });
                break;
            }
        }
        Some(std::mem::replace(&mut start, end)..end)
    })
}

pub(super) struct Row {
    pub line: usize,
    pub bytes: Range<usize>,
}

/// A wrapped layout maps display rows to their logical line and message slice.
/// In the one-row view those indexes are identical and need no mapping.
pub(super) struct Layout {
    pub wrapped: Option<Vec<Row>>,
    len: usize,
}

impl Layout {
    pub fn new(lines: &[&LogLine], w: i32, full: bool) -> Self {
        let wrapped = full.then(|| {
            lines
                .iter()
                .enumerate()
                .flat_map(|(line, l)| {
                    wrap(&l.message, message_width(w)).map(move |bytes| Row { line, bytes })
                })
                .collect()
        });
        Self {
            wrapped,
            len: lines.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.wrapped.as_ref().map_or(self.len, Vec::len)
    }

    pub fn line_at(&self, row: usize) -> usize {
        match &self.wrapped {
            Some(rows) => rows.get(row).map_or(0, |r| r.line),
            None => row,
        }
    }

    pub fn row_at(&self, line: usize, byte: usize) -> usize {
        match &self.wrapped {
            Some(rows) => rows.partition_point(|r| {
                r.line < line || (r.line == line && r.bytes.end <= byte && !r.bytes.is_empty())
            }),
            None => line,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_wrap_preserves_each_character_and_counts_wide_glyphs() {
        let text = "alpha beta  界面 path/verylong 🙂";
        let parts: Vec<_> = wrap(text, 6).map(|range| &text[range]).collect();
        assert_eq!(
            parts,
            ["alpha ", "beta  ", "界面 ", "path/v", "erylon", "g 🙂"]
        );
        assert_eq!(parts.concat(), text);
        let mut blank = wrap("", 6);
        assert_eq!(blank.next(), Some(0..0));
        assert_eq!(blank.next(), None);
    }
}
