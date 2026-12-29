use std::ops::Range;

use super::{array_at, indentation_unit, line_start, newline_of, parse_root};

/// A replacement at original byte offsets. Array edits are sorted by start
/// offset and do not overlap; apply them from last to first.
pub struct TextEdit {
    pub range: Range<usize>,
    pub text: String,
}

/// One array entry's exact JSONC value and its trailing, same-line comments.
/// The separator itself is not part of the fragment.
#[derive(Clone, Copy)]
pub struct ArrayFragment<'a> {
    pub value: &'a str,
    pub before_separator: &'a str,
    pub after_separator: &'a str,
}

impl<'a> ArrayFragment<'a> {
    /// A JSONC value with no trailing comments.
    pub fn bare(value: &'a str) -> Self {
        Self {
            value,
            before_separator: "",
            after_separator: "",
        }
    }

    fn render(self, comma: bool) -> String {
        format!(
            "{}{}{}{}",
            self.value,
            self.before_separator,
            if comma { "," } else { "" },
            self.after_separator
        )
    }
}

/// What to do with one entry of an array. Replacing or removing it also
/// removes the comments trailing it on the same line.
#[derive(Clone, Copy)]
pub enum ArrayChange<'a> {
    Keep,
    Remove,
    Replace(&'a str),
}

/// Original byte offsets for one element of a JSONC array.
pub struct ArrayElement {
    pub value: Range<usize>,
    comma: Option<usize>,
    before: Range<usize>,
    after: Range<usize>,
    comma_touches: bool,
}

/// Byte offsets in an array; use only with the document from which it was read.
pub struct ArrayLayout {
    pub elements: Vec<ArrayElement>,
    opening: usize,
    closing: usize,
    trailing_comma: bool,
}

/// Finds an array by object-key path, including the spans of each entry and
/// any comments beginning after the entry on the same line. Missing members
/// return `None`; an existing non-array is an error.
pub fn array_layout(document: &str, path: &[&str]) -> Result<Option<ArrayLayout>, String> {
    let root = parse_root(document)?;
    let Some(array) = array_at(&root, path)? else {
        return Ok(None);
    };
    let mut elements = Vec::with_capacity(array.elements.len());
    for (index, entry) in array.elements.iter().enumerate() {
        let next = array
            .elements
            .get(index + 1)
            .map_or(array.closing_bracket, |next| next.start);
        let before = inline_comments(document, entry.end, entry.comma_after.unwrap_or(next));
        let comma_touches = entry.comma_after.is_some_and(|comma| {
            horizontal(&document[before.end..comma])
                && !document[entry.end..before.end].contains(['\n', '\r'])
        });
        let after = entry
            .comma_after
            .filter(|_| comma_touches)
            .map_or(next..next, |comma| {
                inline_comments(document, comma + 1, next)
            });
        elements.push(ArrayElement {
            value: entry.start..entry.end,
            comma: entry.comma_after,
            before,
            after,
            comma_touches,
        });
    }
    Ok(Some(ArrayLayout {
        elements,
        opening: array.opening_bracket,
        closing: array.closing_bracket,
        trailing_comma: array.has_trailing_comma,
    }))
}

impl ArrayElement {
    /// The value and its trailing comments as a single original slice. It
    /// includes a separator only when a comment follows that separator.
    pub fn annotated_span(&self) -> Range<usize> {
        self.value.start..self.content_end()
    }

    /// The entry as it can be reinserted elsewhere, with a separator inserted
    /// before a trailing line comment even if it originally had no comma.
    pub fn fragment<'a>(&self, document: &'a str) -> ArrayFragment<'a> {
        let value = &document[self.value.clone()];
        let before = &document[self.before.clone()];
        if self.comma_touches {
            ArrayFragment {
                value,
                before_separator: before,
                after_separator: &document[self.after.clone()],
            }
        } else {
            ArrayFragment {
                value,
                before_separator: "",
                after_separator: before,
            }
        }
    }

    fn content_end(&self) -> usize {
        if self.after.is_empty() {
            self.before.end
        } else {
            self.after.end
        }
    }
}

