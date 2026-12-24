//! Finding keys that stand more than once in one object, using the crate's own
//! JSONC tokens rather than a second parser. Only key paths and line numbers
//! are kept, never the values written under a key.

use std::collections::HashSet;

use crate::{tokenize, TokenKind};

/// One key written more than once in the same object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsoncDuplicateKey {
    /// JSON Pointer of the repeated key. Segments are the unescaped key names
    /// with `~` written as `~0` and `/` as `~1`; array positions use the
    /// element index.
    pub pointer: String,
    /// One-based line of the key's second occurrence in the document as
    /// written, counting newlines inside comments.
    pub line: usize,
}

enum Frame {
    Object {
        path: String,
        seen: HashSet<String>,
        pending_key: Option<String>,
    },
    Array {
        path: String,
        next_index: usize,
    },
}

enum State {
    RootValue,
    Key,
    Colon,
    Value { close_bracket_ok: bool },
    ValueEnd,
}

fn member_pointer(parent: &str, key: &str) -> String {
    format!("{parent}/{}", key.replace('~', "~0").replace('/', "~1"))
}

/// Returns each key that stands more than once in one object once per pointer,
/// in the order of its second occurrence in `doc`, with that second
/// occurrence's line number. Keys compare after JSON unescaping, so `"b"` and
/// `"\u0062"` repeat each other. Comments, trailing commas and one leading byte
/// order mark are skipped by the tokenizer. Fails only when `doc` cannot be
/// tokenized.
pub fn jsonc_duplicate_keys(doc: &str) -> Result<Vec<JsoncDuplicateKey>, String> {
    let tokens = tokenize(doc)?;
    let mut stack: Vec<Frame> = Vec::new();
    let mut state = State::RootValue;
    let mut found = Vec::new();
    let mut reported = HashSet::new();
    // Token offsets are ascending, so one running cursor counts each newline
    // of the original text once and never re-scans earlier bytes.
    let mut line = 1usize;
    let mut scanned_to = 0usize;
    let bytes = doc.as_bytes();

    for token in &tokens {
        if token.start > scanned_to {
            line += bytes[scanned_to..token.start]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            scanned_to = token.start;
        }

        state = match state {
            State::RootValue => match &token.kind {
                TokenKind::LeftBrace => {
                    stack.push(Frame::Object {
                        path: String::new(),
                        seen: HashSet::new(),
                        pending_key: None,
                    });
                    State::Key
                }
                TokenKind::LeftBracket => {
                    stack.push(Frame::Array {
                        path: String::new(),
                        next_index: 0,
                    });
                    State::Value {
                        close_bracket_ok: true,
                    }
                }
                _ => State::ValueEnd,
            },
            State::Key => match &token.kind {
                TokenKind::RightBrace if matches!(stack.last(), Some(Frame::Object { .. })) => {
                    stack.pop();
                    State::ValueEnd
                }
                TokenKind::String(key) => {
                    if let Some(Frame::Object {
                        path,
                        seen,
                        pending_key,
                    }) = stack.last_mut()
                    {
                        let pointer = member_pointer(path, key);
                        if !seen.insert(key.clone()) && reported.insert(pointer.clone()) {
                            found.push(JsoncDuplicateKey { pointer, line });
                        }
                        *pending_key = Some(key.clone());
                        State::Colon
                    } else {
                        state
                    }
                }
                _ => state,
            },
            State::Colon => match &token.kind {
                TokenKind::Colon => State::Value {
                    close_bracket_ok: false,
                },
                _ => state,
            },
            State::Value { close_bracket_ok } => {
                if close_bracket_ok
                    && matches!(token.kind, TokenKind::RightBracket)
                    && matches!(stack.last(), Some(Frame::Array { .. }))
                {
                    stack.pop();
                    State::ValueEnd
                } else {
                    let value_path = match stack.last_mut() {
                        None => String::new(),
                        Some(Frame::Object {
                            path, pending_key, ..
                        }) => match pending_key.take() {
                            Some(key) => member_pointer(path, &key),
                            None => path.clone(),
                        },
                        Some(Frame::Array { path, next_index }) => {
                            let pointer = format!("{path}/{}", *next_index);
                            *next_index += 1;
                            pointer
                        }
                    };
                    match &token.kind {
                        TokenKind::LeftBrace => {
                            stack.push(Frame::Object {
                                path: value_path,
                                seen: HashSet::new(),
                                pending_key: None,
                            });
                            State::Key
                        }
                        TokenKind::LeftBracket => {
                            stack.push(Frame::Array {
                                path: value_path,
                                next_index: 0,
                            });
                            State::Value {
                                close_bracket_ok: true,
                            }
                        }
                        TokenKind::String(_) | TokenKind::Atom => State::ValueEnd,
                        _ => state,
                    }
                }
            }
            State::ValueEnd => match stack.last_mut() {
                Some(Frame::Object { .. }) => match &token.kind {
                    TokenKind::Comma => State::Key,
                    TokenKind::RightBrace => {
                        stack.pop();
                        State::ValueEnd
                    }
                    _ => State::ValueEnd,
                },
                Some(Frame::Array { .. }) => match &token.kind {
                    TokenKind::Comma => State::Value {
                        close_bracket_ok: true,
                    },
                    TokenKind::RightBracket => {
                        stack.pop();
                        State::ValueEnd
                    }
                    _ => State::ValueEnd,
                },
                None => State::ValueEnd,
            },
        };
    }

    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_key_path_escapes_pointer_and_counts_comment_lines() {
        let doc = r#"{
  // "fake": 1, "fake": 2 inside a line comment
  "providers": {
    "go/ogle~x": "first-secret",
    /* block comment
       with a newline */
    "go/ogle~x": "second-secret"
  }
}"#;
        assert_eq!(
            jsonc_duplicate_keys(doc).unwrap(),
            vec![JsoncDuplicateKey {
                pointer: "/providers/go~1ogle~0x".into(),
                line: 7,
            }]
        );
    }

    #[test]
    fn unescaped_keys_match_and_array_elements_carry_their_index() {
        let doc = r#"{
  "items": [
    {
      "b": 1,
      // comment between the two spellings
      "\u0062": 2
    }
  ],
  "other": { "b": 1 }
}"#;
        assert_eq!(
            jsonc_duplicate_keys(doc).unwrap(),
            vec![JsoncDuplicateKey {
                pointer: "/items/0/b".into(),
                line: 6,
            }]
        );

        assert_eq!(
            jsonc_duplicate_keys(r#"{"\u00e9": 1, "é": 2}"#).unwrap(),
            vec![JsoncDuplicateKey {
                pointer: "/é".into(),
                line: 1,
            }]
        );
    }

    #[test]
    fn repeated_keys_come_in_second_occurrence_order_once_each() {
        let doc = "{\n  \"b\": 1,\n  \"a\": 1,\n  \"a\": 2,\n  \"b\": 2,\n  \"b\": 3\n}";
        assert_eq!(
            jsonc_duplicate_keys(doc).unwrap(),
            vec![
                JsoncDuplicateKey {
                    pointer: "/a".into(),
                    line: 4,
                },
                JsoncDuplicateKey {
                    pointer: "/b".into(),
                    line: 5,
                },
            ]
        );
    }

    #[test]
    fn strings_other_objects_and_a_leading_mark_are_handled_by_the_lexer() {
        let no_repeats =
            r#"{ "a": [{"x": 1}, {"x": 2}], "b": {"x": 3}, "text": "{\"x\":1,\"x\":2}" }"#;
        assert_eq!(jsonc_duplicate_keys(no_repeats).unwrap(), Vec::new());

        let marked = "\u{feff}{\n  \"k\": 1,\n  \"k\": 2\n}\n";
        assert_eq!(
            jsonc_duplicate_keys(marked).unwrap(),
            vec![JsoncDuplicateKey {
                pointer: "/k".into(),
                line: 3,
            }]
        );
    }
}
