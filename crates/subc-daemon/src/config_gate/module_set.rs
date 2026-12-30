//! Changes of which modules this computer runs, while Settings protection is
//! on. The service knows the standard entry of each module itself
//! (`standard.rs`), so it can tell a change that `ck setup` makes from any other
//! one:
//!
//! - Adding standard modules, bringing an entry back to the standard one, or
//!   removing modules takes one "Verify it's you" that names the modules.
//! - What `ck upgrade` writes into the entries of modules that are approved
//!   already takes no question at all, like the new programs themselves.
//!
//! Every other change keeps the review.

use serde_json::Value;
use subc_config::RecordedValue;
use subc_control::config::ConfigModuleSet;

use super::release_rule::kept_lists;
use super::standard_judge::{genuine_input, Evidence};
use super::*;
use crate::caller_identity::CallerIdentity;
use crate::config_gate::{
    capture::CapturedFile,
    daemon_settings::DAEMON_SETTINGS_MODULE,
    proxy_change::ProxyChange,
    reviewed_build,
    standard::{self, Installation},
    GateSnapshot, InputKey,
};
use crate::config_store::{CommitKind, HistoryEntry, StoredSnapshot, Tuple};
use crate::privileged_prompt::{gate_question, Question};
use crate::program_origin::kept_lists::KeptLists;

/// How long the question itself may be, so that there's room to name the
/// program that asks.
pub(in crate::config_gate) const QUESTION_LIMIT: usize = 140;

use crate::config_gate::standard::plain_name as name;

fn document<'a>(snapshot: &'a GateSnapshot, key: &InputKey) -> Option<&'a Value> {
    match &snapshot.inputs.get(key)?.value {
        RecordedValue::Value { value } => Some(value),
        _ => None,
    }
}

/// `subc.jsonc` without the modules and without what is reserved for `owners`.
fn service_part(snapshot: &GateSnapshot, owners: &BTreeSet<&str>) -> Option<Value> {
    let mut service = document(snapshot, &InputKey::Daemon)?.clone();
    let members = service.as_object_mut()?;
    members.remove("modules");
    if let Some(Value::Object(reserved)) = members.get_mut("reserved_capabilities") {
        reserved.retain(|capability, owner| {
            !owner.as_str().is_some_and(|owner| {
                owners.contains(owner)
                    && standard::reserved_capabilities(owner).contains(&capability.as_str())
            })
        });
        if reserved.is_empty() {
            members.remove("reserved_capabilities");
        }
    }
    Some(service)
}

fn reserves_its_capabilities(snapshot: &GateSnapshot, module: &str) -> bool {
    let reserved = document(snapshot, &InputKey::Daemon)
        .map(|service| &service["reserved_capabilities"])
        .cloned()
        .unwrap_or_default();
    standard::reserved_capabilities(module)
        .iter()
        .all(|capability| reserved[*capability] == module)
}

/// Whether `after` differs from `before` only by added and repaired standard
/// modules, or only by removed ones.
fn compare(
    before: &GateSnapshot,
    after: &GateSnapshot,
    installation: &Installation,
    lists: &KeptLists,
) -> Option<ConfigModuleSet> {
    let mut set = ConfigModuleSet::default();
    let changed = before.changed_keys(after);
    for key in &changed {
        let InputKey::Entry(module) = key else {
            continue;
        };
        let list = match (before.inputs.get(key), after.inputs.get(key)) {
            (None, Some(_)) => &mut set.added,
            (Some(_), Some(_)) => &mut set.repaired,
            _ => &mut set.removed,
        };
        list.push(module.clone());
    }
    let standard_changes = !set.added.is_empty() || !set.repaired.is_empty();
    if standard_changes == !set.removed.is_empty() {
        return None;
    }
    let touched: BTreeSet<&str> = [&set.added, &set.repaired, &set.removed]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    let removed = |module: &str| set.removed.iter().any(|removed| removed == module);
    for key in changed {
        // Written again with the same settings, as Setup and editors do.
        let same_settings = matches!(key, InputKey::Layer { .. })
            && before
                .inputs
                .get(key)
                .zip(after.inputs.get(key))
                .is_some_and(|(old, new)| old.value == new.value);
        // The question names the proxy beside the modules.
        let allowed = same_settings
            || matches!(&key, InputKey::Layer { module, .. } if module == DAEMON_SETTINGS_MODULE)
                && ProxyChange::between(before, after).is_some()
            || match key {
                InputKey::Daemon => true,
                InputKey::Entry(module) | InputKey::Program { module, .. } => {
                    touched.contains(module.as_str())
                }
                // A removed module takes its settings with it.
                InputKey::Declaration(module) | InputKey::Layer { module, .. } => {
                    removed(module) && !after.inputs.contains_key(key)
                }
                _ => false,
            };
        if !allowed {
            return None;
        }
    }
    if service_part(before, &touched)? != service_part(after, &touched)? {
        return None;
    }
    for id in set.added.iter().chain(&set.repaired) {
        let entry = document(after, &InputKey::Entry(id.clone()))?;
        let module = standard::module(id)?;
        let programs = after.programs(id);
        if !standard::compare(id, entry, installation).is_empty()
            || !reserves_its_capabilities(after, id)
            || programs.is_empty()
            || !programs
                .values()
                .all(|input| genuine_input(lists, module, input).is_some())
        {
            return None;
        }
    }
    Some(set)
}