impl ArrayLayout {
    /// Plans changes to the existing entries in one pass. Separators are
    /// retained where possible, including the array's trailing comma. An
    /// entry on its own line takes that line with it when nothing else is left
    /// there; standalone comments and blank lines are not removed.
    pub fn edit(
        &self,
        document: &str,
        changes: &[ArrayChange<'_>],
    ) -> Result<Vec<TextEdit>, String> {
        if changes.len() != self.elements.len() {
            return Err("array change count does not match the array length".to_string());
        }
        let last = changes
            .iter()
            .rposition(|change| !matches!(change, ArrayChange::Remove));
        let mut edits = Vec::new();
        for (index, (element, change)) in self.elements.iter().zip(changes).enumerate() {
            let remove = matches!(change, ArrayChange::Remove);
            if !matches!(change, ArrayChange::Keep) {
                let text = match change {
                    ArrayChange::Replace(text) => (*text).to_owned(),
                    _ => String::new(),
                };
                add_edit(&mut edits, element.value.clone(), text);
                add_cut(document, &mut edits, element.before.clone());
            }
            if let Some(comma) = element.comma {
                if remove || (last == Some(index) && !self.trailing_comma) {
                    add_cut(document, &mut edits, comma..comma + 1);
                }
            }
            if !matches!(change, ArrayChange::Keep) {
                add_cut(document, &mut edits, element.after.clone());
            }
        }
        for edit in &mut edits {
            if edit.text.is_empty() {
                widen_empty_line(document, &mut edit.range);
            }
        }
        Ok(edits)
    }

    /// Insert an entry before `index`, or append at the array's length. The
    /// fragment must contain a complete JSONC value and only comments and
    /// whitespace outside it. Existing entries, comments and spacing stay in place.
    pub fn insert(
        &self,
        document: &str,
        index: usize,
        fragment: ArrayFragment<'_>,
    ) -> Result<Vec<TextEdit>, String> {
        let newline = newline_of(document);
        let closing_line = line_start(document, self.closing);
        let closing_indent = &document[closing_line..self.closing];
        let closing_on_own_line = closing_line > self.opening && horizontal(closing_indent);
        let indent_at = |at| {
            let prefix = &document[line_start(document, at)..at];
            horizontal(prefix).then_some(prefix)
        };
        let default_indent = || format!("{closing_indent}{}", indentation_unit(document));
        if let Some(next) = self.elements.get(index) {
            let indent = indent_at(next.value.start);
            let separation = if let Some(indent) = indent {
                format!("{newline}{indent}")
            } else if ends_in_line_comment(fragment.after_separator) {
                format!("{newline}{}", indentation_unit(document))
            } else {
                self.spacing(document).to_owned()
            };
            return Ok(vec![insertion(
                next.value.start,
                format!("{}{separation}", fragment.render(true)),
            )]);
        }
        if index != self.elements.len() {
            return Err("array insertion index exceeds its length".to_string());
        }

        let mut edits = Vec::new();
        let last = self.elements.last();
        if let Some(last) = last.filter(|last| last.comma.is_none()) {
            edits.push(insertion(last.value.end, ",".to_string()));
        }
        let rendered = fragment.render(self.trailing_comma);
        if closing_on_own_line {
            let indent = last
                .and_then(|last| indent_at(last.value.start))
                .map_or_else(default_indent, str::to_owned);
            edits.push(insertion(
                closing_line,
                format!("{indent}{rendered}{newline}"),
            ));
        } else {
            let (at, spacing) = if let Some(last) = last {
                let end = last.comma.map_or(last.content_end(), |comma| {
                    last.content_end().max(comma + 1)
                });
                let at = if document[end..self.closing].contains('\n') {
                    self.closing
                } else {
                    end
                };
                (at, self.spacing(document))
            } else {
                (self.closing, "")
            };
            let end = if ends_in_line_comment(fragment.after_separator) {
                newline
            } else {
                ""
            };
            add_edit(&mut edits, at..at, format!("{spacing}{rendered}{end}"));
        }
        Ok(edits)
    }

    fn spacing<'a>(&self, document: &'a str) -> &'a str {
        self.elements
            .windows(2)
            .rev()
            .find_map(|pair| {
                let before = pair[0].comma? + 1;
                let gap = &document[before..pair[1].value.start];
                horizontal(gap).then_some(gap)
            })
            .unwrap_or(" ")
    }
}

fn insertion(at: usize, text: String) -> TextEdit {
    TextEdit {
        range: at..at,
        text,
    }
}

fn ends_in_line_comment(mut text: &str) -> bool {
    loop {
        let next = text.trim_start_matches([' ', '\t']);
        if next.starts_with("//") {
            return true;
        }
        let Some((_, rest)) = next
            .strip_prefix("/*")
            .and_then(|comment| comment.split_once("*/"))
        else {
            return false;
        };
        text = rest;
    }
}

fn inline_comments(document: &str, start: usize, limit: usize) -> Range<usize> {
    let mut end = start;
    loop {
        let comment = document[end..limit].trim_start_matches([' ', '\t']);
        let at = limit - comment.len();
        if let Some(line) = comment.strip_prefix("//") {
            return start..at + 2 + line.find(['\n', '\r']).unwrap_or(line.len());
        }
        if let Some(block) = comment.strip_prefix("/*") {
            if let Some(close) = block.find("*/") {
                end = at + close + 4;
                if block[..close].contains(['\n', '\r']) {
                    return start..end;
                }
                continue;
            }
        }
        return start..end;
    }
}

fn horizontal(text: &str) -> bool {
    text.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
}

fn add_cut(document: &str, edits: &mut Vec<TextEdit>, range: Range<usize>) {
    if range.is_empty() {
        return;
    }
    if let Some(prior) = edits.last_mut() {
        if prior.text.is_empty() && horizontal(&document[prior.range.end..range.start]) {
            prior.range.end = range.end;
            return;
        }
    }
    add_edit(edits, range, String::new());
}

