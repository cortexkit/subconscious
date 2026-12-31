//! Spawn-time authority is a verified in-memory view, never a store read under a module gate.

use std::path::Path;

use super::*;
use crate::config_gate::{program, CapturedInput, GateSnapshot, InputKey};
use crate::proxy_setting::ProxySetting;
use crate::supervise::ModuleSpec;
use subc_control::{stopped_codes as codes, StoppedReason};

/// A program this daemon refused, and what a person reads about it. The next
/// start reads the file again; until then the module stays stopped.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RefusedProgram {
    /// The approved program the refused file was compared with.
    pub(super) base: Digest,
    pub(super) reason: StoppedReason,
}

/// Why [`RuntimeOwner::capture_spawn_program`] reads a module's program.
#[derive(Clone, Copy)]
enum Capture<'a> {
    /// A start: a refusal is recorded, and an earlier one ends.
    Spawn(&'a crate::config_gate::capture::ProgramReads),
    /// Reading a manifest from the program. Nothing is recorded.
    Probe,
    /// Asking whether a start would be refused. Nothing is recorded.
    Check,
}

// Copy of the supervisor's configured-ID set, not a read of live config files.
// A stamped supervisor derives that set from approved configuration. Readers
// reject an absent or poisoned source without locking its mutable set.
pub(super) struct ConfiguredModuleSnapshot {
    ids: std::collections::HashSet<String>,
    source: std::sync::Weak<Mutex<std::collections::HashSet<String>>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AdmissionCache {
    state: StoreState,
    file_authoritative: bool,
    unstamp_exit_pending: bool,
    modules: BTreeMap<String, ModuleAdmission>,
    fenced: BTreeSet<String>,
    /// Modules whose program had changed when the daemon last captured every
    /// input.
    proposed_programs: BTreeSet<String>,
    /// What the store knows about releases of the approved programs.
    releases: crate::config_store::ReleaseRecords,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModuleAdmission {
    evidence: Option<crate::program_origin::ProgramOriginEvidence>,
    approved_declarations: BTreeMap<String, String>,
    program_base: Digest,
    /// The module can start again after its process failed with the settings
    /// it was getting.
    starts_after_failure: bool,
    generation: u64,
    held: bool,
    /// The module didn't take `generation`, has no other version, and gets it
    /// once more at its next start. The text says what happened, for a person.
    failed: Option<String>,
    /// Set while `held` only because this program was refused.
    refused: Option<StoppedReason>,
    /// The approved store still has a refusal of this module's program.
    recorded_refusal: bool,
    /// The approved inputs of this module alone.
    snapshot: std::sync::Arc<GateSnapshot>,
    command: Option<ModuleSpec>,
}

/// The program a spawn of a module is admitted under: the approved program
/// record and the development origin evidence placed for it. A spawn's mark
/// holds only while its module is still admitted under the same program; a
/// placement or an approved change of either supersedes it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AdmittedProgram {
    program_base: Digest,
    evidence: Option<crate::program_origin::ProgramOriginEvidence>,
}

impl AdmittedProgram {
    pub(super) fn base(&self) -> &Digest {
        &self.program_base
    }
}

/// A module as the first-party mark sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MarkView {
    /// The store is in recovery: nothing about the mark changes now.
    Undecided,
    /// The store is unstamped, or the stamped store does not gate the module
    /// (an approved ungated exception): no spawn of it may carry the mark.
    NotGated,
    /// The stamped store gates the module.
    Gated {
        /// The generation whose program record admits the module now.
        generation: u64,
        /// The module declares daemon-delivered configuration, so a spawn
        /// must acknowledge the active generation to be marked.
        delivers_config: bool,
    },
}

impl AdmissionCache {
    /// What the first-party mark reads about `module` from this view.
    pub(super) fn mark_view(&self, module: &str) -> MarkView {
        match self.state {
            StoreState::Unstamped => MarkView::NotGated,
            StoreState::Stamped => match self.modules.get(module) {
                Some(admission) => MarkView::Gated {
                    generation: admission.generation,
                    delivers_config: admission
                        .snapshot
                        .inputs
                        .contains_key(&InputKey::Declaration(module.to_owned())),
                },
                None => MarkView::NotGated,
            },
            _ => MarkView::Undecided,
        }
    }
    pub(super) fn spawn_generation(&self, module: &str) -> Result<u64> {
        self.decision(module)
            .map(|authority| authority.map_or(0, |authority| authority.generation))
    }
    /// The program a spawn of `module` is admitted under now, while the
    /// stamped store gates it. `None` when nothing about it is decided.
    pub(super) fn admitted_program(&self, module: &str) -> Option<AdmittedProgram> {
        (self.state == StoreState::Stamped)
            .then(|| self.modules.get(module))
            .flatten()
            .map(ModuleAdmission::admitted_program)
    }
    pub(super) fn registration_declarations(&self) -> Option<BTreeMap<String, String>> {
        (self.state == StoreState::Stamped).then(|| {
            self.modules
                .iter()
                .map(|(module, authority)| {
                    (
                        module.clone(),
                        super::super::registration::declaration(&authority.snapshot, module).into(),
                    )
                })
                .collect()
        })
    }
    pub(super) fn is_recovering(&self) -> bool {
        matches!(
            self.state,
            StoreState::StoreMissing | StoreState::StoreUnverified
        )
    }
    pub(super) fn held_modules(&self) -> Vec<String> {
        self.modules
            .iter()
            .filter(|(module, authority)| {
                authority.held || (!authority.starts_after_failure && self.fenced.contains(*module))
            })
            .map(|(module, _)| module.clone())
            .collect()
    }
    pub(super) fn transitions_from(&self, previous: &Self) -> (Vec<String>, Vec<String>) {
        let recovery = |state| {
            matches!(
                state,
                StoreState::StoreMissing | StoreState::StoreUnverified
            )
        };
        let held = |cache: &Self, module: &str| {
            recovery(cache.state)
                || cache
                    .modules
                    .get(module)
                    .is_some_and(|authority| authority.held)
        };
        let modules: BTreeSet<_> = self
            .modules
            .keys()
            .chain(previous.modules.keys())
            .cloned()
            .collect();
        let mut holds = Vec::new();
        let mut releases = Vec::new();
        for module in modules {
            match (held(previous, &module), held(self, &module)) {
                (false, true) => holds.push(module),
                (true, false) => releases.push(module),
                // The settings it failed with were replaced, so it may work now.
                (false, false) if self.replaces_failed(previous, &module) => releases.push(module),
                _ => {}
            }
        }
        (holds, releases)
    }
    fn replaces_failed(&self, previous: &Self, module: &str) -> bool {
        previous
            .modules
            .get(module)
            .filter(|before| before.failed.is_some())
            .zip(self.modules.get(module))
            .is_some_and(|(before, now)| before.generation != now.generation)
    }
    pub(super) fn from_store(store: &ConfigStore) -> Self {
        Self::from_store_at(store, store.loaded_admission_state().1.last_generation)
    }

