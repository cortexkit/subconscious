//! Derive level matches and edits from the same admitted user-scope tuples.

use super::edits::LevelPlan;
use super::*;
use crate::config_gate::capture::CapturedFile;
use crate::config_gate::daemon_settings::{self, DAEMON_SETTINGS_MODULE};
use crate::config_gate::safety_texts::{
    qualify_settings_changes, texts, DEFAULT_LEVEL, NEVER_CHANGES,
};
use crate::config_gate::tightening::{has_writable_default, value_direction};
use serde_json::Value;
use subc_control::config::{
    ConfigControlResponse, ConfigEdit, ConfigEditAction, ConfigPlanRefusal,
    ConfigSafetyLevelDifference, ConfigSafetyLevelEntry, ConfigSafetyLevelValues, FieldDirection,
    SafetyLevel, SafetyLevelDirection,
};

struct LevelSnapshot {
    stamped: bool,
    entries: Vec<ConfigSafetyLevelEntry>,
    bases: BTreeMap<String, u64>,
    default_values: BTreeMap<String, BTreeSet<String>>,
}

#[derive(PartialEq, Eq)]
enum LevelPurpose {
    Preview,
    Question,
    Plan,
    PlanAll,
}

impl RuntimeOwner {
    pub fn safety_levels(&self, system: &str) -> Result<ConfigControlResponse> {
        let mut snapshot = self.level_snapshot(system, LevelPurpose::Preview)?;
        if !snapshot.stamped {
            qualify_settings_changes(&mut snapshot.entries);
        }
        let (matches, nearest, differs) = summarize(&snapshot.entries);
        Ok(ConfigControlResponse::SafetyLevels {
            entries: snapshot.entries,
            stamped: snapshot.stamped,
            matches,
            nearest,
            differs,
        })
    }

    pub(crate) fn safety_question(
        &self,
        system: &str,
        asked: bool,
    ) -> Result<ConfigControlResponse> {
        let snapshot = self.level_snapshot(system, LevelPurpose::Question)?;
        Ok(ConfigControlResponse::safety_question_with_defaults(
            asked,
            texts(&snapshot.entries, snapshot.stamped),
            DEFAULT_LEVEL,
            NEVER_CHANGES.map(String::from).into(),
        ))
    }

    pub async fn prepare_level(
        self: &std::sync::Arc<Self>,
        level: SafetyLevel,
        system: String,
        write_all: bool,
    ) -> Result<Vec<PreparedPlan>> {
        let plans = self
            .on_blocking(move |owner| owner.prepare_level_user_plans(level, &system, write_all))
            .await?;
        if !self.project_settings_enabled() {
            return Ok(plans);
        }
        let mut completed = Vec::with_capacity(plans.len());
        for plan in plans {
            completed.push(self.complete_control_edits(plan, Vec::new()).await?);
        }
        Ok(completed)
    }

    pub(crate) async fn reprepare_level(
        self: &std::sync::Arc<Self>,
        plan: PreparedPlan,
        refusals: Vec<ConfigPlanRefusal>,
        refused_plan: &mut Option<PreparedPlan>,
    ) -> Result<Option<PreparedPlan>> {
        let edit = plan.edits.expect("prepared level edits");
        let level = edit.level_plan.expect("prepared a level plan");
        let rejected: BTreeSet<_> = refusals.iter().map(|row| row.module_id.as_str()).collect();
        let edits: Vec<_> = edit
            .user_edits
            .into_iter()
            .filter(|(module, _)| !rejected.contains(module.as_str()))
            .flat_map(|(_, edits)| edits)
            .collect();
        let bases = plan
            .bases
            .into_iter()
            .map(|(module, base)| (module, base.generation))
            .collect();
        let needs_refused_plan = refused_plan.is_none();
        // Rebuild with the original generations, not with a new safety-level
        // snapshot that might include edits the person didn't ask to apply.
        let (remaining, empty) = self
            .on_blocking(move |owner| {
                let prepare = |bases, edits: Vec<ConfigEdit>| {
                    let touched = edits.iter().map(|edit| edit.module_id.clone()).collect();
                    let plan = owner.prepare_edit_base_inner(
                        bases,
                        edits,
                        touched,
                        Some(level),
                        Vec::new(),
                    )?;
                    if plan.edits.as_ref().is_some_and(|edit| edit.unstamped) {
                        return Err(super::capture_plan::changed());
                    }
                    Ok(plan)
                };
                let empty = needs_refused_plan
                    .then(|| prepare(BTreeMap::new(), Vec::new()))
                    .transpose()?;
                let remaining = (!edits.is_empty())
                    .then(|| prepare(bases, edits))
                    .transpose()?;
                Ok((remaining, empty))
            })
            .await?;
        if let Some(empty) = empty {
            *refused_plan = Some(empty);
        }
        refused_plan
            .as_mut()
            .expect("prepared a refusal-only plan")
            .add_edit_refusals(refusals);
        match remaining {
            Some(plan) if self.project_settings_enabled() => {
                Ok(Some(self.complete_control_edits(plan, Vec::new()).await?))
            }
            _ => Ok(remaining),
        }
    }