/// The modules in words, as many as fit into `limit` characters.
pub(in crate::config_gate) fn list(modules: &[String], limit: usize) -> Option<String> {
    (1..=modules.len()).rev().find_map(|shown| {
        let mut names: Vec<_> = modules[..shown].iter().map(|id| name(id)).collect();
        let more = modules.len() - shown;
        let last = if more > 0 {
            format!("{more} more")
        } else {
            names.pop()?.to_owned()
        };
        let text = if names.is_empty() {
            last
        } else {
            format!("{} and {last}", names.join(", "))
        };
        (text.chars().count() <= limit).then_some(text)
    })
}

/// The question for "Verify it's you", with the program that asks.
pub(in crate::config_gate) fn question(
    set: &ConfigModuleSet,
    proxy: Option<&ProxyChange>,
    caller: &CallerIdentity,
    details: bool,
) -> Option<Question> {
    let proxy = proxy.map_or_else(String::new, ProxyChange::beside);
    // Modules can be counted instead of named, the proxy can't be shortened.
    let limit = QUESTION_LIMIT.checked_sub(proxy.chars().count())?;
    let (description, single) = describe(set, limit)?;
    let mut question = gate_question(&format!("{description}{proxy}"), None, &[], caller, details)?;
    if details {
        return Some(question);
    }
    let lists = [&set.removed, &set.added, &set.repaired];
    if lists
        .iter()
        .any(|ids| ids.iter().any(|id| !catalog_part(id)))
    {
        let first = |ids: &[String]| {
            let mut ids = ids.to_vec();
            ids.sort_by_key(|id| catalog_part(id));
            ids
        };
        let mut sorted = ConfigModuleSet::default();
        sorted.removed = first(&set.removed);
        sorted.added = first(&set.added);
        sorted.repaired = first(&set.repaired);
        question.native.fallback = describe(&sorted, limit).and_then(|(text, _)| {
            gate_question(&format!("{text}{proxy}"), None, &[], caller, false)
                .map(|question| question.shown)
        });
        return Some(question);
    }
    let words = single.filter(|_| proxy.is_empty()).and_then(|(code, ids)| {
        Some(crate::prompt_words::service_phrase(code)?.with_value(
            "parts",
            cortexkit_causes::Value::choices(ids.iter().take(3).cloned(), ids.len() as u64),
        ))
    });
    Some(question.with_gate_words(words, caller, details))
}

fn catalog_part(id: &str) -> bool {
    crate::prompt_words::service_catalog()
        .and_then(|list| {
            list.phrases
                .iter()
                .find(|phrase| phrase.code == "ask_remove_parts")
        })
        .and_then(|phrase| phrase.values.iter().find(|value| value.name == "parts"))
        .and_then(|value| value.options.as_ref())
        .is_some_and(|parts| parts.iter().any(|part| part == id))
}

type SingleChange<'a> = (&'static str, &'a [String]);

#[test]
fn prompt_words_for_part_changes_list_three_ids_and_keep_the_audit() {
    let caller = CallerIdentity::default();
    for (code, verb, preposition) in [
        ("ask_add_parts", "Add", "to"),
        ("ask_repair_parts", "Repair", "in"),
        ("ask_remove_parts", "Remove", "from"),
    ] {
        let ids = ["insula", "cerebellum", "aft", "magic-context"]
            .map(String::from)
            .to_vec();
        let mut set = ConfigModuleSet::default();
        match code {
            "ask_add_parts" => set.added = ids,
            "ask_repair_parts" => set.repaired = ids,
            _ => set.removed = ids,
        }
        let question = question(&set, None, &caller, false).unwrap();
        let words = question.native.phrase.unwrap();
        assert_eq!(words.code, code);
        assert_eq!(
            words.values["parts"],
            cortexkit_causes::Value::choices(["insula", "cerebellum", "aft"], 4)
        );
        assert_eq!(question.record, format!("{verb} Usage Limits, Browser and Computer Use, Agent Foundational Toolkit and Context and Memory Manager {preposition} CortexKit — requested by an unidentified local process"));
    }
}

