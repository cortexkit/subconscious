//! `config.plan_program`: a plan that approves the program files of one module
//! as they are now, and nothing else. Everything else in it is what is approved
//! already, so changed settings files and other modules' programs keep waiting.

use super::release_rule::{judge, kept_lists, unchanged, updated_records};
use super::*;
use crate::config_gate::{program, GateSnapshot, InputKey};
use crate::program_place::Files;

fn unknown_module(module: &str) -> GateError {
    GateError::new(
        "unknown_module",
        format!("No module called {module} is approved on this computer."),
    )
}

/// Why the program files can't be read, in words for a person.
fn unreadable(error: GateError) -> GateError {
    let message = match (error.code.as_str(), error.detail.as_str()) {
        ("plan_stale", _) => "The program file changed while it was being read. Try again.",
        (_, program::IS_SCRIPT) => {
            "This module's program is a script. It can't be approved, because CortexKit can't make sure that it stays the approved one."
        }
        _ => "CortexKit can't read this module's program file, so it can't be approved. Check that the file is there.",
    };
    tracing::info!(code = %error.code, detail = %error.detail, "a module's program files can't be read for an approval");
    GateError::new(&error.code, message)
}

impl RuntimeOwner {
    pub(crate) fn prepare_program_plan(&self, module: &str) -> Result<PreparedPlan> {
        // Verify the lists before taking the lock.
        let lists = kept_lists();
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        if state.store.loaded_admission_state().0 != StoreState::Stamped {
            return Err(GateError::new(
                "not_stamped",
                "Settings protection is off on this computer, so there is nothing to approve.",
            ));
        }
        state.store.ensure_history_writable()?;
        let mut candidate = self.capture_module_programs(&state, module)?;
        let actual = candidate.diagnostic.programs(module);
        let (_, body) = state.store.loaded_admission_state();
        let approved = GateSnapshot::from_store(&body.approved)?.programs(module);
        // What a start is compared with can differ from the newest approval,
        // for example while that one waits for a restart of the service.
        let started = admission::AdmissionCache::from_state(&state).approved_programs(module);
        let records = updated_records(body, &lists, Some(module));
        if unchanged(&approved, &actual)
            || unchanged(&started, &actual)
            || judge(
                &lists,
                &records,
                module,
                &started,
                &actual,
                Files::Installed,
            )
            .is_ok()
        {
            return Err(GateError::new(
                "nothing_to_approve",
                "The program files of this module don't need an approval. They are the approved ones, or a CortexKit release that starts without a question.",
            ));
        }
        let touched_modules = BTreeSet::from([module.to_owned()]);
        let active_generations = body
            .versions
            .iter()
            .filter(|(tuple, _)| tuple.module == module)
            .map(|(tuple, versions)| (tuple.clone(), versions.active))
            .collect();
        Ok(PreparedPlan {
            edits: None,
            projects: None,
            project_capture: None,
            settings_users: None,
            programs: program_rows::ProgramRows {
                module: Some(module.to_owned()),
                before: approved,
                ..Default::default()
            },
            module_names: BTreeMap::new(),
            standard: None,
            evidence: None,
            bases: BTreeMap::new(),
            base_schemas: BTreeMap::new(),
            kind: PlanKind::Change,
            review_modules: BTreeSet::new(),
            rereview_modules: BTreeSet::new(),
            base_revision: body.base_revision,
            active_generations,
            read_set: candidate.diagnostic.read_set(&touched_modules)?,
            touched_modules,
            program_keys: Vec::new(),
            observed_handles: candidate.take_handles(),
            candidate,
        })
    }

    /// The approved configuration with the program files that the approved
    /// start command of `module` names, as they are now.
    pub(super) fn capture_module_programs(
        &self,
        state: &OwnerState,
        module: &str,
    ) -> Result<CapturedConfiguration> {
        let (_, body) = state.store.loaded_admission_state();
        let approved = GateSnapshot::from_store(&body.approved)?;
        let delivery = body
            .generations
            .get(&placement::last_approved_generation(body))
            .and_then(|entry| entry.delivery.as_ref())
            .ok_or_else(|| {
                GateError::new(
                    "config_unavailable",
                    "CortexKit can't read the approved settings of this computer.",
                )
            })?;
        let mut captured = self
            .capturer
            .capture_approved_settings(&approved, delivery)?;
        let spec = captured
            .daemon
            .bytes
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|doc| {
                crate::daemon_config::parse_with_activity(doc, &captured.daemon.path).ok()
            })
            .and_then(|(config, _)| {
                config
                    .modules
                    .into_iter()
                    .find(|configured| configured.module_id == module)
            })
            .map(|configured| configured.module_spec())
            .ok_or_else(|| unknown_module(module))?;
        let covered = match approved.inputs.get(&InputKey::Entry(module.to_owned())) {
            Some(super::super::CapturedInput {
                value: subc_config::RecordedValue::Value { value },
                ..
            }) => program::program_files(value).map_err(unreadable)?,
            _ => return Err(unknown_module(module)),
        };
        let launch = program::capture_known(&spec, &covered).map_err(unreadable)?;
        captured.replace_programs(module, launch);
        Ok(captured)
    }
}
