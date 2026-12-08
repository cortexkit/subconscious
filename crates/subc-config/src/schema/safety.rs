use serde_json::Value;

use super::{
    credential, permits_tightening, schema_error, strip_options, titled_values, validate, Layer,
    Refusal, ValidationContext,
};

const LEVELS: [&str; 4] = ["open", "balanced", "careful", "locked"];

pub(super) fn validate_mark(node: &Value, mark: &Value, path: &str) -> Result<(), Refusal> {
    let bad = || schema_error(path);
    if node.get("x-ck-kind").is_some()
        || node.get("x-ck-bound").is_none()
        || !node["x-ck-layers"]
            .as_array()
            .is_some_and(|layers| layers.iter().any(|layer| layer == "user"))
        || !(scalar(node)
            || node["type"] == "array"
                && node.get("prefixItems").is_none()
                && node.get("items").is_some_and(scalar))
    {
        return Err(bad());
    }

    let levels = mark
        .as_object()
        .filter(|levels| {
            !levels.is_empty() && levels.keys().all(|key| LEVELS.contains(&key.as_str()))
        })
        .ok_or_else(bad)?;

    // Validate the declared schema here; check any dynamically fetched list of
    // allowed values later, when the caller can supply it.
    let mut schema = node.clone();
    strip_options(&mut schema);
    let context = ValidationContext::default();
    let mut earlier: Vec<&Value> = Vec::new();
    for cell in LEVELS.into_iter().filter_map(|level| levels.get(level)) {
        let fields = cell
            .as_object()
            .filter(|fields| fields.len() == 2)
            .ok_or_else(bad)?;
        let value = fields.get("value").ok_or_else(bad)?;
        let line = fields.get("line").and_then(Value::as_str).ok_or_else(bad)?;
        if !(1..=80).contains(&line.chars().count()) || line.chars().any(safety_line_forbidden) {
            return Err(bad());
        }
        validate(&schema, value, path, Some(Layer::User), false, &context).map_err(|_| bad())?;
        if earlier
            .iter()
            .any(|old| !permits_tightening(node, old, value))
        {
            return Err(bad());
        }
        earlier.push(value);
    }
    Ok(())
}

fn scalar(node: &Value) -> bool {
    let scalar_type = |kind: &Value| {
        matches!(
            kind.as_str(),
            Some("string" | "number" | "integer" | "boolean")
        )
    };
    let scalar_value = |value: &Value| value.is_string() || value.is_number() || value.is_boolean();
    // Credential references are objects at runtime, regardless of the declared type.
    !credential(node)
        && node.get("type").is_some_and(|kind| {
            scalar_type(kind)
                || kind
                    .as_array()
                    .is_some_and(|types| !types.is_empty() && types.iter().all(scalar_type))
        })
        && node.get("const").is_none_or(scalar_value)
        && node.get("enum").is_none_or(|values| {
            values
                .as_array()
                .is_some_and(|values| values.iter().all(scalar_value))
        })
        && titled_values::constants(node).is_none_or(|mut values| values.all(scalar_value))
}

/// Whether a scalar must not appear in safety-level text shown to the operator.
/// Keep the invisible and format characters in sync with privileged prompts.
pub fn safety_line_forbidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' |
            '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' |
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
            '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' |
            '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' |
            '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' |
            '\u{e0000}'..='\u{e0fff}')
}