#[test]
fn prompt_words_keep_third_party_parts_visible_without_changing_the_audit() {
    let mut set = ConfigModuleSet::default();
    set.removed = [
        "magic-context",
        "cerebellum",
        "aft",
        "insula",
        "widget-plugin-with-driver-code",
    ]
    .map(String::from)
    .to_vec();
    let caller = CallerIdentity::default();
    let ask = |details| question(&set, None, &caller, details).unwrap();
    let plain = ask(false);
    assert!(plain.native.phrase.is_none());
    assert!(plain.shown.starts_with("Remove Context and Memory Manager"));
    assert!(!plain.shown.contains("widget-plugin"));
    assert_eq!(plain.record, "Remove Context and Memory Manager, Browser and Computer Use, Agent Foundational Toolkit, Usage Limits and 1 more from CortexKit — requested by an unidentified local process");
    assert!(plain
        .native
        .fallback
        .unwrap()
        .starts_with("Remove widget-plugin-with-driver-code, "));
    let details = ask(true);
    assert!(details.native.fallback.is_none());
    assert_eq!(details.shown, plain.record);
    assert_eq!(details.record, plain.record);
}

fn describe(set: &ConfigModuleSet, limit: usize) -> Option<(String, Option<SingleChange<'_>>)> {
    let list = |modules: &[String], frame: &str, share: usize| {
        list(modules, limit.checked_sub(frame.len())? / share)
    };
    let description = if !set.removed.is_empty() {
        let frame = "Remove  from CortexKit";
        (
            format!("Remove {} from CortexKit", list(&set.removed, frame, 1)?),
            Some(("ask_remove_parts", set.removed.as_slice())),
        )
    } else if set.repaired.is_empty() {
        let frame = "Add  to CortexKit";
        (
            format!("Add {} to CortexKit", list(&set.added, frame, 1)?),
            Some(("ask_add_parts", set.added.as_slice())),
        )
    } else if set.added.is_empty() {
        let frame = "Repair  in CortexKit";
        (
            format!("Repair {} in CortexKit", list(&set.repaired, frame, 1)?),
            Some(("ask_repair_parts", set.repaired.as_slice())),
        )
    } else {
        let frame = "Add  to CortexKit, and repair ";
        (
            format!(
                "Add {} to CortexKit, and repair {}",
                list(&set.added, frame, 2)?,
                list(&set.repaired, frame, 2)?
            ),
            None,
        )
    };
    Some(description)
}

/// The modules of `set` that must stay, in words.
pub(in crate::config_gate) fn always_installed(set: &ConfigModuleSet) -> Option<String> {
    let kept: Vec<_> = set
        .removed
        .iter()
        .filter(|id| standard::module(id).is_some_and(|module| module.always_installed()))
        .cloned()
        .collect();
    list(&kept, usize::MAX)
}

impl RuntimeOwner {
    /// Which modules a plan adds, repairs or removes, if it does nothing else.
    pub(super) fn module_set(
        &self,
        store: &ConfigStore,
        after: &GateSnapshot,
        evidence: &Evidence,
    ) -> Option<ConfigModuleSet> {
        let (state, body) = store.loaded_admission_state();
        if state != StoreState::Stamped {
            return None;
        }
        let before = GateSnapshot::from_store(&body.approved).ok()?;
        let set = compare(&before, after, self.installation()?, &evidence.lists)?;
        let added = |module: &Option<String>| {
            module
                .as_ref()
                .is_some_and(|id| set.added.contains(id) || set.repaired.contains(id))
        };
        // A program that a module starts itself counts like its own one.
        evidence
            .differences
            .iter()
            .all(|row| !added(&row.module_id))
            .then_some(set)
    }