fn add_edit(edits: &mut Vec<TextEdit>, range: Range<usize>, text: String) {
    if let Some(prior) = edits.last_mut() {
        if prior.range.end == range.start {
            prior.range.end = range.end;
            prior.text.push_str(&text);
            return;
        }
    }
    edits.push(TextEdit { range, text });
}

fn widen_empty_line(document: &str, range: &mut Range<usize>) {
    let prefix = document[..range.start].trim_end_matches([' ', '\t']);
    if !(prefix.is_empty() || prefix.ends_with('\n')) {
        return;
    }
    let suffix = document[range.end..].trim_start_matches([' ', '\t']);
    if let Some(rest) = suffix
        .strip_prefix("\r\n")
        .or_else(|| suffix.strip_prefix('\n'))
    {
        *range = prefix.len()..document.len() - rest.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(document: &str, edits: Vec<TextEdit>) -> String {
        let mut edited = document.to_owned();
        for edit in edits.into_iter().rev() {
            edited.replace_range(edit.range, &edit.text);
        }
        edited
    }

    #[test]
    fn array_removes_only_entries_and_their_inline_comments() {
        let before = "\u{feff}{\r\n\t\"entries\": [\r\n\t\t// standalone\r\n\t\t\"alt\" /* Grün */, // gone\r\n\t\t\"stay\", // kept\r\n\t\t\"gone\",\r\n\t],\r\n}\r\n";
        let array = array_layout(before, &["entries"]).unwrap().unwrap();
        let fragment = array.elements[0].fragment(before);
        assert_eq!(fragment.value, "\"alt\"");
        assert_eq!(fragment.before_separator, " /* Grün */");
        assert_eq!(fragment.after_separator, " // gone");
        let edits = array
            .edit(
                before,
                &[
                    ArrayChange::Replace("\"neu\""),
                    ArrayChange::Keep,
                    ArrayChange::Remove,
                ],
            )
            .unwrap();
        assert_eq!(apply(before, edits), "\u{feff}{\r\n\t\"entries\": [\r\n\t\t// standalone\r\n\t\t\"neu\",\r\n\t\t\"stay\", // kept\r\n\t],\r\n}\r\n");
    }

    #[test]
    fn array_reinsertion_uses_line_comment_and_separator_safely() {
        let from = "{\"entries\":[\n  \"alt\" // keep this with alt\n]}";
        let layout = array_layout(from, &["entries"]).unwrap().unwrap();
        let fragment = layout.elements[0].fragment(from);
        let destination = "{\"entries\":[\r\n\t\"next\",\r\n]}";
        let layout = array_layout(destination, &["entries"]).unwrap().unwrap();
        let before = apply(
            destination,
            layout.insert(destination, 0, fragment).unwrap(),
        );
        assert_eq!(
            before,
            "{\"entries\":[\r\n\t\"alt\", // keep this with alt\r\n\t\"next\",\r\n]}"
        );
        let after = apply(
            destination,
            layout.insert(destination, 1, fragment).unwrap(),
        );
        assert_eq!(
            after,
            "{\"entries\":[\r\n\t\"next\",\r\n\t\"alt\", // keep this with alt\r\n]}"
        );
    }

    #[test]
    fn array_keeps_comments_on_separate_lines_even_next_to_a_comma() {
        let from = "{\"entries\":[\n  1, // one\n  2\n  // kept\n  , // also kept\n  3\n]}";
        let layout = array_layout(from, &["entries"]).unwrap().unwrap();
        let edited = layout
            .edit(
                from,
                &[ArrayChange::Keep, ArrayChange::Remove, ArrayChange::Keep],
            )
            .unwrap();
        assert_eq!(
            apply(from, edited),
            "{\"entries\":[\n  1, // one\n  // kept\n   // also kept\n  3\n]}"
        );
    }

    #[test]
    fn array_owns_the_block_that_starts_inline_but_not_the_next_comment() {
        let from = "{\"entries\":[\n  1 /* starts inline\n    ends here */, // starts on a different line\n  2\n]}";
        let layout = array_layout(from, &["entries"]).unwrap().unwrap();
        assert_eq!(
            layout.elements[0].fragment(from).after_separator,
            " /* starts inline\n    ends here */"
        );
        let edited = layout
            .edit(from, &[ArrayChange::Remove, ArrayChange::Keep])
            .unwrap();
        assert_eq!(
            apply(from, edited),
            "{\"entries\":[\n   // starts on a different line\n  2\n]}"
        );
    }

    #[test]
    fn array_insertion_keeps_compact_spacing_and_trailing_comma() {
        let from = "{\"entries\":[1,2,]}";
        let layout = array_layout(from, &["entries"]).unwrap().unwrap();
        assert_eq!(
            apply(
                from,
                layout.insert(from, 2, ArrayFragment::bare("3")).unwrap()
            ),
            "{\"entries\":[1,2,3,]}"
        );
        assert_eq!(
            apply(
                from,
                layout.insert(from, 1, ArrayFragment::bare("3")).unwrap()
            ),
            "{\"entries\":[1,3,2,]}"
        );
    }
}
