//! Which running processes may go on when Settings protection is turned on.
//!
//! A process that the service started without protection may be anything: its
//! program was never compared with an approved one. So it's stopped and started
//! again, unless a start under the new approval would give exactly the same
//! process. Two parties know parts of that:
//!
//! - This owner knows the bytes that are approved, which release a process was
//!   proven to run at its launch, and which settings it was given. It judges
//!   them under the lock that publishes the approval, about the very capture
//!   that is approved, and keeps the result here.
//! - The supervisor knows what it started the process with, and how the process
//!   registered. See `supervise/take_over.rs`.
//!
//! Nothing here comes from what the process says about itself, and every doubt
//! leads to the restart.

use std::sync::{Arc, Weak};

use super::admission::SpawnAdmission;
use super::*;
use crate::config_gate::{
    apply::Transition, program::ProgramLaunch, review::expected_fields, CapturedInput, InputKey,
};
use crate::spawn_authority::{CapturedProgram, SpawnAuthorityRecord};

/// What an approval found out about the running process of one module.
pub(super) struct RunningStart {
    /// The connection whose settings were compared with the approved ones.
    /// `None` when the module never declared settings.
    connection: Option<ConnectionId>,
    /// The digest of the settings that were compared.
    given: Option<[u8; 32]>,
    /// The process proven to run the approved program, and that program.
    release: Option<(Weak<SpawnAuthorityRecord>, CapturedProgram)>,
}

/// The process that the supervisor asks about.
#[derive(Clone)]
pub(crate) struct RunningProcess {
    pub(crate) module: String,
    pub(crate) connection: ConnectionId,
    pub(crate) authority: Arc<SpawnAuthorityRecord>,
    /// The process was started under an earlier approval of the same program
    /// files, and its running image was checked then. That is as good a proof
    /// as the one of a release.
    pub(crate) checked_before: bool,
    /// For a process that an in-place upgrade handed over: the digest of the
    /// settings that it was given first. This service only saw what the process
    /// read after the upgrade.
    pub(crate) handed_over: Option<Option<[u8; 32]>>,
}

/// The settings in `view`, without where they come from.
fn settings_digest(view: &subc_protocol::config::ConfigView) -> Option<[u8; 32]> {
    use sha2::Digest as _;
    let settings = subc_config::canonical_json(&view.effective).ok()?;
    Some(sha2::Sha256::digest(settings).into())
}

