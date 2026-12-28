use super::{SuperviseError, SupervisorHandle};
use crate::causes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldReason {
    Restoring,
    RestoreRecordLost,
    CopiedComputer,
    ReplacedComputer,
}

impl HoldReason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Restoring => subc_protocol::restore::RESTORING,
            Self::RestoreRecordLost => crate::restore::RECORD_LOST,
            Self::CopiedComputer => subc_control::machine::COPIED_COMPUTER,
            Self::ReplacedComputer => subc_control::machine::REPLACED_COMPUTER,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Restoring => "The module is stopped while its data is being restored.",
            Self::RestoreRecordLost => {
                "CortexKit has lost the record of a restore that did not finish."
            }
            Self::CopiedComputer => causes::COPIED_COMPUTER_MESSAGE,
            Self::ReplacedComputer => causes::REPLACED_COMPUTER_MESSAGE,
        }
    }

    pub(crate) fn supervisor_message(self) -> &'static str {
        match self {
            Self::Restoring => "It is stopped while its data is being restored.",
            _ => self.message(),
        }
    }

    pub(crate) fn supervisor_state(self) -> &'static str {
        match self {
            Self::Restoring => subc_protocol::restore::RESTORING,
            _ => "stopped",
        }
    }

    pub(crate) fn catalog_state(self) -> subc_control::CatalogState {
        match self {
            // A variant of its own would break programs that match on every state.
            Self::Restoring => {
                subc_control::CatalogState::Unknown(subc_protocol::restore::RESTORING.into())
            }
            _ => subc_control::CatalogState::Stopped,
        }
    }

    pub(crate) fn cause(self, module: &str) -> cortexkit_causes::Cause {
        match self {
            Self::Restoring | Self::RestoreRecordLost => causes::module(
                causes::PART_COMING_BACK,
                module,
                crate::cortexkit_modules::display_name(module),
            ),
            Self::CopiedComputer => causes::new(causes::COPIED_COMPUTER),
            Self::ReplacedComputer => causes::new(causes::REPLACED_COMPUTER),
        }
    }

    fn spawn_error(self, module: &str) -> SuperviseError {
        SuperviseError::ConfigHeld {
            module_id: module.into(),
            code: self.code().into(),
            detail: self.message().into(),
        }
    }
}

impl SupervisorHandle {
    pub(crate) fn module_hold(&self, module: &str) -> Option<HoldReason> {
        self.module_hold_with(
            module,
            self.machine_copy.as_ref().and_then(|copy| copy.hold()),
        )
    }

    fn module_hold_with(&self, module: &str, machine: Option<HoldReason>) -> Option<HoldReason> {
        machine.or_else(|| {
            self.gate_runtime
                .lock()
                .ok()
                .and_then(|owner| owner.as_ref().and_then(std::sync::Weak::upgrade))
                .and_then(|owner| {
                    if owner.restore.held(module) {
                        Some(HoldReason::Restoring)
                    } else if owner.restore.orphan(module).is_some() {
                        Some(HoldReason::RestoreRecordLost)
                    } else {
                        None
                    }
                })
        })
    }

    pub(super) fn check_module_start(
        &self,
        module: &str,
        machine: Option<HoldReason>,
    ) -> Result<(), SuperviseError> {
        match self.module_hold_with(module, machine) {
            Some(hold) => Err(hold.spawn_error(module)),
            None => Ok(()),
        }
    }
}