    /// Take over what `ck upgrade` wrote into `subc.jsonc`, without a question.
    /// Returns whether anything was taken over. Everything else in the file
    /// keeps waiting for an approval.
    pub(crate) fn adopt_standard_entries(&self) -> Result<bool> {
        let Some(installation) = self.installation() else {
            return Ok(false);
        };
        let (stamped, revision) = {
            let view = self
                .published
                .read()
                .map_err(|_| GateError::new("config_unavailable", "publication is poisoned"))?;
            let status = &view.projection.status;
            (status.state == "stamped", status.base_revision)
        };
        if !stamped {
            return Ok(false);
        }
        let disk = CapturedFile::open(&self.capturer.daemon_path)?;
        let Some(bytes) = disk.bytes.clone() else {
            return Ok(false);
        };
        // The same file and the same approval give the same answer.
        let seen = (
            subc_config::raw_digest(&bytes),
            revision,
            release_rule::list_names(),
        );
        {
            let mut last = self
                .entries_seen
                .lock()
                .map_err(|_| GateError::new("config_unavailable", "file watch is poisoned"))?;
            if last.as_ref() == Some(&seen) {
                return Ok(false);
            }
            *last = Some(seen);
        }
        let mut state = self.lock()?;
        if state.recovery_exit_hold || state.authority_exit.is_some() {
            // Look again once the last approval is in effect.
            if let Ok(mut last) = self.entries_seen.lock() {
                *last = None;
            }
            return Ok(false);
        }
        state.check_authority_for_read()?;
        let lists = kept_lists();
        let Some(adopted) = self.release_entries(&state, installation, &lists, disk)? else {
            return Ok(false);
        };
        let source = adopted.entry.approval_id.clone();
        let generation = state.store.commit_generation(
            adopted.entry,
            adopted.approved,
            adopted.observed,
            super::runtime_fleet::now_ms(),
        )?;
        state.authority_exit = Some(generation);
        let _ = self.observe_proposal(&mut state);
        drop(state);
        tracing::info!(%source, generation, "standard entries of modules were taken over");
        self.notify_delivery_changed();
        Ok(true)
    }

    /// The generation that takes over what a release writes into the entries,
    /// or `None` when there's nothing of that kind.
    fn release_entries(
        &self,
        state: &OwnerState,
        installation: &Installation,
        lists: &KeptLists,
        disk: CapturedFile,
    ) -> Result<Option<AdoptedEntries>> {
        let (_, body) = state.store.loaded_admission_state();
        let last = body
            .generations
            .get(&placement::last_approved_generation(body))
            .ok_or_else(|| GateError::new("config_unavailable", "no approved generation"))?;
        let mut delivery = last
            .delivery
            .clone()
            .ok_or_else(|| GateError::new("config_unavailable", "no approved settings"))?;
        let approved_bytes = delivery
            .daemon
            .as_ref()
            .and_then(|layer| layer.bytes.clone())
            .ok_or_else(|| GateError::new("config_unavailable", "no approved service settings"))?;
        if disk.bytes.as_ref() == Some(&approved_bytes) {
            return Ok(None);
        }
        let unreadable = |_| {
            GateError::new(
                "invalid_daemon_config",
                "approved service settings are invalid",
            )
        };
        let mut text = String::from_utf8(approved_bytes).map_err(unreadable)?;
        let before: Value = super::super::capture::parse_layer(text.as_bytes())?;
        let wanted = disk.parse()?;
        let changes = taken_over(&before, &wanted, installation);
        if changes.is_empty() {
            return Ok(None);
        }
        for change in &changes {
            let place: Vec<_> = change.place.iter().map(String::as_str).collect();
            subc_jsonc::set_member(&mut text, &place, &change.value)
                .map_err(|error| GateError::new("invalid_daemon_config", error))?;
        }
        // Without anything else in the file, the file itself is approved, and
        // nothing waits.
        let result = super::super::capture::parse_layer(text.as_bytes())?;
        let file = if result == wanted {
            disk
        } else {
            let state = subc_config::InputState::Present {
                digest: subc_config::raw_digest(text.as_bytes()),
            };
            CapturedFile::retained(disk.path.clone(), Some(text.into_bytes()), state)
        };
        let waits = result != wanted;
        let bytes = file.bytes.clone();
        let path = file.path.clone();
        let added: BTreeSet<String> = changes
            .iter()
            .filter(|change| change.adds)
            .map(|change| change.module.clone())
            .collect();
        let captured = self.capturer.capture_service_file(file, &added)?;
        let approved = GateSnapshot::from_store(&body.approved)?;
        let mut next = approved.clone();
        next.inputs
            .retain(|key, _| !matches!(key, InputKey::Daemon | InputKey::Entry(_)));
        next.inputs.extend(captured.diagnostic.inputs.clone());
        for id in &added {
            let module = standard::module(id).expect("only standard modules are taken over");
            let programs = next.programs(id);
            if programs.is_empty()
                || !programs
                    .values()
                    .all(|input| genuine_input(lists, module, input).is_some())
            {
                return Err(GateError::new(
                    "program_refused",
                    format!("{id}: the program isn't a release this computer can check"),
                ));
            }
        }
        let modules: BTreeSet<String> =
            changes.iter().map(|change| change.module.clone()).collect();
        let mut changeset = daemon_review(&approved, &next)?;
        changeset.apply_plan = serde_json::json!({
            "operation": "change",
            "review": changeset.apply_plan,
        });
        if let Some(reviewed) = last
            .generation
            .changeset
            .apply_plan
            .get(reviewed_build::REVIEWED_PROGRAMS)
        {
            changeset.apply_plan[reviewed_build::REVIEWED_PROGRAMS] = reviewed.clone();
        }
        super::super::apply::bind_plan(&mut changeset)?;
        let digest =
            subc_config::raw_digest(&serde_json::to_vec(&changeset).map_err(GateError::invalid)?);
        let mut generation = subc_config::Generation::new(
            0,
            subc_config::ApprovalChannel::Release,
            digest,
            next.read_set(&modules)?,
            changeset,
        );
        for module in &modules {
            generation
                .module_states
                .insert(module.clone(), subc_config::GenerationState::Pending);
        }
        delivery.daemon = Some(ConfigLayerSnapshot::file(
            "subc",
            ConfigLayer::User,
            path.to_string_lossy(),
            bytes,
        ));
        let configuration = StoredSnapshot::from(next.to_store()?);
        let names: Vec<_> = modules.iter().map(|module| name(module)).collect();
        let observed = if waits {
            body.observed
                .clone()
                .unwrap_or_else(|| body.approved.clone())
        } else {
            let mut observed =
                GateSnapshot::from_store(body.observed.as_ref().unwrap_or(&body.approved))?;
            observed
                .inputs
                .retain(|key, _| !matches!(key, InputKey::Daemon | InputKey::Entry(_)));
            observed.inputs.extend(captured.diagnostic.inputs.clone());
            observed.to_store()?.into()
        };
        Ok(Some(AdoptedEntries {
            entry: HistoryEntry {
                generation,
                kind: CommitKind::Approved,
                approval_id: format!("CortexKit release: {}", names.join(", ")),
                outcome: "approved".into(),
                tuples: modules
                    .iter()
                    .map(|module| Tuple {
                        module: module.clone(),
                        project: None,
                    })
                    .collect(),
                project_outcomes: BTreeMap::new(),
                configuration: configuration.clone(),
                delivery: Some(delivery),
            },
            approved: configuration,
            observed,
        }))
    }
}