    fn from_store_at(store: &ConfigStore, started_at: u64) -> Self {
        #[cfg(test)]
        crate::registration_cost::count(|cost| cost.admissions += 1);
        #[cfg(test)]
        let _admission = crate::registration_cost::time(crate::registration_cost::Stage::Admission);
        let (state, body) = store.loaded_admission_state();
        let mut cache = Self {
            state,
            file_authoritative: state == StoreState::Unstamped,
            unstamp_exit_pending: false,
            modules: BTreeMap::new(),
            fenced: BTreeSet::new(),
            proposed_programs: body.proposed_programs(),
            releases: body.releases.clone(),
        };
        if cache.state != StoreState::Stamped {
            return cache;
        }
        let Ok(approved) = body.approved.parsed() else {
            cache.state = StoreState::StoreUnverified;
            return cache;
        };
        for module in approved.modules() {
            // Its settings are approved like a module's, but nothing starts it.
            if module == super::super::daemon_settings::DAEMON_SETTINGS_MODULE {
                continue;
            }
            let versions = body
                .versions
                .iter()
                .find(|(tuple, _)| &tuple.module == module && tuple.project.is_none())
                .map(|(_, versions)| versions);
            let again = body.delivered_again(module);
            let pending = versions.and_then(|versions| versions.pending).or(again);
            let deferred = pending.is_some_and(|id| {
                id > started_at
                    && body.generations.get(&id).is_some_and(|entry| {
                        super::super::apply::Transition::for_module(
                            &entry.generation.changeset,
                            module,
                        )
                        .is_ok_and(|transition| {
                            transition == super::super::apply::Transition::DaemonRestart
                        })
                    })
            });
            let generation = versions.and_then(|versions| {
                if deferred {
                    versions.active
                } else {
                    pending.or(versions.active)
                }
            });
            let selected = generation.unwrap_or_else(|| placement::last_approved_generation(body));
            let entry = body.generations.get(&selected);
            let mut snapshot = entry
                .and_then(|entry| entry.configuration.parsed().ok())
                .unwrap_or(approved)
                .module(module);
            // A release changes only the program. The module's settings stay
            // those of the generation selected above.
            if let Some(programs) = body
                .admitted_after(module, selected)
                .and_then(|programs| GateSnapshot::from_store(programs).ok())
            {
                snapshot = snapshot.with_programs(module, &programs.inputs).into();
            }
            if cfg!(feature = "dev-placement") {
                placement::overlay_programs(body, module, &mut snapshot);
            }
            let command = entry
                .and_then(|entry| entry.delivery.as_ref())
                .and_then(|delivery| store.daemon_config(delivery))
                .and_then(|config| {
                    config
                        .modules
                        .iter()
                        .find(|configured| &configured.module_id == module)
                        .map(|configured| configured.module_spec())
                });
            let program_base = program::approved_base(&snapshot, module);
            // A recorded refusal alone doesn't hold the module: this daemon
            // reads the file again at its first start.
            let recorded_refusal = body
                .program_refusals
                .iter()
                .any(|refusal| &refusal.module == module);
            let config_gated = snapshot
                .inputs
                .contains_key(&InputKey::Declaration(module.clone()));
            let channel_unsupported =
                super::super::registration::declaration(&snapshot, module) == "undeclared";
            cache.modules.insert(
                module.clone(),
                ModuleAdmission {
                    evidence: placement::origin_evidence(body, module),
                    approved_declarations: body
                        .approved_declarations
                        .get(module)
                        .cloned()
                        .unwrap_or_default(),
                    program_base,
                    starts_after_failure: !config_gated
                        || versions.is_some_and(|versions| versions.active.is_some())
                        || body.newest_approved_for(module).is_some(),
                    generation: generation.unwrap_or(0),
                    refused: None,
                    recorded_refusal,
                    held: channel_unsupported
                        || (deferred && generation.is_none())
                        || (config_gated && versions.is_some() && generation.is_none()),
                    failed: again
                        .filter(|_| !deferred)
                        .map(|_| "it didn't take them".to_owned()),
                    snapshot,
                    command,
                },
            );
        }
        cache
    }

