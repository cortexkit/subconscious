use std::collections::BTreeMap;

use serde_json::Value;
use subc_config::{FieldChange, Layer, RecordedValue, Schema};
use subc_control::config::{ConfigFieldDirection, FieldDirection};
use subc_protocol::config::ConfigView;

use super::{
    capture::parse_layer, daemon_settings, runtime::placement, InputKey, PendingPlan, PlanKind,
};
use crate::config_store::{ConfigStore, DeliverySnapshot, Tuple};

impl PendingPlan {
    pub(super) fn field_directions(&self) -> Vec<ConfigFieldDirection> {
        let Some(delivery) = self.delivery.as_ref() else {
            return Vec::new();
        };
        let mut schemas = BTreeMap::new();
        self.view
            .plan
            .changeset
            .fields
            .iter()
            .map(|field| {
                let direction = (|| {
                    let module = &field.module_id;
                    let schema = if module == daemon_settings::DAEMON_SETTINGS_MODULE {
                        daemon_settings::schema()
                    } else {
                        // The comparison needs one declaration that describes both sides.
                        if self
                            .changed
                            .contains(&InputKey::Declaration(module.clone()))
                        {
                            return None;
                        }
                        schemas
                            .entry(module)
                            .or_insert_with(|| {
                                Schema::new(delivery.declarations.get(module)?.schema.clone()).ok()
                            })
                            .as_ref()?
                    };
                    let candidate = match &field.project_id {
                        Some(project) => delivery.project_views.get(module)?.get(project)?,
                        None => delivery.modules.get(module)?,
                    };
                    recorded_direction(schema, &candidate.effective, field)
                })()
                .unwrap_or(FieldDirection::Unknown);
                ConfigFieldDirection::new(field, direction)
            })
            .collect()
    }

    pub(super) fn tightening_only(&self, store: &mut ConfigStore) -> bool {
        self.check_tightening_only(store, Ordinary::AsksToo) == Some(true)
    }

    /// Whether every setting that this plan changes is ordinary by the
    /// approved declaration (`x-ck-guards: false`), or only tightens. A new
    /// declaration can't call its own settings ordinary: it has to be approved
    /// first, and then this plan's declaration is the approved one.
    pub(super) fn ordinary_or_tightening(&self, store: &mut ConfigStore) -> bool {
        self.user_layer_only()
            && self.check_tightening_only(store, Ordinary::NeedsNothing) == Some(true)
    }