    fn prepare_level_user_plans(
        &self,
        level: SafetyLevel,
        system: &str,
        write_all: bool,
    ) -> Result<Vec<PreparedPlan>> {
        let purpose = if write_all {
            LevelPurpose::PlanAll
        } else {
            LevelPurpose::Plan
        };
        let snapshot = self.level_snapshot(system, purpose)?;
        let (matched, nearest, _) = summarize(&snapshot.entries);
        let plan = LevelPlan {
            level,
            write_all,
            matched,
            nearest,
        };
        let mut groups = Vec::<LevelEdits>::new();
        for entry in snapshot.entries {
            let Some(choice) = entry.levels.get(level) else {
                continue;
            };
            let matches = entry.matched_levels.contains(&level);
            if matches
                && !snapshot
                    .default_values
                    .get(&entry.module_id)
                    .is_some_and(|paths| paths.contains(&entry.path))
            {
                continue;
            }
            if groups
                .last()
                .is_none_or(|group| !snapshot.stamped && group.module != entry.module_id)
            {
                groups.push(LevelEdits {
                    module: entry.module_id.clone(),
                    ..LevelEdits::default()
                });
            }
            let group = groups.last_mut().expect("level edit group");
            if let Some(error) = &entry.file_error {
                if !(snapshot.stamped && entry.module_id == DAEMON_SETTINGS_MODULE) {
                    if group.refused_modules.insert(entry.module_id.clone()) {
                        group.refusals.push(ConfigPlanRefusal {
                            module_id: entry.module_id,
                            path: error.pointer.clone().unwrap_or_default(),
                            code: error.code.clone(),
                            message: error.message.clone(),
                            project_id: None,
                            workspace_id: None,
                        });
                    }
                    continue;
                }
            }
            group.edits.push(ConfigEdit {
                module_id: entry.module_id,
                layer: "user".into(),
                workspace_id: None,
                project_id: None,
                path: entry.path,
                action: ConfigEditAction::Set {
                    // Set-valued settings can match in a different order. Save
                    // the effective value without changing its representation.
                    set: if matches {
                        entry.current
                    } else {
                        choice.value.clone()
                    },
                },
            });
        }
        groups
            .into_iter()
            .map(|group| {
                let touched = group
                    .edits
                    .iter()
                    .map(|edit| edit.module_id.clone())
                    .collect();
                self.prepare_edit_base_inner(
                    snapshot.bases.clone(),
                    group.edits,
                    touched,
                    Some(plan),
                    group.refusals,
                )
            })
            .collect()
    }