    pub(super) fn from_state(state: &OwnerState) -> Self {
        let mut cache = Self::from_store_at(&state.store, state.delivery.started_at_generation());
        cache.unstamp_exit_pending = cache.file_authoritative && state.authority_exit.is_some();
        if state.recovery_exit_hold {
            cache.state = StoreState::StoreUnverified;
        }
        for (module, why) in state.delivery.failures() {
            if let Some(failed) = cache
                .modules
                .get_mut(module)
                .and_then(|authority| authority.failed.as_mut())
            {
                failed.clone_from(why);
            }
        }
        for (module, refused) in &state.refused_programs {
            if let Some(authority) = cache
                .modules
                .get_mut(module)
                .filter(|authority| authority.program_base == refused.base)
            {
                if !authority.held {
                    authority.held = true;
                    authority.refused = Some(refused.reason.clone());
                }
            }
        }
        cache.fenced.extend(state.delivery.fenced_modules());
        cache
    }

    /// Why the approved store doesn't let `module` start, for a person.
    pub(crate) fn stopped_reason(&self, module: &str) -> Option<StoppedReason> {
        if self.is_recovering() {
            return Some(StoppedReason::store_unreadable());
        }
        if self.state != StoreState::Stamped {
            return None;
        }
        let Some(authority) = self.modules.get(module) else {
            return Some(settings_not_approved());
        };
        if super::super::registration::require_channel_declaration(&authority.snapshot, module)
            .is_err()
        {
            return Some(StoppedReason::new(
                codes::REGISTRATION_CHANNEL_UNSUPPORTED,
                "Settings protection is on, and this module's entry in the settings doesn't say that the module supports it.",
            ));
        }
        authority
            .refused
            .clone()
            .or_else(|| authority.held.then(settings_not_approved))
            .or_else(|| {
                authority.failed.as_ref().map(|why| {
                    StoppedReason::new(
                        codes::KEEPS_FAILING,
                        format!(
                            "It didn't start with its approved settings (generation {}): {why}. To try again, run ck module restart {module}.",
                            authority.generation
                        ),
                    )
                })
            })
    }

    pub(super) fn is_unstamped(&self) -> bool {
        self.state == StoreState::Unstamped
    }

    /// The program files that a start of `module` is compared with, or why no
    /// program of it would start.
    pub(super) fn programs_to_start(
        &self,
        module: &str,
    ) -> std::result::Result<BTreeMap<InputKey, CapturedInput>, StoppedReason> {
        match self.start_decision(module) {
            // A start that only has to wait isn't refused.
            Err(error) if error.code != "config_delivery_deferred" => Err(self
                .stopped_reason(module)
                .unwrap_or_else(settings_not_approved)),
            _ => Ok(self.approved_programs(module)),
        }
    }

    pub(super) fn gated_modules(&self) -> impl Iterator<Item = &String> {
        self.modules.keys()
    }

    /// The program files a start of `module` is compared with.
    pub(super) fn approved_programs(&self, module: &str) -> BTreeMap<InputKey, CapturedInput> {
        self.modules
            .get(module)
            .map(|authority| authority.snapshot.programs(module))
            .unwrap_or_default()
    }

    pub(super) fn release_rule(&self) -> crate::program_origin::kept_lists::ReleaseRule {
        use crate::program_origin::kept_lists::ReleaseRule;
        match self.state {
            StoreState::Unstamped => ReleaseRule::Pointer,
            _ => ReleaseRule::Lists {
                seen_ms: self.releases.newest_list_ms,
            },
        }
    }

    pub(super) fn releases(&self) -> &crate::config_store::ReleaseRecords {
        &self.releases
    }

    /// Whether `base` is still the program that a start of `module` is
    /// compared with.
    pub(super) fn is_base(&self, module: &str, base: &Digest) -> bool {
        self.modules
            .get(module)
            .is_some_and(|authority| &authority.program_base == base)
    }

    /// What admits a start of `module` now.
    pub(super) fn admission(&self, module: &str) -> Result<ModuleAdmission> {
        self.start_decision(module)?
            .cloned()
            .ok_or_else(|| GateError::new("config_gated", "module is not approved"))
    }

    pub(super) fn has_proposed_program(&self, module: &str) -> bool {
        self.proposed_programs.contains(module)
    }

    /// The refused programs, by module.
    pub(super) fn refused_programs(&self) -> impl Iterator<Item = (&String, &StoppedReason)> {
        self.modules
            .iter()
            .filter_map(|(module, authority)| Some((module, authority.refused.as_ref()?)))
    }

    fn decision(&self, module: &str) -> Result<Option<&ModuleAdmission>> {
        let authority = self.start_decision(module)?;
        if let Some(refused) = authority.and_then(|authority| authority.refused.as_ref()) {
            return Err(GateError::new("config_gated", &refused.message));
        }
        Ok(authority)
    }