    fn check_tightening_only(&self, store: &mut ConfigStore, ordinary: Ordinary) -> Option<bool> {
        let changes = &self.view.plan.changeset;
        if self.kind != PlanKind::Change
            || self.recovery
            || self.view.unstamped
            || !self.view.refusals.is_empty()
            || !changes.launch_manifests.is_empty()
            || self.decided_rows().next().is_some()
            || !changes.apply_plan["replaces_invalid_layer"].is_null()
            || self.changed.is_empty()
            || self.changed.iter().any(|key| {
                !matches!(
                    key,
                    InputKey::Layer { .. }
                        | InputKey::ProjectFile { .. }
                        | InputKey::ProjectTuple { .. }
                )
            })
        {
            return Some(false);
        }

        let body = store.body().ok()?;
        let delivery = self.delivery.as_ref()?;
        let mut effective_change = false;
        for tuple in self.targets().ok()? {
            let module = &tuple.module;
            if module == daemon_settings::DAEMON_SETTINGS_MODULE && tuple.project.is_none() {
                let schema = daemon_settings::schema();
                let old = body
                    .generations
                    .get(&placement::last_approved_generation(body))?
                    .delivery
                    .as_ref()?
                    .modules
                    .get(module);
                let layers = match old
                    .and_then(crate::config_gate::fleet::layers::user_layer)
                    .and_then(|layer| layer.bytes.as_deref())
                {
                    Some(bytes) => vec![subc_config::LayerValue::new(
                        subc_config::Layer::User,
                        parse_layer(bytes).ok()?,
                    )],
                    None => Vec::new(),
                };
                let before = schema
                    .review_tuple(&layers, &subc_config::ValidationContext::new(module, None))
                    .ok()?
                    .effective;
                let after = &delivery.modules.get(module)?.effective;
                if !schema.permits_tightening(&before, &ordinary.guarding(schema, &before, after)) {
                    return Some(false);
                }
                effective_change |= before != *after;
                continue;
            }
            let approved = if tuple.project.is_some() {
                body.generations
                    .values()
                    .rev()
                    .find(|entry| entry.tuples.contains(&tuple))?
            } else {
                body.generations
                    .get(&placement::last_approved_generation(body))?
            };
            let active_id = body
                .versions
                .iter()
                .find(|(target, _)| target == &tuple)?
                .1
                .active?;
            let active = body.generations.get(&active_id)?;
            if active_id != approved.generation.id {
                let entry_key = serde_json::to_string(&InputKey::Entry(module.clone())).ok()?;
                if active.configuration.get(&entry_key)?
                    != approved.configuration.get(&entry_key)?
                {
                    return Some(false);
                }
            }
            let approved = approved.delivery.as_ref()?;
            let active = active.delivery.as_ref()?;
            let declaration = delivery.declarations.get(module)?;
            if approved.declarations.get(module)? != declaration
                || active.declarations.get(module)? != declaration
            {
                return Some(false);
            }
            let schema = Schema::new(declaration.schema.clone()).ok()?;
            let before = tuple_view(approved, &tuple)?;
            let current = tuple_view(active, &tuple)?;
            let candidate = tuple_view(delivery, &tuple)?;
            if !permits_layer_changes(
                &schema,
                before,
                candidate,
                ordinary,
                self.view.level_written.is_some(),
            )? || !schema.permits_tightening(
                &current.effective,
                &ordinary.guarding(&schema, &current.effective, &candidate.effective),
            ) {
                return Some(false);
            }
            effective_change |= before.effective != candidate.effective;

            if let Some(project) = &tuple.project {
                // A higher layer can mask a change that still affects a lower
                // settings view. Compare the cutoffs as well as the final tuple.
                let old = approved.project_cutoffs.get(module)?.get(project)?;
                let live = active.project_cutoffs.get(module)?.get(project)?;
                let new = delivery.project_cutoffs.get(module)?.get(project)?;
                if !permitted(&schema, &old.user, &live.user, &new.user)
                    || !permitted(&schema, &old.workspace, &live.workspace, &new.workspace)
                {
                    return Some(false);
                }
                effective_change |= old.user.effective != new.user.effective
                    || old.workspace.effective != new.workspace.effective;
            }
        }
        // Writing down a chosen level's values changes nothing that counts today, and
        // every value is the approved one, so there is nothing to ask about either.
        Some(effective_change || self.writes_only_unchanged_level_values())
    }
}

fn recorded_direction(
    schema: &Schema,
    candidate: &Value,
    field: &FieldChange,
) -> Option<FieldDirection> {
    let (RecordedValue::Value { value: old }, RecordedValue::Value { value: new }) =
        (&field.old, &field.new)
    else {
        return None;
    };
    value_direction(schema, candidate, &field.path, old, new)
}

/// Compare one field in the context of either the current or candidate tuple.
pub(super) fn value_direction(
    schema: &Schema,
    context: &Value,
    path: &str,
    old: &Value,
    new: &Value,
) -> Option<FieldDirection> {
    if old == new {
        return None;
    }
    if schema.is_ordinary(path) {
        return Some(FieldDirection::Ordinary);
    }
    if old.is_null()
        || new.is_null()
        || !super::review::has_directional_bound(schema, context, path)
    {
        return None;
    }
    // Keep every other field fixed so the comparison uses the same schema
    // traversal and bound checks as approval, without judging unrelated rows.
    let mut other = context.clone();
    let slot = other.pointer_mut(path)?;
    let (before, after) = if *slot == *old {
        slot.clone_from(new);
        (context, &other)
    } else if *slot == *new {
        slot.clone_from(old);
        (&other, context)
    } else {
        return None;
    };
    if schema.permits_tightening(before, after) {
        Some(FieldDirection::Tightens)
    } else if schema.permits_tightening(after, before) {
        Some(FieldDirection::Loosens)
    } else {
        None
    }
}

fn tuple_view<'a>(delivery: &'a DeliverySnapshot, tuple: &Tuple) -> Option<&'a ConfigView> {
    match &tuple.project {
        Some(project) => delivery.project_views.get(&tuple.module)?.get(project),
        None => delivery.modules.get(&tuple.module),
    }
}

fn permitted(
    schema: &Schema,
    approved: &ConfigView,
    active: &ConfigView,
    candidate: &ConfigView,
) -> bool {
    schema.permits_tightening(&approved.effective, &candidate.effective)
        && schema.permits_tightening(&active.effective, &candidate.effective)
}

/// What a changed ordinary setting means for a check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ordinary {
    AsksToo,
    NeedsNothing,
}

