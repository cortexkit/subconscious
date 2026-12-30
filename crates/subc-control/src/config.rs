//! Opt-in config-gate client wire. Plans never commit until `config.apply` is
//! approved; a terminal's claim to have displayed a diff grants no authority.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub use subc_config::{ApprovalChannel, ConfigFieldText, Digest, Generation, Plan};
pub use subc_protocol::config::ConfigDeclarationPending;
pub use subc_protocol::consent::{ConfigAuthorBy, ConfigAuthorRow, ConfigPlanAuthor};

mod safety_levels;
pub use safety_levels::*;
mod fleet;
pub use fleet::*;
mod program_check;
pub use program_check::*;
mod programs;
pub use programs::*;
mod setting_notes;
pub use setting_notes::*;

/// What helps a person if this computer can't ask them about a whole change of
/// CortexKit's settings. The middle of a sentence.
pub const WITHOUT_A_QUESTION_HERE: &str = "make the change on the part's page in Alfonso, approve it on a paired phone, change fewer settings at a time, or take it back with ck config revert";
pub const CONFIG_GATE_CAPABILITY: &str = "config.gate";
pub const CONFIG_SETTINGS_CAPABILITY: &str = "config.settings/v1";
pub const CONFIG_SETTINGS_PROJECTS_CAPABILITY: &str = "config.settings.projects/v1";

/// One approved-layer patch. Workspace and project edits currently produce
/// `layer_not_served`; daemon settings cannot be edited through this operation.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConfigEdit {
    pub module_id: String,
    pub layer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub path: String,
    #[serde(flatten)]
    pub action: ConfigEditAction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConfigEditAction {
    Set { set: serde_json::Value },
    Remove { remove: bool },
}

impl<'de> Deserialize<'de> for ConfigEdit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            module_id: String,
            layer: String,
            workspace_id: Option<String>,
            project_id: Option<String>,
            path: String,
            #[serde(default, deserialize_with = "present_value")]
            set: Option<serde_json::Value>,
            remove: Option<bool>,
        }
        fn present_value<'de, D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<serde_json::Value>, D::Error> {
            serde_json::Value::deserialize(deserializer).map(Some)
        }
        let wire = Wire::deserialize(deserializer)?;
        let action = match (wire.set, wire.remove) {
            (Some(set), None) => ConfigEditAction::Set { set },
            (None, Some(true)) => ConfigEditAction::Remove { remove: true },
            _ => return Err(serde::de::Error::custom("expected set or remove: true")),
        };
        Ok(Self {
            module_id: wire.module_id,
            layer: wire.layer,
            workspace_id: wire.workspace_id,
            project_id: wire.project_id,
            path: wire.path,
            action,
        })
    }
}

/// A diagnostic displayed verbatim for a blocking refusal or a skipped input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigPlanRefusal {
    pub module_id: String,
    pub path: String,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

/// Standalone bodies keep additions out of the legacy exhaustive control enum.
/// Unknown request fields are refused, including caller-authored review claims.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
#[non_exhaustive]
pub enum ConfigControlRequest {
    #[serde(rename = "config.status")]
    Status {},
    #[serde(rename = "config.modules")]
    Modules {},
    #[serde(rename = "config.safety_levels")]
    SafetyLevels {},
    #[serde(rename = "config.safety_question")]
    SafetyQuestion {},
    #[serde(rename = "config.safety_asked")]
    SafetyAsked {},
    #[serde(rename = "config.schema")]
    Schema { module_id: String },
    #[serde(rename = "config.show")]
    Show {
        module_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        through: Option<ConfigThrough>,
    },
    #[serde(rename = "config.watch")]
    Watch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modules: Option<Vec<String>>,
        /// Only `true` opts in to project rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projects: Option<bool>,
    },
    #[serde(rename = "config.plan")]
    Plan {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_generations: Option<BTreeMap<String, u64>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edits: Option<Vec<ConfigEdit>>,
    },
    #[serde(rename = "config.plan_get")]
    PlanGet { digest: Digest },
    #[serde(rename = "config.plan_level")]
    PlanLevel { level: SafetyLevel },
    #[serde(rename = "config.plan_level_all")]
    PlanLevelAll { level: SafetyLevel },
    #[serde(rename = "config.plan_discard")]
    PlanDiscard { digest: Digest },
    /// Restore approved bytes only for unchanged files in the pending capture.
    #[serde(rename = "config.revert")]
    Revert { digest: Digest },
    #[serde(rename = "config.apply")]
    Apply { digest: Digest },
    #[serde(rename = "config.stamp")]
    Stamp {},
    #[serde(rename = "config.unstamp")]
    Unstamp {},
    #[serde(rename = "config.history")]
    History {},
    #[serde(rename = "config.rollback")]
    Rollback { generation: u64 },
    #[serde(rename = "config.place_program")]
    PlaceProgram {
        module_id: String,
        path: String,
        sha256: Digest,
        /// Offline manifest reported by the placement tool, not executed by the daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<serde_json::Value>,
    },
    /// Whether each module could start with new program files. This changes
    /// nothing. With an empty list it only tells whether settings approval is on.
    #[serde(rename = "config.program_check")]
    ProgramCheck { modules: Vec<ConfigProgramCheck> },
    /// Prepare a plan that approves the program files of one module as they
    /// are now, and nothing else.
    #[serde(rename = "config.plan_program")]
    PlanProgram { module_id: String },
    /// What this computer did with the fleet setting records it holds, for
    /// one module or all modules.
    #[serde(rename = "config.fleet_status")]
    FleetStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module_id: Option<String>,
    },
    /// Prepare the fleet values whose records one device key signed for
    /// signing with another key. This changes nothing here.
    #[serde(rename = "config.fleet_renew")]
    FleetRenew {
        /// The fingerprint of the key that signed: 64 lowercase hex digits.
        signer: String,
        /// `next` of the reply before, or absent for the first one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
}

impl ConfigControlRequest {
    pub fn op(&self) -> &'static str {
        match self {
            Self::Status {} => "config.status",
            Self::Modules {} => "config.modules",
            Self::SafetyLevels {} => "config.safety_levels",
            Self::SafetyQuestion {} => "config.safety_question",
            Self::SafetyAsked {} => "config.safety_asked",
            Self::Schema { .. } => "config.schema",
            Self::Show { .. } => "config.show",
            Self::Watch { .. } => "config.watch",
            Self::Plan { .. } => "config.plan",
            Self::PlanGet { .. } => "config.plan_get",
            Self::PlanLevel { .. } => "config.plan_level",
            Self::PlanLevelAll { .. } => "config.plan_level_all",
            Self::PlanDiscard { .. } => "config.plan_discard",
            Self::Revert { .. } => "config.revert",
            Self::Apply { .. } => "config.apply",
            Self::Stamp {} => "config.stamp",
            Self::Unstamp {} => "config.unstamp",
            Self::History {} => "config.history",
            Self::Rollback { .. } => "config.rollback",
            Self::PlaceProgram { .. } => "config.place_program",
            Self::ProgramCheck { .. } => "config.program_check",
            Self::PlanProgram { .. } => "config.plan_program",
            Self::FleetStatus { .. } => "config.fleet_status",
            Self::FleetRenew { .. } => "config.fleet_renew",
        }
    }
}

/// An inclusive upper bound on the layers merged by `config.show`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigThrough {
    Default,
    /// Schema defaults and the applied fleet layer, without local layers.
    Fleet,
    User,
    Workspace,
}

/// Which settings layer a refused file belongs to: the project's own file or its workspace's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigFileErrorLayer {
    Project,
    Workspace,
}

/// A settings-file observation failure, separate from the approved settings status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFileError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<ConfigFileErrorLayer>,
    /// The absolute file path resolved by the daemon, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The JSON pointer of the setting at fault, if the error singles out one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
}