    /// [`Self::decision`] for a start. A refused program doesn't stop it here,
    /// because the start reads the file again.
    fn start_decision(&self, module: &str) -> Result<Option<&ModuleAdmission>> {
        if matches!(
            self.state,
            StoreState::StoreMissing | StoreState::StoreUnverified
        ) {
            return Err(GateError::new(
                "config_gated",
                "configuration store is in recovery",
            ));
        }
        if self.state == StoreState::Unstamped {
            return Ok(None);
        }
        let authority = self
            .modules
            .get(module)
            .ok_or_else(|| GateError::new("config_gated", "module is not approved"))?;
        super::super::registration::require_channel_declaration(&authority.snapshot, module)?;
        if authority.held && authority.refused.is_none() {
            return Err(GateError::new(
                "config_gated",
                "module has no active or pending approved generation",
            ));
        }
        if self.fenced.contains(module) {
            return Err(GateError::new(
                "config_delivery_deferred",
                "exited delivery target is pending reconciliation",
            ));
        }
        Ok(Some(authority))
    }
}

fn settings_not_approved() -> StoppedReason {
    StoppedReason::new(
        codes::SETTINGS_NOT_APPROVED,
        "Settings protection is on, and nobody has approved this module's settings yet. Approve them in Alfonso on the module's Settings page.",
    )
}

/// The file passed the check, but another one was there at the start.
fn program_changed(module: &str) -> StoppedReason {
    StoppedReason::new(
        codes::PROGRAM_CHANGED,
        format!(
            "The program file changed while the module was starting. To check it again, run ck module start {module}."
        ),
    )
}

fn unusable_program(detail: &str, program: &Path) -> StoppedReason {
    let why = match detail {
        program::NOT_SIGNED => {
            let path = program.to_string_lossy().replace('\'', "'\\''");
            return StoppedReason::new(
                codes::PROGRAM_NOT_USABLE,
                format!(
                    "Settings protection is on, and macOS can't tell who made this program, because it isn't signed. Run `codesign --force --sign - '{path}'`."
                ),
            );
        }
        program::IS_SCRIPT => {
            "this program is a script, and CortexKit can't make sure that it stays the approved one"
        }
        _ => "this program file can't be checked",
    };
    StoppedReason::new(
        codes::PROGRAM_NOT_USABLE,
        format!("Settings protection is on, and {why}."),
    )
}

pub(crate) struct SpawnAdmission {
    unstamped_at_prepare: bool,
    authority: Option<ModuleAdmission>,
    pub(crate) launch: Option<program::ProgramLaunch>,
    /// The proxy from the service's settings, as they were for this start.
    pub(crate) proxy: Option<ProxySetting>,
}

impl ModuleAdmission {
    fn admitted_program(&self) -> AdmittedProgram {
        AdmittedProgram {
            program_base: self.program_base.clone(),
            evidence: self.evidence.clone(),
        }
    }
}

#[cfg(all(test, unix))]
mod script_origin_tests {
    use super::*;

    #[test]
    fn script_admission_never_inherits_runner_development_origin_or_mark() {
        let root = cortexkit_test_support::ScratchDir::new("script-origin");
        // A script is refused when any folder in its path is a symlink, and the
        // scratch folder can be under macOS's /tmp or /var, which are symlinks.
        let path = std::fs::canonicalize(&root).unwrap().join("bundle.js");
        std::fs::write(&path, b"abc").unwrap();
        let spec = ModuleSpec {
            script: Some(crate::ScriptEntry::new(crate::ScriptRuntime::Bun, path)),
            module_id: "example".into(),
            program: crate::supervise::script::runner_path(crate::ScriptRuntime::Bun).unwrap(),
            args: vec![],
            env: vec![],
            reserved: true,
            reserved_prefixes: vec![],
            protocol: subc_control::ModuleProtocol::Subc,
            overlap: Default::default(),
            carry_containment: false,
        };
        let launch = program::capture(&spec, &[]).unwrap();
        let witness = crate::program_origin::LaunchWitness::capture(&spec).unwrap();
        let digest = subc_config::raw_digest(b"approved-script-and-runner");
        let evidence = crate::program_origin::ProgramOriginEvidence {
            origin: subc_protocol::peer::CallerOrigin::Development,
            module_id: "example".into(),
            published_commit: "a".repeat(40),
            program_digest: digest.clone(),
            launch: witness.clone(),
            hosts_third_party_code: Some(false),
            declarations: Default::default(),
        };
        assert_eq!(
            crate::program_origin::derive_origin(Some(&evidence), "example", &digest, &witness),
            subc_protocol::peer::CallerOrigin::Development
        );
        let admission = SpawnAdmission {
            unstamped_at_prepare: false,
            proxy: None,
            launch: Some(launch),
            authority: Some(ModuleAdmission {
                evidence: Some(evidence),
                approved_declarations: Default::default(),
                program_base: digest,
                starts_after_failure: true,
                generation: 1,
                held: false,
                failed: None,
                refused: None,
                recorded_refusal: false,
                snapshot: Default::default(),
                command: Some(spec),
            }),
        };
        let record = crate::spawn_authority::SpawnAuthorityRecord::new("script-test", 1, "example");
        admission.initialize_origin(&record, &witness);
        assert_eq!(
            record.capture().unwrap().origin,
            subc_protocol::peer::CallerOrigin::Other
        );
        assert!(!record.origin_qualifies_for_mark());
    }
}