impl Ordinary {
    /// The part of `after` that this check has to look at.
    fn guarding<'a>(
        self,
        schema: &Schema,
        before: &Value,
        after: &'a Value,
    ) -> std::borrow::Cow<'a, Value> {
        use std::borrow::Cow;
        match self {
            Self::AsksToo => Cow::Borrowed(after),
            Self::NeedsNothing => Cow::Owned(schema.without_ordinary_changes(before, after)),
        }
    }
}

fn permits_layer_changes(
    schema: &Schema,
    before: &ConfigView,
    candidate: &ConfigView,
    ordinary: Ordinary,
    writes_level: bool,
) -> Option<bool> {
    let effective = ordinary.guarding(schema, &before.effective, &candidate.effective);
    if !schema.permits_tightening(&before.effective, &effective) {
        return Some(false);
    }
    if before.layers.len() != candidate.layers.len() {
        return Some(false);
    }
    for (old, new) in before.layers.iter().zip(&candidate.layers) {
        if old.layer != new.layer || old.path != new.path || old.workspace_id != new.workspace_id {
            return Some(false);
        }
        if old.bytes != new.bytes {
            let writes_level =
                writes_level && old.layer == subc_protocol::config::ConfigLayer::User;
            let old = parse_layer(old.bytes.as_deref().unwrap_or(b"{}")).ok()?;
            let new = parse_layer(new.bytes.as_deref().unwrap_or(b"{}")).ok()?;
            let new = ordinary.guarding(schema, &old, &new);
            // A level may explicitly write a default. Other additions must
            // already have passed the effective-value comparison as new keys.
            let writes_same_default = |path: &str, value: &Value| {
                writes_level
                    && before.effective.pointer(path) == Some(value)
                    && candidate.effective.pointer(path) == Some(value)
                    && has_writable_default(&before.sources, path)
            };
            if !keys_tighten(
                &old,
                &new,
                Some(&before.effective),
                Some(&effective),
                "",
                &writes_same_default,
            ) {
                return Some(false);
            }
        }
    }
    fn keys_tighten(
        old: &Value,
        new: &Value,
        before: Option<&Value>,
        candidate: Option<&Value>,
        path: &str,
        writes_same_default: &impl Fn(&str, &Value) -> bool,
    ) -> bool {
        match (old.as_object(), new.as_object()) {
            (Some(old), Some(new)) => {
                let before = before.and_then(Value::as_object);
                let candidate = candidate.and_then(Value::as_object);
                old.iter().all(|(key, value)| {
                    new.get(key).is_some_and(|next| {
                        keys_tighten(
                            value,
                            next,
                            before.and_then(|object| object.get(key)),
                            candidate.and_then(|object| object.get(key)),
                            &child_path(path, key),
                            writes_same_default,
                        )
                    })
                }) && (old.len() == new.len()
                    || before.zip(candidate).is_some_and(|(before, candidate)| {
                        new.iter()
                            .filter(|(key, _)| !old.contains_key(*key))
                            .all(|(key, value)| {
                                !before.contains_key(key) && candidate.contains_key(key)
                                    || writes_same_default(&child_path(path, key), value)
                            })
                    }))
            }
            (None, None) => true,
            _ => false,
        }
    }

    fn child_path(path: &str, key: &str) -> String {
        format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
    }

    Some(true)
}

