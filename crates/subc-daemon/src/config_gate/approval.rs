use std::collections::{BTreeMap, BTreeSet};

use crate::caller_identity::CallerIdentity;
use crate::config_store::{ProjectFileApproval, ProjectFileLayer};
use crate::privileged_prompt::{
    gate_question, home_folders, path_from_home, setting_text_fits, Question,
};
use subc_config::{ApplyKind, Digest, FieldChange};
use subc_control::config::SafetyLevel;
use subc_protocol::consent::{ConsentRequest, ConsentResponse};

use super::{
    daemon_settings, proxy_change, proxy_change::ProxyChange, runtime::module_set, setting_list,
    ConfigGate, GateError, GateSnapshot, InputKey, PendingPlan, PlanKind, Result,
};

/// The question before Settings protection goes off.
const TURN_OFF: &str =
    "Turn off Settings protection, so that any program you run can change CortexKit's settings";
/// The question before it goes on where the person has to look at the proxy.
const TURN_ON: &str = "Turn on Settings protection";

/// One phone card may wait for five minutes, including its outbound write.
pub const CONFIG_PHONE_APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

use crate::config_store::ConfigStore;

/// A marked spawn lends its module's labels only to the same captured files.
pub(super) fn marked_question_program(
    current: &GateSnapshot,
    module: &str,
    record: &crate::spawn_authority::SpawnAuthorityRecord,
    admitted: Option<&Digest>,
) -> bool {
    if record.module_id() != module || !record.capture().is_some_and(|capture| capture.first_party)
    {
        return false;
    }
    let programs = current.programs(module);
    if programs.is_empty() {
        return false;
    }
    if let Some(admitted) = admitted {
        return &super::program::approved_base(current, module) == admitted;
    }
    // A release marked before Settings protection was turned on has only its
    // executable proof, not an approved set of other files.
    programs.len() == 1
        && record.proven_release().is_some_and(|released| {
            programs.values().next().is_some_and(|input| {
                input
                    .program_member("path")
                    .is_some_and(|path| released.resolved == std::path::Path::new(path))
                    && input
                        .program_member("raw")
                        .and_then(|raw| raw.strip_prefix("sha256:"))
                        == Some(released.hex_digest().as_str())
            })
        })
}

/// Observed facts from the active registration, its approved declaration/entry,
/// and the supervisor's current spawn. A claimed module id alone proves none of
/// these. The owner re-reads every fact when a consent reply arrives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneSurface {
    pub module_id: String,
    pub connection: u64,
    pub spawn_generation: u64,
    pub enabled_by_policy: bool,
    pub opted_in: bool,
    pub approved_declaration: bool,
    pub reserved: bool,
    pub channel_registered: bool,
    pub program_admitted: bool,
    pub active_registration: bool,
    /// Whether it keeps a card without an end until somebody answers.
    pub keeps_cards: bool,
}
impl PhoneSurface {
    fn trusted(&self) -> bool {
        self.module_id == "callosum"
            && self.enabled_by_policy
            && self.opted_in
            && self.approved_declaration
            && self.reserved
            && self.channel_registered
            && self.program_admitted
            && self.active_registration
    }
}

/// Built from daemon-observed peer/app state, never deserialized from a request.
/// Under the development feature, a same-user local connection may present a
/// complete desktop review without app attestation. Its channel records that
/// weaker check explicitly; OS presence is still required.
#[derive(Clone)]
pub struct ApprovalFacts {
    pub connection: u64,
    pub owner_uid: bool,
    pub desktop_app: bool,
    pub attested_operator_app: bool,
    pub os_prompt_available: bool,
    pub phone: Option<PhoneSurface>,
    pub caller: CallerIdentity,
}
impl ApprovalFacts {
    fn desktop(&self) -> bool {
        self.desktop_channel().is_some()
    }
    fn desktop_channel(&self) -> Option<subc_config::ApprovalChannel> {
        if !self.owner_uid {
            None
        } else if self.attested_operator_app {
            Some(subc_config::ApprovalChannel::AttestedDesktop)
        } else if cfg!(feature = "dev-desktop-approval") && self.desktop_app {
            Some(subc_config::ApprovalChannel::UnverifiedDevelopmentDesktop)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug)]
pub enum ApprovalChallenge {
    Desktop {
        attempt: u64,
        prompt: String,
        /// What the audit keeps: `prompt` with checksum and process number.
        record: String,
    },
    OsPrompt {
        attempt: u64,
        prompt: String,
        /// As in `Desktop`.
        record: String,
    },
    ProgramPrompt {
        attempt: u64,
        prompt: String,
        record: String,
    },
    Phone {
        attempt: u64,
        connection: u64,
        /// None for a card that waits until somebody answers.
        deadline: Option<tokio::time::Instant>,
        request: Box<ConsentRequest>,
    },
}
impl ApprovalChallenge {
    pub fn attempt(&self) -> u64 {
        match self {
            Self::Desktop { attempt, .. }
            | Self::OsPrompt { attempt, .. }
            | Self::ProgramPrompt { attempt, .. }
            | Self::Phone { attempt, .. } => *attempt,
        }
    }
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Desktop { prompt, .. }
            | Self::OsPrompt { prompt, .. }
            | Self::ProgramPrompt { prompt, .. } => Some(prompt),
            Self::Phone { .. } => None,
        }
    }
    pub(crate) fn question(&self) -> Option<Question> {
        match self {
            Self::Desktop { prompt, record, .. }
            | Self::OsPrompt { prompt, record, .. }
            | Self::ProgramPrompt { prompt, record, .. } => Some(Question {
                shown: prompt.clone(),
                record: record.clone(),
                asked_by: None,
                native: Default::default(),
            }),
            Self::Phone { .. } => None,
        }
    }
}

