use serde_json::Value;
use subc_config::Schema;
use subc_protocol::config::ConfigView;

use super::{
    capture::parse_layer, daemon_settings, runtime::placement, InputKey, PendingPlan, PlanKind,
};
use crate::config_store::{ConfigStore, DeliverySnapshot, Tuple};

impl PendingPlan {
    pub(super) fn tightening_only(&self, store: &mut ConfigStore) -> bool {
        self.check_tightening_only(store) == Some(true)
    }

    fn check_tightening_only(&self, store: &mut ConfigStore) -> Option<bool> {
        let changes = &self.view.plan.changeset;
        if self.kind != PlanKind::Change
            || self.recovery
            || self.view.unstamped
            || !self.view.refusals.is_empty()
            || !changes.launch_manifests.is_empty()
            || !changes.policy_changes.is_empty()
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
                    .and_then(|view| view.layers.first())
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
                if !schema.permits_tightening(&before, after) {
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
            if !same_layer_keys(before, candidate)?
                || !permitted(&schema, before, current, candidate)
            {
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
        Some(effective_change)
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

fn same_layer_keys(before: &ConfigView, candidate: &ConfigView) -> Option<bool> {
    if before.layers.len() != candidate.layers.len() {
        return Some(false);
    }
    for (old, new) in before.layers.iter().zip(&candidate.layers) {
        if old.layer != new.layer || old.path != new.path || old.workspace_id != new.workspace_id {
            return Some(false);
        }
        if old.bytes != new.bytes {
            // Defaults and overlays can hide a key's addition or removal from
            // the effective diff, so also check the retained documents.
            let old = parse_layer(old.bytes.as_deref().unwrap_or(b"{}")).ok()?;
            let new = parse_layer(new.bytes.as_deref().unwrap_or(b"{}")).ok()?;
            if !same_keys(&old, &new) {
                return Some(false);
            }
        }
    }
    Some(true)
}

fn same_keys(old: &Value, new: &Value) -> bool {
    match (old.as_object(), new.as_object()) {
        (Some(old), Some(new)) => {
            old.len() == new.len()
                && old
                    .iter()
                    .all(|(key, value)| new.get(key).is_some_and(|next| same_keys(value, next)))
        }
        (None, None) => true,
        _ => false,
    }
}