impl SpawnAdmission {
    /// A development origin from the stored evidence. Ungated admissions have
    /// none, and a release is proven at the launch instead.
    pub(crate) fn initialize_origin(
        &self,
        record: &crate::spawn_authority::SpawnAuthorityRecord,
        witness: &crate::program_origin::LaunchWitness,
    ) {
        if let Some(authority) = &self.authority {
            record.initialize_origin(
                if self
                    .launch
                    .as_ref()
                    .is_some_and(|launch| launch.spec.script.is_some())
                {
                    subc_protocol::peer::CallerOrigin::Other
                } else {
                    crate::program_origin::derive_origin(
                        authority.evidence.as_ref(),
                        record.module_id(),
                        &authority.program_base,
                        witness,
                    )
                },
                authority.approved_declarations.clone(),
                authority
                    .evidence
                    .as_ref()
                    .and_then(|evidence| evidence.hosts_third_party_code),
            );
        }
    }
    pub(crate) fn generation(&self) -> u64 {
        self.authority
            .as_ref()
            .map_or(0, |authority| authority.generation)
    }
    /// The program this spawn is admitted under, when the stamped store
    /// gated its module.
    pub(crate) fn admitted_program(&self) -> Option<AdmittedProgram> {
        self.authority
            .as_ref()
            .map(ModuleAdmission::admitted_program)
    }
    /// The stamped store gated this module at admission.
    pub(crate) fn gated(&self) -> bool {
        self.authority.is_some()
    }
    /// Whether the launch collects evidence of the program's origin, off-lock.
    /// Delivery independently checks the loaded store to witness admission.
    pub(crate) fn collects_origin(&self) -> bool {
        self.unstamped_at_prepare || self.gated()
    }
    #[cfg(test)]
    pub(crate) fn unstamped_at_prepare(&self) -> bool {
        self.unstamped_at_prepare
    }
    /// Whether `program` is the file this admission checked. Without settings
    /// approval any file may start, so there is none to compare with.
    pub(crate) fn admits(&self, program: &crate::spawn_authority::CapturedProgram) -> bool {
        self.authority.is_none()
            || self.launch.as_ref().is_some_and(|launch| {
                launch.image == program.identity
                    && launch.executable_value().is_ok_and(|value| {
                        value["raw"]
                            .as_str()
                            .and_then(|raw| raw.strip_prefix("sha256:"))
                            == Some(&program.hex_digest())
                    })
            })
    }
    pub(crate) fn registration_declaration(&self, module: &str) -> Option<String> {
        self.authority.as_ref().map(|authority| {
            super::super::registration::declaration(&authority.snapshot, module).into()
        })
    }
    pub(crate) fn approved_base(&self) -> Option<&Digest> {
        self.authority
            .as_ref()
            .map(|authority| &authority.program_base)
    }
}

/// A store that can't be read or written for a moment, for example on a full
/// disk, delays a start and doesn't fail it.
fn start_later(module: &str, error: GateError) -> GateError {
    if error.code != "config_store_io" {
        return error;
    }
    tracing::warn!(module_id = %module, detail = %error.detail, "the module's start waits for the approved store");
    GateError::new("config_delivery_deferred", error.detail)
}

fn approved_command(authority: &ModuleAdmission) -> Result<&ModuleSpec> {
    authority
        .command
        .as_ref()
        .ok_or_else(|| GateError::new("config_gated", "approved launch command is unavailable"))
}

impl RuntimeOwner {
    /// Only a committed, still-pending unstamp may stage enabled state while held.
    pub(crate) fn can_stage_unstamp_enable(&self) -> bool {
        self.published
            .read()
            .map(|cache| cache.unstamp_exit_pending)
            .unwrap_or(false)
    }
    /// A committed unstamp permits its definition reconciliation while the
    /// separate recovery admission hold still prevents every child spawn.
    pub(crate) fn file_configuration_is_gated(&self, module: &str) -> bool {
        self.published
            .read()
            .map(|cache| {
                !cache.file_authoritative
                    && match cache.state {
                        StoreState::Stamped => cache.modules.contains_key(module),
                        _ => true,
                    }
            })
            .unwrap_or(true)
    }
    pub(crate) fn observe_supervisor_configured_ids(
        &self,
        ids: Option<&std::collections::HashSet<String>>,
        source: std::sync::Weak<Mutex<std::collections::HashSet<String>>>,
    ) {
        *self
            .configured_modules
            .write()
            .unwrap_or_else(|p| p.into_inner()) = ids.map(|ids| ConfiguredModuleSnapshot {
            ids: ids.clone(),
            source,
        });
    }

    pub(crate) fn module_is_gated(&self, module: &str) -> bool {
        if self.inner.is_poisoned() {
            return true;
        }
        {
            let Ok(cache) = self.published.read() else {
                return true;
            };
            match cache.state {
                StoreState::Unstamped => return false,
                StoreState::Stamped if !cache.modules.contains_key(module) => {}
                _ => return true,
            }
        }
        self.configured_modules
            .read()
            .map(|snapshot| {
                snapshot.as_ref().is_none_or(|snapshot| {
                    snapshot
                        .source
                        .upgrade()
                        .is_none_or(|source| source.is_poisoned())
                        || snapshot.ids.contains(module)
                })
            })
            .unwrap_or(true)
    }

