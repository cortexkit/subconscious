//! Preserve a person's stop across installation and recovery.

use std::path::Path;

use crate::stack;

use super::runtime::{self, login_start, CommandRunner, RuntimePaths, RuntimePlatform};

pub const NEXT_START: &str = "The new version runs at the next ck stack start.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Starter {
    CliUpgrade,
    CliUndo,
    AppUpgrade,
    AppUndo,
    FleetPlacement,
    RegistrationRecovery,
    ActivationRecovery,
}

impl Starter {
    pub const ALL: [Self; 7] = [
        Self::CliUpgrade,
        Self::CliUndo,
        Self::AppUpgrade,
        Self::AppUndo,
        Self::FleetPlacement,
        Self::RegistrationRecovery,
        Self::ActivationRecovery,
    ];
}

/// A decision made before authorization or replacement. A service-manager
/// query after the installer stops its daemon cannot reveal the person's intent.
#[derive(Clone, Copy, Debug)]
pub struct Decision {
    running: bool,
    stopped_by_person: Option<bool>,
    login_start: login_start::State,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Lifecycle {
    #[default]
    Normal,
    LeaveStopped(login_start::State),
    RestartPreserving(login_start::State),
}

impl Lifecycle {
    pub(super) fn person_stopped(self) -> bool {
        matches!(self, Self::LeaveStopped(_))
    }

    pub(super) fn registration_login(self) -> Option<login_start::State> {
        match self {
            Self::Normal => None,
            Self::LeaveStopped(login) | Self::RestartPreserving(login) => Some(login),
        }
    }
}

impl Decision {
    pub(super) fn before_upgrade(
        root: &Path,
        platform: RuntimePlatform,
        paths: &RuntimePaths,
        runner: &mut dyn CommandRunner,
    ) -> Result<Self, String> {
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_UPGRADE_INITIAL_RUNNING").is_some() {
            // Fixtures exercising later upgrade stages can supply their initial
            // running state instead of querying the host's real service manager.
            return Ok(Self::from_observations(
                true,
                Some(false),
                login_start::State::On,
            ));
        }
        Self::read(root, platform, paths, runner)
    }

    /// Fails, with a sentence for the person, when the service manager doesn't
    /// say whether the service runs. That isn't a stop by the person: the service
    /// can be running with its old modules, and a command that takes it for
    /// stopped would replace the programs, restart nothing and say "Done".
    pub(crate) fn read(
        root: &Path,
        platform: RuntimePlatform,
        paths: &RuntimePaths,
        runner: &mut dyn CommandRunner,
    ) -> Result<Self, String> {
        let (manager, marker) = stack::observe_manager_and_marker(platform, runner, root);
        let running = match manager {
            Ok(job) => job.live(),
            // Task Scheduler has answered: a task that isn't there doesn't run.
            Err(_) if platform == RuntimePlatform::Windows && no_task(runner) => false,
            Err(error) => return Err(runtime::user_manager::unanswered(&error)),
        };
        let login_start = login_start::read(platform, paths, runner);
        Ok(Self::from_observations(
            running,
            marker.stopped_by_person(),
            login_start,
        ))
    }

    fn from_observations(
        running: bool,
        stopped_by_person: Option<bool>,
        login_start: login_start::State,
    ) -> Self {
        Self {
            running,
            stopped_by_person,
            login_start,
        }
    }

    pub fn person_stopped(self) -> bool {
        !self.running
            && (self.stopped_by_person != Some(false) || self.login_start != login_start::State::On)
    }

    pub(super) fn is_running(self) -> bool {
        self.running
    }

    pub(super) fn lifecycle(self) -> Lifecycle {
        if self.person_stopped() {
            Lifecycle::LeaveStopped(self.login_start)
        } else if self.running && self.login_start != login_start::State::On {
            Lifecycle::RestartPreserving(self.login_start)
        } else {
            Lifecycle::Normal
        }
    }

    pub(super) fn start_for_preflight(
        self,
        platform: RuntimePlatform,
        paths: &RuntimePaths,
        runner: &mut impl CommandRunner,
        run: Option<&super::update_run::UpdateRun>,
    ) -> Result<(), String> {
        if self.person_stopped() {
            return Err(NEXT_START.into());
        }
        runtime::start_installed_for_update(platform, paths, runner, run)
    }
}

fn no_task(runner: &mut dyn CommandRunner) -> bool {
    runtime::windows_task_state(runner) == Ok(runtime::WindowsTaskState::Missing)
}

pub(crate) fn current(root: &Path) -> Result<Decision, String> {
    let platform = RuntimePlatform::current();
    let paths = runtime::session_runtime_paths(platform, &root.join("bin"), &super::user_home()?)?;
    Decision::read(root, platform, &paths, &mut runtime::SystemCommandRunner)
}

#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod tests;