    /// Publish the complete batch under one owner lock. The staging gate cannot
    /// overwrite an existing digest, deadline or retained file on failure.
    pub fn finish_level_plans(
        &self,
        batch: Vec<(PreparedPlan, Changeset)>,
    ) -> Result<Vec<ConfigPlanView>> {
        let mut state = self.lock()?;
        let occupied = state
            .gate
            .plans
            .values()
            .filter(|plan| !plan.kept_after_refused_decline)
            .count();
        if batch.len() > 64_usize.saturating_sub(occupied) {
            return Err(GateError::new("config_busy", "too many pending plans"));
        }
        if batch.iter().any(|(plan, _)| {
            plan.edits
                .as_ref()
                .is_none_or(|edit| edit.level_plan.is_none())
        }) {
            return Err(GateError::invalid("expected daemon-built level plans"));
        }
        let mut staging = ConfigGate::new(state.gate.incarnation.clone());
        staging.next_plan_sequence = state.gate.next_plan_sequence;
        let previous_gate = std::mem::replace(&mut state.gate, staging);
        let previous_deadlines = std::mem::take(&mut state.plan_deadlines);
        let previous_handles = std::mem::take(&mut state.retained_plan_files);
        let result = batch
            .into_iter()
            .map(|(plan, changes)| {
                self.finish_plan_inner(&mut state, plan, None, |old, new| {
                    let mut reviewed = daemon_review(old, new)?;
                    reviewed.fields = changes.fields;
                    Ok(reviewed)
                })
            })
            .collect::<Result<Vec<_>>>();
        let staging = std::mem::replace(&mut state.gate, previous_gate);
        let deadlines = std::mem::replace(&mut state.plan_deadlines, previous_deadlines);
        let mut handles = std::mem::replace(&mut state.retained_plan_files, previous_handles);
        let mut views = result?;
        for view in &mut views {
            if let Some(previous) = state.gate.plans.get(&view.digest) {
                // Equal plans share a digest. Keep the first view for plan_get,
                // but return level_written only for the request that set it.
                let level_written = view.level_written;
                *view = previous.view.clone();
                view.level_written = level_written;
            }
        }
        for (digest, plan) in staging.plans {
            if state.gate.plans.contains_key(&digest) {
                continue;
            }
            if let Some(deadline) = deadlines.get(&digest) {
                state.plan_deadlines.insert(digest.clone(), *deadline);
            }
            if let Some(files) = handles.remove(&digest) {
                state.retained_plan_files.insert(digest.clone(), files);
            }
            state.gate.plans.insert(digest, plan);
        }
        state.gate.next_plan_sequence = staging.next_plan_sequence;
        Ok(views)
    }
}

impl PreparedPlan {
    pub(crate) fn separable_level_refusals(&self) -> Option<Vec<ConfigPlanRefusal>> {
        let edit = self.edits.as_ref()?;
        if edit.unstamped || edit.level_plan.is_none() {
            return None;
        }
        let mut refusals = edit.refusals.clone();
        if let Some(capture) = &self.project_capture {
            refusals.extend(capture.refusals.iter().cloned());
        }
        (!refusals.is_empty()
            && refusals
                .iter()
                .all(|row| !row.module_id.is_empty() && row.module_id != DAEMON_SETTINGS_MODULE))
        .then_some(refusals)
    }
}

#[derive(Default)]
struct LevelEdits {
    module: String,
    edits: Vec<ConfigEdit>,
    refused_modules: BTreeSet<String>,
    refusals: Vec<ConfigPlanRefusal>,
}

