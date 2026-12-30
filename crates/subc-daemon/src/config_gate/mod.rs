//! Immutable config planning and approval, independent of transport dispatch.
//!
//! The daemon owner captures files, validates schemas/bounds and runs module
//! review before handing snapshots here. It serializes this engine with the
//! store and supervisor commit locks, recaptures files at completion, and uses
//! only the committed snapshot for delivery. No client text is approval input.

mod anchor_retry;
mod apply;
mod approval;
pub(crate) mod approved_edits;
pub mod capture;
mod capture_plan;
pub mod daemon_settings;
mod edit_notes;
mod file_problem;
pub mod fleet;
mod left_out;
pub(crate) mod no_card;
mod plan_authors;
mod plan_texts;
pub(crate) mod program;
mod project_changes;
pub mod project_layers;
pub mod project_registry;
mod proxy_change;
mod recovery_inventory;
mod refusal_rule;
mod restore;
pub(crate) mod review;
mod reviewed_build;
pub(crate) mod root_io;
mod run_question;
pub mod runtime;
mod safety_asked;
mod safety_texts;
mod setting_list;
pub(crate) mod settings_fingerprint;
mod snapshot;
pub mod standard;
pub(crate) mod targets;
mod tightening;
mod value_diagnostics;

pub(crate) use apply::Transition;
pub use approval::*;
pub use file_problem::{module_name, settings_file_problem};
pub use runtime::{refused_after_restore, refused_by_list};
pub(crate) use safety_asked::default_safety_data_directory;
pub use safety_asked::{record_safety_asked, safety_asked_path};
pub(crate) use snapshot::{same_programs, same_stored_input, FILE_OBJECT};
pub use snapshot::{CapturedInput, GateSnapshot, InputKey};

/// The settings edit base advances only when a retained generation names the module.
pub(crate) fn module_base_generation(body: &crate::config_store::StoreBody, module: &str) -> u64 {
    if !body.stamped {
        return 0;
    }
    body.generations
        .values()
        .rev()
        .find(|entry| entry.tuples.iter().any(|tuple| tuple.module == module))
        .map_or(0, |entry| entry.generation.id)
}

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use subc_config::{Changeset, Digest, Generation, Layer, Plan, Refusal, RefusalRule};
use subc_control::config::{ConfigFileError, ConfigFileErrorLayer, ConfigPlanView};