/// A `config.apply` control request can select an exemption; in-process callers
/// of `begin_approval` still receive an interactive challenge.
pub(crate) enum ApplyChallenge {
    Interactive(ApprovalChallenge),
    SettingsPresence {
        attempt: u64,
        question: Question,
        local_available: bool,
    },
    WithoutPresence {
        attempt: u64,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum ApplyPresence {
    Local,
    AnyDevice,
}

impl ApplyChallenge {
    pub(crate) fn attempt(&self) -> u64 {
        match self {
            Self::Interactive(challenge) => challenge.attempt(),
            Self::SettingsPresence { attempt, .. } | Self::WithoutPresence { attempt } => *attempt,
        }
    }

    pub(super) fn into_interactive(self) -> Result<ApprovalChallenge> {
        match self {
            Self::Interactive(challenge) => Ok(challenge),
            Self::SettingsPresence { .. } | Self::WithoutPresence { .. } => Err(unavailable()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresenceDecision {
    InteractiveApproval,
    Declined,
    Unavailable,
}

pub enum ApprovalReply {
    Presence(PresenceDecision),
    Phone {
        connection: u64,
        correlation: u64,
        response: Option<ConsentResponse>,
    },
}

pub(crate) enum ApplyReply {
    Interactive(ApprovalReply),
    WithoutPresence,
}

impl From<ApprovalReply> for ApplyReply {
    fn from(reply: ApprovalReply) -> Self {
        Self::Interactive(reply)
    }
}

pub(super) enum Surface {
    DesktopTighteningOnly,
    /// Every changed setting is ordinary by the approved declaration, or only
    /// tightens.
    DesktopOrdinary,
    /// Settings protection goes on for a standard installation.
    StandardInstallation,
    NoCheckBySetting,
    Desktop {
        channel: subc_config::ApprovalChannel,
    },
    Os,
    /// "Verify it's you" for modules that are added, repaired or removed.
    Modules,
    /// "Verify it's you" for the changed programs of a module of your own.
    Program,
    /// "Verify it's you" for Settings protection on an installation where only
    /// the proxy isn't standard, or where a person turned protection off before.
    Protection,
    Phone {
        facts: PhoneSurface,
        request: Box<ConsentRequest>,
        correlation: Option<u64>,
    },
    /// The files of projects that counted when Settings protection went on. The
    /// yes to that covers them, so nobody is asked again.
    ProjectCarry(SwitchApproval),
}

/// How the generation that turned Settings protection on was approved.
pub(super) struct SwitchApproval {
    pub channel: subc_config::ApprovalChannel,
    pub presence_skipped: Option<String>,
    pub approval_id: String,
}

pub(super) struct Attempt {
    digest: Digest,
    caller: u64,
    surface: Surface,
    native_question: Option<Question>,
}

#[derive(Default)]
pub(super) struct PhoneProofHistory(
    std::sync::Mutex<std::collections::BTreeMap<(u64, Digest), u64>>,
);

#[cfg(test)]
#[path = "approval_proof_tests.rs"]
mod proof_tests;

impl PhoneProofHistory {
    pub(super) fn check(
        &self,
        list: Option<&crate::config_store::Approvers>,
        request: &ConsentRequest,
        response: &ConsentResponse,
        first_sent_ms: u64,
        connected_devices_proves: bool,
    ) -> std::result::Result<(), crate::operator_confirm::proof::Judgement> {
        use crate::operator_confirm::proof::{self, Card, Judgement};
        let proof = response.proof.as_ref();
        let judgement = if !response.approves(request) {
            Judgement::Settings(cortexkit_approval_statement::settings::Refusal::Plan)
        } else {
            match proof {
                None => Judgement::NoProof,
                Some(proof) => match request.plan.digest() {
                    Ok(digest) => self.judge(
                        list,
                        proof,
                        &Card {
                            plan_digest: &digest,
                            base_revision: request.plan.base_revision,
                            first_sent_ms,
                            now_ms: crate::config_store::wall_time_ms(),
                        },
                        response.approves(request),
                    ),
                    Err(_) => {
                        Judgement::Settings(cortexkit_approval_statement::settings::Refusal::Plan)
                    }
                },
            }
        };
        proof::log(
            "settings_card",
            judgement,
            list,
            proof,
            connected_devices_proves,
        );
        if proof::counts(judgement, connected_devices_proves) {
            Ok(())
        } else {
            Err(judgement)
        }
    }

    pub(super) fn judge(
        &self,
        list: Option<&crate::config_store::Approvers>,
        proof: &subc_protocol::approver::ApprovalProof,
        card: &crate::operator_confirm::proof::Card<'_>,
        legacy_approves: bool,
    ) -> crate::operator_confirm::proof::Judgement {
        use crate::operator_confirm::proof::{self, Judgement};
        let binding = (card.base_revision, card.plan_digest.clone());
        let mut used = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match proof::settings_yes(list, Some(proof), card, used.get(&binding).copied()) {
            Ok(issued_ms) => {
                if legacy_approves {
                    // A renewed card may overlap the previous card's clock
                    // allowance. Remember its last yes until the base changes;
                    // after a restart only the verifier's time window remains.
                    used.retain(|(base, _), _| *base >= card.base_revision);
                    used.insert(binding, issued_ms);
                }
                Judgement::Fits
            }
            Err(judgement) => judgement,
        }
    }
}

fn unavailable() -> GateError {
    GateError::new(
        "approval_surface_unavailable",
        "required trusted review surface is unavailable",
    )
}
/// For changed settings that the question of this computer can't hold.
fn needs_a_review(plan: &PendingPlan) -> GateError {
    if let Some(module) = &plan.program_module {
        let ways = if crate::cortexkit_modules::display_name(module).is_some() {
            crate::cortexkit_modules::CORTEXKIT_PROGRAM_ADVICE
        } else {
            "Its path is too long for the question. Put the program into a folder with a shorter path."
        };
        return GateError::new(
            "approval_surface_unavailable",
            format!("This computer can't ask you about this changed program. {ways}"),
        );
    }
    let ways = if plan.changed.contains(&InputKey::Daemon) {
        crate::cortexkit_modules::STARTUP_WITHOUT_A_QUESTION
    } else if plan.changed.iter().any(InputKey::is_project)
        && plan
            .changed
            .iter()
            .all(|key| key.is_project() || key.is_program())
    {
        crate::cortexkit_modules::PROJECT_WITHOUT_A_QUESTION
    } else {
        subc_control::config::WITHOUT_A_QUESTION_HERE
    };
    GateError::new(
        "approval_surface_unavailable",
        format!("This computer can't ask you about this change. You can {ways}."),
    )
}
fn declined() -> GateError {
    GateError::new("approval_declined", "approval was declined or unanswered")
}

impl PendingPlan {
    fn only_programs_of(&self, module: &str) -> bool {
        let changes = &self.view.plan.changeset;
        self.kind == PlanKind::Change
            && !self.recovery
            && self.edits.is_none()
            && self.development_approval.is_none()
            && self.project_files.is_empty()
            && self.view.module_set.is_none()
            && changes.fields.is_empty()
            && changes.affected_projects.is_empty()
            && changes.launch_manifests.len() == 1
            && changes.launch_manifests.contains_key(module)
            && self.decided_rows().next().is_none()
            && !self.changed.is_empty()
            && self
                .changed
                .iter()
                .all(|key| key.is_program() && key.module() == Some(module))
    }

    fn program_question(&self, caller: &CallerIdentity, details: bool) -> Option<Question> {
        let module = self.program_module.as_deref()?;
        if crate::cortexkit_modules::display_name(module).is_some()
            || !self.only_programs_of(module)
            || !setting_text_fits(module)
        {
            return None;
        }
        let programs = &self.view.program_changes;
        let example = programs.iter().find(|row| row.new.is_some())?;
        let path = path_from_home(std::path::Path::new(&example.path), home_folders());
        let file = path.to_str().filter(|file| setting_text_fits(file))?;
        let plain = if programs.len() == 1 {
            format!("Let {module} start its changed program {file}? It isn't a CortexKit release.")
        } else {
            let count = programs.len();
            format!("Let {module} start {count} changed programs, such as {file}? They aren't CortexKit releases.")
        };
        let digest = &self.view.digest.as_str()["sha256:".len()..][..12];
        let detailed = format!("{plain} Plan {digest}.");
        gate_question(&detailed, Some(&plain), &[module], caller, details)
    }

    pub(super) fn writes_only_unchanged_level_values(&self) -> bool {
        let fields = &self.view.plan.changeset.fields;
        !fields.is_empty()
            && fields
                .iter()
                .all(|field| super::plan_texts::writes_unchanged_value(&self.view, field))
    }

    /// Whether this plan turns Settings protection on for a standard
    /// installation. In recovery nobody knows what was approved before.
    pub(super) fn is_standard(&self) -> bool {
        self.kind == PlanKind::Stamp && !self.recovery && self.view.standard == Some(true)
    }

    /// Whether this plan changes nothing but files of projects and workspaces.
    fn only_project_files(&self) -> bool {
        let changes = &self.view.plan.changeset;
        self.kind == PlanKind::Change
            && !self.recovery
            && !self.view.unstamped
            && self.edits.is_none()
            && self
                .settings_users
                .as_ref()
                .is_none_or(|users| users.is_empty())
            && self.decided_rows().next().is_none()
            && changes.launch_manifests.is_empty()
            && changes
                .fields
                .iter()
                .all(|field| field.project_id.is_some())
            && self.changed.iter().all(InputKey::is_project)
    }

    fn can_carry_project_files(&self) -> bool {
        self.settings_users.is_some() && self.only_project_files()
    }

    /// A short question can name one project's own file, not a workspace or
    /// a file whose approval also changes another project's settings.
    fn project_question_file(&self) -> Option<&str> {
        if !self.only_project_files() {
            return None;
        }
        let changes = &self.view.plan.changeset;
        let [ProjectFileApproval::Adopt { target, .. }] = self.project_files.as_slice() else {
            return None;
        };
        let ProjectFileLayer::Project { project_id } = &target.layer else {
            return None;
        };
        let mut project_tuples = self.changed.iter().filter_map(|key| match key {
            InputKey::ProjectTuple { module, project } => Some((module, project)),
            _ => None,
        });
        let fields = &changes.fields;
        let one_project = changes.affected_projects.as_slice() == [project_id.as_str()]
            && fields
                .iter()
                .all(|field| field.project_id.as_ref() == Some(project_id))
            && project_tuples
                .clone()
                .all(|(_, project)| project == project_id);
        if !one_project
            || fields.iter().any(|field| field.module_id != target.module)
            || project_tuples.any(|(module, _)| module != &target.module)
        {
            return None;
        }
        let mut files = self.changed.iter().filter_map(|key| match key {
            InputKey::ProjectFile { module, path } => Some((module, path.as_str())),
            _ => None,
        });
        let (Some((module, path)), None) = (files.next(), files.next()) else {
            return None;
        };
        // The key's path is a string; don't show a lossy spelling of the file.
        (module == &target.module
            && target.path()?.to_str() == Some(path)
            && setting_text_fits(path))
        .then_some(path)
    }

    fn governed(&self) -> bool {
        let changes = &self.view.plan.changeset;
        self.kind == PlanKind::Change
            && !self.view.unstamped
            && self.edits.is_some()
            && self.decided_rows().next().is_none()
            && changes.launch_manifests.is_empty()
            && reviews_nothing(changes)
            // What ends a running part is never done without a question.
            && changes.fields.iter().all(|field| {
                field.project_id.is_some()
                    || matches!(field.apply, ApplyKind::Live | ApplyKind::NewSessions)
            })
            && self.changed.iter().all(|key| {
                matches!(
                    key,
                    InputKey::Layer { .. }
                        | InputKey::ProjectTuple { .. }
                        | InputKey::ProjectFile { .. }
                )
            })
    }

    pub(super) fn user_layer_only(&self) -> bool {
        self.view.plan.changeset.affected_projects.is_empty()
            && self
                .changed
                .iter()
                .all(|key| matches!(key, InputKey::Layer { .. }))
    }

    /// A project tuple records what the project reads, not a second file.
    /// Only allow it when its module has a changed personal file.
    fn user_layers_for_question(&self) -> bool {
        let modules: BTreeSet<_> = self
            .changed
            .iter()
            .filter_map(|key| match key {
                InputKey::Layer { module, .. } => Some(module.as_str()),
                _ => None,
            })
            .collect();
        !modules.is_empty()
            && self.changed.iter().all(|key| match key {
                InputKey::Layer { .. } => true,
                InputKey::ProjectTuple { module, .. } => modules.contains(module.as_str()),
                _ => false,
            })
    }

    pub(super) fn one_user_question_file(&self) -> Option<&str> {
        let mut files = self
            .changed
            .iter()
            .filter(|key| !matches!(key, InputKey::ProjectTuple { .. }));
        let (Some(InputKey::Layer { module, .. }), None) = (files.next(), files.next()) else {
            return None;
        };
        self.changed
            .iter()
            .all(|key| key.module() == Some(module.as_str()))
            .then_some(module.as_str())
    }

    /// A personal setting's line covers a project only when it describes the
    /// very same change there, including when the new value takes effect.
    pub(super) fn question_fields(
        &self,
        project_file: Option<&str>,
    ) -> Option<impl Iterator<Item = &FieldChange> + Clone> {
        let project_file = project_file.is_some();
        let fields = &self.view.plan.changeset.fields;
        let user = fields.iter().filter(|field| field.project_id.is_none());
        let projects = fields.iter().filter(|field| field.project_id.is_some());
        if !project_file && projects.clone().next().is_some() {
            let user: BTreeMap<_, _> = user
                .filter(|field| field.reasons.is_empty())
                .map(|field| ((&field.module_id, &field.path), field))
                .collect();
            for field in projects {
                let personal = user.get(&(&field.module_id, &field.path))?;
                if !field.reasons.is_empty()
                    || field.old != personal.old
                    || field.new != personal.new
                    || field.apply != personal.apply
                {
                    return None;
                }
            }
        }
        Some(
            fields
                .iter()
                .filter(move |field| field.project_id.is_some() == project_file),
        )
    }

    fn allows_settings_skip(&self, facts: &ApprovalFacts) -> bool {
        !facts.caller.is_daemon_settings()
            && !facts.caller.is_a_modules()
            && match facts.desktop_channel() {
                Some(subc_config::ApprovalChannel::AttestedDesktop) => true,
                None => !self.desktop_only(),
                Some(_) => false,
            }
    }

    fn allows_tightening_skip(&self, setting: daemon_settings::SettingsChanges) -> bool {
        !self.governed()
            || setting != daemon_settings::SettingsChanges::PromptAlways
            || self.view.plan.changeset.apply_plan["level_plan"].is_string()
    }

    /// Unlike a tightening, an ordinary change asks whenever the person wants
    /// every change to ask.
    fn allows_ordinary_skip(&self, setting: daemon_settings::SettingsChanges) -> bool {
        setting != daemon_settings::SettingsChanges::PromptAlways
    }

    pub(super) fn desktop_only(&self) -> bool {
        // Turning protection off always fits one question at this computer.
        // Otherwise nobody could turn it off without a working Alfonso.
        if self.kind == PlanKind::Unstamp {
            return false;
        }
        self.kind == PlanKind::Stamp
            || self.callosum_entry_changed
            || self
                .view
                .plan
                .changeset
                .launch_manifests
                .contains_key("callosum")
            || self
                .changed
                .iter()
                .any(|key| key.module() == Some("callosum"))
            || self
                .view
                .plan
                .changeset
                .fields
                .iter()
                .any(|field| field.module_id == "callosum")
    }

    /// Whether a person can turn protection on with "Verify it's you", without
    /// the review.
    pub(super) fn takes_a_yes(&self) -> bool {
        self.kind == PlanKind::Stamp
            && !self.recovery
            && self.view.standard == Some(false)
            && proxy_change::takes_a_yes(&self.view.not_standard)
    }

    /// The change of the proxy in this plan, for the question about it.
    fn proxy_change(&self, store: &ConfigStore) -> Option<ProxyChange> {
        match self.kind {
            PlanKind::Stamp if self.takes_a_yes() => ProxyChange::first_approval(&self.snapshot),
            PlanKind::Change => {
                let (_, body) = store.loaded_admission_state();
                let approved = GateSnapshot::from_store(&body.approved).ok()?;
                ProxyChange::between(&approved, &self.snapshot)
            }
            _ => None,
        }
    }

    /// Whether a question without the review can be about these settings at all.
    fn only_settings(&self, project_file: Option<&str>) -> bool {
        let changes = &self.view.plan.changeset;
        self.kind == PlanKind::Change
            && !self.desktop_only()
            && (changes.affected_projects.is_empty()
                || project_file.is_some()
                || self.user_layers_for_question() && self.question_fields(None).is_some())
            && reviews_nothing(changes)
            && changes.apply_plan["replaces_invalid_layer"].is_null()
    }

    fn small_question(
        &self,
        proxy: Option<&ProxyChange>,
        caller: &CallerIdentity,
        details: bool,
        titled_module: Option<&str>,
        project_file: Option<&str>,
    ) -> Option<Question> {
        if self.kind == PlanKind::Unstamp {
            return gate_question(TURN_OFF, None, &[], caller, details).map(|question| {
                question.with_gate_words(
                    crate::prompt_words::service_phrase("ask_protection_off"),
                    caller,
                    details,
                )
            });
        }
        if !self.only_settings(project_file) {
            return None;
        }
        let changes = &self.view.plan.changeset;
        if let Some(file) = project_file {
            let [field] = changes.fields.as_slice() else {
                return None;
            };
            if proxy.is_some() || !field.reasons.is_empty() {
                return None;
            }
            return setting_list::field_question(
                &self.view,
                field,
                caller,
                details,
                titled_module,
                Some(file),
            );
        }
        let mut user_fields = self.question_fields(None)?.peekable();
        if proxy.is_none()
            && self.decided_rows().next().is_none()
            && changes.launch_manifests.is_empty()
            && self.user_layers_for_question()
            && user_fields.peek().is_some()
            && user_fields
                .clone()
                .all(|field| super::plan_texts::writes_unchanged_value(&self.view, field))
        {
            return gate_question(WRITE_LEVEL, None, &[], caller, details).map(|question| {
                question.with_gate_words(
                    crate::prompt_words::service_phrase("ask_keep_level"),
                    caller,
                    details,
                )
            });
        }
        if let Some((text, words)) = self.level_question() {
            let words = words.filter(|_| proxy.is_none());
            return gate_question(&text, None, &[], caller, details)
                .map(|question| question.with_gate_words(words, caller, details));
        }
        let mut fields = user_fields
            .filter(|field| !super::plan_texts::writes_unchanged_value(&self.view, field));
        let field = fields.next();
        if proxy.is_none() && (field.is_none() || fields.next().is_some())
            || self.decided_rows().next().is_some()
            || !changes.launch_manifests.is_empty()
        {
            return None;
        }
        let module = self.one_user_question_file()?;
        if let Some(proxy) = proxy {
            if self.changed.len() != 1 {
                return None;
            }
            let text = proxy
                .alone()
                .filter(|text| text.chars().count() <= module_set::QUESTION_LIMIT)?;
            return gate_question(&text, None, &[], caller, details);
        }
        let field = field?;
        if module != field.module_id || !field.reasons.is_empty() {
            return None;
        }
        setting_list::field_question(&self.view, field, caller, details, titled_module, None)
    }
}

impl PendingPlan {
    /// The question about a whole safety level. The service works out every value
    /// of such a plan itself, from the approved declarations, so the level's name
    /// says what changes, also when that is more than a question can list.
    fn level_question(&self) -> Option<(String, Option<cortexkit_causes::Phrase>)> {
        use cortexkit_causes::Value;

        let plan = self.edits.as_ref()?.level_plan?;
        let changes = &self.view.plan.changeset;
        if self.decided_rows().next().is_some()
            || !changes.launch_manifests.is_empty()
            || !self.user_layers_for_question()
        {
            return None;
        }
        // A setting counts once, also when projects inherit it.
        let fields = self.question_fields(None)?;
        if fields.clone().any(|field| !field.reasons.is_empty()) {
            return None;
        }
        let from = plan
            .matched
            .map(|level| format!(" from {}", level_name(level)))
            .unwrap_or_default();
        let count = fields
            .filter(|field| !super::plan_texts::writes_unchanged_value(&self.view, field))
            .count();
        let settings = match count {
            0 => return None,
            1 => "1 setting changes".into(),
            count => format!("{count} settings change"),
        };
        let text = format!(
            "Change the safety level{from} to {}. {settings}.",
            level_name(plan.level)
        );
        let words = crate::prompt_words::service_phrase("ask_change_level").map(|phrase| {
            let phrase = phrase
                .with_value("to", Value::choice(plan.level.as_str()))
                .with_value("count", Value::count(count as u64));
            if let Some(level) = plan.matched {
                phrase.with_value("from", Value::choice(level.as_str()))
            } else {
                phrase
            }
        });
        Some((text, words))
    }
}

/// Whether nothing in the plan needs the review. Two members of `review` are
/// only there for the check at the plan's apply, and a person decides nothing
/// about them: the checksums of the project list, which a plan with edits
/// carries, and the record of the programs that have read these settings.
fn reviews_nothing(changes: &subc_config::Changeset) -> bool {
    match &changes.apply_plan["review"] {
        serde_json::Value::Null => true,
        serde_json::Value::Object(review) => review.keys().all(|member| {
            matches!(
                member.as_str(),
                "edit_registry" | super::reviewed_build::REVIEWED_PROGRAMS
            )
        }),
        _ => false,
    }
}

fn level_name(level: SafetyLevel) -> &'static str {
    match level {
        SafetyLevel::Open => "Open",
        SafetyLevel::Balanced => "Balanced",
        SafetyLevel::Careful => "Careful",
        SafetyLevel::Locked => "Locked",
        other => other.as_str(),
    }
}

const WRITE_LEVEL: &str =
    "Keep the safety level as it is, also after updates. No setting changes now.";

impl ConfigGate {
    /// How many approvals somebody asked for. The service's own cards wait for
    /// days and must not keep anybody from the next one.
    fn asked_for(&self) -> usize {
        self.attempts
            .values()
            .filter(|attempt| {
                !matches!(&attempt.surface, Surface::Phone { request, .. } if request.waits)
            })
            .count()
    }

    pub(crate) fn has_open_approval(&self, digest: &Digest) -> bool {
        self.attempts
            .values()
            .any(|attempt| &attempt.digest == digest)
    }

    pub(crate) fn approval_digest(&self, attempt: u64) -> Result<Digest> {
        self.attempts
            .get(&attempt)
            .map(|attempt| attempt.digest.clone())
            .ok_or_else(unavailable)
    }

    pub(super) fn approval_words(
        &self,
        attempt: u64,
        caller: u64,
        question: &Question,
    ) -> Option<crate::prompt_words::NativeWords> {
        let attempt = self
            .attempts
            .get(&attempt)
            .filter(|attempt| attempt.caller == caller)?;
        let saved = attempt.native_question.as_ref()?;
        (saved.shown == question.shown && saved.record == question.record)
            .then(|| saved.native.clone())
    }

    pub(crate) fn connection_approval_digests(&self, connection: u64) -> Vec<Digest> {
        self.attempts
            .values()
            .filter(|attempt| attempt.caller == connection)
            .map(|attempt| attempt.digest.clone())
            .collect()
    }
    pub(crate) fn approval_modules(
        &self,
        attempt: u64,
    ) -> Result<std::collections::BTreeSet<String>> {
        let attempt = self.attempts.get(&attempt).ok_or_else(unavailable)?;
        self.plan_modules(&attempt.digest)
    }

    pub(crate) fn approval_gate_modules(
        &self,
        attempt: u64,
    ) -> Result<std::collections::BTreeSet<String>> {
        let pending = self.attempts.get(&attempt).ok_or_else(unavailable)?;
        let mut modules = self.plan_modules(&pending.digest)?;
        if matches!(pending.surface, Surface::Phone { .. }) {
            modules.insert("callosum".into());
        }
        Ok(modules)
    }

    pub(crate) fn cancel_connection_approvals(&mut self, connection: u64) -> Vec<u64> {
        let ids = self
            .attempts
            .iter()
            .filter_map(|(id, attempt)| (attempt.caller == connection).then_some(*id))
            .collect();
        self.attempts
            .retain(|_, attempt| attempt.caller != connection);
        ids
    }
    /// Select a required surface. Legacy `log` policy and operator-app shortcuts
    /// are deliberately absent: neither proves review of an immutable plan.
    pub fn begin_approval(
        &mut self,
        digest: &Digest,
        store: &mut ConfigStore,
        current: &GateSnapshot,
        facts: &ApprovalFacts,
    ) -> Result<ApprovalChallenge> {
        self.begin_apply_approval(digest, store, current, facts, None, None)?
            .into_interactive()
    }

    pub(super) fn begin_apply_approval(
        &mut self,
        digest: &Digest,
        store: &mut ConfigStore,
        current: &GateSnapshot,
        facts: &ApprovalFacts,
        wire_apply: Option<ApplyPresence>,
        titled_module: Option<&str>,
    ) -> Result<ApplyChallenge> {
        let plan = self
            .plans
            .get(digest)
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))?;
        if plan.restoring {
            return Err(GateError::new(
                "config_busy",
                "the settings plan is being restored",
            ));
        }
        if !plan.view.refusals.is_empty() {
            return Err(GateError::new(
                "plan_refused",
                "the plan contains refused edits",
            ));
        }
        Self::fresh(plan, store, current)?;
        if !facts.owner_uid {
            return Err(unavailable());
        }
        if self.asked_for() >= 4 {
            return Err(GateError::new("config_busy", "approval queue is full"));
        }
        self.next_attempt = self.next_attempt.checked_add(1).ok_or_else(unavailable)?;
        let id = self.next_attempt;
        let ask_devices = matches!(wire_apply, Some(ApplyPresence::AnyDevice));
        let wire_apply = wire_apply.is_some();
        let settings = daemon_settings::settings_changes(self.daemon_view.as_ref());
        let details = daemon_settings::question_details(self.daemon_view.as_ref());
        let proxy = plan.proxy_change(store);
        let project_file = plan.project_question_file();
        let only_settings = plan.only_settings(project_file);
        let mut native_question = None;
        let (surface, challenge) = if wire_apply
            && plan.is_standard()
            && !facts.caller.is_daemon_settings()
        {
            (
                Surface::StandardInstallation,
                ApplyChallenge::WithoutPresence { attempt: id },
            )
        } else if wire_apply
            && plan.governed()
            && plan.user_layer_only()
            && settings == daemon_settings::SettingsChanges::NoPrompt
            && plan.allows_settings_skip(facts)
        {
            (
                Surface::NoCheckBySetting,
                ApplyChallenge::WithoutPresence { attempt: id },
            )
        } else if let Some(channel) = facts.desktop_channel().filter(|_| {
            !(facts.caller.is_daemon_settings() || plan.recovery && plan.kind == PlanKind::Unstamp)
        }) {
            if wire_apply
                && channel == subc_config::ApprovalChannel::AttestedDesktop
                && plan.allows_tightening_skip(settings)
                && plan.tightening_only(store)
            {
                (
                    Surface::DesktopTighteningOnly,
                    ApplyChallenge::WithoutPresence { attempt: id },
                )
            } else if wire_apply
                && channel == subc_config::ApprovalChannel::AttestedDesktop
                && plan.allows_ordinary_skip(settings)
                && plan.ordinary_or_tightening(store)
            {
                (
                    Surface::DesktopOrdinary,
                    ApplyChallenge::WithoutPresence { attempt: id },
                )
            } else {
                if !facts.os_prompt_available {
                    return Err(unavailable());
                }
                let (description, plain) = if plan.writes_only_unchanged_level_values() {
                    (format!("{WRITE_LEVEL} Plan {digest}"), WRITE_LEVEL)
                } else {
                    (
                        format!("Approve config plan {digest}"),
                        "Approve the settings change",
                    )
                };
                let programs = (plan.kind == PlanKind::Change && !plan.recovery)
                    .then(|| super::run_question::text(&plan.view.plan.changeset))
                    .flatten();
                let (description, plain) = match &programs {
                    Some(programs) => {
                        let short = &digest.as_str()["sha256:".len()..][..12];
                        (format!("{programs}. Plan {short}"), programs.as_str())
                    }
                    None => (description, plain),
                };
                let caller = match channel {
                    subc_config::ApprovalChannel::AttestedDesktop => {
                        facts.caller.clone().recognised_alfonso()
                    }
                    _ => facts.caller.clone(),
                };
                let question = gate_question(&description, Some(plain), &[], &caller, details)
                    .ok_or_else(unavailable)?;
                let question = question.with_gate_words(
                    plan.writes_only_unchanged_level_values()
                        .then(|| crate::prompt_words::service_phrase("ask_keep_level"))
                        .flatten(),
                    &caller,
                    details,
                );
                native_question = Some(question.clone());
                (
                    Surface::Desktop { channel },
                    ApplyChallenge::Interactive(ApprovalChallenge::Desktop {
                        attempt: id,
                        prompt: question.shown,
                        record: question.record,
                    }),
                )
            }
        } else if let Some(set) = plan
            .view
            .module_set
            .as_ref()
            .filter(|_| wire_apply && !facts.caller.is_daemon_settings())
        {
            if let Some(parts) = module_set::always_installed(set) {
                return Err(GateError::new(
                    "always_installed",
                    format!("These parts are always installed: {parts}"),
                ));
            }
            if !facts.os_prompt_available {
                return Err(unavailable());
            }
            let question = module_set::question(set, proxy.as_ref(), &facts.caller, details)
                .ok_or_else(unavailable)?;
            native_question = Some(question.clone());
            (
                Surface::Modules,
                ApplyChallenge::Interactive(ApprovalChallenge::OsPrompt {
                    attempt: id,
                    prompt: question.shown,
                    record: question.record,
                }),
            )
        } else if wire_apply && plan.takes_a_yes() && !facts.caller.is_daemon_settings() {
            // A proxy that the question can't name needs the review.
            let names_all =
                proxy.is_some() || !plan.view.not_standard.iter().any(proxy_change::is_proxy);
            if !facts.os_prompt_available || !names_all {
                return Err(unavailable());
            }
            let beside = proxy.as_ref().map(ProxyChange::beside).unwrap_or_default();
            let text = format!("{TURN_ON}{beside}");
            let question = (text.chars().count() <= module_set::QUESTION_LIMIT)
                .then(|| gate_question(&text, None, &[], &facts.caller, details))
                .flatten()
                .ok_or_else(unavailable)?;
            let question = question.with_gate_words(
                beside
                    .is_empty()
                    .then(|| crate::prompt_words::service_phrase("ask_protection_on"))
                    .flatten(),
                &facts.caller,
                details,
            );
            native_question = Some(question.clone());
            (
                Surface::Protection,
                ApplyChallenge::Interactive(ApprovalChallenge::OsPrompt {
                    attempt: id,
                    prompt: question.shown,
                    record: question.record,
                }),
            )
        } else if let Some(question) = (wire_apply
            && facts.os_prompt_available
            && !facts.caller.is_daemon_settings()
            && !facts.caller.is_a_modules()
            && store.loaded_admission_state().0 == crate::config_store::StoreState::Stamped)
            .then(|| plan.program_question(&facts.caller, details))
            .flatten()
        {
            (
                Surface::Program,
                ApplyChallenge::Interactive(ApprovalChallenge::ProgramPrompt {
                    attempt: id,
                    prompt: question.shown,
                    record: question.record,
                }),
            )
        } else if plan.desktop_only() {
            if plan.program_module.is_some() {
                return Err(needs_a_review(plan));
            }
            return Err(unavailable());
        } else if let Some(question) = (!facts.caller.is_daemon_settings())
            .then(|| {
                plan.small_question(
                    proxy.as_ref(),
                    &facts.caller,
                    details,
                    titled_module,
                    project_file,
                )
                .or_else(|| {
                    // Where nobody can be asked, the phone still can be.
                    (setting_list::SHOWS_A_LIST
                        && facts.os_prompt_available
                        && only_settings
                        && (project_file.is_none() || proxy.is_none())
                        && !plan.recovery)
                        .then(|| {
                            plan.list_question(&facts.caller, details, titled_module, project_file)
                        })
                        .flatten()
                })
            })
            .flatten()
        {
            // Only a settings question that fits unchanged can be repeated on devices.
            let challenge = if ask_devices
                && only_settings
                && proxy.is_none()
                && crate::operator_confirm::valid_summary(&question.shown)
            {
                ApplyChallenge::SettingsPresence {
                    attempt: id,
                    question,
                    local_available: facts.os_prompt_available,
                }
            } else if facts.os_prompt_available {
                native_question = Some(question.clone());
                ApplyChallenge::Interactive(ApprovalChallenge::OsPrompt {
                    attempt: id,
                    prompt: question.shown,
                    record: question.record,
                })
            } else {
                return Err(unavailable());
            };
            (Surface::Os, challenge)
        } else {
            let phone = facts
                .phone
                .as_ref()
                // Only the service sends cards for changed settings. A program that
                // could do it by applying a plan could send them without end, each in
                // the place of the last one.
                .filter(|_| !wire_apply || facts.caller.is_daemon_settings())
                // Turning protection off is a decision at this computer.
                .filter(|phone| !plan.recovery && plan.kind != PlanKind::Unstamp && phone.trusted())
                .ok_or_else(|| {
                    if plan.kind == PlanKind::Change && !plan.recovery {
                        needs_a_review(plan)
                    } else {
                        unavailable()
                    }
                })?;
            let mut request = Box::new(super::plan_texts::consent_request(&plan.view)?);
            if plan.project_card.is_some() {
                super::plan_texts::say_what_the_answers_do(&mut request);
            } else if facts.caller.is_daemon_settings() {
                // A program that applies its own plan has written nothing yet, so
                // nothing is put back there.
                request.note_code = Some(subc_protocol::consent::NOTE_RESTORES_THE_FILE.to_owned());
            }
            // A program that applies its own plan waits for the answer, so only
            // the service's own cards have no end.
            request.waits = facts.caller.is_daemon_settings() && phone.keeps_cards;
            (
                Surface::Phone {
                    facts: phone.clone(),
                    request: request.clone(),
                    correlation: None,
                },
                ApplyChallenge::Interactive(ApprovalChallenge::Phone {
                    attempt: id,
                    connection: phone.connection,
                    deadline: (!request.waits)
                        .then(|| tokio::time::Instant::now() + CONFIG_PHONE_APPROVAL_TIMEOUT),
                    request,
                }),
            )
        };
        self.attempts.insert(
            id,
            Attempt {
                digest: digest.clone(),
                caller: facts.connection,
                surface,
                native_question,
            },
        );
        Ok(challenge)
    }

    /// Reserve the approval of a plan that the service made itself, for the
    /// files of projects right after Settings protection went on. Only
    /// `RuntimeOwner::begin_project_carry` calls this, never a control request.
    pub(super) fn begin_project_carry(
        &mut self,
        digest: &Digest,
        store: &mut ConfigStore,
        current: &GateSnapshot,
        facts: &ApprovalFacts,
        approval: SwitchApproval,
    ) -> Result<ApplyChallenge> {
        let plan = self
            .plans
            .get(digest)
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))?;
        if !plan.view.refusals.is_empty() || !plan.can_carry_project_files() {
            return Err(GateError::new(
                "plan_refused",
                "the plan changes more than the files of projects",
            ));
        }
        Self::fresh(plan, store, current)?;
        if self.asked_for() >= 4 {
            return Err(GateError::new("config_busy", "approval queue is full"));
        }
        self.next_attempt = self.next_attempt.checked_add(1).ok_or_else(unavailable)?;
        let attempt = self.next_attempt;
        self.attempts.insert(
            attempt,
            Attempt {
                digest: digest.clone(),
                caller: facts.connection,
                surface: Surface::ProjectCarry(approval),
                native_question: None,
            },
        );
        Ok(ApplyChallenge::WithoutPresence { attempt })
    }

    pub(super) fn settings_declined(
        &self,
        attempt: u64,
        facts: &ApprovalFacts,
        reply: &ApplyReply,
    ) -> bool {
        let Some(pending) = self.attempts.get(&attempt) else {
            return false;
        };
        if !facts.owner_uid
            || !facts.caller.is_daemon_settings()
            || facts.connection != pending.caller
        {
            return false;
        }
        match (&pending.surface, reply) {
            (
                Surface::Phone {
                    facts: sent,
                    request,
                    correlation: sent_id,
                },
                ApplyReply::Interactive(ApprovalReply::Phone {
                    connection,
                    correlation,
                    response: Some(response),
                }),
            ) => {
                facts.phone.as_ref().filter(|phone| phone.trusted()) == Some(sent)
                    && *connection == sent.connection
                    && Some(*correlation) == *sent_id
                    && response.decision == subc_protocol::consent::ConsentDecision::Declined
                    && response.plan_digest == request.plan_digest
                    && response.base_revision == request.base_revision
                    && response.input_vector == request.input_vector
            }
            _ => false,
        }
    }

    /// Complete under the commit lock after a fresh snapshot and active-surface
    /// lookup. The transport must match a response frame, not an unsolicited
    /// request. A wrong answer consumes this attempt, never the pending plan.
    pub fn finish_approval(
        &mut self,
        attempt: u64,
        reply: ApprovalReply,
        store: &mut ConfigStore,
        current: &GateSnapshot,
        facts: &ApprovalFacts,
        now_ms: u64,
    ) -> Result<u64> {
        self.finish_approval_with_precommit(
            attempt,
            reply.into(),
            store,
            current,
            facts,
            now_ms,
            || Ok(()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_approval_with_precommit(
        &mut self,
        attempt: u64,
        reply: ApplyReply,
        store: &mut ConfigStore,
        current: &GateSnapshot,
        facts: &ApprovalFacts,
        now_ms: u64,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<u64> {
        let pending = self.attempts.remove(&attempt).ok_or_else(unavailable)?;
        if !facts.owner_uid || facts.connection != pending.caller {
            return Err(unavailable());
        }
        let (channel, presence_skipped) = match (&pending.surface, reply) {
            (
                surface @ (Surface::DesktopTighteningOnly | Surface::DesktopOrdinary),
                ApplyReply::WithoutPresence,
            ) => {
                if facts.desktop_channel() != Some(subc_config::ApprovalChannel::AttestedDesktop) {
                    return Err(unavailable());
                }
                let reason = match surface {
                    Surface::DesktopOrdinary => "ordinary_settings",
                    _ => "tightening_only",
                };
                (subc_config::ApprovalChannel::AttestedDesktop, Some(reason))
            }
            (Surface::StandardInstallation, ApplyReply::WithoutPresence) => (
                subc_config::ApprovalChannel::StandardInstallation,
                Some("standard_installation"),
            ),
            (Surface::NoCheckBySetting, ApplyReply::WithoutPresence) => (
                subc_config::ApprovalChannel::NoCheckBySetting,
                Some("settings_no_prompt"),
            ),
            (Surface::ProjectCarry(switch), ApplyReply::WithoutPresence) => {
                (switch.channel, switch.presence_skipped.as_deref())
            }
            (
                Surface::Desktop { channel },
                ApplyReply::Interactive(ApprovalReply::Presence(decision)),
            ) => {
                if facts.desktop_channel() != Some(*channel) {
                    return Err(unavailable());
                }
                presence(decision)?;
                (*channel, None)
            }
            (
                Surface::Os | Surface::Modules | Surface::Program | Surface::Protection,
                ApplyReply::Interactive(ApprovalReply::Presence(decision)),
            ) => {
                presence(decision)?;
                (subc_config::ApprovalChannel::OsPrompt, None)
            }
            (
                Surface::Phone {
                    facts: sent,
                    request,
                    correlation: sent_correlation,
                },
                ApplyReply::Interactive(ApprovalReply::Phone {
                    connection,
                    correlation,
                    response,
                }),
            ) => {
                let current = facts
                    .phone
                    .as_ref()
                    .filter(|phone| phone.trusted())
                    .ok_or_else(unavailable)?;
                if current != sent
                    || connection != sent.connection
                    || Some(correlation) != *sent_correlation
                {
                    return Err(unavailable());
                }
                let response = response.ok_or_else(declined)?;
                if !response.approves(request) {
                    return Err(declined());
                }
                (subc_config::ApprovalChannel::PhoneCard, None)
            }
            _ => return Err(unavailable()),
        };
        let plan = self
            .plans
            .get(&pending.digest)
            .ok_or_else(|| GateError::new("plan_unknown", "plan is absent or already applied"))?;
        Self::fresh(plan, store, current)?;
        let settings = daemon_settings::settings_changes(self.daemon_view.as_ref());
        let covered_by = match &pending.surface {
            Surface::ProjectCarry(switch) => Some(switch.approval_id.as_str()),
            _ => None,
        };
        match (channel, presence_skipped) {
            _ if covered_by.is_some() => {
                if !plan.can_carry_project_files() {
                    return Err(GateError::stale());
                }
            }
            (subc_config::ApprovalChannel::AttestedDesktop, Some("tightening_only"))
                if plan.allows_tightening_skip(settings) && plan.tightening_only(store) => {}
            (subc_config::ApprovalChannel::AttestedDesktop, Some("ordinary_settings"))
                if plan.allows_ordinary_skip(settings) && plan.ordinary_or_tightening(store) => {}
            (subc_config::ApprovalChannel::NoCheckBySetting, Some("settings_no_prompt"))
                if settings == daemon_settings::SettingsChanges::NoPrompt
                    && plan.governed()
                    && plan.user_layer_only()
                    && plan.allows_settings_skip(facts) => {}
            (subc_config::ApprovalChannel::StandardInstallation, Some("standard_installation"))
                if plan.is_standard() => {}
            (_, None) => {}
            _ => return Err(GateError::stale()),
        }
        self.commit(
            &pending.digest,
            channel,
            presence_skipped,
            covered_by,
            store,
            current,
            now_ms,
            before_commit,
        )
    }

    /// Bind the transport's allocated correlation exactly once, before sending.
    /// Attempt ids and endpoint-scoped wire correlations are different counters.
    pub(crate) fn bind_phone_rpc(
        &mut self,
        attempt: u64,
        connection: u64,
        correlation: u64,
    ) -> Result<()> {
        let pending = self.attempts.get_mut(&attempt).ok_or_else(unavailable)?;
        match &mut pending.surface {
            Surface::Phone {
                facts,
                correlation: bound,
                ..
            } if facts.connection == connection && bound.is_none() => {
                *bound = Some(correlation);
                Ok(())
            }
            _ => Err(unavailable()),
        }
    }

    pub(super) fn phone_rpc_open(&self, attempt: u64, connection: u64, correlation: u64) -> bool {
        self.attempts.get(&attempt).is_some_and(|pending| {
            matches!(&pending.surface, Surface::Phone { facts, correlation: Some(bound), .. }
                if facts.connection == connection && *bound == correlation)
        })
    }

    pub(super) fn release_phone_rpc(
        &mut self,
        attempt: u64,
        connection: u64,
        correlation: u64,
    ) -> Result<()> {
        if !self.phone_rpc_open(attempt, connection, correlation) {
            return Err(unavailable());
        }
        let pending = self
            .attempts
            .get_mut(&attempt)
            .expect("checked phone attempt");
        if let Surface::Phone { correlation, .. } = &mut pending.surface {
            *correlation = None;
        }
        Ok(())
    }

    /// Whether this approval asks only which modules are added, repaired or
    /// removed.
    pub(super) fn asks_for_modules(&self, attempt: u64) -> bool {
        self.attempts
            .get(&attempt)
            .is_some_and(|attempt| matches!(attempt.surface, Surface::Modules))
    }

    /// Whether this approval asks only to turn protection on, because a yes was
    /// all that was missing when the plan was made.
    pub(super) fn asks_for_protection(&self, attempt: u64) -> bool {
        self.attempts
            .get(&attempt)
            .is_some_and(|attempt| matches!(attempt.surface, Surface::Protection))
    }

    pub(crate) fn cancel_approval(&mut self, attempt: u64) {
        self.attempts.remove(&attempt);
    }

    pub(crate) fn phone_approval_digests(&self, connection: u64) -> Vec<Digest> {
        self.attempts.values().filter(|attempt| {
            matches!(&attempt.surface, Surface::Phone { facts, .. } if facts.connection == connection)
        }).map(|attempt| attempt.digest.clone()).collect()
    }

    /// The owner wakes each waiting client with surface-unavailable when the
    /// supervised callosum connection exits or is replaced by a swap. An old
    /// phone card must not remain pending until its response deadline.
    pub fn invalidate_phone(&mut self, connection: u64) -> Vec<u64> {
        let ids: Vec<_> = self.attempts.iter().filter_map(|(id, attempt)| {
            matches!(&attempt.surface, Surface::Phone { facts, .. } if facts.connection == connection).then_some(*id)
        }).collect();
        for id in &ids {
            self.attempts.remove(id);
        }
        ids
    }
}

fn presence(decision: PresenceDecision) -> Result<()> {
    match decision {
        PresenceDecision::InteractiveApproval => Ok(()),
        PresenceDecision::Declined => Err(declined()),
        PresenceDecision::Unavailable => Err(unavailable()),
    }
}

/// Availability is a daemon observation (on Linux, test the per-user action
/// file as well as provider readiness); missing policy is never a silent grant.
pub fn missing_surfaces(facts: &ApprovalFacts, recovery: bool) -> Vec<String> {
    let mut missing = Vec::new();
    if !facts.desktop() {
        missing.push("desktop (required for stamp)".into());
    }
    if recovery || !facts.phone.as_ref().is_some_and(PhoneSurface::trusted) {
        missing.push(
            if recovery {
                "phone (unavailable in recovery)"
            } else {
                "phone"
            }
            .into(),
        );
    }
    if !facts.os_prompt_available {
        missing.push("Verify it's you (Linux requires the per-user polkit action file)".into());
    }
    missing
}

/// A present policy is a prerequisite, not a promise that an interactive agent
/// is reachable. The provider's actual outcome remains authoritative.
pub fn os_prompt_policy_present() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new(&subc_presence::polkit::action_path(subc_os::effective_uid()))
            .is_file()
    }
    #[cfg(not(target_os = "linux"))]
    {
        cfg!(any(target_os = "macos", windows))
    }
}