    pub(crate) fn with_legacy_nonce_authority<T>(
        &self,
        module: &str,
        commit: impl FnOnce() -> T,
    ) -> std::result::Result<Option<T>, ()> {
        // Stamping takes this same owner mutex and publishes admission before
        // releasing it. Keep it through the syscall-free accounting mutation,
        // without an OwnerGuard whose drop would wake the delivery worker.
        let _state = self.inner.try_lock().map_err(|_| ())?;
        Ok((!self.module_is_gated(module)).then(commit))
    }
    pub(crate) fn checked_admission_hold(&self, module: Option<&str>) -> Result<()> {
        {
            let mut state = self.lock()?;
            state.check_authority_for_read()?;
        }
        match module {
            Some(module) => self.check_start(module),
            None => {
                if self
                    .published
                    .read()
                    .is_ok_and(|cache| cache.state == StoreState::Stamped)
                {
                    let _ = self.status();
                }
                self.check_rescan_hold()
            }
        }
    }
    pub(crate) fn take_admission_transitions(&self) -> Result<(Vec<String>, Vec<String>)> {
        let mut state = self.lock()?;
        if state.admission_holds.is_empty() && state.admission_releases.is_empty() {
            // Nothing to take: leave the owner unchanged.
            return Ok((Vec::new(), Vec::new()));
        }
        Ok((
            std::mem::take(&mut state.admission_holds),
            std::mem::take(&mut state.admission_releases),
        ))
    }
    #[cfg(all(test, unix))]
    pub(crate) fn set_spawn_exec_hook_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        *self.spawn_exec_hook.lock().unwrap() = Some(Box::new(hook));
    }
    #[cfg(test)]
    pub(crate) fn before_spawn_exec_for_test(&self) {
        let hook = self.spawn_exec_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }
    pub(crate) fn exit_is_held(&self, module: &str) -> bool {
        self.published
            .read()
            .map(|cache| {
                matches!(
                    cache.state,
                    StoreState::StoreMissing | StoreState::StoreUnverified
                ) || cache.modules.get(module).is_some_and(|authority| {
                    authority.held
                        || (!authority.starts_after_failure && cache.fenced.contains(module))
                })
            })
            .unwrap_or(true)
    }
    /// The approval under which `module` may start, if its program passes.
    fn start_authority(&self, module: &str) -> Result<Option<ModuleAdmission>> {
        let state = self.lock()?;
        let cache = AdmissionCache::from_state(&state);
        Ok(cache.start_decision(module).ok().flatten().cloned())
    }

    /// Whether a start of `module` would be held now. Its program file is read
    /// for this, because it may have been replaced since the last start, and a
    /// refusal ends when its reason is gone. Ask this before stopping anything:
    /// a module that runs then keeps running when its file would be refused.
    pub(crate) fn check_start(&self, module: &str) -> Result<()> {
        let Some(authority) = self.start_authority(module)? else {
            return self.check_module_hold(module);
        };
        let spec = approved_command(&authority)?.clone();
        self.capture_spawn_program(&spec, Some(authority), Capture::Check, false)
            .map(|_| ())
            .map_err(|error| {
                if error.code == "program_refused" {
                    GateError::new("config_gated", error.detail)
                } else {
                    error
                }
            })
    }

    /// End the refusal of `module`'s program if its file is fine again. The
    /// supervisor asks when a running child exits: an old refusal, for example
    /// of a file that has been replaced since, must not keep the module down.
    pub(crate) fn end_refusal_if_resolved(&self, module: &str) -> Result<()> {
        if let Some(authority) = self
            .start_authority(module)?
            .filter(|authority| authority.refused.is_some())
        {
            let spec = approved_command(&authority)?.clone();
            self.capture_spawn_program(
                &spec,
                Some(authority),
                Capture::Spawn(&Default::default()),
                false,
            )?;
        }
        Ok(())
    }

    fn refuse_program(
        &self,
        module: &str,
        base: &Digest,
        inputs: &BTreeMap<InputKey, CapturedInput>,
        reason: StoppedReason,
    ) -> Result<bool> {
        let identity = subc_config::raw_digest(
            &serde_json::to_vec(&inputs.iter().collect::<Vec<_>>()).map_err(GateError::invalid)?,
        );
        self.record_refusal(module, base, identity, reason)
    }

    /// Record a program that passed the check before the start and failed one
    /// after it.
    pub(crate) fn record_program_refusal(
        &self,
        module: &str,
        checked_base: &Digest,
        identity: Digest,
    ) -> Result<bool> {
        self.record_refusal(module, checked_base, identity, program_changed(module))
    }

    /// Record a start that ended with the refusal `detail` after the program
    /// had passed the check. Apart from a missing signature, which only the
    /// start looks for, the file changed in between.
    pub(crate) fn record_start_refusal(
        &self,
        module: &str,
        checked_base: &Digest,
        detail: &str,
        program: &Path,
    ) -> Result<bool> {
        let reason = if detail == program::NOT_SIGNED {
            unusable_program(detail, program)
        } else {
            program_changed(module)
        };
        let identity = subc_config::raw_digest(detail.as_bytes());
        self.record_refusal(module, checked_base, identity, reason)
    }

    fn record_refusal(
        &self,
        module: &str,
        checked_base: &Digest,
        identity: Digest,
        reason: StoppedReason,
    ) -> Result<bool> {
        let mut state = self.lock()?;
        let base = AdmissionCache::from_state(&state)
            .modules
            .get(module)
            .map(|authority| authority.program_base.clone());
        if let Some(base) = base.filter(|current| current == checked_base) {
            state.refused_programs.insert(
                module.to_owned(),
                RefusedProgram {
                    base: base.clone(),
                    reason,
                },
            );
            let held_modules = AdmissionCache::from_state(&state)
                .held_modules()
                .into_iter()
                .collect();
            state
                .store
                .record_program_refusal(module, base, identity, &held_modules)?;
            return Ok(true);
        }
        Ok(false)
    }
    /// The module's program is the approved one: earlier refusals are over.
    fn forget_refusals(&self, module: &str) -> Result<()> {
        let mut state = self.lock()?;
        if state.refused_programs.contains_key(module) {
            state.refused_programs.remove(module);
        }
        state.store_update(|store| {
            let before = store.publication_sequence();
            store.clear_program_refusals(module)?;
            Ok::<_, crate::config_store::StoreError>(store.publication_sequence() != before)
        })?;
        Ok(())
    }

    /// Run before taking a module gate; hashing and integrity checks may block.
    pub(crate) fn prepare_spawn(&self, spec: &ModuleSpec) -> Result<SpawnAdmission> {
        self.prepare_with_reads(spec, true, &Default::default())
    }

    /// [`Self::prepare_spawn`] for a start that is tried again when it is put
    /// off. `wait` is for a thread that may block: the start then waits for the
    /// owner.
    pub(crate) fn prepare_start(&self, spec: &ModuleSpec, wait: bool) -> Result<SpawnAdmission> {
        self.prepare_with_reads(spec, wait, &self.program_reads(&spec.module_id))
    }

    fn prepare_with_reads(
        &self,
        spec: &ModuleSpec,
        wait: bool,
        reads: &crate::config_gate::capture::ProgramReads,
    ) -> Result<SpawnAdmission> {
        let (authority, unstamped_at_prepare, proxy) = {
            let mut state = self.lock_for_start(wait)?;
            // Store recovery is a launch hold released by the recovery worker.
            // A failed program capture or refusal write is not such a hold.
            if let Err(error) = state.check_authority_for_read() {
                if AdmissionCache::from_state(&state).is_recovering() {
                    return Err(GateError::new("config_gated", error.detail));
                }
                return Err(start_later(&spec.module_id, error));
            }
            // Setup or a person can have changed the file since the last poll.
            self.reread_unstamped_daemon_settings(&mut state);
            state.with_checked_admission(|cache| {
                Ok::<_, GateError>((
                    cache.start_decision(&spec.module_id)?.cloned(),
                    cache.state == StoreState::Unstamped,
                    super::super::daemon_settings::proxy(state.gate.daemon_view.as_ref()),
                ))
            })?
        };
        let mut admission = self
            .capture_spawn_program(spec, authority, Capture::Spawn(reads), unstamped_at_prepare)
            .map_err(|error| start_later(&spec.module_id, error))?;
        admission.proxy = proxy;
        Ok(admission)
    }

    /// Say in the log which proxy modules get at their start, once for each change.
    pub(crate) fn log_module_proxy(&self, module: &str, proxy: Option<&ProxySetting>) {
        let Ok(mut logged) = self.logged_proxy.lock() else {
            return;
        };
        if logged.as_ref() == proxy {
            return;
        }
        match proxy {
            Some(proxy) => tracing::info!(module_id = %module, address = %proxy.address(),
                no_proxy = %proxy.no_proxy(),
                "modules get the proxy from the service's settings at their start"),
            None => tracing::info!(module_id = %module,
                "modules get no proxy from the service's settings any more"),
        }
        *logged = proxy.cloned();
    }

    pub(crate) fn prepare_manifest_probe(&self, spec: &ModuleSpec) -> Result<SpawnAdmission> {
        let authority = {
            let state = self.inner.try_lock().map_err(|_| {
                GateError::new(
                    "config_delivery_deferred",
                    "configuration publication is busy",
                )
            })?;
            state.store.check_for_manifest_probe()?;
            AdmissionCache::from_state(&state)
                .decision(&spec.module_id)?
                .cloned()
        };
        self.capture_spawn_program(spec, authority, Capture::Probe, false)
    }

    fn capture_spawn_program(
        &self,
        spec: &ModuleSpec,
        authority: Option<ModuleAdmission>,
        capture: Capture<'_>,
        unstamped_at_prepare: bool,
    ) -> Result<SpawnAdmission> {
        let starts = matches!(capture, Capture::Spawn(_));
        let mut admitted = None;
        let launch = if let Some(authority) = &authority {
            let entry = authority
                .snapshot
                .inputs
                .get(&InputKey::Entry(spec.module_id.clone()))
                .and_then(|input| match &input.value {
                    subc_config::RecordedValue::Value { value } => Some(value),
                    _ => None,
                })
                .ok_or_else(|| {
                    GateError::new("config_gated", "approved module entry is missing")
                })?;
            let covered = program::program_files(entry)?;
            let command = approved_command(authority)?;
            let approved = authority.snapshot.programs(&spec.module_id);
            let captured = match capture {
                Capture::Spawn(reads) => program::capture_for_start(command, &covered, reads),
                _ => program::capture(command, &covered),
            };
            let launch = match captured {
                Ok(launch) => launch,
                Err(error) => {
                    if program::definite_program_change(&approved) {
                        let reason = unusable_program(&error.detail, &command.program);
                        if starts
                            && !self.record_refusal(
                                &spec.module_id,
                                &authority.program_base,
                                subc_config::raw_digest(error.detail.as_bytes()),
                                reason.clone(),
                            )?
                        {
                            return Err(GateError::new(
                                "config_delivery_deferred",
                                "program approval changed during capture",
                            ));
                        }
                        tracing::warn!(module_id = %spec.module_id, detail = %error.detail, "program refused");
                        return Err(GateError::new("program_refused", reason.message));
                    }
                    return Err(GateError::new("config_delivery_deferred", error.detail));
                }
            };
            if !release_rule::unchanged(&approved, &launch.inputs) {
                let module = &spec.module_id;
                let base = &authority.program_base;
                let refused = match capture {
                    Capture::Probe => Some(release_rule::needs_approval(module)),
                    Capture::Check => self.check_release(module, &approved, &launch.inputs)?,
                    // The files checked here are open in `launch`, which is
                    // compared once more with what starts.
                    Capture::Spawn(_) => {
                        match self.admit_release(module, base, &approved, &launch.inputs)? {
                            Ok(admission) => {
                                admitted = Some(admission);
                                None
                            }
                            Err(refused) => Some(refused),
                        }
                    }
                };
                if let Some(reason) = refused {
                    let message = reason.message.clone();
                    if starts && !self.refuse_program(module, base, &launch.inputs, reason)? {
                        return Err(GateError::new(
                            "config_delivery_deferred",
                            "program approval changed during capture",
                        ));
                    }
                    return Err(GateError::new("program_refused", message));
                }
            }
            if starts && (authority.refused.is_some() || authority.recorded_refusal) {
                self.forget_refusals(&spec.module_id)?;
            }
            Some(launch)
        } else {
            None
        };
        Ok(SpawnAdmission {
            authority: admitted.or(authority),
            launch,
            unstamped_at_prepare,
            proxy: None,
        })
    }

    pub(crate) fn approved_script(
        &self,
        module: &str,
        path: &std::path::Path,
    ) -> Option<CapturedInput> {
        self.published
            .read()
            .ok()?
            .admission
            .modules
            .get(module)?
            .snapshot
            .inputs
            .get(&InputKey::Program {
                module: module.into(),
                path: path.to_string_lossy().into_owned(),
            })
            .cloned()
    }

    /// Called under exactly one module gate. Only the verified memory copy is read.
    pub(crate) fn check_spawn(&self, module: &str, admission: &SpawnAdmission) -> Result<()> {
        let cache = self
            .published
            .read()
            .map_err(|_| GateError::new("config_gated", "admission authority is unavailable"))?;
        let current = cache.decision(module)?;
        let witness = |authority: &ModuleAdmission| {
            (
                authority.program_base.clone(),
                authority.generation,
                authority.evidence.clone(),
                authority.approved_declarations.clone(),
            )
        };
        if current.map(witness) != admission.authority.as_ref().map(witness) {
            return Err(GateError::new(
                "config_delivery_deferred",
                "configuration changed during spawn preparation",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_module_hold(&self, module: &str) -> Result<()> {
        self.published
            .read()
            .map_err(|_| GateError::new("config_gated", "admission authority is unavailable"))?
            .decision(module)
            .map(|_| ())
    }

    pub(crate) fn has_recorded_admission_hold(&self, module: &str) -> bool {
        !self.inner.is_poisoned()
            && self.published.read().is_ok_and(|view| {
                view.admission.is_recovering()
                    || view
                        .admission
                        .held_modules()
                        .iter()
                        .any(|held| held == module)
            })
    }

    pub(crate) fn with_recorded_admission_hold<T>(
        &self,
        module: &str,
        program_base: Option<&Digest>,
        park: impl FnOnce(Option<String>) -> T,
    ) -> Result<Option<T>> {
        if self.inner.is_poisoned() {
            return Err(GateError::new(
                "config_unavailable",
                "configuration owner is poisoned",
            ));
        }
        let view = self.published.read().map_err(|_| {
            GateError::new(
                "config_unavailable",
                "configuration publication is poisoned",
            )
        })?;
        if program_base.is_some_and(|expected| {
            view.admission
                .modules
                .get(module)
                .is_none_or(|current| &current.program_base != expected)
        }) {
            return Ok(None);
        }
        if !view.admission.is_recovering()
            && !view.admission.fenced.contains(module)
            && !view
                .admission
                .held_modules()
                .iter()
                .any(|held| held == module)
        {
            return Ok(None);
        }
        let refusal = view
            .decision(module)
            .err()
            .filter(|error| error.code == subc_control::REGISTRATION_CHANNEL_UNSUPPORTED)
            .map(|error| error.code);
        // Pin the current recorded hold through the park. A child's content
        // refusal is eligible only while that same program remains approved.
        // A child's exit blocks replacement starts until the worker records which
        // configuration generation failed; completing that record queues release.
        Ok(Some(park(refusal)))
    }

    #[cfg(test)]
    pub(crate) fn pause_before_config_park_for_test(&self) {
        let hook = self.config_park_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn check_rescan_hold(&self) -> Result<()> {
        let cache = self
            .published
            .read()
            .map_err(|_| GateError::new("config_gated", "admission authority is unavailable"))?;
        if matches!(
            cache.state,
            StoreState::StoreMissing | StoreState::StoreUnverified
        ) {
            return Err(GateError::new(
                "config_gated",
                "configuration store is in recovery",
            ));
        }
        if cache.state == StoreState::Stamped {
            return Err(GateError::new(
                "config_gated",
                "stamped configuration changes require plan and apply, not rescan",
            ));
        }
        Ok(())
    }
}