impl RuntimeOwner {
    /// The digest of the settings that the process on `connection` was given
    /// first, for the next service.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn first_settings(&self, connection: ConnectionId) -> Result<Option<[u8; 32]>> {
        let state = self.lock()?;
        Ok(state
            .delivery
            .first_view(connection)
            .and_then(settings_digest))
    }

    /// Compare the running processes with what is about to be approved. The
    /// caller holds the lock that publishes `approved`.
    pub(super) fn judge_running(
        &self,
        state: &mut OwnerState,
        approved: &CapturedConfiguration,
    ) -> BTreeMap<String, RunningStart> {
        let mut programs: BTreeMap<&str, Vec<&CapturedInput>> = BTreeMap::new();
        for (key, input) in &approved.diagnostic.inputs {
            if let InputKey::Program { module, .. } = key {
                programs.entry(module.as_str()).or_default().push(input);
            }
        }
        let records = state.delivery.mark_records();
        programs
            .into_iter()
            .filter(|(module, _)| settings_fit(state, approved, module))
            .map(|(module, inputs)| {
                let connection = state.active_declarations.get(module).copied();
                let start = RunningStart {
                    connection,
                    given: connection
                        .and_then(|connection| state.delivery.first_view(connection))
                        .and_then(settings_digest),
                    release: approved_release(&records, module, &inputs),
                };
                (module.to_owned(), start)
            })
            .collect()
    }

    /// Whether the approval found that `process` runs what is approved, with
    /// settings that need no start.
    pub(crate) fn judged_running(&self, process: &RunningProcess) -> Result<bool> {
        let state = self.lock()?;
        Ok(state
            .take_over
            .get(&process.module)
            .is_some_and(|start| start.is(process)))
    }

    /// Whether the file that a start would run now is the one that `process`
    /// runs, and not another file with the same bytes.
    pub(crate) fn runs_approved_file(
        &self,
        process: &RunningProcess,
        launch: &ProgramLaunch,
    ) -> Result<bool> {
        let state = self.lock()?;
        Ok(process.checked_before
            || state
                .take_over
                .get(&process.module)
                .and_then(|start| start.release.as_ref())
                .is_some_and(|(_, program)| {
                    program.identity == launch.image
                        && launch.executable_value().is_ok_and(|value| {
                            value["raw"]
                                .as_str()
                                .and_then(|raw| raw.strip_prefix("sha256:"))
                                == Some(&program.hex_digest())
                        })
                }))
    }

    /// Record `process` as started under `admission`, which the caller got for
    /// a start of the module now. `None` when the approval's evidence is about
    /// another process, or its release was withdrawn in the meantime. The
    /// caller holds the module's gate.
    pub(crate) fn take_over(
        &self,
        process: &RunningProcess,
        admission: &SpawnAdmission,
        register: Duration,
        health: Duration,
    ) -> Result<Option<DeliverySpawn>> {
        let mut state = self.lock()?;
        self.check_spawn(&process.module, admission)?;
        let fits = admission.gated()
            && state.store.loaded_admission_state().0 == StoreState::Stamped
            && state
                .take_over
                .get(&process.module)
                .is_some_and(|start| start.is(process));
        if !fits || process.authority.record_admission(false) {
            return Ok(None);
        }
        state.take_over.remove(&process.module);
        state
            .delivery
            .taken_over(process, admission, register, health)
            .map(Some)
    }
}

impl RunningStart {
    fn is(&self, process: &RunningProcess) -> bool {
        self.connection
            .is_none_or(|connection| connection == process.connection)
            && process.handed_over.is_none_or(|first| first == self.given)
            && (process.checked_before
                || self
                    .release
                    .as_ref()
                    .is_some_and(|(record, _)| std::ptr::eq(record.as_ptr(), &*process.authority)))
    }
}

/// The running process of `module` that was proven to run the approved program.
fn approved_release(
    records: &[(Arc<SpawnAuthorityRecord>, delivery::MarkAdmission)],
    module: &str,
    inputs: &[&CapturedInput],
) -> Option<(Weak<SpawnAuthorityRecord>, CapturedProgram)> {
    // A process may have read its other program files before they were
    // replaced. Nobody can say that afterwards.
    let [program] = inputs else {
        return None;
    };
    let approved_sha256 = program.program_member("raw")?.strip_prefix("sha256:")?;
    records
        .iter()
        .filter(|(record, _)| record.module_id() == module)
        .find_map(|(record, _)| Some((Arc::downgrade(record), record.proven_release()?)))
        .filter(|(_, program)| program.hex_digest() == approved_sha256)
}

/// Whether everything that `module` reads only at its start is as approved. A
/// difference in the other settings is delivered to the running process like
/// any later change.
fn settings_fit(state: &OwnerState, approved: &CapturedConfiguration, module: &str) -> bool {
    let captured = approved.modules.get(module);
    let Some(connection) = state.active_declarations.get(module) else {
        return captured.is_none();
    };
    let Some((given, captured)) = state.delivery.first_view(*connection).zip(captured) else {
        return false;
    };
    expected_fields(
        module,
        &captured.schema,
        Some(given),
        Some(&captured.schema),
        &captured.view,
    )
    .is_ok_and(|fields| {
        fields.values().all(|field| {
            Transition::from_apply(field.apply)
                .is_ok_and(|transition| transition == Transition::Live)
        })
    })
}