use crate::config_store::{
    ApprovedFiles, CommitKind, ConfigStore, HistoryEntry, StoreError, StoreState, Tuple,
    UserWriteBackIntent,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateError {
    pub code: String,
    pub detail: String,
    capture_race: bool,
    restore_installed: bool,
    settings_file: Option<Box<SettingsFile>>,
    settings_field: Option<Box<SettingsField>>,
    pub(crate) wire_detail: Option<Box<serde_json::Value>>,
    pub(crate) settings_review_paths: Vec<std::path::PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SettingsFile {
    layer: Layer,
    path: Option<String>,
    content_digest: Option<Digest>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SettingsField {
    pointer: Option<String>,
    rule: Option<&'static str>,
    detail: Option<String>,
}
type Result<T> = std::result::Result<T, GateError>;

// Titled string choices are scalar settings, not branches with child fields.
fn tagged_branches(schema: &Value) -> Option<&[Value]> {
    if schema["type"] == "string" {
        return None;
    }
    schema.get("oneOf")?.as_array().map(Vec::as_slice)
}

impl GateError {
    pub fn new(code: &str, detail: impl ToString) -> Self {
        Self {
            code: code.into(),
            detail: detail.to_string(),
            capture_race: false,
            restore_installed: false,
            settings_file: None,
            settings_field: None,
            wire_detail: None,
            settings_review_paths: Vec::new(),
        }
    }

    fn invalid_declaration_schema(
        module: &str,
        schema: &serde_json::Value,
        refusal: &Refusal,
    ) -> Self {
        let detail = if !refusal.path.is_empty() {
            &refusal.path
        } else if schema.get("$schema").and_then(serde_json::Value::as_str)
            != Some("https://json-schema.org/draft/2020-12/schema")
        {
            "the schema root must declare $schema draft 2020-12"
        } else {
            "the schema root"
        };
        let detail = match refusal.rule.as_deref() {
            Some(RefusalRule::TitledValuesSchema { message }) => {
                format!("{module}: {detail}: {message}")
            }
            _ => format!("{module}: {detail}"),
        };
        Self::new("schema_invalid", detail)
    }

    pub(crate) fn with_wire_detail(mut self, detail: serde_json::Value) -> Self {
        self.wire_detail = Some(Box::new(detail));
        self
    }

    pub(crate) fn with_settings_review_paths(mut self, paths: Vec<std::path::PathBuf>) -> Self {
        self.settings_review_paths = paths;
        self
    }

    fn at_settings_layer(mut self, layer: Layer) -> Self {
        if matches!(layer, Layer::Project | Layer::Workspace) {
            self.settings_file = Some(Box::new(SettingsFile {
                layer,
                path: None,
                content_digest: None,
            }));
        }
        self
    }

    fn at_user_file(mut self, path: &std::path::Path, bytes: Option<&[u8]>) -> Self {
        self.settings_file = Some(Box::new(SettingsFile {
            layer: Layer::User,
            path: Some(path.to_string_lossy().into_owned()),
            content_digest: bytes.map(subc_config::raw_digest),
        }));
        self
    }

    fn with_settings_path(mut self, path_for: impl FnOnce(Layer) -> Option<String>) -> Self {
        if let Some(file) = self.settings_file.as_mut() {
            file.path =
                path_for(file.layer).filter(|path| std::path::Path::new(path).is_absolute());
        }
        self
    }

    fn with_settings_pointer(mut self, pointer: String) -> Self {
        // An empty pointer means the refusal is about the document as a whole.
        if !pointer.is_empty() {
            self.settings_field
                .get_or_insert_with(Default::default)
                .pointer = Some(pointer);
        }
        self
    }

    pub(crate) fn with_view_problem_detail(mut self, detail: String) -> Self {
        self.settings_field
            .get_or_insert_with(Default::default)
            .detail = Some(detail);
        self
    }

    fn settings_pointer(&self) -> Option<&str> {
        self.settings_field.as_ref()?.pointer.as_deref()
    }

    fn with_settings_refusal(mut self, refusal: Refusal) -> Self {
        use RefusalRule::*;
        let rule = match refusal.rule.as_deref() {
            Some(Type { .. }) => Some("type"),
            Some(Const { .. }) => Some("const"),
            Some(Enum { .. }) => Some("enum"),
            Some(ClosedOption) => Some("closed_option"),
            Some(Credential) => Some("credential"),
            Some(Variant) => Some("one_of"),
            Some(Expansion | Reference) => Some("no_expansion"),
            Some(MinLength { .. }) => Some("min_length"),
            Some(MaxLength { .. }) => Some("max_length"),
            Some(Pattern { .. }) => Some("pattern"),
            Some(Minimum {
                exclusive: true, ..
            }) => Some("exclusive_minimum"),
            Some(Minimum { .. }) => Some("minimum"),
            Some(Maximum {
                exclusive: true, ..
            }) => Some("exclusive_maximum"),
            Some(Maximum { .. }) => Some("maximum"),
            Some(MinItems { .. }) => Some("min_items"),
            Some(MaxItems { .. }) => Some("max_items"),
            Some(UniqueItems) => Some("unique_items"),
            Some(DuplicateId) => Some("duplicate_id"),
            Some(Undeclared) => Some("undeclared"),
            Some(Required { .. }) => Some("required"),
            Some(Bound { .. }) => Some("bound"),
            _ => None,
        };
        if let Some(rule) = rule {
            self.settings_field
                .get_or_insert_with(Default::default)
                .rule = Some(rule);
        }
        self.with_settings_pointer(refusal.path)
    }

    pub(crate) fn view_problem(
        &self,
        project: Option<String>,
    ) -> subc_protocol::config::ConfigViewProblem {
        let mut problem = subc_protocol::config::ConfigViewProblem::new(project, &self.code);
        problem.pointer = self.settings_pointer().map(str::to_owned);
        problem.rule = self
            .settings_field
            .as_ref()
            .and_then(|field| field.rule)
            .map(str::to_owned);
        problem.file = self
            .settings_file
            .as_ref()
            .and_then(|file| file.path.clone());
        problem.detail = self
            .settings_field
            .as_ref()
            .and_then(|field| field.detail.clone());
        problem
    }

    fn into_settings_file_error(self) -> ConfigFileError {
        let mut error = ConfigFileError::new(self.code, self.detail);
        error.pointer = self.settings_field.and_then(|field| field.pointer);
        if let Some(file) = self.settings_file {
            error.layer = match file.layer {
                Layer::Project => Some(ConfigFileErrorLayer::Project),
                Layer::Workspace => Some(ConfigFileErrorLayer::Workspace),
                _ => None,
            };
            error.path = file.path;
        }
        error
    }
    fn invalid(detail: impl ToString) -> Self {
        Self::new("value_invalid", detail)
    }
    fn stale() -> Self {
        Self::new(
            "plan_stale",
            "reviewed inputs or generation changed; plan again",
        )
    }

    // Observational retries must not also retry stale review or plan decisions
    // just because those refusals use the same wire code and message.
    pub(crate) fn capture_race() -> Self {
        Self {
            capture_race: true,
            ..Self::stale()
        }
    }

    pub(crate) fn is_capture_race(&self) -> bool {
        self.capture_race
    }

    pub(crate) fn commit_timeout() -> Self {
        Self::new("config_commit_timeout", "the post-answer commit window expired before durable publication; plan remains unapproved")
    }
}
impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}
impl std::error::Error for GateError {}
impl From<StoreError> for GateError {
    fn from(error: StoreError) -> Self {
        use crate::config_store::StoreErrorCode as Code;
        let code = match error.code {
            Code::StoreUnverified => "store_unverified",
            Code::StoreMissing => "store_missing",
            Code::StoreTampered => "store_tampered",
            Code::StoreTooLarge => "store_too_large",
            Code::AnchorPending => "anchor_pending",
            Code::GenerationPruned => "generation_pruned",
            Code::GenerationMissing => "generation_missing",
            Code::RevisionExhausted => "revision_exhausted",
            Code::InvalidState => "config_gated",
            Code::Io => "config_store_io",
        };
        Self::new(code, error.detail)
    }
}

/// The supervisor's program-admission adapter supplies this authority. A module
/// registration and a schema declaration alone never admit its running code.
pub trait ReviewAdmission: Send + Sync {
    fn check(&self, registration: &crate::registry::ModuleRegistration) -> Result<()>;
}

pub(crate) struct MissingReviewAdmission;
impl ReviewAdmission for MissingReviewAdmission {
    fn check(&self, registration: &crate::registry::ModuleRegistration) -> Result<()> {
        Err(GateError::new(
            "program_admission_unavailable",
            format!(
                "{}: running program review admission is not connected",
                registration.manifest.module_id
            ),
        ))
    }
}

/// Which build each module's approved configuration was reviewed by, as a
/// plan writes it into its generation.
pub(crate) enum ReviewRecord<'a> {
    /// Write no record. Later plans then treat every module this plan approves
    /// as owing a re-review.
    Absent,
    /// These modules' admitted reviewers answered `config.review` for this
    /// plan. Their builds are recorded; other modules keep their entries from
    /// the newest approved generation.
    Reviewed(&'a BTreeSet<String>),
    /// Copy a record verbatim, for a rollback to a generation whose reviewers
    /// are known. `None` (that generation had no record) writes none.
    Copied(Option<serde_json::Value>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    Change,
    Stamp,
    Unstamp,
    Rollback(u64),
}
impl PlanKind {
    fn commit_kind(self) -> CommitKind {
        match self {
            Self::Change => CommitKind::Approved,
            Self::Stamp => CommitKind::Stamp,
            Self::Unstamp => CommitKind::Unstamp,
            Self::Rollback(_) => CommitKind::Rollback,
        }
    }
}

struct PendingPlan {
    settings_attempt_owner: Option<u64>,
    /// The project whose card this plan is for. A "no" to it leaves the files.
    project_card: Option<String>,
    kept_after_refused_decline: bool,
    decline_accepted: bool,
    restoring: bool,
    restored_paths: BTreeSet<std::path::PathBuf>,
    user_restore: BTreeMap<std::path::PathBuf, restore::UserRestoreMetadata>,
    settings_users: Option<BTreeSet<String>>,
    /// Set for a plan that approves only the program files of this module.
    program_module: Option<String>,
    settings_file_witness: Option<Digest>,
    creation_sequence: u64,
    edits: Option<runtime::edits::EditPlan>,
    development_approval: Option<crate::program_origin::DevelopmentApproval>,
    view: ConfigPlanView,
    kind: PlanKind,
    snapshot: GateSnapshot,
    modules: BTreeSet<String>,
    changed: BTreeSet<InputKey>,
    callosum_entry_changed: bool,
    recovery: bool,
    delivery: Option<crate::config_store::DeliverySnapshot>,
    project_files: Vec<crate::config_store::ProjectFileApproval>,
    project_capture: Option<capture_plan::ProjectCapture>,
    changed_files: plan_authors::ChangedFiles,
}

impl PendingPlan {
    /// Whether this is the plan of changed files and can still be approved. After any
    /// approval the plans from before it are kept for a while, and those that turn
    /// protection on or off name every module.
    fn waits_as_a_change(&self, base_revision: u64) -> bool {
        self.kind == PlanKind::Change
            && self.edits.is_none()
            && self.program_module.is_none()
            && self.view.base_revision == base_revision
    }

    /// Which of several such plans the rows name: the service's own, which says what
    /// changed in which file and stays as long as the change does. Only without one,
    /// the plan that somebody asked for last, for example `ck config plan`.
    fn shown_before(&self) -> (bool, u64) {
        let own = self.settings_attempt_owner.is_some();
        (own, self.creation_sequence)
    }
}

/// The row that says which of a module's programs has checked the settings.
const REVIEWED_PROGRAM: &str = "reviewed_program";

impl PendingPlan {
    /// The rows of policy that a person decides about.
    ///
    /// After an update, the next plan has a row for each module whose newer program has
    /// checked the settings. That program was approved, or is a CortexKit release, before it
    /// ran, and a new one would have its launch in the plan. So these rows only keep the
    /// record up to date, and a question about the rest of the plan needn't name them.
    fn decided_rows(&self) -> impl Iterator<Item = &serde_json::Value> {
        let rows = &self.view.plan.changeset.policy_changes;
        rows.iter().filter(|row| row["path"] != REVIEWED_PROGRAM)
    }

    /// Whether a person would find nothing in the plan. A file that was saved
    /// again with the same content is a changed input and has a row, but it's no
    /// change. After a restart, macOS can also give the same disk another number,
    /// and then every file looks like that.
    /// Comparing the values is a second safeguard: a file with another value
    /// always has a changed field or a row whose two sides differ, too. The row of
    /// `subc.jsonc` shows no vault references, so its two sides can be equal when
    /// the file isn't. `same_service_file` says whether its bytes are the approved
    /// ones.
    fn changes_nothing(&self, approved: &GateSnapshot, same_service_file: bool) -> bool {
        let changes = &self.view.plan.changeset;
        let same_settings = |key: &InputKey| {
            matches!(key, InputKey::Daemon | InputKey::Layer { .. })
                && approved.inputs.get(key).map(|input| &input.value)
                    == self.snapshot.inputs.get(key).map(|input| &input.value)
        };
        self.changed.iter().all(same_settings)
            && changes.fields.is_empty()
            && changes.affected_projects.is_empty()
            && self.decided_rows().all(|row| {
                row["old"] == row["new"]
                    && (row["kind"] == "layer_file"
                        || same_service_file && row["path"] == "subc.jsonc")
            })
            && changes.launch_manifests.is_empty()
    }

    fn targets(&self) -> Result<BTreeSet<Tuple>> {
        let targets = targets::checked(&self.view.plan)?;
        // Approving more provider declarations for a development build does
        // not start config delivery. The module read set still detects changes
        // while the operator reviews those declarations.
        Ok(if self.development_approval.is_some() {
            BTreeSet::new()
        } else {
            targets
        })
    }
}

/// Memory-only plans cannot be replayed across a daemon restart. A successful
/// generation commit changes the base revision and consumes its approval once.
pub struct ConfigGate {
    incarnation: String,
    plans: BTreeMap<Digest, PendingPlan>,
    kept_paths: BTreeMap<std::path::PathBuf, Digest>,
    attempts: BTreeMap<u64, approval::Attempt>,
    next_attempt: u64,
    next_plan_sequence: u64,
    daemon_view: Option<subc_protocol::config::ConfigView>,
}

impl ConfigGate {
    fn pending_file_plan(&self, module: &str, base_revision: u64) -> Option<Digest> {
        self.plans
            .values()
            .filter(|plan| {
                plan.waits_as_a_change(base_revision)
                    && plan.modules.contains(module)
                    && plan.targets().is_ok_and(|targets| {
                        targets
                            .iter()
                            .any(|tuple| tuple.module == module && tuple.project.is_none())
                            || !targets.iter().any(|tuple| tuple.module == module)
                    })
            })
            .max_by_key(|plan| plan.shown_before())
            .map(|plan| plan.view.digest.clone())
    }

    pub(crate) fn plan_modules(&self, digest: &Digest) -> Result<BTreeSet<String>> {
        self.plans
            .get(digest)
            .map(|plan| plan.modules.clone())
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))
    }

    pub(crate) fn cancel_attempt(&mut self, attempt: u64) {
        self.attempts.remove(&attempt);
    }

    pub(crate) fn expire_plan(&mut self, digest: &Digest) -> bool {
        self.kept_paths.retain(|_, owner| owner != digest);
        self.plans.remove(digest).is_some()
    }
    pub fn new(incarnation: String) -> Self {
        Self {
            incarnation,
            plans: BTreeMap::new(),
            kept_paths: BTreeMap::new(),
            attempts: BTreeMap::new(),
            next_attempt: 0,
            next_plan_sequence: 0,
            daemon_view: None,
        }
    }

    /// `review` enforces the approved schema and every affected project's bounds
    /// before asking admitted module reviewers. Refusals produce no plan.
    pub fn plan(
        &mut self,
        store: &mut ConfigStore,
        kind: PlanKind,
        candidate: GateSnapshot,
        observed: &GateSnapshot,
        review: impl FnOnce(&GateSnapshot, &GateSnapshot) -> Result<Changeset>,
    ) -> Result<ConfigPlanView> {
        self.plan_reviewed(
            store,
            kind,
            candidate,
            observed,
            ReviewRecord::Absent,
            review,
        )
    }

    /// As [`Self::plan`], also writing the record of which build each module's
    /// approved configuration was reviewed by. A generation planned without that
    /// record vouches for no review, so later plans treat each module it
    /// approved as needing re-review.
    pub(crate) fn plan_reviewed(
        &mut self,
        store: &mut ConfigStore,
        kind: PlanKind,
        candidate: GateSnapshot,
        observed: &GateSnapshot,
        record: ReviewRecord<'_>,
        review: impl FnOnce(&GateSnapshot, &GateSnapshot) -> Result<Changeset>,
    ) -> Result<ConfigPlanView> {
        self.plan_reviewed_inner(
            store,
            kind,
            candidate,
            observed,
            record,
            None,
            None,
            None,
            Vec::new(),
            review,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_reviewed_inner(
        &mut self,
        store: &mut ConfigStore,
        kind: PlanKind,
        mut candidate: GateSnapshot,
        observed: &GateSnapshot,
        record: ReviewRecord<'_>,
        edits: Option<runtime::edits::EditPlan>,
        projects: Option<targets::ProjectReviews>,
        settings_file_witness: Option<Digest>,
        refusals: Vec<subc_control::config::ConfigPlanRefusal>,
        review: impl FnOnce(&GateSnapshot, &GateSnapshot) -> Result<Changeset>,
    ) -> Result<ConfigPlanView> {
        let status = store.status();
        store.ensure_history_writable()?;
        candidate.strip_daemon_authority();
        let recovery = matches!(
            status.state,
            StoreState::StoreUnverified | StoreState::StoreMissing
        );
        if (recovery && !matches!(kind, PlanKind::Stamp | PlanKind::Unstamp))
            || (status.state == StoreState::Unstamped && kind != PlanKind::Stamp && edits.is_none())
        {
            return Err(GateError::new(
                "config_gated",
                "stamp is required before planning changes",
            ));
        }
        if self
            .plans
            .values()
            .filter(|plan| !plan.kept_after_refused_decline)
            .count()
            >= 64
        {
            return Err(GateError::new("config_busy", "too many pending plans"));
        }
        let mut rollback_programs = Vec::new();
        if let PlanKind::Rollback(id) = kind {
            let configuration = store.rollback_configuration(id)?;
            let mut target = GateSnapshot::from_store(&configuration)?;
            target.strip_daemon_authority();
            if target
                .inputs
                .iter()
                .filter(|(key, _)| !key.is_program() && !key.is_project())
                .ne(candidate
                    .inputs
                    .iter()
                    .filter(|(key, _)| !key.is_program() && !key.is_project()))
            {
                return Err(GateError::invalid(
                    "rollback must reverse the target configuration",
                ));
            }
            for (key, now) in candidate.inputs.iter().filter(|(key, _)| key.is_program()) {
                if !target
                    .inputs
                    .get(key)
                    .is_some_and(|then| then.same_program(now))
                {
                    rollback_programs.push(serde_json::json!({
                        "module_id":key.module(),
                        "input":key,
                        "reason":"program changed since that version",
                        "approved_then":target.inputs.get(key),
                        "on_disk_now":now,
                    }));
                }
            }
        }
        let (base_revision, base_generation, mut approved, active) =
            if let Some(edit) = edits.as_ref().filter(|edit| edit.unstamped) {
                (
                    status.base_revision,
                    0,
                    edit.baseline.clone(),
                    BTreeMap::new(),
                )
            } else if recovery {
                (0, 0, GateSnapshot::default(), BTreeMap::new())
            } else {
                store.delivery_ready()?;
                let body = store.body()?;
                let active = body
                    .versions
                    .iter()
                    .filter(|(tuple, _)| tuple.module != daemon_settings::DAEMON_SETTINGS_MODULE)
                    .filter_map(|(tuple, versions)| {
                        versions
                            .active
                            .map(|id| (serde_json::to_string(tuple).expect("tuple"), id))
                    })
                    .collect();
                (
                    body.base_revision,
                    body.last_generation,
                    GateSnapshot::from_store(&body.approved)?,
                    active,
                )
            };
        approved.strip_daemon_authority();
        if !recovery {
            candidate.carry_project_inputs(&approved);
        }
        let changed: BTreeSet<InputKey> = approved
            .changed_keys(&candidate)
            .into_iter()
            .cloned()
            .collect();
        let callosum_entry_changed = if changed.contains(&InputKey::Daemon) {
            match (
                approved.inputs.get(&InputKey::Daemon),
                candidate.inputs.get(&InputKey::Daemon),
            ) {
                (
                    Some(CapturedInput {
                        value: subc_config::RecordedValue::Value { value: old },
                        ..
                    }),
                    Some(CapturedInput {
                        value: subc_config::RecordedValue::Value { value: new },
                        ..
                    }),
                ) => old.pointer("/modules/callosum") != new.pointer("/modules/callosum"),
                _ => true,
            }
        } else {
            false
        };
        let mut user_modules: BTreeSet<String> = changed
            .iter()
            .filter(|key| !key.is_project())
            .filter_map(|key| key.module().map(str::to_owned))
            .collect();
        let mut changeset = review(&approved, &candidate)?;
        for difference in &rollback_programs {
            if let Some(module) = difference["module_id"].as_str() {
                user_modules.insert(module.to_owned());
                changeset
                    .launch_manifests
                    .entry(module.to_owned())
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
                    .ok_or_else(|| GateError::invalid("launch manifest must be an object"))?
                    .insert(
                        "program_changed_since_target".into(),
                        serde_json::Value::Bool(true),
                    );
            }
        }
        user_modules.extend(
            changeset
                .fields
                .iter()
                .filter(|field| field.project_id.is_none())
                .map(|field| field.module_id.clone()),
        );
        user_modules.extend(changeset.launch_manifests.keys().cloned());
        if matches!(kind, PlanKind::Stamp | PlanKind::Unstamp) {
            user_modules.extend(
                observed
                    .inputs
                    .keys()
                    .chain(approved.inputs.keys())
                    .filter(|key| !key.is_project())
                    .filter_map(|key| key.module().map(str::to_owned)),
            );
        }
        // Bind the full retained view and operation, including identity-only and
        // declaration-only changes a module's scalar diff would not describe.
        // Keep activation policy out of reviewer metadata. `small_prompt` in
        // approval.rs offers the compact one-change prompt only when `review`
        // is null, so leaving the transition table in it would deny that
        // prompt to every one-field change.
        let transitions = changeset
            .apply_plan
            .as_object_mut()
            .and_then(|review| review.remove("module_transitions"));
        if transitions.is_some()
            && changeset
                .apply_plan
                .as_object()
                .is_some_and(|review| review.is_empty())
        {
            changeset.apply_plan = serde_json::Value::Null;
        }
        let previous = if edits
            .as_ref()
            .is_some_and(|edit| edit.replaces_invalid_daemon_layer.is_some())
        {
            let mut previous = approved.clone();
            // The read set binds the rejected bytes. They have no values the
            // running schema can describe to a reviewer.
            for (key, input) in &mut previous.inputs {
                if key.module() == Some(daemon_settings::DAEMON_SETTINGS_MODULE) {
                    input.value = subc_config::RecordedValue::new(serde_json::json!({}));
                }
            }
            previous.to_store()?
        } else {
            approved.to_store()?
        };
        changeset.apply_plan = serde_json::json!({
            "operation": match kind { PlanKind::Change => "change", PlanKind::Stamp => "stamp", PlanKind::Unstamp => "unstamp", PlanKind::Rollback(_) => "rollback" },
            "rollback_to": if let PlanKind::Rollback(id) = kind { Some(id) } else { None },
            "review": changeset.apply_plan,
            "previous": previous,
            "snapshot": candidate.to_store()?,
        });
        if let Some(mut transitions) = transitions {
            if let Some(table) = transitions.as_object_mut() {
                if projects.is_some() {
                    table.retain(|module, _| user_modules.contains(module));
                } else {
                    user_modules.extend(table.keys().cloned());
                }
            }
            changeset.apply_plan["module_transitions"] = transitions;
        }
        if matches!(kind, PlanKind::Rollback(_)) {
            changeset.apply_plan["rollback_programs"] = serde_json::Value::Array(rollback_programs);
        }
        if !refusals.is_empty() {
            let key = if kind == PlanKind::Stamp {
                "stamp_refusals"
            } else {
                "rollback_refusals"
            };
            changeset.apply_plan[key] = serde_json::json!(refusals);
        }
        let replaces_programs =
            !recovery && matches!(kind, PlanKind::Change | PlanKind::Rollback(_));
        if replaces_programs {
            // A module whose active generation ran an older program than this
            // plan's (an earlier program change not yet active, say) still has
            // that older process running. It must not acknowledge this
            // generation either, even though the program matches the last
            // approval.
            let body = store.body()?;
            for module in &user_modules {
                if module == daemon_settings::DAEMON_SETTINGS_MODULE {
                    continue;
                }
                if reviewed_build::active(body, module)?
                    .is_some_and(|active| active != reviewed_build::identity(&candidate, module))
                {
                    changeset
                        .launch_manifests
                        .entry(module.clone())
                        .or_insert_with(|| serde_json::json!({}))
                        .as_object_mut()
                        .ok_or_else(|| GateError::invalid("launch manifest must be an object"))?
                        .insert(
                            "program_changed_since_active".into(),
                            serde_json::Value::Bool(true),
                        );
                }
            }
        }
        let reviewed = match record {
            ReviewRecord::Absent | ReviewRecord::Copied(None) => None,
            ReviewRecord::Copied(Some(copied)) => {
                let mut copied = copied;
                if let Some(record) = copied.as_object_mut() {
                    record.remove(daemon_settings::DAEMON_SETTINGS_MODULE);
                }
                changeset.apply_plan[reviewed_build::REVIEWED_PROGRAMS] = copied;
                None
            }
            ReviewRecord::Reviewed(reviewed) => Some(reviewed),
        };
        if let Some(reviewed) = reviewed {
            let mut record = if replaces_programs {
                reviewed_build::recorded(store.body()?)?
            } else {
                BTreeMap::new()
            };
            let present = candidate.modules();
            record.retain(|module, _| {
                module != daemon_settings::DAEMON_SETTINGS_MODULE && present.contains(module)
            });
            for module in reviewed {
                if module == daemon_settings::DAEMON_SETTINGS_MODULE {
                    continue;
                }
                // A stamp records the programs already running. Otherwise the
                // reviewer is the process that acknowledged the active
                // generation, or one admitted from the last approval when the
                // module has never acknowledged one.
                let program = if replaces_programs {
                    match reviewed_build::active(store.body()?, module)? {
                        Some(active) => active,
                        None => reviewed_build::identity(&approved, module),
                    }
                } else {
                    reviewed_build::identity(&candidate, module)
                };
                if let Some(previous) = record.get(module).filter(|previous| **previous != program)
                {
                    if projects.is_some() {
                        user_modules.insert(module.clone());
                    }
                    changeset.policy_changes.push(serde_json::json!({
                        "module_id": module,
                        "path": REVIEWED_PROGRAM,
                        "old": previous,
                        "new": program,
                        "reason": "approved configuration re-reviewed by the module's newly approved program",
                    }));
                }
                record.insert(module.clone(), program);
            }
            changeset.apply_plan[reviewed_build::REVIEWED_PROGRAMS] = serde_json::json!(record);
        }
        apply::bind_plan(&mut changeset)?;
        if let Some(edit) = &edits {
            changeset.apply_plan["edit_plan"] = serde_json::json!({
                "unstamped": edit.unstamped,
                "write_back": edit.files.iter().map(runtime::edits::WriteBack::intent).collect::<Vec<_>>(),
            });
            if !edit.refusals.is_empty() {
                // Keep refusals bound to the plan digest so apply can reject it;
                // settings clients read the keyed rows from view.refusals.
                changeset.apply_plan["edit_refusals"] = serde_json::json!(edit.refusals);
            }
            if let Some(plan) = edit.level_plan {
                changeset.apply_plan["level_plan"] = serde_json::json!(plan.level);
                changeset.apply_plan["level_before"] = serde_json::json!({
                    "matches": plan.matched,
                    "nearest": plan.nearest,
                });
            }
            if !edit.fleet_records.is_empty() {
                // Bound to the digest; apply refuses when one of them changed.
                changeset.apply_plan[fleet::binding::APPLY_PLAN_KEY] =
                    serde_json::json!(edit.fleet_records);
            }
            if let Some(error) = &edit.replaces_invalid_daemon_layer {
                changeset.apply_plan["replaces_invalid_layer"] = serde_json::json!({
                    "module_id": daemon_settings::DAEMON_SETTINGS_MODULE,
                    "file_error": error,
                });
            }
        }
        let mut modules = user_modules.clone();
        modules.extend(changed.iter().filter_map(|key| match key {
            InputKey::ProjectTuple { module, .. } => Some(module.clone()),
            _ => None,
        }));
        if let Some(projects) = &projects {
            modules.extend(projects.tuples.keys().map(|tuple| tuple.module.clone()));
        }
        let mut inputs = plan_input_vector(observed, &modules, kind)?;
        add_settings_file_witness(&mut inputs, settings_file_witness.as_ref());
        let (delivery, project_files) = if let Some(projects) = projects {
            let body = if recovery { None } else { Some(store.body()?) };
            let (delivery, files) = projects.bind(body, &inputs, &mut changeset, &user_modules)?;
            if recovery && !files.is_empty() {
                return Err(GateError::new(
                    "apply_plan_invalid",
                    "recovery cannot approve project file write-back",
                ));
            }
            (Some(delivery), files)
        } else {
            (None, Vec::new())
        };
        let mut plan = Plan::new(
            base_revision,
            base_generation,
            if settings_file_witness.is_some() {
                SETTINGS_CARD_INCARNATION
            } else {
                &self.incarnation
            },
            inputs,
            changeset,
        );
        plan.active_generations = active;
        targets::checked(&plan)?;
        debug_assert_classified_apply_plan(&plan.changeset.apply_plan);
        let mut view = ConfigPlanView::new(plan).map_err(GateError::invalid)?;
        view.unstamped = status.state == StoreState::Unstamped;
        if let Some(edit) = &edits {
            view.refusals = edit.refusals.clone();
            view.level_written = edit
                .level_plan
                .filter(|plan| plan.write_all)
                .map(|p| p.level);
        }
        view.refusals.extend(refusals);
        if self.plans.get(&view.digest).is_some_and(|plan| {
            plan.kept_after_refused_decline || plan.decline_accepted || plan.restoring
        }) {
            return Err(GateError::new(
                "settings_decline_kept",
                "the declined settings plan is waiting for a manual restore",
            ));
        }
        if settings_file_witness.is_some()
            && self
                .plans
                .get(&view.digest)
                .is_some_and(|plan| plan.settings_attempt_owner.is_some())
            && self.has_open_approval(&view.digest)
        {
            return Err(GateError::new(
                "config_busy",
                "a settings approval already owns this plan",
            ));
        }
        self.next_plan_sequence = self
            .next_plan_sequence
            .checked_add(1)
            .ok_or_else(|| GateError::new("config_busy", "plan creation sequence exhausted"))?;
        self.plans.insert(
            view.digest.clone(),
            PendingPlan {
                settings_attempt_owner: None,
                project_card: None,
                kept_after_refused_decline: false,
                decline_accepted: false,
                restoring: false,
                restored_paths: BTreeSet::new(),
                user_restore: BTreeMap::new(),
                settings_users: None,
                program_module: None,
                settings_file_witness,
                creation_sequence: self.next_plan_sequence,
                edits,
                development_approval: None,
                view: view.clone(),
                kind,
                snapshot: candidate,
                modules,
                changed,
                callosum_entry_changed,
                recovery,
                delivery,
                project_files,
                project_capture: None,
                changed_files: Default::default(),
            },
        );
        Ok(view)
    }

    fn plan_program_keys(&self, digest: &Digest) -> Result<Vec<InputKey>> {
        let plan = self
            .plans
            .get(digest)
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))?;
        Ok(plan
            .snapshot
            .inputs
            .keys()
            .filter(|key| {
                key.is_program()
                    && key
                        .module()
                        .is_some_and(|module| plan.modules.contains(module))
            })
            .cloned()
            .collect())
    }

    /// Attach daemon-reviewed raw inputs without exposing them in diagnostic
    /// plans. The saved file identities and byte digests still bind the bytes
    /// captured for review.
    pub(crate) fn bind_delivery(
        &mut self,
        digest: &Digest,
        mut delivery: crate::config_store::DeliverySnapshot,
    ) -> Result<()> {
        let plan = self
            .plans
            .get_mut(digest)
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))?;
        if let Some(projects) = &plan.delivery {
            for (module, declaration) in &projects.declarations {
                if delivery
                    .declarations
                    .get(module)
                    .is_some_and(|user| user != declaration)
                {
                    return Err(GateError::new(
                        "apply_plan_invalid",
                        "user and project views name different declarations of the same module",
                    ));
                }
                delivery
                    .declarations
                    .insert(module.clone(), declaration.clone());
            }
            delivery.project_views.clone_from(&projects.project_views);
            delivery
                .project_cutoffs
                .clone_from(&projects.project_cutoffs);
            delivery
                .project_approval_digests
                .clone_from(&projects.project_approval_digests);
        }
        plan.delivery = Some(delivery);
        Ok(())
    }

    /// Capture program identities for the reverse configuration's launch specs
    /// at the restored paths at plan time. No executable bytes or historical
    /// identities are restored. The restored generation's reviewed-program
    /// record is copied: its reviewers are known. If that generation has no
    /// record, the rollback has none either, so its modules owe re-review.
    pub fn rollback(
        &mut self,
        store: &mut ConfigStore,
        generation: u64,
        observed: &GateSnapshot,
        current_programs: &GateSnapshot,
        review: impl FnOnce(&GateSnapshot, &GateSnapshot) -> Result<Changeset>,
    ) -> Result<ConfigPlanView> {
        let configuration = store.rollback_configuration(generation)?;
        let mut target = GateSnapshot::from_store(&configuration)?;
        target.inputs.retain(|key, _| !key.is_project());
        target.strip_daemon_authority();
        target.restore_programs_from(current_programs)?;
        let copied = store
            .body()?
            .generations
            .get(&generation)
            .and_then(|entry| {
                entry
                    .generation
                    .changeset
                    .apply_plan
                    .get(reviewed_build::REVIEWED_PROGRAMS)
            })
            .cloned();
        self.plan_reviewed(
            store,
            PlanKind::Rollback(generation),
            target,
            observed,
            ReviewRecord::Copied(copied),
            review,
        )
    }

    fn fresh(plan: &PendingPlan, store: &mut ConfigStore, current: &GateSnapshot) -> Result<()> {
        plan.targets()?;
        let status = store.status();
        let recovery = matches!(
            status.state,
            StoreState::StoreUnverified | StoreState::StoreMissing
        );
        if recovery != plan.recovery {
            return Err(GateError::stale());
        }
        let base = if recovery {
            0
        } else {
            store.delivery_ready()?;
            store.body()?.base_revision
        };
        let mut inputs = plan_input_vector(current, &plan.modules, plan.kind)?;
        // Before publication, the registry reopens each reviewed workspace
        // file. That filesystem work must not hold the owner mutex.
        add_settings_file_witness(&mut inputs, plan.settings_file_witness.as_ref());
        plan.view.plan.check_fresh(base, &inputs).map_err(|_| {
            if plan.project_capture.is_some() {
                capture_plan::changed()
            } else {
                GateError::stale()
            }
        })?;
        if let Some(edit) = &plan.edits {
            edit.check_level_files()?;
        }
        fleet::binding::check(
            &plan.view.plan.changeset.apply_plan,
            store.loaded_fleet_settings(),
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        digest: &Digest,
        approval_channel: subc_config::ApprovalChannel,
        presence_skipped: Option<&str>,
        // The approval that covers this plan. `None` for one of its own.
        covered_by: Option<&str>,
        store: &mut ConfigStore,
        current: &GateSnapshot,
        now_ms: u64,
        before_publication: impl FnOnce() -> Result<()>,
    ) -> Result<u64> {
        let plan = self
            .plans
            .get(digest)
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))?;
        Self::fresh(plan, store, current)?;
        let mut generation = Generation::new(
            0,
            approval_channel,
            digest.clone(),
            plan.view.plan.input_vector.clone(),
            plan.view.plan.changeset.clone(),
        );
        generation.presence_skipped = presence_skipped.map(str::to_owned);
        let declarations_only = plan.development_approval.is_some();
        generation.active_generations = plan.view.plan.active_generations.clone();
        let tuples = plan.targets()?;
        for tuple in &tuples {
            let module = &tuple.module;
            if tuple.project.is_none() {
                generation
                    .module_states
                    .insert(module.clone(), subc_config::GenerationState::Pending);
            }
            if let Some(CapturedInput {
                state: subc_config::InputState::Present { digest },
                ..
            }) = plan
                .snapshot
                .inputs
                .get(&InputKey::Declaration(module.clone()))
            {
                generation
                    .declaration_digests
                    .insert(module.clone(), digest.clone());
            }
        }
        let snapshot = plan.snapshot.to_store()?;
        let entry = HistoryEntry {
            generation,
            kind: if declarations_only {
                CommitKind::DeclarationApproval
            } else {
                plan.kind.commit_kind()
            },
            approval_id: covered_by.map_or_else(|| digest.to_string(), str::to_owned),
            outcome: "approved".into(),
            tuples,
            project_outcomes: BTreeMap::new(),
            configuration: snapshot.clone().into(),
            delivery: plan.delivery.clone(),
        };
        let base_before = store.status().base_revision;
        let mut observed = current.clone();
        if !plan.recovery {
            let body = store.body()?;
            let previous = body.observed.as_ref().unwrap_or(&body.approved);
            let previous = GateSnapshot::from_store(previous)?;
            if plan.settings_users.is_some()
                || plan.program_module.is_some()
                || plan
                    .edits
                    .as_ref()
                    .is_some_and(|edit| edit.level_plan.is_some())
            {
                // The scoped read set intentionally never opens unrelated
                // inputs. Keep their last observed proposals, not the approved
                // values that the staged generation carries forward. The worker
                // can refile those proposals on the new base; an old card's
                // consent is bound to the digest of the superseded plan.
                observed = previous.clone();
                for key in &plan.changed {
                    if let Some(input) = plan.snapshot.inputs.get(key) {
                        observed.inputs.insert(key.clone(), input.clone());
                    } else {
                        observed.inputs.remove(key);
                    }
                }
            }
            // Project file observations are maintained by the project capture,
            // not by the user-only file capturer. Keep deferred observations.
            observed.inputs.retain(|key, _| !key.is_project());
            observed.carry_project_inputs(&previous);
            observed.carry_project_inputs(&plan.snapshot);
            if let Some(capture) = &plan.project_capture {
                observed
                    .inputs
                    .extend(capture.edit_observations.inputs.clone());
                for (key, input) in &plan.snapshot.inputs {
                    if matches!(key, InputKey::ProjectTuple { .. }) {
                        observed.inputs.insert(key.clone(), input.clone());
                    }
                }
                // A file that isn't approved yet is only in the last observation.
                let keys = observed.inputs.keys().chain(previous.inputs.keys());
                for key in keys.cloned().collect::<BTreeSet<_>>() {
                    if matches!(&key, InputKey::Layer { module, .. } if capture.held_user.contains(module) || capture.not_running.contains(module))
                    {
                        if let Some(input) = previous.inputs.get(&key) {
                            observed.inputs.insert(key, input.clone());
                        } else {
                            observed.inputs.remove(&key);
                        }
                    }
                }
            }
        }
        observed.strip_daemon_authority();
        let observed = observed.to_store()?;
        before_publication()?;
        debug_assert_classified_apply_plan(&entry.generation.changeset.apply_plan);
        let result = if plan.recovery {
            store.recovery_exit(entry, snapshot, now_ms)
        } else {
            store.commit_generation_with_project_files(
                entry,
                snapshot,
                observed,
                ApprovedFiles {
                    projects: plan.project_files.clone(),
                    users: plan
                        .edits
                        .iter()
                        .flat_map(|edit| &edit.files)
                        .map(|file| {
                            let intent = UserWriteBackIntent {
                                module: file.module.clone(),
                                edits: file.edits.clone(),
                            };
                            (file.path.clone(), intent)
                        })
                        .collect(),
                },
                now_ms,
            )
        };
        // The sealed store's external revision/digest anchor may fail to update
        // after a durable commit. The committed base makes the old plan stale;
        // never repeat that generation while retrying the anchor update.
        if result.is_ok() || store.status().base_revision != base_before {
            self.expire_plan(digest);
        }
        let id = result?;
        store.delivery_ready()?;
        Ok(id)
    }
}