impl RuntimeOwner {
    fn level_snapshot(&self, system: &str, purpose: LevelPurpose) -> Result<LevelSnapshot> {
        let mut state = self.lock()?;
        let authority = state.check_authority_for_read();
        if matches!(
            state.store.loaded_admission_state().0,
            StoreState::StoreMissing | StoreState::StoreUnverified
        ) {
            return Err(GateError::new(
                "config_gated",
                "configuration store is in recovery",
            ));
        }
        authority?;
        if matches!(purpose, LevelPurpose::Plan | LevelPurpose::PlanAll) {
            state.store.ensure_history_writable()?;
        }
        let (_, body) = state.store.loaded_admission_state();
        let approved = body
            .generations
            .get(&placement::last_approved_generation(body))
            .and_then(|entry| entry.delivery.as_ref());
        let mut snapshot = LevelSnapshot {
            stamped: body.stamped,
            entries: Vec::new(),
            bases: BTreeMap::new(),
            default_values: BTreeMap::new(),
        };
        for (module, connection) in std::iter::once((DAEMON_SETTINGS_MODULE, None)).chain(
            state
                .active_declarations
                .iter()
                .map(|(module, connection)| (module.as_str(), Some(*connection))),
        ) {
            let daemon = module == DAEMON_SETTINGS_MODULE;
            let declaration = if daemon {
                &state.daemon_declaration
            } else if body.stamped {
                let Some(declaration) =
                    approved.and_then(|delivery| delivery.declarations.get(module))
                else {
                    continue;
                };
                declaration
            } else {
                let Some((_, declaration)) =
                    connection.and_then(|connection| state.declarations.get(&connection))
                else {
                    continue;
                };
                &**declaration
            };
            let schema = settings::schema(declaration)?;
            let mut marks = Vec::new();
            collect_marks(schema.normalized(), "", system, &mut marks)?;
            if marks.is_empty() {
                continue;
            }
            let display_name = schema.normalized()["title"].as_str().unwrap_or(module);
            let generation = super::super::module_base_generation(body, module);
            let versions = body
                .versions
                .iter()
                .find(|(tuple, _)| tuple.module == module && tuple.project.is_none())
                .map(|(_, versions)| versions);
            let delivery_pending = body.stamped
                && !daemon
                && generation != 0
                && versions.and_then(|versions| versions.active) != Some(generation);
            let base = if body.stamped && daemon {
                daemon_settings::approved_view(&self.capturer, body)
            } else if body.stamped {
                let layer = approved
                    .and_then(|delivery| delivery.modules.get(module))
                    .and_then(crate::config_gate::fleet::layers::user_layer);
                self.capturer
                    .capture_module(module, declaration, |path| {
                        let bytes = layer.and_then(|layer| layer.bytes.clone());
                        let state =
                            bytes
                                .as_deref()
                                .map_or(subc_config::InputState::Absent, |bytes| {
                                    subc_config::InputState::Present {
                                        digest: subc_config::raw_digest(bytes),
                                    }
                                });
                        Ok(CapturedFile::retained(path.to_owned(), bytes, state))
                    })
                    .map(|(captured, _)| captured.view)
            } else {
                self.capturer
                    .capture_module(module, declaration, CapturedFile::open)
                    .map(|(captured, _)| captured.view)
            };
            let (effective, file_error) = match &base {
                Ok(view) => (Some(&view.effective), None),
                Err(error) => {
                    let active = if daemon {
                        state.gate.daemon_view.as_ref()
                    } else if body.stamped {
                        versions
                            .and_then(|versions| versions.active)
                            .and_then(|generation| body.generations.get(&generation))
                            .and_then(|entry| entry.delivery.as_ref())
                            .and_then(|delivery| delivery.modules.get(module))
                    } else {
                        connection
                            .and_then(|id| state.delivery.unstamped_views.get(&id))
                            .map(std::sync::Arc::as_ref)
                    };
                    (
                        active.map(|view| &view.effective),
                        Some(error.clone().into_settings_file_error()),
                    )
                }
            };
            snapshot.bases.insert(module.into(), generation);
            for mut mark in marks {
                if purpose == LevelPurpose::PlanAll
                    && base
                        .as_ref()
                        .is_ok_and(|view| has_writable_default(&view.sources, &mark.path))
                {
                    snapshot
                        .default_values
                        .entry(module.into())
                        .or_default()
                        .insert(mark.path.clone());
                }
                let current = effective
                    .and_then(|value| value.pointer(&mark.path))
                    .cloned()
                    .unwrap_or(Value::Null);
                let matched_levels = if file_error.is_some() {
                    Vec::new()
                } else {
                    SafetyLevel::ALL
                        .into_iter()
                        .filter(|level| {
                            mark.levels
                                .get(*level)
                                .is_some_and(|choice| equal(&current, &choice.value, mark.set))
                        })
                        .collect()
                };
                if purpose == LevelPurpose::Preview {
                    for cell in [
                        &mut mark.levels.open,
                        &mut mark.levels.balanced,
                        &mut mark.levels.careful,
                        &mut mark.levels.locked,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        let direction = match effective.filter(|_| file_error.is_none()) {
                            Some(value) if !current.is_null() => {
                                if equal(&current, &cell.value, mark.set) {
                                    SafetyLevelDirection::Same
                                } else {
                                    match value_direction(
                                        &schema,
                                        value,
                                        &mark.path,
                                        &current,
                                        &cell.value,
                                    ) {
                                        Some(FieldDirection::Tightens) => {
                                            SafetyLevelDirection::Tightens
                                        }
                                        Some(FieldDirection::Loosens) => {
                                            SafetyLevelDirection::Loosens
                                        }
                                        _ => SafetyLevelDirection::Unknown,
                                    }
                                }
                            }
                            _ => SafetyLevelDirection::Unknown,
                        };
                        cell.direction = Some(direction);
                    }
                }
                let mut entry = ConfigSafetyLevelEntry::new(
                    module.into(),
                    display_name.into(),
                    mark.path,
                    mark.levels,
                    current,
                    matched_levels,
                );
                entry.file_error = file_error.clone();
                entry.delivery_pending = delivery_pending;
                snapshot.entries.push(entry);
            }
        }
        snapshot.entries.sort_by(|a, b| {
            (
                a.module_id != DAEMON_SETTINGS_MODULE,
                &a.display_name,
                &a.module_id,
                &a.path,
            )
                .cmp(&(
                    b.module_id != DAEMON_SETTINGS_MODULE,
                    &b.display_name,
                    &b.module_id,
                    &b.path,
                ))
        });
        Ok(snapshot)
    }
}

