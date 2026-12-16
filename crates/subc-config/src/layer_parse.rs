use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{fmt, str::Utf8Error};

use crate::{canonical_json, CanonicalError};

/// A settings layer could not be decoded. Display messages do not include
/// settings values or the location of a rejected value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayerParseError {
    /// The bytes were not UTF-8.
    InvalidUtf8(Utf8Error),
    /// Settings text could not be normalized to JSON (for example, because a
    /// block comment was left open).
    InvalidJsonc(String),
    /// The normalized text was not valid JSON with unique keys.
    InvalidJson,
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
            Self::InvalidJsonc(message) => f.write_str(message),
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
    Checked::deserialize(&mut parser).map_err(|_| LayerParseError::InvalidJson)?;
    parser.end().map_err(|_| LayerParseError::InvalidJson)?;
    let value = serde_json::from_str(&normalized).map_err(|_| LayerParseError::InvalidJson)?;
    canonical_json(&value).map_err(|error| LayerParseError::NonCanonical {
        number_pointer: error.number_pointer(&value),
        error,
    })?;
    Ok(value)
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
        assert_eq!(error, LayerParseError::InvalidJson);
        assert!(!error.to_string().contains("private-value"));
        assert!(matches!(
            parse_layer(b"{\"a\":\"\xff\"}"),
            Err(LayerParseError::InvalidUtf8(_))
        ));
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