pub(super) fn has_writable_default(sources: &BTreeMap<String, Layer>, path: &str) -> bool {
    // An object can list a source for each leaf instead of for the whole object.
    // Leave fleet values alone even when other leaves inherit defaults.
    let prefix = format!("{path}/");
    let mut default = false;
    let layers = sources.get(path).into_iter().chain(
        sources
            .range(prefix.clone()..)
            .take_while(|(source_path, _)| source_path.starts_with(&prefix))
            .map(|(_, layer)| layer),
    );
    for layer in layers {
        match layer {
            Layer::Fleet => return false,
            Layer::Default => default = true,
            _ => {}
        }
    }
    default
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use subc_config::{Layer, LayerValue, ValidationContext};
    use subc_protocol::config::{ConfigLayer, ConfigLayerSnapshot, ConfigStatus};

    fn limits(marked: bool) -> Value {
        let mut map = json!({
            "type": "object", "unevaluatedProperties": false,
            "patternProperties": {"^[a-z]+$": {
                "type": "integer", "description": "Limit", "x-ck-required": false,
                "x-ck-bound": "lower_only"
            }}
        });
        if marked {
            map["x-ck-absent"] = json!("loosest");
        }
        map
    }

    fn schema(properties: Value) -> Schema {
        Schema::new(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "unevaluatedProperties": false,
            "x-ck-layers": ["user", "project"], "x-ck-apply": "live",
            "properties": properties
        }))
        .unwrap()
    }

    fn view(schema: &Schema, user: Value, project: Option<Value>) -> ConfigView {
        let mut snapshots = vec![ConfigLayerSnapshot::file(
            "demo",
            ConfigLayer::User,
            "user/demo.jsonc",
            Some(serde_json::to_vec(&user).unwrap()),
        )];
        let mut layers = vec![LayerValue::new(Layer::User, user)];
        let project_id = project.as_ref().map(|_| "project-one".into());
        if let Some(project) = project {
            snapshots.push(ConfigLayerSnapshot::file(
                "demo",
                ConfigLayer::Project,
                "project/demo.jsonc",
                Some(serde_json::to_vec(&project).unwrap()),
            ));
            layers.push(LayerValue::new(Layer::Project, project));
        }
        let reviewed = schema
            .review_tuple(&layers, &ValidationContext::new("demo", project_id))
            .unwrap();
        ConfigView::new(
            1,
            reviewed.effective,
            reviewed.sources,
            snapshots,
            ConfigStatus::Active,
        )
    }

    #[test]
    fn raw_and_effective_map_addition_requires_mark() {
        for marked in [false, true] {
            let schema = schema(json!({"limits": limits(marked)}));
            let old = view(&schema, json!({"limits": {"team": 20}}), None);
            let new = view(&schema, json!({"limits": {"team": 20, "tools": 8}}), None);
            assert!(old.effective.pointer("/limits/tools").is_none());
            assert_eq!(new.effective["limits"]["tools"], 8);
            assert_eq!(
                permits_layer_changes(&schema, &old, &new, Ordinary::AsksToo, false),
                Some(marked)
            );
        }
    }

    #[test]
    fn marked_raw_key_added_or_removed_behind_default_is_not_tightening() {
        let mut limits = limits(true);
        limits["default"] = json!({"tools": 8});
        let schema = schema(json!({"limits": limits}));
        let old = view(&schema, json!({"limits": {"team": 20}}), None);
        let added = view(&schema, json!({"limits": {"team": 19, "tools": 8}}), None);
        let removed = view(&schema, json!({"limits": {"team": 18}}), None);
        for (old, new) in [(&old, &added), (&added, &removed)] {
            assert_ne!(old.effective, new.effective);
            assert!(schema.permits_tightening(&old.effective, &new.effective));
            assert_eq!(
                permits_layer_changes(&schema, old, new, Ordinary::AsksToo, false),
                Some(false)
            );
        }
    }

    #[test]
    fn marked_raw_key_addition_masked_by_project_layer_is_not_tightening() {
        let schema = schema(json!({"limits": limits(true)}));
        let project = json!({"limits": {"tools": 8}});
        let old = view(
            &schema,
            json!({"limits": {"team": 20}}),
            Some(project.clone()),
        );
        let new = view(
            &schema,
            json!({"limits": {"team": 19, "tools": 9}}),
            Some(project),
        );
        assert_eq!(old.effective["limits"]["tools"], 8);
        assert_eq!(new.effective["limits"]["tools"], 8);
        assert!(schema.permits_tightening(&old.effective, &new.effective));
        assert_eq!(
            permits_layer_changes(&schema, &old, &new, Ordinary::AsksToo, false),
            Some(false)
        );
    }

    #[test]
    fn marked_raw_key_addition_with_variant_switch_is_not_tightening() {
        let branch = |mode: &str| {
            json!({
                "type": "object", "unevaluatedProperties": false, "required": ["mode"],
                "properties": {
                    "mode": {"type": "string", "description": "Mode", "const": mode, "default": mode},
                    "limits": limits(true)
                }
            })
        };
        let schema = schema(json!({"policy": {"oneOf": [branch("a"), branch("b")]}}));
        let old = view(
            &schema,
            json!({"policy": {"mode": "a", "limits": {"team": 20}}}),
            None,
        );
        let new = view(
            &schema,
            json!({"policy": {"mode": "b", "limits": {"team": 20, "tools": 8}}}),
            None,
        );
        assert_eq!(old.effective["policy"]["mode"], "a");
        assert_eq!(new.effective["policy"]["mode"], "b");
        assert_eq!(
            permits_layer_changes(&schema, &old, &new, Ordinary::AsksToo, false),
            Some(false)
        );
    }
}