impl ConfigFileError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            layer: None,
            path: None,
            pointer: None,
        }
    }
}

/// Status strings are open: clients display an unfamiliar status as raw text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigModule {
    #[serde(flatten)]
    pub problems: subc_protocol::config::ConfigViewProblems,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_pending: Option<ConfigDeclarationPending>,
    pub module_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub gated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_digest: Option<Digest>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_error: Option<ConfigFileError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_plan: Option<Digest>,
}

/// Parsed layer documents, never file paths, raw bytes, or proposal values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSettingsLayer {
    pub layer: subc_config::Layer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub document: serde_json::Value,
}

impl ConfigSettingsLayer {
    pub fn new(layer: subc_config::Layer, document: serde_json::Value) -> Self {
        Self {
            layer,
            workspace_id: None,
            project_id: None,
            document,
        }
    }
}

/// A watch always begins with a full resync, including after reconnecting.
/// A resync may arrive at any time and replaces the reader's entire state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[non_exhaustive]
// Resync holds a vector, while Change exposes its fields directly so Rust
// callers can keep matching the existing optional fields without indirection.
#[allow(clippy::large_enum_variant)]
pub enum ConfigWatchEvent {
    Resync {
        modules: Vec<ConfigModule>,
        stamped: bool,
    },
    Change {
        module_id: String,
        #[serde(flatten)]
        problems: subc_protocol::config::ConfigViewProblems,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declaration_pending: Option<ConfigDeclarationPending>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved_generation: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_generation: Option<u64>,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_error: Option<ConfigFileError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema_digest: Option<Digest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_plan: Option<Digest>,
    },
}

