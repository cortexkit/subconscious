use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{fmt, str::Utf8Error};

use crate::{canonical_json, CanonicalError};

/// A settings layer could not be decoded. Display messages can name repeated
/// keys and their lines, but never include settings values.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayerParseError {
    /// The bytes were not UTF-8.
    InvalidUtf8(Utf8Error),
    /// Settings text could not be normalized to JSON (for example, because a
    /// block comment was left open).
    InvalidJsonc(String),
    /// The normalized text was not valid JSON with unique keys, or repeated
    /// keys in it could not be located.
    InvalidJson,
    /// Keys stood more than once in an object. Holds their JSON Pointers and
    /// line numbers and what to keep, never setting values.
    DuplicateKeys(String),
    /// The JSON value is not canonically representable. `number_pointer` locates
    /// a non-lossless number when one can be identified.
    NonCanonical {
        error: CanonicalError,
        number_pointer: Option<String>,
    },
}

impl fmt::Display for LayerParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8(error) => error.fmt(f),
            Self::InvalidJsonc(message) | Self::DuplicateKeys(message) => f.write_str(message),
            Self::InvalidJson | Self::NonCanonical { .. } => f.write_str(
                "configuration must be JSON with unique keys and lossless finite numbers",
            ),
        }
    }
}

impl std::error::Error for LayerParseError {}

/// Parse raw settings-layer bytes using the daemon's rules. Comments and
/// trailing commas are allowed, but duplicate keys and numbers that cannot be
/// encoded losslessly by [`canonical_json`] are refused. This does not merge
/// layers or validate the result against a module schema.
pub fn parse_layer(bytes: &[u8]) -> Result<Value, LayerParseError> {
    let text = std::str::from_utf8(bytes).map_err(LayerParseError::InvalidUtf8)?;
    let normalized = subc_jsonc::jsonc_to_json(text).map_err(LayerParseError::InvalidJsonc)?;
    // Check uniqueness before building a Value, which would keep only the last
    // occurrence of each key. Do not retain serde errors that may quote input.
    let mut parser = serde_json::Deserializer::from_str(&normalized);
    let checked = Checked::deserialize(&mut parser).and_then(|_| parser.end());
    if checked.is_err() {
        // Locate repeats with the JSONC reader's own tokens on the original
        // text: keys arrive unescaped and line numbers count comment lines.
        if let Ok(repeated) = subc_jsonc::jsonc_duplicate_keys(text) {
            if !repeated.is_empty() {
                return Err(LayerParseError::DuplicateKeys(format_repeated_keys(
                    &repeated,
                )));
            }
        }
        return Err(LayerParseError::InvalidJson);
    }
    let value = serde_json::from_str(&normalized).map_err(|_| LayerParseError::InvalidJson)?;
    canonical_json(&value).map_err(|error| LayerParseError::NonCanonical {
        number_pointer: error.number_pointer(&value),
        error,
    })?;
    Ok(value)
}

fn format_repeated_keys(keys: &[subc_jsonc::JsoncDuplicateKey]) -> String {
    if let [key] = keys {
        return format!(
            "{} stands twice; keep one of the two (second on line {})",
            key.pointer, key.line
        );
    }
    let shown = keys
        .iter()
        .take(5)
        .map(|key| format!("{} (line {})", key.pointer, key.line))
        .collect::<Vec<_>>()
        .join(", ");
    let more = keys.len().saturating_sub(5);
    if more == 0 {
        format!("{shown} stand twice; keep one of each")
    } else {
        format!("{shown}, and {more} more stand twice; keep one of each")
    }
}