struct AdoptedEntries {
    entry: HistoryEntry,
    approved: StoredSnapshot,
    observed: StoredSnapshot,
}

/// One member of `subc.jsonc` that a release brings.
struct Change {
    module: String,
    place: Vec<String>,
    value: Value,
    /// The module is new on this computer.
    adds: bool,
}

/// What of the difference between two versions of `subc.jsonc` comes with a
/// release: the entry of a module that belongs to approved ones, an entry that
/// was standard before and is today's standard one, and declarations that only
/// keep other programs out.
fn taken_over(before: &Value, after: &Value, installation: &Installation) -> Vec<Change> {
    let mut changes = Vec::new();
    let approved = |id: &str| !before["modules"][id].is_null();
    for (id, entry) in after["modules"].as_object().into_iter().flatten() {
        let Some(module) = standard::module(id) else {
            continue;
        };
        let old = &before["modules"][id];
        let place = |rest: Option<&str>| -> Vec<String> {
            ["modules", id]
                .into_iter()
                .chain(rest)
                .map(str::to_owned)
                .collect()
        };
        if old == entry {
            continue;
        }
        let is_standard = standard::compare(id, entry, installation).is_empty();
        if old.is_null() {
            if is_standard
                && !module.comes_with.is_empty()
                && module.comes_with.iter().all(|id| approved(id))
            {
                changes.push(Change {
                    module: id.clone(),
                    place: place(None),
                    value: entry.clone(),
                    adds: true,
                });
            }
            continue;
        }
        let was_standard = standard::compare(id, old, installation)
            .iter()
            .all(|difference| difference.code == standard::codes::DECLARATION_MISSING);
        if is_standard && was_standard {
            changes.push(Change {
                module: id.clone(),
                place: place(None),
                value: entry.clone(),
                adds: false,
            });
            continue;
        }
        for declaration in standard::NARROWING_DECLARATIONS {
            if old[declaration].is_null() && entry[declaration] == true {
                changes.push(Change {
                    module: id.clone(),
                    place: place(Some(declaration)),
                    value: Value::Bool(true),
                    adds: false,
                });
            }
        }
    }
    changes
}

#[cfg(all(test, feature = "test-support"))]
#[path = "module_set_tests.rs"]
mod tests;