pub(super) struct Mark {
    pub(super) path: String,
    pub(super) levels: ConfigSafetyLevelValues,
    pub(super) set: bool,
}

pub(super) fn collect_marks(
    node: &Value,
    path: &str,
    system: &str,
    marks: &mut Vec<Mark>,
) -> Result<()> {
    if node["x-ck-platforms"]
        .as_array()
        .is_some_and(|platforms| !platforms.iter().any(|platform| platform == system))
    {
        return Ok(());
    }
    if let Some(levels) = node.get("x-ck-safety") {
        marks.push(Mark {
            path: path.into(),
            levels: serde_json::from_value(levels.clone()).map_err(GateError::invalid)?,
            set: node["x-ck-bound"] == "subset_only",
        });
    }
    if let Some(properties) = node["properties"].as_object() {
        for (key, child) in properties {
            collect_marks(
                child,
                &format!("{path}/{}", key.replace('~', "~0").replace('/', "~1")),
                system,
                marks,
            )?;
        }
    }
    Ok(())
}

pub(super) fn equal(left: &Value, right: &Value, set: bool) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => {
            // JSON distinguishes integral and floating encodings. Don't round an
            // integer before comparing it with a float that may not represent it.
            let integer = |n: &serde_json::Number| {
                n.as_i64()
                    .map(i128::from)
                    .or_else(|| n.as_u64().map(i128::from))
            };
            let exact = |i: i128, f: f64| f.fract() == 0.0 && f as i128 == i;
            match (integer(a), integer(b)) {
                (Some(a), Some(b)) => a == b,
                (Some(a), None) => b.as_f64().is_some_and(|b| exact(a, b)),
                (None, Some(b)) => a.as_f64().is_some_and(|a| exact(b, a)),
                (None, None) => a == b,
            }
        }
        (Value::Array(a), Value::Array(b)) if set => {
            a.iter().all(|a| b.iter().any(|b| equal(a, b, false)))
                && b.iter().all(|b| a.iter().any(|a| equal(a, b, false)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b, false))
        }
        _ => left == right,
    }
}

pub(super) fn summarize(
    entries: &[ConfigSafetyLevelEntry],
) -> (
    Option<SafetyLevel>,
    Option<SafetyLevel>,
    Vec<ConfigSafetyLevelDifference>,
) {
    let mut nearest = None;
    for level in SafetyLevel::ALL.into_iter().rev() {
        let mut eligible = entries
            .iter()
            .filter(|entry| entry.levels.get(level).is_some())
            .peekable();
        if eligible.peek().is_none() {
            continue;
        }
        let differs: Vec<_> = eligible
            .filter(|entry| !entry.matched_levels.contains(&level))
            .map(|entry| {
                ConfigSafetyLevelDifference::new(entry.module_id.clone(), entry.path.clone())
            })
            .collect();
        if differs.is_empty() {
            return (Some(level), None, Vec::new());
        }
        if nearest
            .as_ref()
            .is_none_or(|(_, previous): &(_, Vec<_>)| differs.len() < previous.len())
        {
            nearest = Some((level, differs));
        }
    }
    let (level, differs) = nearest.map_or((None, Vec::new()), |(level, differs)| {
        (Some(level), differs)
    });
    (None, level, differs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_config::Layer;

    #[test]
    fn level_object_uses_descendant_sources_but_leaves_fleet_values_alone() {
        let mut sources = BTreeMap::from([
            ("/policy/limit".into(), Layer::Default),
            ("/policy2/limit".into(), Layer::Fleet),
        ]);
        assert!(has_writable_default(&sources, "/policy"));
        assert!(!has_writable_default(&sources, "/policy2"));
        sources.insert("/policy/mode".into(), Layer::Fleet);
        assert!(!has_writable_default(&sources, "/policy"));
    }
}