struct Checked;
impl<'de> Deserialize<'de> for Checked {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}
impl<'de> Visitor<'de> for Checked {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unique-key JSON")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut seen = std::collections::BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(serde::de::Error::custom("duplicate configuration key"));
            }
            map.next_value::<Checked>()?;
        }
        Ok(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self, A::Error> {
        while sequence.next_element::<Checked>()?.is_some() {}
        Ok(self)
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Self, E> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_parse_accepts_comments_and_trailing_commas() {
        let layer = br#"{
            // A comment before the settings
            "a": [1, {"b": "/* not a comment */",},], /* A block comment */
        }"#;
        assert_eq!(
            parse_layer(layer).unwrap(),
            serde_json::json!({"a": [1, {"b": "/* not a comment */"}]})
        );
    }

    #[test]
    fn layer_parse_refuses_duplicate_keys_and_invalid_utf8() {
        let duplicate = br#"{"a":[{"b": "private-value", "\u0062": 2}]}"#;
        let error = parse_layer(duplicate).unwrap_err();
        let LayerParseError::DuplicateKeys(message) = &error else {
            panic!("expected a duplicate-key error, got {error:?}");
        };
        assert_eq!(
            message,
            "/a/0/b stands twice; keep one of the two (second on line 1)"
        );
        assert!(!error.to_string().contains("private-value"));
        assert!(!format!("{error:?}").contains("private-value"));
        assert!(matches!(
            parse_layer(b"{\"a\":\"\xff\"}"),
            Err(LayerParseError::InvalidUtf8(_))
        ));
    }

    #[test]
    fn layer_parse_single_repeated_key_names_pointer_second_line_and_no_value() {
        let layer = br#"{
  // root note before providers
  "providers": {
    "google": {"key": "secret-one"},
    /* note
       across lines */
    "google": {"key": "secret-two"}
  }
}"#;
        let error = parse_layer(layer).unwrap_err();
        assert_eq!(
            error.to_string(),
            "/providers/google stands twice; keep one of the two (second on line 7)"
        );
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn layer_parse_names_first_five_repeated_keys_and_counts_the_rest() {
        let layer = br#"{
  "k1": 1,
  "k2": 2,
  "k3": 3,
  "k4": 4,
  "k5": 5,
  "k6": 6,
  "k7": 7,
  // second copies below
  "k1": "value-secret-1",
  "k2": "value-secret-2",
  "k3": "value-secret-3",
  "k4": "value-secret-4",
  "k5": "value-secret-5",
  "k6": "value-secret-6",
  "k7": "value-secret-7"
}"#;
        let error = parse_layer(layer).unwrap_err();
        assert_eq!(
            error.to_string(),
            "/k1 (line 10), /k2 (line 11), /k3 (line 12), /k4 (line 13), /k5 (line 14), and 2 more stand twice; keep one of each"
        );
        assert!(!error.to_string().contains("/k6"));
        assert!(!error.to_string().contains("/k7"));
        assert!(!error.to_string().contains("value-secret"));

        // Two repeats in second-occurrence order, without an "and N more" tail.
        let two = br#"{
  "x": 1,
  "y": 2,
  "y": 3,
  "x": 4
}"#;
        let LayerParseError::DuplicateKeys(message) = parse_layer(two).unwrap_err() else {
            panic!("expected a duplicate-key error");
        };
        assert_eq!(
            message,
            "/y (line 4), /x (line 5) stand twice; keep one of each"
        );
    }

    #[test]
    fn layer_parse_keeps_valid_files_and_non_duplicate_syntax_errors_as_before() {
        let valid = br#"{"a":{"b":1},"c":{"b":2},"d":[1,2],"e":"\"b\":1,\"b\":2"}"#;
        assert_eq!(
            parse_layer(valid).unwrap(),
            serde_json::json!({"a":{"b":1},"c":{"b":2},"d":[1,2],"e":"\"b\":1,\"b\":2"})
        );
        for invalid in [b"{".as_slice(), br#"{"a":}"#.as_slice()] {
            let error = parse_layer(invalid).unwrap_err();
            assert_eq!(error, LayerParseError::InvalidJson);
            assert_eq!(
                error.to_string(),
                "configuration must be JSON with unique keys and lossless finite numbers"
            );
        }
    }

    #[test]
    fn layer_parse_locates_non_lossless_numbers_without_displaying_values() {
        let error =
            parse_layer(br#"{"a/b":[9007199254740991,{"~":9007199254740992}]}"#).unwrap_err();
        assert_eq!(
            error,
            LayerParseError::NonCanonical {
                error: CanonicalError::NumberNotLossless,
                number_pointer: Some("/a~1b/1/~0".into()),
            }
        );
        assert!(!error.to_string().contains("9007199254740992"));
        assert!(!error.to_string().contains("/a~1b/1/~0"));
    }
}
