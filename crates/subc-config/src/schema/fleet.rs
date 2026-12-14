//! Fleet values are merged as one unit per marked setting.
//!
//! A setting marked `x-ck-fleet` takes either the fleet's value or this
//! computer's own values, never a mix. When a local layer (user, workspace or
//! project) sets anything at or under the marked setting, the fleet value is
//! left out of the tuple for that setting and the local layers merge over the
//! defaults as they would without a fleet. Otherwise the fleet value merges
//! over the setting's defaults, as a single layer. So whether a fleet value is
//! valid depends only on the marked setting's own schema, never on what else
//! this computer has.
//!
//! Marks are refused at declaration where a setting's validity could depend
//! on a sibling: under an object that carries `dependencies`, `dependentRequired`,
//! `dependentSchemas`, `if`/`then`/`else`, `minProperties`, `maxProperties`,
//! `enum` or `const`. A mark is also refused on a
//! setting that is required (named in its parent's `required`, or
//! `x-ck-required: true`) and has no `default` of its own: clearing the fleet
//! value would leave this computer's settings without it. Marks inside a union
//! variant, a list item or a map entry are refused by the hint rules, which
//! accept a mark only on a named setting.

use super::*;

impl Schema {
    /// The pointers of the settings marked `x-ck-fleet`, in schema order.
    pub fn fleet_settings(&self) -> Vec<String> {
        let mut marked = Vec::new();
        collect_marks(&self.normalized, "", &mut marked);
        marked
    }

    /// Whether the layer document `value` sets anything at or under the
    /// setting at `pointer`; see [`Self::set_pointers_within`].
    pub fn sets_within(&self, value: &Value, pointer: &str) -> bool {
        !self.set_pointers_within(value, pointer).is_empty()
    }

    /// The pointers at or under the setting at `pointer` that the layer
    /// document `value` sets: its leaves there, and each empty object that
    /// the merge would create. An empty object sets nothing only where the
    /// object always exists, because the defaults already hold it; an empty
    /// map entry or an optional object without a default is created by the
    /// merge and filled with its members' defaults, so it sets something.
    pub fn set_pointers_within(&self, value: &Value, pointer: &str) -> Vec<String> {
        let mut set = Vec::new();
        if let Some(at) = value.pointer(pointer) {
            let defaults = self.defaults();
            collect_set(
                fixed_setting(&self.normalized, pointer),
                at,
                defaults.pointer(pointer),
                pointer,
                &mut set,
            );
        }
        set
    }

    /// Check the value of one fleet-marked setting on its own: the fleet may
    /// set the setting at `pointer`, and the setting's defaults with `value`
    /// merged over them are a valid value for the setting. Nothing outside
    /// the setting is consulted, because the one-unit merge never mixes a
    /// fleet value with anything else.
    pub fn review_fleet_value(
        &self,
        pointer: &str,
        value: &Value,
        context: &ValidationContext,
    ) -> Result<(), Refusal> {
        let setting = fixed_setting(&self.normalized, pointer)
            .filter(|setting| setting["x-ck-fleet"] == true)
            .ok_or_else(|| refusal(RefusalCode::LayerForbidden, pointer, context))?;
        let document = single_document(pointer, value)
            .ok_or_else(|| refusal(RefusalCode::LayerForbidden, pointer, context))?;
        validate_fleet(&self.normalized, &document, "", context)?;
        let mut effective = self.defaults();
        let mut sources = self.default_sources(&effective);
        validate(
            &overlay_schema(&self.normalized, &effective, &document),
            &document,
            "",
            Some(Layer::Fleet),
            true,
            context,
        )?;
        merge(
            &self.normalized,
            &mut effective,
            &document,
            "",
            Layer::Fleet,
            &mut sources,
            context,
        )?;
        let merged = effective
            .pointer(pointer)
            .ok_or_else(|| refusal(RefusalCode::ValueInvalid, pointer, context))?;
        validate(setting, merged, pointer, None, false, context)
    }

    /// The fleet document a tuple merges: `fleet` without every marked
    /// setting that one of `locals` sets anything at or under. Ancestor
    /// objects left empty are removed, since a fleet layer can't create an
    /// empty object outside a marked setting.
    pub(super) fn fleet_for_tuple(&self, fleet: &Value, locals: &[&Value]) -> Value {
        let mut kept = fleet.clone();
        for marked in self.fleet_settings() {
            if kept.pointer(&marked).is_some()
                && locals.iter().any(|local| self.sets_within(local, &marked))
            {
                remove_pointer(&mut kept, &marked);
            }
        }
        kept
    }
}

