//! Subjects of fleet settings: marked pointers, their values, and which
//! pointers inside a subject this computer's own settings set.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use subc_config::{Layer, LayerValue, Schema, ValidationContext};

/// What a setting record asks for at its subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FleetValue {
    Set(Value),
    Clear,
}

impl FleetValue {
    /// Decode the detached value: exactly `{"set": <value>}` or `{"clear": true}`.
    pub(crate) fn from_payload(bytes: &[u8]) -> Option<Self> {
        let Value::Object(mut object) = serde_json::from_slice::<Value>(bytes).ok()? else {
            return None;
        };
        if object.len() != 1 {
            return None;
        }
        if let Some(value) = object.remove("set") {
            return Some(Self::Set(value));
        }
        (object.get("clear") == Some(&Value::Bool(true))).then_some(Self::Clear)
    }

    /// The payload object before canonical encoding.
    pub(crate) fn payload(&self) -> Value {
        match self {
            Self::Set(value) => serde_json::json!({ "set": value }),
            Self::Clear => serde_json::json!({ "clear": true }),
        }
    }

    pub(crate) fn into_value(self) -> Option<Value> {
        match self {
            Self::Set(value) => Some(value),
            Self::Clear => None,
        }
    }
}

/// Split an RFC 6901 pointer into keys. The root pointer is not a setting.
pub(crate) fn pointer_keys(pointer: &str) -> Option<Vec<String>> {
    let rest = pointer.strip_prefix('/')?;
    let mut keys = Vec::new();
    for raw in rest.split('/') {
        let mut key = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c == '~' {
                match chars.next() {
                    Some('0') => key.push('~'),
                    Some('1') => key.push('/'),
                    _ => return None,
                }
            } else {
                key.push(c);
            }
        }
        keys.push(key);
    }
    Some(keys)
}

/// Whether the schema marks exactly this pointer with `x-ck-fleet: true`.
/// Marks sit on named settings, so only `properties` are followed.
pub(crate) fn marked(schema: &Schema, pointer: &str) -> bool {
    let Some(keys) = pointer_keys(pointer) else {
        return false;
    };
    let mut node = schema.normalized();
    for key in &keys {
        match node
            .get("properties")
            .and_then(|properties| properties.get(key))
        {
            Some(child) => node = child,
            None => return false,
        }
    }
    node.get("x-ck-fleet") == Some(&Value::Bool(true))
}

/// Whether any setting in the schema is marked. Only such modules are sent a
/// fleet layer.
pub(crate) fn schema_has_marks(schema: &Value) -> bool {
    match schema {
        Value::Object(object) => {
            object.get("x-ck-fleet") == Some(&Value::Bool(true))
                || object.values().any(schema_has_marks)
        }
        Value::Array(items) => items.iter().any(schema_has_marks),
        _ => false,
    }
}