impl ConfigWatchEvent {
    pub fn change(row: &ConfigModule) -> Self {
        Self::Change {
            module_id: row.module_id.clone(),
            problems: row.problems.clone(),
            project_id: row.project_id.clone(),
            workspace_id: row.workspace_id.clone(),
            declaration_pending: row.declaration_pending.clone(),
            approved_generation: row.approved_generation,
            active_generation: row.active_generation,
            status: row.status.clone(),
            status_reason: row.status_reason.clone(),
            file_error: row.file_error.clone(),
            schema_digest: row.schema_digest.clone(),
            pending_plan: row.pending_plan.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigWatchResponse {
    op: ConfigWatchOp,
    #[serde(flatten)]
    pub event: ConfigWatchEvent,
}

impl ConfigWatchResponse {
    pub fn new(event: ConfigWatchEvent) -> Self {
        Self {
            op: ConfigWatchOp::Watch,
            event,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum ConfigWatchOp {
    #[serde(rename = "config.watch")]
    Watch,
}

/// The trusted surface renders the entire plan, not just the digest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigPlanView {
    pub digest: Digest,
    /// Display-only grouping for a daemon-filed settings plan. Returned by
    /// `config.plan_get` but not covered by the approval digest or sent to consent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_file_change: Option<ConfigSettingsFileChange>,
    /// When the service saw the first and the last change that
    /// `settings_file_change` names, in milliseconds since the Unix epoch. For
    /// display only. Absent where it can't know, for example for a change made
    /// before it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_first_changed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_last_changed_ms: Option<u64>,
    /// Whether the store was unstamped when the plan was made. This is outside
    /// the plan digest. An absent wire member means "not stated", even though
    /// older replies deserialize with the default `false`.
    #[serde(default)]
    pub unstamped: bool,
    /// Advisory classification, not a promise of prompt-free approval or part
    /// of the approval digest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tightening_only: bool,
    /// Advisory labels in `plan.changeset.fields` order. An empty list means
    /// the labels were not computed. Not part of the approval digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_directions: Vec<ConfigFieldDirection>,
    /// Every changed setting in words, in `plan.changeset.fields` order. An
    /// empty list means the texts were not computed. For display only, and not
    /// part of the approval digest: whoever shows them must also show the path
    /// and the plain values when asked, because a person approves those.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_texts: Vec<ConfigFieldText>,
    /// The agents that changed the plan's settings files, as far as the service
    /// knows it. Every one of them is named by a row in `field_authors` or by
    /// `service_file_authors`. For display only, and not part of the approval
    /// digest. `config.plan_get` can name more of them than the first reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<ConfigPlanAuthor>,
    /// Who changed the file of each change, in `plan.changeset.fields` order. An
    /// empty list means that nothing is known about any of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_authors: Vec<ConfigAuthorRow>,
    /// The same for `subc.jsonc`, whose changes aren't in
    /// `plan.changeset.fields`. Absent when the plan doesn't change that file or
    /// nothing is known about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_file_authors: Option<ConfigAuthorRow>,
    /// Every program file that turning settings approval on with this plan
    /// approves. For display only, and not part of the approval digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub programs: Vec<ConfigProgram>,
    /// The program files that a `config.plan_program` plan replaces. For
    /// display only, and not part of the approval digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub program_changes: Vec<ConfigProgramChange>,
    /// Only in a plan that turns Settings protection on: whether this computer
    /// holds exactly what `ck setup` installs. Then `config.apply` of this plan
    /// needs no check from any local program. The service judges again when the
    /// plan is applied. Not part of the approval digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard: Option<bool>,
    /// What differs when `standard` is `false`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_standard: Vec<ConfigDifference>,
    /// The safety level that the settings match, in a plan that turns Settings
    /// protection on. Absent when they match none. For display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_level: Option<SafetyLevel>,
    /// The level this plan writes down, including values already in effect.
    /// Only returned for `config.plan_level_all`; not part of the approval digest.
    /// `config.plan_get` returns the retained view, which may omit this when
    /// `config.plan_level` produced the same plan first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level_written: Option<SafetyLevel>,
    /// Set when the plan only adds standard modules from CortexKit releases or
    /// brings entries back to the standard one, or only removes modules. Then
    /// one "Verify it's you" at this computer can approve it. Not part of the
    /// approval digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_set: Option<ConfigModuleSet>,
    pub base_revision: u64,
    pub plan: Plan,
    /// Every entry prevents applying the plan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<ConfigPlanRefusal>,
    /// Inputs skipped while reading layer files do not block the plan or enter its digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<ConfigPlanRefusal>,
    /// Modules that don't run and whose settings files have changed. This plan
    /// leaves those files out, because nobody can check them now: the approved
    /// content stays in force, and a later plan finds the change again. For
    /// display only, and not part of the approval digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_modules: Vec<ConfigWaitingModule>,
    /// Set when nothing has changed but the files that `waiting_modules` names.
    /// The service keeps no such plan, so its digest can't be applied. When it's
    /// absent, look at the plan's changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nothing_to_approve: bool,
}

/// A module whose changed settings files a plan leaves out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigWaitingModule {
    pub module_id: String,
    /// The module's name for a person.
    pub name: String,
    /// Why it can't check its settings: `off`, `stopped`, `failed`, `starting`,
    /// or `not_running` where the service doesn't know more. More can follow.
    pub state: String,
    /// The changed files that are left out.
    pub files: Vec<std::path::PathBuf>,
    /// One sentence for a person that says why the changed settings wait.
    pub message: String,
}

impl ConfigWaitingModule {
    pub fn new(
        module_id: impl Into<String>,
        name: impl Into<String>,
        state: impl Into<String>,
        files: Vec<std::path::PathBuf>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            module_id: module_id.into(),
            name: name.into(),
            state: state.into(),
            files,
            message: message.into(),
        }
    }
}

// These two stay declared here although `subc-config` has the same ones: they
// are published under this path, and the check of published crates can't follow
// a name that another crate exports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFieldDirection {
    pub module_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub path: String,
    pub direction: FieldDirection,
}

impl ConfigFieldDirection {
    pub fn new(field: &subc_config::FieldChange, direction: FieldDirection) -> Self {
        Self {
            module_id: field.module_id.clone(),
            project_id: field.project_id.clone(),
            path: field.path.clone(),
            direction,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FieldDirection {
    Tightens,
    Loosens,
    /// The approved declaration says that changing this setting can't let
    /// anything do more (`x-ck-guards: false`). Its discriminant keeps
    /// `Unknown` at the number it had before.
    Ordinary = 3,
    #[serde(other)]
    Unknown = 2,
}

/// A module's approval card carries the same rows in `subc-config`'s types.
impl From<&ConfigFieldDirection> for subc_config::ConfigFieldDirection {
    fn from(row: &ConfigFieldDirection) -> Self {
        let direction = match row.direction {
            FieldDirection::Tightens => subc_config::FieldDirection::Tightens,
            FieldDirection::Loosens => subc_config::FieldDirection::Loosens,
            FieldDirection::Ordinary => subc_config::FieldDirection::Ordinary,
            FieldDirection::Unknown => subc_config::FieldDirection::Unknown,
        };
        Self::of(
            row.module_id.clone(),
            row.project_id.clone(),
            row.path.clone(),
            direction,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSettingsFileChange {
    pub label: String,
    pub files: Vec<ConfigSettingsFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSettingsFile {
    pub module_id: String,
    pub layer: subc_config::Layer,
    pub path: std::path::PathBuf,
    pub workspace_id: Option<String>,
    pub affected_projects: Vec<String>,
}

impl ConfigPlanView {
    pub fn new(plan: Plan) -> Result<Self, subc_config::CanonicalError> {
        Ok(Self {
            digest: plan.digest()?,
            base_revision: plan.base_revision,
            plan,
            refusals: Vec::new(),
            skipped: Vec::new(),
            settings_file_change: None,
            settings_first_changed_ms: None,
            settings_last_changed_ms: None,
            unstamped: false,
            tightening_only: false,
            field_directions: Vec::new(),
            field_texts: Vec::new(),
            authors: Vec::new(),
            field_authors: Vec::new(),
            service_file_authors: None,
            programs: Vec::new(),
            program_changes: Vec::new(),
            standard: None,
            not_standard: Vec::new(),
            safety_level: None,
            level_written: None,
            module_set: None,
            waiting_modules: Vec::new(),
            nothing_to_approve: false,
        })
    }
}

/// The durable review channel for a retained or pruned generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigApprovalRecord {
    pub generation: u64,
    pub channel: ApprovalChannel,
    /// Reason OS presence was not required, when retained with the approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_skipped: Option<String>,
}

impl ConfigApprovalRecord {
    pub fn new(generation: u64, channel: ApprovalChannel) -> Self {
        Self {
            generation,
            channel,
            presence_skipped: None,
        }
    }
}

/// Counts from the service's own approval list, without names or keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigApprovers {
    pub taken: usize,
    pub waiting: usize,
}

impl ConfigApprovers {
    pub fn new(taken: usize, waiting: usize) -> Self {
        Self { taken, waiting }
    }
}

/// Diagnostic strings are extensible; they never grant approval authority.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigStatus {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub declaration_pending: BTreeMap<String, ConfigDeclarationPending>,
    pub approval_channels: Vec<ConfigApprovalRecord>,
    /// Whether settings approval is on, and since when. Absent from an older
    /// service, and while the service can't read its approved settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ConfigApproval>,
    /// Omitted until the service has an approval list, even if an empty one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvers: Option<ConfigApprovers>,
    pub state: String,
    pub integrity: String,
    pub revision: u64,
    pub base_revision: u64,
    /// How many changes wait for an approval: one for changed settings files,
    /// one for those in `waiting_project_files`, and one for each module in
    /// `waiting_programs`.
    pub pending_proposals: u64,
    /// Modules whose program file the daemon won't start as it is now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_programs: Vec<ConfigWaitingProgram>,
    /// Projects' settings files that don't say what was approved for them. The
    /// approved settings count until a person approves the change: the plan of a
    /// `config.plan` without edits holds it. A paired device gets a card for each
    /// project; `pending_settings_card` and its reason don't speak of those.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_project_files: Vec<ConfigWaitingProjectFile>,
    /// By module: values that a new version would set differently or no
    /// longer accepts, lines of settings files that wait for an approval, and
    /// pieces of projects' files that aren't used. The last have `layer` and
    /// `project_id`, and can be there with settings approval off, too.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub setting_notes: BTreeMap<String, Vec<ConfigSettingNote>>,
    /// Present only while the daemon is asking for approval of changed settings files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_settings_card: Option<Digest>,
    /// Why the daemon did not file a card for the current waiting settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_settings_card_reason: Option<String>,
    /// The same reason as a code, for an app with words of its own:
    /// `no_approving_device`, `only_this_computer` or `too_many_changes`. More can follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_settings_card_code: Option<String>,
    /// Newest recovery copies on disk, including routine archives and copies kept beside settings files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings_recovery_copies: Vec<ConfigSettingsRecoveryCopy>,
    /// Number of recovery copies on disk, including rows beyond the newest 50.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_recovery_copy_count: Option<u64>,
    pub anchor_pending: bool,
    pub ungated_modules: Vec<String>,
    pub ungated_inputs: Vec<String>,
    pub gated_modules: Vec<String>,
    pub interpreter_only_covered: Vec<String>,
    pub approved_but_inactive: Vec<serde_json::Value>,
    pub development_switches: Vec<String>,
    pub missing_approval_surfaces: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_errors: Vec<ConfigStatusFileError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_errors_incomplete: Option<ConfigFileErrorsIncomplete>,
    #[serde(default, skip_serializing_if = "ConfigRootIo::absent_or_idle")]
    pub root_io: Option<ConfigRootIo>,
}

/// A module whose program file isn't the approved one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigWaitingProgram {
    pub module_id: String,
    /// The same code and sentence as `stopped` in `supervisor.list`.
    #[serde(flatten)]
    pub reason: crate::StoppedReason,
}

impl ConfigWaitingProgram {
    pub fn new(module_id: impl Into<String>, reason: crate::StoppedReason) -> Self {
        Self {
            module_id: module_id.into(),
            reason,
        }
    }
}

/// A project's settings file with a change that waits for an approval.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigWaitingProjectFile {
    pub module_id: String,
    pub project_id: String,
    pub path: String,
}

impl ConfigWaitingProjectFile {
    pub fn new(
        module_id: impl Into<String>,
        project_id: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            module_id: module_id.into(),
            project_id: project_id.into(),
            path: path.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSettingsRecoveryCopy {
    pub path: String,
    pub recovery_path: String,
}

/// The file error for one user or project settings row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigStatusFileError {
    pub module_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(flatten)]
    pub error: ConfigFileError,
}

impl ConfigStatusFileError {
    pub fn new(module_id: String, error: ConfigFileError) -> Self {
        Self {
            module_id,
            project_id: None,
            workspace_id: None,
            error,
        }
    }
}

/// An open diagnostic reason for missing project file observations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFileErrorsIncomplete {
    pub reason: String,
}

impl ConfigFileErrorsIncomplete {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// Root I/O still outstanding after its deadline.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigRootIo {
    /// Canonical paths in sorted order.
    pub stuck_roots: Vec<String>,
    /// Workers still occupied by past-deadline jobs.
    pub charged_workers: u64,
}

impl ConfigRootIo {
    fn absent_or_idle(root_io: &Option<Self>) -> bool {
        root_io
            .as_ref()
            .is_none_or(|io| io.stuck_roots.is_empty() && io.charged_workers == 0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigRevertFile {
    pub path: String,
    pub status: ConfigRevertFileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigRevertFileStatus {
    Restored,
    Refused,
}

impl ConfigRevertFile {
    pub fn restored(path: String) -> Self {
        Self {
            path,
            status: ConfigRevertFileStatus::Restored,
            code: None,
            message: None,
            detail: None,
        }
    }

    pub fn refused(
        path: String,
        code: String,
        message: String,
        detail: Option<serde_json::Value>,
    ) -> Self {
        Self {
            path,
            status: ConfigRevertFileStatus::Refused,
            code: Some(code),
            message: Some(message),
            detail,
        }
    }
}

/// Unmet requirements or a platform mismatch at one settings location.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSettingDependency {
    /// JSON pointer into the module's settings, not into its schema.
    pub path: String,
    /// A titled choice's individual value, absent for whole settings and groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_requires: Vec<String>,
    /// Built-in CortexKit modules that can provide at least one unmet capability.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provided_by: Vec<ConfigSettingProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_on_this_system: Option<bool>,
}

impl ConfigSettingDependency {
    pub fn new(path: String) -> Self {
        Self {
            path,
            value: None,
            unmet_requires: Vec::new(),
            provided_by: Vec::new(),
            not_on_this_system: None,
        }
    }
}

/// A CortexKit module that can satisfy a settings requirement, whether or not it is enabled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigSettingProvider {
    pub module_id: String,
    pub name: String,
}

impl ConfigSettingProvider {
    pub fn new(module_id: String, name: String) -> Self {
        Self { module_id, name }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
#[non_exhaustive]
pub enum ConfigControlResponse {
    #[serde(rename = "config.status")]
    Status { status: ConfigStatus },
    #[serde(rename = "config.modules")]
    Modules {
        modules: Vec<ConfigModule>,
        stamped: bool,
    },
    #[serde(rename = "config.safety_levels")]
    SafetyLevels {
        entries: Vec<ConfigSafetyLevelEntry>,
        stamped: bool,
        matches: Option<SafetyLevel>,
        nearest: Option<SafetyLevel>,
        differs: Vec<ConfigSafetyLevelDifference>,
    },
    #[serde(rename = "config.safety_question")]
    #[non_exhaustive]
    SafetyQuestion {
        asked: bool,
        texts: BTreeMap<SafetyLevel, ConfigSafetyLevelText>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<SafetyLevel>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        never_changes: Option<Vec<String>>,
    },
    #[serde(rename = "config.safety_asked")]
    #[non_exhaustive]
    SafetyAsked { asked: bool },
    #[serde(rename = "config.schema")]
    Schema {
        module_id: String,
        schema_digest: Digest,
        schema: serde_json::Value,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dependencies: Vec<ConfigSettingDependency>,
    },
    #[serde(rename = "config.show")]
    Show {
        module_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        through: Option<ConfigThrough>,
        stamped: bool,
        base_generation: u64,
        effective: serde_json::Value,
        sources: std::collections::BTreeMap<String, subc_config::Layer>,
        layers: Vec<ConfigSettingsLayer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_error: Option<ConfigFileError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_plan: Option<Digest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declaration_pending: Option<ConfigDeclarationPending>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dependencies: Vec<ConfigSettingDependency>,
    },
    #[serde(rename = "config.plan")]
    Plan { view: ConfigPlanView },
    #[serde(rename = "config.plan_program")]
    PlanProgram { view: ConfigPlanView },
    #[serde(rename = "config.plan_get")]
    PlanGet { view: ConfigPlanView },
    #[serde(rename = "config.plan_level")]
    PlanLevel { plans: Vec<ConfigPlanView> },
    #[serde(rename = "config.plan_level_all")]
    PlanLevelAll { plans: Vec<ConfigPlanView> },
    #[serde(rename = "config.plan_discard")]
    PlanDiscard {},
    #[serde(rename = "config.revert")]
    Revert {
        #[serde(default)]
        files: Vec<ConfigRevertFile>,
    },
    #[serde(rename = "config.stamp")]
    Stamp { view: ConfigPlanView },
    #[serde(rename = "config.unstamp")]
    Unstamp { view: ConfigPlanView },
    #[serde(rename = "config.rollback")]
    Rollback { view: ConfigPlanView },
    #[serde(rename = "config.apply")]
    Applied {
        generation: u64,
        #[serde(default)]
        restart_required: bool,
    },
    #[serde(rename = "config.history")]
    History {
        generations: Vec<Generation>,
        pruned: Vec<serde_json::Value>,
    },
    #[serde(rename = "config.place_program")]
    ProgramPlaced {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    /// One verdict for each module of the request, in its order. Without
    /// settings approval (`stamped` is false) everything is admitted.
    #[serde(rename = "config.program_check")]
    ProgramCheck {
        stamped: bool,
        modules: Vec<ConfigProgramVerdict>,
    },
    /// The reply to a fleet edit in `config.plan`. It shares the `config.plan`
    /// op with [`Self::Plan`], so this enum only encodes it; decode the body
    /// with [`ConfigFleetPlan::from_reply`].
    #[serde(rename = "config.plan", skip_deserializing)]
    FleetPlan(ConfigFleetPlan),
    #[serde(rename = "config.fleet_status")]
    FleetStatus { subjects: Vec<ConfigFleetSubject> },
    /// In the order of `subject_key`. `next` is there when more follow.
    #[serde(rename = "config.fleet_renew")]
    FleetRenew {
        renewals: Vec<ConfigFleetRenewal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    /// A [`Self::Show`] with notes. It shares that op, so this enum only
    /// encodes it; decode the body as [`ConfigShowReply`].
    #[serde(untagged, skip_deserializing)]
    ShowWithNotes(ConfigShowReply),
    /// The reply to `config.apply` for a change that waits. It shares the op
    /// with [`Self::Applied`], so this enum only encodes it; decode the body
    /// with [`ConfigApplyWaiting::from_reply`].
    #[serde(untagged, skip_deserializing)]
    ApplyWaiting(ConfigApplyWaiting),
}

/// Refuses an operation that only a person may start: turning settings approval
/// on or off, and going back to earlier settings.
pub const PERSON_ONLY: &str = "person_only";

/// The `detail.reason` of [`PERSON_ONLY`] for an Alfonso that the person runs but
/// that isn't a released one, such as a build they trusted with `ck app trust`.
/// Other callers get no `detail`.
pub const APP_NOT_RELEASED: &str = "app_not_released";

/// The reply to `config.apply` from a process of a module while settings
/// approval is on: the change stands in the settings files and waits for the
/// person's card. Nothing was applied.
///
/// It has no `generation`, which [`ConfigControlResponse::Applied`] requires, so
/// a reader that doesn't know this reply refuses it and never takes it for an
/// applied change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigApplyWaiting {
    op: ConfigApplyOp,
    /// Always `false`.
    pub applied: bool,
    /// Always `true`.
    pub waiting: bool,
    /// Finished sentences for a reader who only prints the reply.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ConfigApplyOp {
    #[serde(rename = "config.apply")]
    Apply,
}

impl ConfigApplyWaiting {
    pub const MESSAGE: &'static str =
        "This change waits for approval. The person gets one card for everything that waits.";

    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            op: ConfigApplyOp::Apply,
            applied: false,
            waiting: true,
            message: Self::MESSAGE.into(),
        }
    }

    /// This reply, if `body` is one, or `None` for every other body.
    pub fn from_reply(body: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(body)
            .ok()
            .filter(|reply| reply.waiting && !reply.applied)
    }
}

impl ConfigControlResponse {
    pub fn safety_question(
        asked: bool,
        texts: BTreeMap<SafetyLevel, ConfigSafetyLevelText>,
    ) -> Self {
        Self::SafetyQuestion {
            asked,
            texts,
            default: None,
            never_changes: None,
        }
    }

    pub fn safety_question_with_defaults(
        asked: bool,
        texts: BTreeMap<SafetyLevel, ConfigSafetyLevelText>,
        default: SafetyLevel,
        never_changes: Vec<String>,
    ) -> Self {
        Self::SafetyQuestion {
            asked,
            texts,
            default: Some(default),
            never_changes: Some(never_changes),
        }
    }

    pub fn safety_asked(asked: bool) -> Self {
        Self::SafetyAsked { asked }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn config_wire_view_problems_reach_settings_changes() {
        use super::*;

        let samples = serde_json::json!({"op":"config.modules","stamped":false,"modules":[{
            "module_id":"sample","gated":true,"status":"active",
            "view_problems":[{"scope":"user","code":"value_invalid","pointer":"/old_key","future":true}],
            "project_scan_incomplete":true,"future":true
        }]});
        let ConfigControlResponse::Modules { modules, .. } =
            serde_json::from_value(samples).unwrap()
        else {
            panic!("expected a modules reply")
        };
        let reply = ConfigWatchResponse::new(ConfigWatchEvent::change(&modules[0]));
        let mut wire = serde_json::to_value(&reply).unwrap();
        assert_eq!(wire["view_problems"][0]["pointer"], "/old_key");
        assert_eq!(wire["project_scan_incomplete"], true);
        wire["future"] = true.into();
        assert_eq!(
            serde_json::from_value::<ConfigWatchResponse>(wire).unwrap(),
            reply
        );
    }

    #[test]
    fn config_wire_declaration_pending_reaches_settings_watch() {
        use super::*;
        let row = ConfigModule {
            module_id: "sample".into(),
            declaration_pending: Some(ConfigDeclarationPending::default()),
            ..ConfigModule::default()
        };
        let event = ConfigWatchResponse::new(ConfigWatchEvent::change(&row));
        let mut wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["declaration_pending"], serde_json::json!({}));
        wire["declaration_pending"]["future_member"] = serde_json::json!(true);
        assert_eq!(
            serde_json::from_value::<ConfigWatchResponse>(wire).unwrap(),
            event
        );
    }
    #[test]
    fn config_wire_a_waiting_change_is_not_an_applied_one() {
        use super::*;
        let sample: serde_json::Value = serde_json::from_str(include_str!(
            "../../../vectors/config-settings-v1/apply-waiting.json"
        ))
        .unwrap();
        let body = serde_json::to_vec(&sample["reply"]).unwrap();
        let waiting = ConfigApplyWaiting::from_reply(&body).unwrap();
        assert_eq!(waiting, ConfigApplyWaiting::new());
        assert_eq!(
            serde_json::to_value(ConfigControlResponse::ApplyWaiting(waiting)).unwrap(),
            sample["reply"]
        );
        assert!(
            serde_json::from_slice::<ConfigControlResponse>(&body).is_err(),
            "a reader that doesn't know the reply refuses it"
        );
        let applied = br#"{"op":"config.apply","generation":3,"restart_required":false}"#;
        assert_eq!(ConfigApplyWaiting::from_reply(applied), None);
    }

    #[test]
    fn config_wire_bodies_match_expected_bytes() {
        const DIGEST: &str =
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for wire in [
            r#"{"op":"config.status"}"#,
            r#"{"op":"config.modules"}"#,
            r#"{"op":"config.schema","module_id":"demo"}"#,
            r#"{"op":"config.show","module_id":"demo"}"#,
            r#"{"op":"config.show","module_id":"demo","through":"workspace"}"#,
            r#"{"op":"config.watch"}"#,
            r#"{"op":"config.watch","modules":["demo"]}"#,
            r#"{"op":"config.plan"}"#,
            r#"{"op":"config.plan","base_generations":{"demo":3},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":3}]}"#,
            r#"{"op":"config.stamp"}"#,
            r#"{"op":"config.unstamp"}"#,
            r#"{"op":"config.history"}"#,
            r#"{"op":"config.rollback","generation":3}"#,
            r#"{"op":"config.program_check","modules":[]}"#,
            r#"{"op":"config.plan_program","module_id":"demo"}"#,
            r#"{"op":"config.program_check","modules":[{"module_id":"demo","programs":[{"path":"/bin/demo","file":"/tmp/new/demo"}]}]}"#,
        ] {
            assert_wire_bytes::<ConfigControlRequest>(wire);
        }
        for op in [
            "config.plan_get",
            "config.plan_discard",
            "config.apply",
            "config.revert",
        ] {
            assert_wire_bytes::<ConfigControlRequest>(&format!(
                r#"{{"op":"{op}","digest":"{DIGEST}"}}"#
            ));
        }
        assert_wire_bytes::<ConfigControlRequest>(&format!(
            r#"{{"op":"config.place_program","module_id":"demo","path":"/bin/demo","sha256":"{DIGEST}"}}"#
        ));

        let row = r#"{"module_id":"demo","gated":true,"status":"adopted"}"#;
        for wire in [
            r#"{"op":"config.status","status":{"approval_channels":[],"state":"","integrity":"","revision":0,"base_revision":0,"pending_proposals":0,"anchor_pending":false,"ungated_modules":[],"ungated_inputs":[],"gated_modules":[],"interpreter_only_covered":[],"approved_but_inactive":[],"development_switches":[],"missing_approval_surfaces":[],"warnings":[]}}"#.to_owned(),
            format!(r#"{{"op":"config.modules","modules":[{row}],"stamped":true}}"#),
            format!(r#"{{"op":"config.schema","module_id":"demo","schema_digest":"{DIGEST}","schema":{{"type":"object"}}}}"#),
            r#"{"op":"config.show","module_id":"demo","through":"workspace","stamped":true,"base_generation":3,"effective":{"limit":3},"sources":{"/limit":"user"},"layers":[{"layer":"user","document":{"limit":3}}]}"#.to_owned(),
            r#"{"op":"config.plan_discard"}"#.to_owned(),
            r#"{"op":"config.apply","generation":3,"restart_required":false}"#.to_owned(),
            r#"{"op":"config.history","generations":[],"pruned":[]}"#.to_owned(),
            r#"{"op":"config.place_program","generation":3}"#.to_owned(),
            r#"{"op":"config.program_check","stamped":true,"modules":[{"module_id":"demo","admitted":true},{"module_id":"other","admitted":false,"stopped":{"code":"needs_approval","message":"Approve it."}}]}"#.to_owned(),
        ] {
            assert_wire_bytes::<ConfigControlResponse>(&wire);
        }
        let plan = r#"{"base_revision":7,"base_generation":3,"active_generations":{},"daemon_incarnation":"daemon","input_vector":{"inputs":{}},"changeset":{"fields":[],"affected_projects":[],"policy_changes":[],"launch_manifests":{},"apply_plan":null}}"#;
        for op in [
            "config.plan",
            "config.plan_program",
            "config.plan_get",
            "config.stamp",
            "config.unstamp",
            "config.rollback",
        ] {
            assert_wire_bytes::<ConfigControlResponse>(&format!(
                r#"{{"op":"{op}","view":{{"digest":"{DIGEST}","unstamped":false,"base_revision":7,"plan":{plan}}}}}"#
            ));
        }
        let refusal = r#"{"module_id":"demo","path":"/limit","code":"value_invalid","message":"invalid limit"}"#;
        assert_wire_bytes::<ConfigControlResponse>(&format!(
            r#"{{"op":"config.plan","view":{{"digest":"{DIGEST}","unstamped":false,"base_revision":7,"plan":{plan},"refusals":[{refusal}]}}}}"#
        ));
        assert_wire_bytes::<ConfigWatchResponse>(&format!(
            r#"{{"op":"config.watch","event":"resync","modules":[{row}],"stamped":true}}"#
        ));
        assert_wire_bytes::<ConfigWatchResponse>(
            r#"{"op":"config.watch","event":"change","module_id":"demo","status":"adopted"}"#,
        );
    }

    #[test]
    fn config_wire_fleet_bodies_match_expected_bytes() {
        use super::*;
        assert_wire_bytes::<ConfigControlRequest>(r#"{"op":"config.fleet_status"}"#);
        assert_wire_bytes::<ConfigControlRequest>(
            r#"{"op":"config.fleet_status","module_id":"demo"}"#,
        );
        assert_wire_bytes::<ConfigControlRequest>(
            r#"{"op":"config.plan","base_generations":{"demo":3},"edits":[{"module_id":"demo","layer":"fleet","path":"/limit","remove":true}]}"#,
        );
        assert_wire_bytes::<ConfigControlResponse>(
            r#"{"op":"config.fleet_status","subjects":[{"module_id":"demo","pointer":"/limit","subject_key":"00","record_id":"11","generation":2,"state":"applied_overridden","overridden":["/limit"],"pending":{"record_id":"44","generation":3,"state":"refused","reason":"value_invalid"}},{"module_id":"demo","pointer":"/other","subject_key":"22","record_id":"33","generation":1,"state":"waiting","reason":"guard_unavailable","overridden":[]}]}"#,
        );

        assert_wire_bytes::<ConfigControlRequest>(r#"{"op":"config.fleet_renew","signer":"aa"}"#);
        assert_wire_bytes::<ConfigControlRequest>(
            r#"{"op":"config.fleet_renew","signer":"aa","after":"00"}"#,
        );
        assert_wire_bytes::<ConfigControlResponse>(r#"{"op":"config.fleet_renew","renewals":[]}"#);
        assert_wire_bytes::<ConfigControlResponse>(
            r#"{"op":"config.fleet_renew","renewals":[{"module_id":"demo","pointer":"/limit","record":{"kind":"fleet-setting/v1"},"record_b64url":"e30","payload_b64url":"e30","subject_key":"00"}],"next":"00"}"#,
        );

        // The fleet plan reply shares the `config.plan` op with a plan view.
        let wire = r#"{"op":"config.plan","record":{"kind":"fleet-setting/v1"},"record_b64url":"e30","payload_b64url":"e30","subject_key":"00"}"#;
        let plan = ConfigFleetPlan::from_reply(wire.as_bytes()).unwrap();
        assert_eq!(
            serde_json::to_string(&ConfigControlResponse::FleetPlan(plan)).unwrap(),
            wire
        );
        assert!(ConfigFleetPlan::from_reply(
            br#"{"op":"config.show","record":{},"record_b64url":"","payload_b64url":"","subject_key":""}"#
        )
        .is_err());
    }

    fn assert_wire_bytes<T: serde::de::DeserializeOwned + Serialize>(wire: &str) {
        let decoded: T =
            serde_json::from_str(wire).unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(serde_json::to_string(&decoded).unwrap(), wire);
    }

    #[test]
    fn config_wire_revert_decodes_legacy_success_and_writes_a_file_list() {
        let old: ConfigControlResponse = serde_json::from_str(r#"{"op":"config.revert"}"#).unwrap();
        assert!(matches!(old, ConfigControlResponse::Revert { files } if files.is_empty()));
        assert_wire_bytes::<ConfigControlResponse>(
            r#"{"op":"config.revert","files":[{"path":"/settings/demo.jsonc","status":"restored"}]}"#,
        );
        assert_wire_bytes::<ConfigControlResponse>(r#"{"op":"config.revert","files":[]}"#);
    }

    #[test]
    fn config_wire_project_watch_round_trips_ids_and_opt_in() {
        assert_eq!(
            CONFIG_SETTINGS_PROJECTS_CAPABILITY,
            "config.settings.projects/v1"
        );
        assert_wire_bytes::<ConfigControlRequest>(
            r#"{"op":"config.watch","modules":["demo"],"projects":true}"#,
        );
        assert_wire_bytes::<ConfigControlRequest>(r#"{"op":"config.watch","projects":false}"#);
        assert!(serde_json::from_str::<ConfigControlRequest>(
            r#"{"op":"config.watch","projects":"true"}"#
        )
        .is_err());

        let row = ConfigModule {
            module_id: "demo".into(),
            project_id: Some("p".into()),
            workspace_id: Some("w".into()),
            gated: true,
            status: "adopted".into(),
            ..ConfigModule::default()
        };
        let change = ConfigWatchResponse::new(ConfigWatchEvent::change(&row));
        let wire = r#"{"op":"config.watch","event":"change","module_id":"demo","project_id":"p","workspace_id":"w","status":"adopted"}"#;
        assert_eq!(serde_json::to_string(&change).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<ConfigWatchResponse>(wire).unwrap(),
            change
        );
        assert_wire_bytes::<ConfigWatchResponse>(
            r#"{"op":"config.watch","event":"resync","modules":[{"module_id":"demo","project_id":"p","workspace_id":"w","gated":true,"status":"adopted"}],"stamped":true}"#,
        );
    }

    #[test]
    fn config_wire_plan_view_unstamped_does_not_change_the_plan_digest() {
        let plan = Plan::new(7, 3, "daemon", Default::default(), Default::default());
        let digest = plan.digest().unwrap();
        let mut view = ConfigPlanView::new(plan).unwrap();
        assert_eq!(serde_json::to_value(&view).unwrap()["unstamped"], false);

        view.unstamped = true;
        let mut wire = serde_json::to_value(&view).unwrap();
        assert_eq!(wire["unstamped"], true);
        assert_eq!(
            serde_json::from_value::<ConfigPlanView>(wire.clone()).unwrap(),
            view
        );

        wire.as_object_mut().unwrap().remove("unstamped");
        let legacy: ConfigPlanView = serde_json::from_value(wire).unwrap();
        assert!(!legacy.unstamped);
        assert_eq!(legacy.plan, view.plan);
        assert_eq!(legacy.plan.digest().unwrap(), digest);
        assert_eq!(view.plan.digest().unwrap(), digest);
        assert_eq!(legacy.digest, digest);
        assert_eq!(view.digest, digest);
    }

    #[test]
    fn config_wire_program_rows_stand_outside_the_plan_and_its_digest() {
        let plan = Plan::new(7, 3, "daemon", Default::default(), Default::default());
        let mut view = ConfigPlanView::new(plan).unwrap();
        let without = serde_json::to_value(&view).unwrap();
        assert!(without.get("programs").is_none() && without.get("program_changes").is_none());
        let row = ConfigProgram::new("demo", "Demo", "/bin/demo", 3, "ab");
        view.programs.push(row.clone());
        view.program_changes
            .push(ConfigProgramChange::new("/bin/demo", None, Some(row)));
        let wire = serde_json::to_value(&view).unwrap();
        assert_eq!(wire["plan"], without["plan"]);
        assert_eq!(wire["digest"], without["digest"]);
        assert_eq!(view.plan.digest().unwrap(), view.digest);
        assert_eq!(
            serde_json::from_value::<ConfigPlanView>(wire).unwrap(),
            view
        );
    }

    #[test]
    fn config_wire_project_plan_keeps_skips_separate_from_refusals() {
        let plan = Plan::new(7, 3, "daemon", Default::default(), Default::default());
        let mut view = ConfigPlanView::new(plan).unwrap();
        view.refusals.push(ConfigPlanRefusal {
            module_id: "demo".into(),
            path: "/limit".into(),
            code: "credential_layer_unsupported".into(),
            message: "section is user-only".into(),
            project_id: Some("p".into()),
            workspace_id: None,
        });
        view.skipped.push(ConfigPlanRefusal {
            module_id: "demo".into(),
            path: ".cortexkit/demo.jsonc".into(),
            code: "layer_symlink".into(),
            message: "layer is a symlink".into(),
            project_id: Some("q".into()),
            workspace_id: Some("w".into()),
        });
        let response = ConfigControlResponse::Plan { view };
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(
            wire["view"]["refusals"],
            json!([{
                "module_id":"demo","path":"/limit","code":"credential_layer_unsupported",
                "message":"section is user-only","project_id":"p"
            }])
        );
        assert_eq!(
            wire["view"]["skipped"],
            json!([{
                "module_id":"demo","path":".cortexkit/demo.jsonc","code":"layer_symlink",
                "message":"layer is a symlink","project_id":"q","workspace_id":"w"
            }])
        );
        assert_eq!(
            serde_json::from_value::<ConfigControlResponse>(wire).unwrap(),
            response
        );
    }

    #[test]
    fn config_wire_status_emits_only_non_idle_root_io_health() {
        let mut status = ConfigStatus::default();
        let legacy = serde_json::to_vec(&status).unwrap();
        status.root_io = Some(ConfigRootIo::default());
        assert_eq!(serde_json::to_vec(&status).unwrap(), legacy);

        status.root_io = Some(ConfigRootIo {
            stuck_roots: vec!["/roots/a".into(), "/roots/b".into()],
            charged_workers: 2,
        });
        let response = ConfigControlResponse::Status { status };
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(
            wire["status"]["root_io"],
            json!({
                "stuck_roots":["/roots/a","/roots/b"],"charged_workers":2
            })
        );
        assert_eq!(
            serde_json::from_value::<ConfigControlResponse>(wire).unwrap(),
            response
        );
    }

    #[test]
    fn config_wire_settings_status_is_open_and_selectors_are_strict() {
        use super::*;
        let module: ConfigModule = serde_json::from_value(
            serde_json::json!({"module_id":"sample","gated":true,"status":"future_status"}),
        )
        .unwrap();
        assert_eq!(module.status, "future_status");
        assert!(serde_json::from_value::<ConfigControlRequest>(
            serde_json::json!({"op":"config.show","module_id":"sample","through":"project"})
        )
        .is_err());
        let event = ConfigWatchResponse::new(ConfigWatchEvent::Resync {
            modules: vec![module],
            stamped: false,
        });
        assert_eq!(
            serde_json::from_slice::<ConfigWatchResponse>(&serde_json::to_vec(&event).unwrap())
                .unwrap(),
            event
        );
    }

    #[test]
    fn config_wire_file_errors_are_optional_and_tolerate_extensions() {
        let legacy = json!({"module_id":"sample","gated":true,"status":"adopted"});
        let mut row: ConfigModule = serde_json::from_value(legacy).unwrap();
        assert!(row.file_error.is_none());
        let error = ConfigFileError::new("value_invalid", "invalid settings");
        row.file_error = Some(error.clone());
        let change = ConfigWatchResponse::new(ConfigWatchEvent::change(&row));
        let mut wire = serde_json::to_value(&change).unwrap();
        assert_eq!(
            wire["file_error"],
            json!({"code":"value_invalid","message":"invalid settings"})
        );
        wire["file_error"]["future"] = json!(true);
        assert_eq!(
            serde_json::from_value::<ConfigWatchResponse>(wire).unwrap(),
            change
        );
        let mut shown = json!({"op":"config.show","module_id":"sample","stamped":true,"base_generation":1,"effective":{},"sources":{},"layers":[]});
        assert!(matches!(
            serde_json::from_value::<ConfigControlResponse>(shown.clone()).unwrap(),
            ConfigControlResponse::Show {
                file_error: None,
                ..
            }
        ));
        let mut error = error;
        error.pointer = Some("/count".into());
        shown["file_error"] = json!({
            "code":"value_invalid", "message":"invalid settings", "pointer":"/count"
        });
        assert!(
            matches!(serde_json::from_value::<ConfigControlResponse>(shown).unwrap(), ConfigControlResponse::Show {file_error:Some(found), ..} if found == error)
        );
    }

    #[test]
    fn config_wire_setting_dependencies_are_optional_and_tolerate_extensions() {
        let baseline = [
            json!({"op":"config.schema","module_id":"sample","schema_digest":subc_config::raw_digest(b"sample"),"schema":{}}),
            json!({"op":"config.show","module_id":"sample","stamped":false,"base_generation":0,"effective":{},"sources":{},"layers":[]}),
        ];
        let round_trip = |value| {
            serde_json::to_value(serde_json::from_value::<ConfigControlResponse>(value).unwrap())
                .unwrap()
        };
        for mut wire in baseline {
            assert_eq!(round_trip(wire.clone()), wire);
            let rows = json!([
                {"path":"/group","unmet_requires":["archive/v1"]},
                {"path":"/choice","value":"spoken","unmet_requires":["speech/v1"]},
                {"path":"/publish","unmet_requires":["message-bus/v1"],
                    "provided_by":[{"module_id":"ckbus","name":"Message Bus"}]},
                {"path":"/shortcut","not_on_this_system":true}
            ]);
            wire["dependencies"] = rows;
            assert_eq!(round_trip(wire.clone()), wire);
            let mut extended = wire.clone();
            extended["dependencies"][0]["future"] = json!(true);
            extended["dependencies"][2]["provided_by"][0]["future"] = json!(true);
            assert_eq!(round_trip(extended), wire);
        }
    }

    #[test]
    fn config_wire_project_file_errors_keep_layer_path_and_pointer() {
        let mut status = serde_json::to_value(ConfigStatus::default()).unwrap();
        let path = "/home/example/workspace/.cortexkit/demo.jsonc";
        status["file_errors"] = json!([
            {"module_id":"demo","code":"value_invalid","message":"legacy"},
            {"module_id":"demo","project_id":"p","workspace_id":"w","code":"value_invalid",
                "message":"new","layer":"workspace","path":path,"pointer":"/consumers","future":true}
        ]);
        let response: ConfigControlResponse =
            serde_json::from_value(json!({"op":"config.status","status":status})).unwrap();
        let ConfigControlResponse::Status { status } = &response else {
            panic!("expected config.status");
        };
        assert_eq!(status.file_errors[0].error.layer, None);
        assert_eq!(status.file_errors[0].error.path, None);
        assert_eq!(status.file_errors[0].error.pointer, None);
        assert_eq!(
            status.file_errors[1].error.layer,
            Some(ConfigFileErrorLayer::Workspace)
        );
        assert_eq!(status.file_errors[1].error.path.as_deref(), Some(path));
        assert_eq!(
            status.file_errors[1].error.pointer.as_deref(),
            Some("/consumers")
        );
        let wire = serde_json::to_value(response).unwrap();
        assert!(wire["status"]["file_errors"][0].get("layer").is_none());
        assert!(wire["status"]["file_errors"][0].get("path").is_none());
        assert!(wire["status"]["file_errors"][0].get("pointer").is_none());
        assert_eq!(wire["status"]["file_errors"][1]["layer"], "workspace");
        assert_eq!(wire["status"]["file_errors"][1]["path"], path);
        assert_eq!(wire["status"]["file_errors"][1]["pointer"], "/consumers");
    }

    #[test]
    fn config_wire_program_placement_names_and_optional_generation() {
        use super::*;
        let body = serde_json::json!({"op":"config.place_program","module_id":"demo","path":"/bin/demo","sha256":format!("sha256:{}", "a".repeat(64))});
        let request: ConfigControlRequest = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(request.op(), "config.place_program");
        assert_eq!(serde_json::to_value(request).unwrap(), body);
        assert!(matches!(
            serde_json::from_value::<ConfigControlResponse>(
                serde_json::json!({"op":"config.place_program"})
            )
            .unwrap(),
            ConfigControlResponse::ProgramPlaced { generation: None }
        ));
        let response = ConfigControlResponse::ProgramPlaced {
            generation: Some(3),
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({"op":"config.place_program","generation":3})
        );
    }
    #[test]
    fn config_wire_applied_reports_restart_required_and_defaults_absent_to_false() {
        use super::*;
        let response = ConfigControlResponse::Applied {
            generation: 7,
            restart_required: true,
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({"op":"config.apply", "generation":7, "restart_required":true})
        );
        assert_eq!(
            serde_json::from_value::<ConfigControlResponse>(
                serde_json::json!({"op":"config.apply", "generation":7})
            )
            .unwrap(),
            ConfigControlResponse::Applied {
                generation: 7,
                restart_required: false,
            }
        );
        assert_eq!(
            serde_json::to_value(ConfigControlResponse::Applied {
                generation: 7,
                restart_required: false,
            })
            .unwrap()["restart_required"],
            false
        );
    }

    #[test]
    fn config_wire_status_omits_approvers_until_a_list_exists() {
        use super::*;
        let response = |approvers| ConfigControlResponse::Status {
            status: ConfigStatus {
                approvers,
                ..ConfigStatus::default()
            },
        };
        let without_list = serde_json::to_value(response(None)).unwrap();
        assert!(without_list["status"].get("approvers").is_none());
        let with_list = response(Some(ConfigApprovers::new(0, 2)));
        let json = serde_json::to_value(&with_list).unwrap();
        assert_eq!(
            json["status"]["approvers"],
            serde_json::json!({"taken":0,"waiting":2})
        );
        assert_eq!(
            serde_json::from_value::<ConfigControlResponse>(json).unwrap(),
            with_list
        );
    }

    #[test]
    fn config_wire_status_and_history_preserve_approval_details() {
        use super::*;
        for (channel, wire, skipped) in [
            (
                ApprovalChannel::UnverifiedDevelopmentDesktop,
                "unverified_development_desktop",
                None,
            ),
            (
                ApprovalChannel::AttestedDesktop,
                "attested_desktop",
                Some("tightening_only"),
            ),
        ] {
            let mut status = ConfigStatus::default();
            let mut record = ConfigApprovalRecord::new(1, channel);
            record.presence_skipped = skipped.map(str::to_owned);
            status.approval_channels.push(record);
            let mut generation = Generation::new(
                1,
                channel,
                subc_config::raw_digest(b"plan"),
                subc_config::InputVector::default(),
                subc_config::Changeset::new(),
            );
            generation.presence_skipped = skipped.map(str::to_owned);
            for response in [
                ConfigControlResponse::Status { status },
                ConfigControlResponse::History {
                    generations: vec![generation],
                    pruned: vec![],
                },
            ] {
                let encoded = serde_json::to_string(&response).unwrap();
                assert!(encoded.contains(wire));
                assert_eq!(
                    encoded.contains("\"presence_skipped\":\"tightening_only\""),
                    skipped.is_some()
                );
                assert_eq!(
                    serde_json::from_str::<ConfigControlResponse>(&encoded).unwrap(),
                    response
                );
            }
        }
    }

    #[test]
    fn config_wire_plan_tightening_only_is_optional_and_not_digest_bound() {
        let plan = Plan::new(
            0,
            0,
            "daemon",
            Default::default(),
            subc_config::Changeset::new(),
        );
        let mut view = ConfigPlanView::new(plan).unwrap();
        let absent = serde_json::to_value(&view).unwrap();
        assert!(absent.get("tightening_only").is_none());
        assert!(
            !serde_json::from_value::<ConfigPlanView>(absent)
                .unwrap()
                .tightening_only
        );
        view.tightening_only = true;
        let mut encoded = serde_json::to_value(&view).unwrap();
        assert_eq!(encoded["tightening_only"], true);
        encoded["future_member"] = json!(true);
        assert_eq!(
            serde_json::from_value::<ConfigPlanView>(encoded).unwrap(),
            view
        );
        assert_eq!(view.plan.digest().unwrap(), view.digest);
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn config_wire_requests_are_strict_and_round_trip() {
        for body in [
            json!({"op":"config.status"}),
            json!({"op":"config.modules"}),
            json!({"op":"config.schema","module_id":"sample-reader"}),
            json!({"op":"config.show","module_id":"sample-reader"}),
            json!({"op":"config.show","module_id":"sample-reader","project_id":"sample-project","through":"workspace"}),
            json!({"op":"config.watch"}),
            json!({"op":"config.watch","modules":["sample-reader"]}),
            json!({"op":"config.plan"}),
            json!({"op":"config.plan_get", "digest":subc_config::raw_digest(b"plan")}),
            json!({"op":"config.plan_discard", "digest":subc_config::raw_digest(b"plan")}),
            json!({"op":"config.apply", "digest":subc_config::raw_digest(b"plan")}),
            json!({"op":"config.stamp"}),
            json!({"op":"config.unstamp"}),
            json!({"op":"config.history"}),
            json!({"op":"config.rollback", "generation":4}),
        ] {
            let request: ConfigControlRequest = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(body["op"], request.op());
            assert_eq!(serde_json::to_value(&request).unwrap(), body);
            let mut claimed = body;
            claimed["reviewed"] = json!(true);
            assert!(serde_json::from_value::<ConfigControlRequest>(claimed).is_err());
        }
        assert!(
            serde_json::from_value::<ConfigControlRequest>(json!({"op":"config.apply"})).is_err()
        );
    }

    #[test]
    fn config_wire_plan_view_and_status_tolerate_reply_extensions() {
        let plan = Plan::new(7, 3, "daemon", Default::default(), Default::default());
        let view = ConfigPlanView::new(plan.clone()).unwrap();
        assert_eq!(view.digest, plan.digest().unwrap());
        let response = ConfigControlResponse::Stamp { view };
        let mut body = serde_json::to_value(&response).unwrap();
        body["future"] = json!(true);
        assert_eq!(
            serde_json::from_value::<ConfigControlResponse>(body).unwrap(),
            response
        );
        let status = ConfigControlResponse::Status {
            status: ConfigStatus::default(),
        };
        assert_eq!(
            serde_json::from_value::<ConfigControlResponse>(serde_json::to_value(&status).unwrap())
                .unwrap(),
            status
        );
    }

    #[test]
    fn config_wire_edit_actions_are_exclusive_and_null_is_not_absence() {
        let base = json!({"module_id":"demo","layer":"user","path":"/limit"});
        for action in [
            json!({"set":0}),
            json!({"set":false}),
            json!({"set":null}),
            json!({"remove":true}),
        ] {
            let mut value = base.clone();
            value
                .as_object_mut()
                .unwrap()
                .extend(action.as_object().unwrap().clone());
            let edit: ConfigEdit = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(edit).unwrap(), value);
        }
        for action in [
            json!({}),
            json!({"set":1,"remove":true}),
            json!({"remove":false}),
            json!({"remove":true,"extra":1}),
        ] {
            let mut value = base.clone();
            value
                .as_object_mut()
                .unwrap()
                .extend(action.as_object().unwrap().clone());
            assert!(serde_json::from_value::<ConfigEdit>(value).is_err());
        }
        let request: ConfigControlRequest =
            serde_json::from_value(json!({"op":"config.plan"})).unwrap();
        assert_eq!(
            serde_json::to_vec(&request).unwrap(),
            br#"{"op":"config.plan"}"#
        );
    }

    #[test]
    fn config_wire_empty_refusals_are_omitted_and_legacy_views_decode() {
        let plan = Plan::new(7, 3, "daemon", Default::default(), Default::default());
        let view = ConfigPlanView::new(plan.clone()).unwrap();
        let legacy = json!({"digest":plan.digest().unwrap(),"base_revision":7,"plan":plan});
        let mut expected = legacy.clone();
        expected["unstamped"] = json!(false);
        assert_eq!(serde_json::to_value(&view).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<ConfigPlanView>(legacy).unwrap(),
            view
        );
        assert_eq!(
            serde_json::to_string(&ConfigControlResponse::PlanDiscard {}).unwrap(),
            r#"{"op":"config.plan_discard"}"#
        );
    }
}