fn collect_marks(s: &Value, path: &str, marked: &mut Vec<String>) {
    if s["x-ck-fleet"] == true {
        marked.push(path.to_owned());
        return;
    }
    if !can_contain_named_settings(s) {
        return;
    }
    if let Some(properties) = s.get("properties").and_then(Value::as_object) {
        for (key, child) in properties {
            collect_marks(child, &pointer(path, key), marked);
        }
    }
}

/// Add to `set` what `value`, at `path` with schema `s`, sets; `default` is
/// what the defaults hold at `path`.
fn collect_set(
    s: Option<&Value>,
    value: &Value,
    default: Option<&Value>,
    path: &str,
    set: &mut Vec<String>,
) {
    match value.as_object() {
        Some(object) if s.is_some_and(can_contain_named_settings) => {
            if object.is_empty() {
                if !default.is_some_and(Value::is_object) {
                    set.push(path.to_owned());
                }
                return;
            }
            for (key, child) in object {
                collect_set(
                    s.and_then(|s| child_schema(s, key)),
                    child,
                    default.and_then(|default| default.get(key)),
                    &pointer(path, key),
                    set,
                );
            }
        }
        _ => set.push(path.to_owned()),
    }
}

fn pointer_keys(pointer: &str) -> Option<Vec<String>> {
    let rest = pointer
        .strip_prefix('/')
        .filter(|_| valid_pointer(pointer))?;
    Some(
        rest.split('/')
            .map(|key| key.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

/// A document that sets only `value` at `pointer`.
fn single_document(pointer: &str, value: &Value) -> Option<Value> {
    let keys = pointer_keys(pointer)?;
    Some(keys.iter().rev().fold(value.clone(), |inner, key| {
        let mut object = Map::new();
        object.insert(key.clone(), inner);
        Value::Object(object)
    }))
}

/// Remove the value at `pointer` and every ancestor object it leaves empty,
/// keeping the root.
fn remove_pointer(value: &mut Value, pointer: &str) {
    let Some(keys) = pointer_keys(pointer) else {
        return;
    };
    fn remove(value: &mut Value, keys: &[String]) {
        let Some((first, rest)) = keys.split_first() else {
            return;
        };
        let Some(object) = value.as_object_mut() else {
            return;
        };
        if rest.is_empty() {
            object.remove(first);
            return;
        }
        if let Some(child) = object.get_mut(first) {
            remove(child, rest);
            if child.as_object().is_some_and(Map::is_empty) {
                object.remove(first);
            }
        }
    }
    remove(value, &keys);
}

/// Object keywords that tie members' validity to each other. Ordinary
/// validation enforces none of them (or, for `enum` and `const` on an object,
/// would make a member's validity depend on its siblings), but a module's own
/// reader may, and a fleet value must be valid or invalid on its own. So no
/// object above a mark may carry one.
const SIBLING_KEYWORDS: &[&str] = &[
    // The draft-7 form of `dependentRequired` and `dependentSchemas`.
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "if",
    "then",
    "else",
    "minProperties",
    "maxProperties",
    "enum",
    "const",
];

/// Refuse a mark whose validity could depend on a sibling: one under an
/// object that carries one of [`SIBLING_KEYWORDS`]. Also refuse a mark
/// on a setting that is required without a default of its own (`required`
/// says whether the parent's `required` names it): a fleet clear would then
/// leave the module's settings invalid wherever no local layer sets it.
pub(super) fn check_independent_marks(
    s: &Value,
    path: &str,
    conditional: bool,
    required: bool,
) -> Result<(), Refusal> {
    if s["x-ck-fleet"] == true {
        let required = required || s["x-ck-required"] == true;
        return if conditional || (required && s.get("default").is_none()) {
            Err(schema_error(path))
        } else {
            Ok(())
        };
    }
    if !can_contain_named_settings(s) {
        return Ok(());
    }
    let conditional = conditional
        || SIBLING_KEYWORDS
            .iter()
            .any(|keyword| s.get(*keyword).is_some());
    let names_required = |key: &str| {
        s.get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| required.iter().any(|name| name == key))
    };
    if let Some(properties) = s.get("properties").and_then(Value::as_object) {
        for (key, child) in properties {
            check_independent_marks(child, &pointer(path, key), conditional, names_required(key))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod tests;