/// Put `value` at `keys`, creating objects on the way.
pub(crate) fn insert(document: &mut Value, keys: &[String], value: Value) {
    let Some((last, parents)) = keys.split_last() else {
        *document = value;
        return;
    };
    let mut node = document;
    for key in parents {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        node = node
            .as_object_mut()
            .expect("object")
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if !node.is_object() {
        *node = Value::Object(Map::new());
    }
    node.as_object_mut()
        .expect("object")
        .insert(last.clone(), value);
}

/// A fleet document holding one subject's value.
pub(crate) fn single_document(pointer: &str, value: &Value) -> Option<Value> {
    let keys = pointer_keys(pointer)?;
    let mut document = Value::Object(Map::new());
    insert(&mut document, &keys, value.clone());
    Some(document)
}

/// Check one value at a marked pointer on its own: the fleet layer accepts
/// it and the merged result is valid.
pub(crate) fn value_valid(schema: &Schema, module: &str, pointer: &str, value: &Value) -> bool {
    let Some(document) = single_document(pointer, value) else {
        return false;
    };
    let context = ValidationContext::new(module, None);
    schema
        .validate_layer(Layer::Fleet, &document, &context)
        .is_ok()
        && schema
            .review_tuple(&[LayerValue::new(Layer::Fleet, document)], &context)
            .is_ok()
}

/// Pointers at or inside `pointer` whose effective value comes from a layer
/// above the fleet layer on this computer.
pub(crate) fn overridden(sources: &BTreeMap<String, Layer>, pointer: &str) -> Vec<String> {
    let inside = format!("{pointer}/");
    sources
        .iter()
        .filter(|(path, _)| path.as_str() == pointer || path.starts_with(&inside))
        .filter(|(_, layer)| matches!(layer, Layer::User | Layer::Workspace | Layer::Project))
        .map(|(path, _)| path.clone())
        .collect()
}

/// Sort object keys so the same document always encodes to the same bytes.
pub(crate) fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let ordered: BTreeMap<_, _> = object.iter().collect();
            Value::Object(
                ordered
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Schema {
        Schema::new(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "x-ck-layers": ["user"],
            "x-ck-apply": "live",
            "unevaluatedProperties": false,
            "properties": {
                "limit": {"type": "integer", "minimum": 0, "description": "Limit", "default": 5, "x-ck-fleet": true},
                "local": {"type": "integer", "description": "Local", "default": 1},
                "spend": {
                    "type": "object",
                    "unevaluatedProperties": false,
                    "x-ck-fleet": true,
                    "description": "Spend",
                    "properties": {
                        "daily": {"type": "integer", "description": "Daily", "default": 1},
                        "weekly": {"type": "integer", "description": "Weekly", "default": 2}
                    },
                    "default": {}
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn fleet_subject_payload_accepts_only_set_or_clear() {
        assert_eq!(
            FleetValue::from_payload(br#"{"set":3}"#),
            Some(FleetValue::Set(json!(3)))
        );
        assert_eq!(
            FleetValue::from_payload(br#"{"clear":true}"#),
            Some(FleetValue::Clear)
        );
        for bad in [
            &br#"{"clear":false}"#[..],
            br#"{"set":1,"clear":true}"#,
            br#"{"other":1}"#,
            br#"[]"#,
            b"not json",
        ] {
            assert_eq!(FleetValue::from_payload(bad), None);
        }
    }

    #[test]
    fn fleet_subject_marks_are_exact_named_settings() {
        let schema = schema();
        assert!(marked(&schema, "/limit"));
        assert!(marked(&schema, "/spend"));
        assert!(!marked(&schema, "/spend/daily"));
        assert!(!marked(&schema, "/local"));
        assert!(!marked(&schema, ""));
        assert!(!marked(&schema, "/missing"));
        assert!(schema_has_marks(schema.normalized()));
        assert_eq!(
            pointer_keys("/a~1b/c~0"),
            Some(vec!["a/b".into(), "c~".into()])
        );
        assert_eq!(pointer_keys("/bad~2"), None);
    }

    #[test]
    fn fleet_subject_values_validate_alone() {
        let schema = schema();
        assert!(value_valid(&schema, "m", "/limit", &json!(9)));
        assert!(!value_valid(&schema, "m", "/limit", &json!(-1)));
        assert!(!value_valid(&schema, "m", "/local", &json!(2)));
        assert!(value_valid(&schema, "m", "/spend", &json!({"daily": 4})));
    }

    #[test]
    fn fleet_subject_overrides_list_higher_layers_inside_the_subject() {
        let sources = BTreeMap::from([
            ("/limit".to_owned(), Layer::User),
            ("/limitless".to_owned(), Layer::User),
            ("/spend/daily".to_owned(), Layer::User),
            ("/spend/weekly".to_owned(), Layer::Fleet),
        ]);
        assert_eq!(overridden(&sources, "/limit"), vec!["/limit".to_owned()]);
        assert_eq!(
            overridden(&sources, "/spend"),
            vec!["/spend/daily".to_owned()]
        );
    }
}