mod registration;

/// Stands for the service's own run in the plans it files for changed settings
/// files. Such a card outlives the service: an approval surface recognizes it
/// by its digest when the next run asks again, so the digest may only depend on
/// the approved settings and the files.
const SETTINGS_CARD_INCARNATION: &str = "settings-approval";

fn plan_input_vector(
    snapshot: &GateSnapshot,
    modules: &BTreeSet<String>,
    kind: PlanKind,
) -> Result<subc_config::InputVector> {
    let daemon = daemon_settings::DAEMON_SETTINGS_MODULE;
    let mut inputs = snapshot.read_set(modules)?;
    if matches!(kind, PlanKind::Stamp | PlanKind::Unstamp) && !modules.contains(daemon) {
        // Check for a file created after review without making an absent user
        // layer an approved delivery tuple.
        inputs.inputs.insert(
            "built-in-settings-file".into(),
            snapshot.module_witness(daemon)?,
        );
    }
    Ok(inputs)
}

fn add_settings_file_witness(inputs: &mut subc_config::InputVector, witness: Option<&Digest>) {
    if let Some(digest) = witness {
        inputs.inputs.insert(
            "settings-files".into(),
            subc_config::InputState::Present {
                digest: digest.clone(),
            },
        );
    }
}

// Debug builds fail when a plan or stored generation has a top-level `apply_plan`
// member that `subc_config::plan_member` does not classify, so adding a member
// requires deciding what an approval card must do with it. Empty in release builds.
pub(crate) fn debug_assert_classified_apply_plan(apply_plan: &Value) {
    debug_assert!(
        apply_plan.as_object().is_none_or(|members| members
            .keys()
            .all(|name| subc_config::plan_member(name).is_some())),
        "unclassified top-level apply_plan member in {apply_plan}"
    );
}
#[cfg(test)]
mod tests;
