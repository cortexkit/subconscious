//! Stack command implementation shared by the CLI and window revert.

mod binding;
pub(crate) mod host;
pub(crate) mod manager;
pub(crate) mod named_port;
mod report;
mod restart;

pub use crate::apart::Seen as RestartWorker;
pub use report::*;
pub use restart::{RestartAnswer, RestartProgress, RestartRequest};

use std::{
    collections::BTreeMap,
    fs::{self, File, TryLockError},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use host::{Host, ProcessReading};
use manager::{BoundedRunner, Job};
use subc_control::{ModuleProtocol, SupervisorEntry, SupervisorHealthStatus};
use subc_daemon::{LiveChild, LiveChildrenRoster};
use subc_os::OpenRegularError;
use subc_presence::{LocalAuthenticationFailure, Outcome};

use crate::machine::Held;
use crate::setup::{
    self,
    install_lock::{self, open_lock_file, read_regular, write_holder, InstallHold, InstallLock},
    runtime::{
        self, login_start, CommandRunner, RuntimePaths, RuntimePlatform, SystemCommandRunner,
    },
    start_failure,
};

pub const STOP_TIMEOUT: Duration = Duration::from_secs(70);
pub const START_TIMEOUT: Duration = Duration::from_secs(120);
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
pub const STOP_DURATION: &str = "A stop holds until `ck stack start`, including across sign-out and restart. \
`ck setup` also starts the stack; `ck upgrade` (including app upgrade and undo) and fleet placement tools leave a stopped stack stopped.";
pub const STOP_HELP: &str = "A stop holds until `ck stack start`, including across sign-out and restart. \
`ck setup` also starts the stack; `ck upgrade` (including app upgrade and undo) and fleet placement tools leave a stopped stack stopped.\n\
Standalone stop tells modules to stop and give up long-running work.\n\
A service manager call already in progress cannot be interrupted and can run past the timeout.";
pub const START_HELP: &str =
    "Start the stack and wait for the CortexKit service and configured modules.\n\
A service manager call already in progress cannot be interrupted and can run past the timeout.";
pub const RESTART_HELP: &str = "Restart without changing login start or the stopped marker.\n\
The stop leg has its own 70 s timeout. --timeout applies only to the start leg.\n\
A restart that has begun goes on when this command ends, for example with Ctrl-C.\n\
A service manager call already in progress cannot be interrupted and can run past the timeout.";
pub const STOP_PROMPT: &str =
    "Allow `ck stack stop` to stop CortexKit? Its parts stop and give up long-running work.";
pub const START_PROMPT: &str = "Allow `ck stack start` to start CortexKit?";
const RESTART_PROMPT: &str = "Allow `ck stack restart` to restart CortexKit?";
const RESTART_COMMAND: &str = "ck stack restart";

const POLL: Duration = Duration::from_millis(100);
/// How long a start waits for parts that run and are only degraded. Many report
/// that for a moment while they come up; one that waits for the person would hold
/// the command for its whole budget, although it doesn't make it fail.
const DEGRADED_SETTLE: Duration = Duration::from_secs(15);
const DAEMON_STOP_BOUND: Duration = Duration::from_secs(60);
const DAEMON_REQUEST_BOUND: Duration = Duration::from_secs(2);
/// How long the manager may still name a process that has ended.
const MANAGER_SETTLE_BOUND: Duration = Duration::from_secs(10);
pub(crate) const STOPPED_MARKER: &str = "stack-stopped";

/// Resolve from the same install and session paths as setup. Operations with
/// deadlines and presence prompts run synchronously; call off the async executor.
pub struct Stack {
    root: PathBuf,
    paths: RuntimePaths,
    platform: RuntimePlatform,
    config: PathBuf,
    connection: Option<PathBuf>,
}

/// Start must consult the window journal after observing the manager and before
/// looking for an answering daemon. An open window with no running revert does
/// not block start. A revert caller excludes only its own window from its check.
#[derive(Debug, PartialEq, Eq)]
pub enum WindowCheck {
    NoWindow,
    Open,
    Reverting { id: String },
    RevertInterrupted { id: String },
    Unreadable { id: String, error: String },
}

/// A restart or revert may announce a restart so modules can keep long-running work.
/// Standalone stop and revert on installs that require operator-approved
/// configuration use ordinary shutdown without an announcement.
#[derive(Clone, Copy)]
pub enum StopIntent {
    Stop,
    Restart,
}

/// A standalone start or stop changes what happens at sign-in. A revert keeps
/// the login setting while it restores and restarts the stack.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LoginStartPolicy {
    Update,
    Preserve,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StateChanges {
    MarkerAndLoginStart,
    MarkerOnly,
    Neither,
}

impl From<LoginStartPolicy> for StateChanges {
    fn from(login: LoginStartPolicy) -> Self {
        match login {
            LoginStartPolicy::Update => Self::MarkerAndLoginStart,
            LoginStartPolicy::Preserve => Self::MarkerOnly,
        }
    }
}

impl Stack {
    pub(crate) fn carrying_modules(
        &self,
        modules: &std::collections::BTreeSet<String>,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let mut carrying = std::collections::BTreeSet::new();
        for module in modules {
            if crate::setup::carries_helpers(&self.config, module)? {
                carrying.insert(module.clone());
            }
        }
        Ok(carrying)
    }

    pub fn current(connection: Option<&Path>) -> Result<Self, String> {
        let root = setup::data_directory()?;
        let platform = RuntimePlatform::current();
        let paths =
            runtime::session_runtime_paths(platform, &root.join("bin"), &setup::user_home()?)?;
        Ok(Self {
            root,
            paths,
            platform,
            config: subc_daemon::daemon_config::default_config_path(),
            connection: connection.map(Path::to_path_buf),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn daemon_path(&self) -> &Path {
        &self.paths.daemon
    }

    #[cfg(test)]
    pub(crate) fn with_test_paths(
        root: &Path,
        platform: RuntimePlatform,
        paths: RuntimePaths,
    ) -> Self {
        Self {
            root: root.to_owned(),
            paths,
            platform,
            config: root.join("subc.jsonc"),
            connection: None,
        }
    }

    fn marker(&self) -> PathBuf {
        self.root.join(STOPPED_MARKER)
    }

    fn report_login_start(
        &self,
        mut result: StackResult,
        runner: &mut dyn CommandRunner,
    ) -> StackResult {
        result.login_start = login_start::read(self.platform, &self.paths, runner);
        result
    }

    fn set_login_start(
        &self,
        enabled: bool,
        runner: &mut dyn CommandRunner,
    ) -> Result<(), LoginStartState> {
        login_start::set(self.platform, &self.paths, enabled, runner)
    }

    fn engine(&self) -> Result<host::SystemHost<'_>, String> {
        Ok(host::SystemHost {
            stack: self,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("could not prepare service connection: {error}"))?,
        })
    }

    pub fn stop(&self, timeout: Duration) -> StackResult {
        let clock = RealClock::new();
        let budget = Budget::new(&clock, timeout);
        match self.confirm_and_lock(STOP_PROMPT, "ck stack stop", &mut SystemPresence) {
            Ok(locked) => {
                locked.stop_with_budget(budget, StopIntent::Stop, LoginStartPolicy::Update)
            }
            Err(result) => self.report_login_start(*result, &mut SystemCommandRunner),
        }
    }

    pub fn start(&self, timeout: Duration, window: impl FnOnce() -> WindowCheck) -> StackResult {
        let clock = RealClock::new();
        let budget = Budget::new(&clock, timeout);
        match self.confirm_and_lock(START_PROMPT, "ck stack start", &mut SystemPresence) {
            Ok(locked) => locked.start_with_budget(budget, LoginStartPolicy::Update, window),
            Err(result) => self.report_login_start(*result, &mut SystemCommandRunner),
        }
    }

    /// Ask the person whether CortexKit may restart. Another command that holds
    /// the locks refuses it here already, before a process is started for it.
    fn approve_restart(
        &self,
        presence: &mut impl Presence,
        runner: &mut dyn CommandRunner,
    ) -> Result<(), Box<StackResult>> {
        self.confirm_and_lock(RESTART_PROMPT, RESTART_COMMAND, presence)
            .map(drop)
            .map_err(|result| Box::new(self.report_login_start(*result, runner)))
    }

    fn restart_locked(
        &self,
        runner: &mut dyn CommandRunner,
        run: impl FnOnce(&LockedStack<'_>, &mut dyn CommandRunner) -> StackResult,
    ) -> StackResult {
        let result = match self.lock(RESTART_COMMAND) {
            Ok(locked) => run(&locked, runner),
            Err(error) => StackResult::refused(error),
        };
        self.report_login_start(result, runner)
    }

    pub fn status(&self, timeout: Duration) -> Result<StackStatus, String> {
        self.check_readable()?;
        let clock = RealClock::new();
        Ok(self.status_inner(
            &clock,
            timeout,
            &mut self.engine()?,
            &mut SystemCommandRunner,
        ))
    }

    /// Wait until the modules of a running service are up, with the same view as
    /// [`start`](Self::start). `seen` hears after each look which ones aren't yet.
    pub fn wait_for_modules(
        &self,
        timeout: Duration,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult {
        self.wait_for_running_modules(timeout, false, seen)
    }

    /// Like [`wait_for_modules`](Self::wait_for_modules), without the parts
    /// that must wait for account sign-in.
    pub fn wait_for_sign_in_modules(
        &self,
        timeout: Duration,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult {
        self.wait_for_running_modules(timeout, true, seen)
    }

    fn wait_for_running_modules(
        &self,
        timeout: Duration,
        sign_in: bool,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult {
        let clock = RealClock::new();
        match self.engine() {
            Ok(mut host) => self.wait_for_health(
                Budget::new(&clock, timeout),
                &mut host,
                None,
                StackResult::default(),
                sign_in,
                seen,
            ),
            Err(error) => StackResult::refused(error),
        }
    }

    /// Revert uses this after confirming its own plan. Standalone mutations
    /// always use the presence-checked entry points instead.
    ///
    /// It waits like every other command, because the service's own
    /// `ck upgrade --clean-up` can hold the install lock for a moment.
    pub fn lock(&self, command: &str) -> Result<LockedStack<'_>, String> {
        let lock = InstallLock::acquire_within(
            &self.root.join("installer-manifest.json"),
            command,
            install_lock::WAIT,
        )?;
        self.lock_stack(command, InstallerGuard::Exclusive { _lock: lock })
    }

    pub(crate) fn lock_for_upgrade_undo(&self) -> Result<LockedStack<'_>, String> {
        let command = "ck upgrade --undo";
        let hold = InstallHold::take(
            &self.root.join("installer-manifest.json"),
            command,
            install_lock::WAIT,
        )?;
        self.lock_stack(command, InstallerGuard::SharedWithUndo { _hold: hold })
    }

    fn lock_stack(
        &self,
        command: &str,
        installer: InstallerGuard,
    ) -> Result<LockedStack<'_>, String> {
        let path = self.root.join("stack.lock");
        let note = self.root.join("stack.lock.holder");
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let holder = read_regular(&note).unwrap_or_else(|| "another stack command".into());
                return Err(format!("{} holds {}", holder.trim(), path.display()));
            }
            Err(TryLockError::Error(error)) => {
                return Err(format!("could not lock {}: {error}", path.display()))
            }
        }
        let _ = write_holder(&note, &format!("pid {}, {command}\n", std::process::id()));
        let stack = StackHold { file, note };
        self.check_binding()?;
        Ok(LockedStack {
            stack: self,
            _stack: stack,
            _installer: installer,
            command: command.into(),
        })
    }

    pub(crate) fn definition_path(&self) -> &Path {
        &self.paths.definition
    }

    fn confirm_and_lock(
        &self,
        text: &str,
        command: &str,
        presence: &mut impl Presence,
    ) -> Result<LockedStack<'_>, Box<StackResult>> {
        confirm_with(text, presence).map_err(|outcome| {
            Box::new(StackResult {
                refusal: Some(if was_declined(&outcome) {
                    StackRefusal::PresenceDeclined
                } else {
                    StackRefusal::PresenceUnavailable
                }),
                ..StackResult::refused(presence_message(outcome))
            })
        })?;
        self.lock(command)
            .map_err(|error| Box::new(StackResult::refused(error)))
    }

    fn check_binding(&self) -> Result<(), String> {
        let path = &self.paths.definition;
        let repair = |reason: &str| {
            format!(
                "the service start file {} {reason}; run ck setup to repair it",
                path.display()
            )
        };
        let expected =
            runtime::desired_definition_checked(self.platform, &self.paths).map_err(|error| {
                format!("could not determine how this install starts the service: {error}")
            })?;
        let mut file = subc_os::open_regular_nofollow(path).map_err(|error| match error {
            OpenRegularError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
                repair("is missing")
            }
            OpenRegularError::Io(error) => repair(&format!("could not be opened: {error}")),
            OpenRegularError::Symlink => repair("is a link or redirected file"),
            OpenRegularError::NotRegularFile => repair("is not a regular file"),
        })?;
        let mut definition = Vec::new();
        file.read_to_end(&mut definition)
            .map_err(|error| repair(&format!("could not be read: {error}")))?;
        binding::check(self.platform, &definition, &expected).map_err(|reason| repair(&reason))
    }

    fn check_readable(&self) -> Result<(), String> {
        fs::read_dir(&self.root).map(|_| ()).map_err(|error| {
            format!(
                "could not read install home {}: {error}",
                self.root.display()
            )
        })
    }
}

trait Presence {
    fn prompt(&mut self, text: &str) -> Outcome;
}
struct SystemPresence;
impl Presence for SystemPresence {
    fn prompt(&mut self, text: &str) -> Outcome {
        while_waiting(
            UNANSWERED_AFTER,
            |line| eprintln!("{line}"),
            || subc_presence::prompt(text, Box::new(|_| {})),
        )
    }
}

/// The question is a window on this computer's screen. Over a remote login, or with
/// the screen locked, nobody sees it, and the command seems to hang.
pub const WAITS_ON_THE_SCREEN: &str = "Waiting for your answer. This computer asks on its own screen whether it's you. If the screen is locked, unlock it first.";
pub const UNANSWERED_AFTER: Duration = Duration::from_secs(5);

/// Runs `ask` and says once that it waits when it takes longer than `after`.
fn while_waiting<T>(after: Duration, say: impl FnOnce(&str) + Send, ask: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let (answered, unanswered) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            if unanswered.recv_timeout(after) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                say(WAITS_ON_THE_SCREEN);
            }
        });
        let answer = ask();
        drop(answered);
        answer
    })
}

fn confirm_with(text: &str, presence: &mut impl Presence) -> Result<(), Outcome> {
    match presence.prompt(text) {
        Outcome::Approved => Ok(()),
        outcome => Err(outcome),
    }
}

/// Whether a person was asked and it wasn't confirmed. macOS reports a cancelled Touch ID
/// or password window as an error of its own.
fn was_declined(outcome: &Outcome) -> bool {
    matches!(
        outcome,
        Outcome::Declined
            | Outcome::LocalAuthenticationError {
                failure: LocalAuthenticationFailure::Declined,
                ..
            }
    ) || wrong_password(outcome)
}

/// Only Linux tells it apart from a "no".
fn wrong_password(outcome: &Outcome) -> bool {
    matches!(
        outcome,
        Outcome::ProviderErrorWithReason {
            reason: subc_presence::NOT_AUTHENTICATED,
        }
    )
}

fn presence_message(outcome: Outcome) -> String {
    let shared = |reason| subc_control::operator_prompt::refusal_sentence(reason);
    if was_declined(&outcome) && !wrong_password(&outcome) {
        return format!(
            "Nothing was done: {}.",
            subc_control::operator_prompt::NOT_CONFIRMED
        );
    }
    let why = match outcome {
        _ if wrong_password(&outcome) => shared(subc_control::operator_prompt::NOT_AUTHENTICATED),
        Outcome::SetupRequired => shared("operator_prompt_setup_required"),
        Outcome::NoPresence
        | Outcome::UnsupportedPlatform
        | Outcome::LocalAuthenticationError {
            failure: LocalAuthenticationFailure::NoPresence,
            ..
        } => shared("no_presence"),
        Outcome::AuthorizedWithoutPrompt => Some(
            "this computer approved without asking anybody, so CortexKit can't tell whether it's you",
        ),
        Outcome::ProviderErrorWithReason {
            reason: subc_presence::ACCOUNT_WITHOUT_PASSWORD,
        } => shared(subc_control::operator_prompt::ACCOUNT_WITHOUT_PASSWORD),
        // The shared sentence is about a service that runs as root; here it is
        // the command.
        Outcome::ProviderErrorWithReason {
            reason: "root_user",
        } => Some("Verify it's you can't work as root; run the command as your own user"),
        _ => None,
    };
    match why {
        Some(why) => format!("Nothing was done: {why}."),
        None => "Nothing was done. Verifying it's you didn't complete.".into(),
    }
}

/// Confirm a window command without contacting the daemon.
pub fn confirm(text: &str) -> Result<(), String> {
    confirm_with(text, &mut SystemPresence).map_err(presence_message)
}

struct StackHold {
    file: File,
    note: PathBuf,
}
impl Drop for StackHold {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.note);
        let _ = self.file.unlock();
    }
}

/// Both advisory locks are held and the service definition starts this install's daemon.
/// Revert keeps the locks through preflight, stop, restore, and start without
/// taking them again or prompting again.
pub struct LockedStack<'a> {
    stack: &'a Stack,
    _stack: StackHold,
    _installer: InstallerGuard,
    command: String,
}

enum InstallerGuard {
    Exclusive { _lock: InstallLock },
    // Undo writes the Chrome receipt while the install lock is still held.
    SharedWithUndo { _hold: InstallHold },
}

impl LockedStack<'_> {
    pub(crate) fn stop_helpers_for_undo(
        &self,
        modules: &std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        if modules.is_empty()
            || crate::setup::owner_control::stop_helpers_for_undo(
                self.stack.connection.as_deref(),
                modules,
            )?
        {
            return Ok(());
        }
        let first = modules.first().expect("at least one module needs proof");
        let refuse = crate::setup::owner_control::undo_helpers_unproven;
        let run = subc_daemon::daemon_config::daemon_run_dir().map_err(|_| refuse(first))?;
        let record = run.join("live-children.json");
        if subc_daemon::live_children_quarantine_reason(&record).is_some() {
            return Err(refuse(first));
        }
        let roster = subc_daemon::read_live_children_roster(&record)
            .ok()
            .flatten()
            .ok_or_else(|| refuse(first))?;
        for module in modules {
            if !host::record_proves_module_ended(&roster, module) {
                return Err(refuse(module));
            }
        }
        Ok(())
    }
    pub fn stop(
        &self,
        timeout: Duration,
        intent: StopIntent,
        login: LoginStartPolicy,
    ) -> StackResult {
        self.stop_with_budget(Budget::new(&RealClock::new(), timeout), intent, login)
    }

    pub fn start(
        &self,
        timeout: Duration,
        login: LoginStartPolicy,
        window: impl FnOnce() -> WindowCheck,
    ) -> StackResult {
        self.start_with_budget(Budget::new(&RealClock::new(), timeout), login, window)
    }

    pub(crate) fn start_observing_health(
        &self,
        timeout: Duration,
        login: LoginStartPolicy,
        window: impl FnOnce() -> WindowCheck,
        waiting: impl FnOnce(),
    ) -> StackResult {
        self.start_with_observer(
            Budget::new(&RealClock::new(), timeout),
            login,
            window,
            waiting,
        )
    }

    /// Check whether revert can reuse a running daemon. Only Linux can prove
    /// the image it is running; the caller stops and starts on other platforms.
    pub(crate) fn revert_daemon_live(&self) -> Result<bool, Box<StackResult>> {
        let platform = self.stack.platform;
        let job = manager::observe(platform, &mut SystemCommandRunner).map_err(|error| {
            Box::new(StackResult {
                exit: 1,
                manager_error: Some(error),
                ..StackResult::default()
            })
        })?;
        let mut host = self
            .stack
            .engine()
            .map_err(|error| Box::new(StackResult::refused(error)))?;
        if !job.live() && !host.connects(DAEMON_REQUEST_BOUND) {
            return Ok(false);
        }
        if platform == RuntimePlatform::Linux {
            let expected = subc_os::file_identity(&self.stack.paths.daemon);
            let proven = host
                .list(DAEMON_REQUEST_BOUND)
                .and_then(|list| list.daemon)
                .is_some_and(|daemon| {
                    let reading = host.bind_daemon(daemon.pid, daemon.start_time_ms);
                    let ProcessReading::Alive(native) = reading else {
                        return false;
                    };
                    expected.is_some()
                        && subc_os::Process::open(daemon.pid)
                            .ok()
                            .flatten()
                            .and_then(|process| process.observe())
                            .is_some_and(|process| {
                                process.start_time == native && process.executable == expected
                            })
                        && host.daemon_process(daemon.pid) == reading
                        && job.pid.is_none_or(|pid| pid == daemon.pid)
                });
            if !proven {
                return Err(Box::new(StackResult::refused(format!(
                    "cannot prove the running service image matches {}",
                    self.stack.paths.daemon.display()
                ))));
            }
        }
        Ok(true)
    }

    pub(crate) fn revert_running_health(&self, timeout: Duration) -> StackResult {
        let clock = RealClock::new();
        let budget = Budget::new(&clock, timeout);
        let mut host = match self.stack.engine() {
            Ok(host) => host,
            Err(error) => return StackResult::refused(error),
        };
        let mut result = StackResult::default();
        remove_marker(self.stack, &mut result);
        self.stack
            .wait_for_health(budget, &mut host, None, result, false, &mut |_| ())
    }

    fn stop_with_budget(
        &self,
        budget: Budget<'_>,
        intent: StopIntent,
        login: LoginStartPolicy,
    ) -> StackResult {
        let runner = &mut SystemCommandRunner;
        match self.stack.engine() {
            Ok(mut host) => self.stop_inner(budget, intent, login, &mut host, runner),
            Err(error) => self
                .stack
                .report_login_start(StackResult::refused(error), runner),
        }
    }

    fn start_with_budget(
        &self,
        budget: Budget<'_>,
        login: LoginStartPolicy,
        window: impl FnOnce() -> WindowCheck,
    ) -> StackResult {
        self.start_with_observer(budget, login, window, || {})
    }

    fn start_with_observer(
        &self,
        budget: Budget<'_>,
        login: LoginStartPolicy,
        window: impl FnOnce() -> WindowCheck,
        waiting: impl FnOnce(),
    ) -> StackResult {
        let runner = &mut SystemCommandRunner;
        match self.stack.engine() {
            Ok(mut host) => {
                let result =
                    self.start_steps(budget, login.into(), window, &mut host, runner, waiting);
                self.stack.report_login_start(result, runner)
            }
            Err(error) => self
                .stack
                .report_login_start(StackResult::refused(error), runner),
        }
    }
}

trait Clock {
    fn elapsed(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}
struct RealClock(Instant);
impl RealClock {
    fn new() -> Self {
        Self(Instant::now())
    }
}
impl Clock for RealClock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Clone, Copy)]
struct Budget<'a> {
    clock: &'a dyn Clock,
    deadline: Duration,
}
impl<'a> Budget<'a> {
    fn new(clock: &'a dyn Clock, timeout: Duration) -> Self {
        Self {
            clock,
            deadline: clock.elapsed().saturating_add(timeout),
        }
    }
    fn slice(self, timeout: Duration) -> Self {
        Self {
            deadline: self
                .deadline
                .min(self.clock.elapsed().saturating_add(timeout)),
            ..self
        }
    }
    fn remaining(self) -> Duration {
        self.deadline.saturating_sub(self.clock.elapsed())
    }
    fn overdue(self) -> bool {
        self.clock.elapsed() > self.deadline
    }
    fn tick(self) -> bool {
        let sleep = self.remaining().min(POLL);
        if sleep.is_zero() {
            return false;
        }
        self.clock.sleep(sleep);
        true
    }
}

impl LockedStack<'_> {
    fn restart_steps(
        &self,
        clock: &dyn Clock,
        timeout: Duration,
        window: impl FnOnce() -> WindowCheck,
        host: &mut impl Host,
        runner: &mut dyn CommandRunner,
    ) -> StackResult {
        if let Some(message) = window_refusal(window()) {
            return StackResult::refused(message);
        }
        let platform = self.stack.platform;
        let (job, marker) = observe_manager_and_marker(platform, runner, &self.stack.root);
        let job = match job {
            Ok(job) if job.state != ManagerState::Unknown => job,
            observed => {
                return StackResult {
                    exit: 2,
                    manager_error: Some(observed.err().unwrap_or_else(|| {
                        "the service manager did not report a conclusive state".into()
                    })),
                    ..StackResult::default()
                };
            }
        };
        if marker.stopped_by_person() != Some(false) {
            return StackResult::refused("CortexKit was stopped by you; use ck stack start.");
        }
        let login = login_start::read(platform, &self.stack.paths, runner);
        if login != LoginStartState::On {
            return StackResult::refused(format!(
                "Login start is {login}, so a restart could leave CortexKit stopped at sign-in. Run ck stack stop, then ck stack start."
            ));
        }

        let mut left = Vec::new();
        if job.live() {
            let stopped = self.stop_steps(
                Budget::new(clock, STOP_TIMEOUT),
                StopIntent::Restart,
                StateChanges::Neither,
                host,
                runner,
            );
            if stopped.exit != 0 && !stopped.only_modules_left() {
                return stopped;
            }
            left = stopped.survivors;
        }

        // The window was already checked under the locks held across both legs.
        let mut started = self.start_steps(
            Budget::new(clock, timeout),
            StateChanges::Neither,
            || WindowCheck::NoWindow,
            host,
            runner,
            || {},
        );
        if started.exit != 0 {
            let mut reader = BoundedRunner::new(runner, Budget::new(clock, Duration::MAX));
            started.describe_failed_restart(
                manager::observe(platform, &mut reader).is_ok_and(Job::live),
            );
        }
        // The starting service ends what its predecessor left behind, and holds
        // a module back while it can't. Leaving everything stopped is worse.
        for module in left {
            started.note(format!(
                "{} may not have ended before the restart.",
                report::module_name(&module.name)
            ));
        }
        started
    }

    fn stop_inner(
        &self,
        budget: Budget<'_>,
        intent: StopIntent,
        login: LoginStartPolicy,
        host: &mut impl Host,
        runner: &mut dyn CommandRunner,
    ) -> StackResult {
        let result = self.stop_steps(budget, intent, login.into(), host, runner);
        self.stack.report_login_start(result, runner)
    }

    fn stop_steps(
        &self,
        budget: Budget<'_>,
        intent: StopIntent,
        changes: StateChanges,
        host: &mut impl Host,
        runner: &mut dyn CommandRunner,
    ) -> StackResult {
        let platform = self.stack.platform;
        let reading = host.list(budget.remaining().min(DAEMON_REQUEST_BOUND));
        let answered = reading.is_some();
        let daemon = reading
            .and_then(|list| list.daemon)
            .filter(|daemon| daemon.pid > 0);
        let mut result = StackResult::default();
        let mut children = Vec::new();
        snapshot_roster(host, &mut children, &mut result);
        let daemon = daemon.map(|daemon| {
            let bound = host.bind_daemon(daemon.pid, daemon.start_time_ms);
            (daemon, bound)
        });
        if budget.remaining().is_zero() {
            return StackResult::refused("deadline passed before stopping the stack");
        }
        if answered
            && matches!(intent, StopIntent::Restart)
            && budget.remaining() >= DAEMON_REQUEST_BOUND
        {
            let _ = runner.announce_restart(self.stack.connection.as_deref());
        }
        let mut manager = BoundedRunner::new(runner, budget);
        let stopped = manager::stop(
            platform,
            &self.stack.paths,
            self.stack.connection.as_deref(),
            &mut manager,
        );
        if let Err(error) = stopped {
            result.exit = if manager.mutation_started || manager.overrun.is_some() {
                1
            } else {
                2
            };
            result.manager_error = Some(error);
            if let Some(overrun) = manager.overrun {
                result.note(overrun);
            }
            return result;
        }
        if changes != StateChanges::Neither {
            let stopped_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let marker = format!("stopped_at_ms={stopped_at_ms}\ncommand={}\n", self.command);
            if let Err(error) = write_holder(&self.stack.marker(), &marker) {
                result.exit = 1;
                result.note(format!("could not write the stopped marker: {error}"));
            }
        }
        // The manager already accepted the stop. Disable login start even if
        // the marker write failed or the stop used up the wait budget.
        if changes == StateChanges::MarkerAndLoginStart {
            if let Err(state) = self.stack.set_login_start(false, manager.unbounded()) {
                result.exit = 1;
                result.note(if state == LoginStartState::On {
                    "CortexKit is stopped but will start at the next sign-in. Run ck stack stop again."
                } else {
                    "CortexKit is stopped; whether it starts at the next sign-in could not be read. Run ck stack stop again."
                });
            }
        }

        let daemon_budget = budget.slice(DAEMON_STOP_BOUND);
        let stopped_pid = daemon.as_ref().map(|(daemon, _)| daemon.pid);
        if let Some((daemon, bound)) = daemon {
            loop {
                let gone = match (bound, host.daemon_process(daemon.pid)) {
                    (ProcessReading::Gone, _) | (_, ProcessReading::Gone) => true,
                    (ProcessReading::Alive(before), ProcessReading::Alive(after)) => {
                        before != after
                    }
                    _ => false,
                };
                if gone {
                    break;
                }
                if !daemon_budget.tick() {
                    result.daemon_past_bound = true;
                    result.note(format!(
                        "Service pid {} (start time {}) was not proven gone.",
                        daemon.pid, daemon.start_time_ms
                    ));
                    break;
                }
            }
        } else {
            loop {
                if manager::observe(platform, &mut manager).is_ok_and(|job| !job.live()) {
                    let probe = daemon_budget.slice(DAEMON_REQUEST_BOUND);
                    let mut answered = false;
                    loop {
                        if host.connects(probe.remaining()) {
                            answered = true;
                            break;
                        }
                        if !probe.tick() {
                            break;
                        }
                    }
                    if !answered {
                        break;
                    }
                }
                if !daemon_budget.tick() {
                    result.daemon_past_bound = true;
                    break;
                }
            }
        }

        snapshot_roster(host, &mut children, &mut result);
        share_containers(&mut children);
        let ended_with_it = !result.daemon_past_bound && host.programs_end_with_the_service();
        loop {
            result.survivors.clear();
            children.retain(|(child, retained)| {
                let Some(reason) = survivor_reason(host, child, *retained, ended_with_it) else {
                    return false;
                };
                result.survivors.push(Survivor {
                    name: child.module_id.clone(),
                    pid: child.pid,
                    start_time: child.start_time,
                    executable: child.executable,
                    state: if reason.is_some() {
                        SurvivorState::Indeterminate
                    } else {
                        SurvivorState::Alive
                    },
                    reason,
                });
                true
            });
            if children.is_empty() || !budget.tick() {
                break;
            }
        }
        // launchd can name the service for a moment after its process has ended.
        // Another process means that something started it again.
        let settling = budget.slice(MANAGER_SETTLE_BOUND);
        let job = loop {
            let job = manager::observe(platform, &mut manager);
            let ended = !result.daemon_past_bound
                && stopped_pid.is_some()
                && matches!(&job, Ok(job) if job.live() && job.pid == stopped_pid);
            if !ended || !settling.tick() {
                break job;
            }
        };
        match job {
            Ok(job) if job.live() => {
                result.exit = 1;
                result.relaunched_pid = job.pid;
                result.note(job.pid.map_or_else(
                    || "The manager reports the job live after stop (no pid reported).".into(),
                    |pid| format!("The manager reports the job live after stop (pid {pid})."),
                ));
            }
            Err(error) => {
                result.exit = 1;
                result.manager_error = Some(error);
            }
            _ => {}
        }
        if let Some(overrun) = manager.overrun {
            result.exit = 1;
            result.note(overrun);
        }
        if result.daemon_past_bound || result.roster_error.is_some() || !result.survivors.is_empty()
        {
            result.exit = 1;
        }
        result
    }

    #[cfg(test)]
    fn start_inner(
        &self,
        budget: Budget<'_>,
        login: LoginStartPolicy,
        window: impl FnOnce() -> WindowCheck,
        host: &mut impl Host,
        runner: &mut dyn CommandRunner,
    ) -> StackResult {
        let result = self.start_steps(budget, login.into(), window, host, runner, || {});
        self.stack.report_login_start(result, runner)
    }

    fn start_steps(
        &self,
        budget: Budget<'_>,
        changes: StateChanges,
        window: impl FnOnce() -> WindowCheck,
        host: &mut impl Host,
        runner: &mut dyn CommandRunner,
        waiting: impl FnOnce(),
    ) -> StackResult {
        let platform = self.stack.platform;
        let mut manager = BoundedRunner::new(runner, budget);
        let observed = manager::observe(platform, &mut manager);
        if let Some(overrun) = manager.overrun.take() {
            return StackResult {
                exit: 1,
                manager_error: observed.err(),
                message: Some(overrun),
                ..StackResult::default()
            };
        }
        let job = match observed {
            Ok(job) => job,
            Err(error) => {
                return StackResult {
                    exit: 2,
                    manager_error: Some(error),
                    ..StackResult::default()
                }
            }
        };
        if let Some(message) = window_refusal(window()) {
            return StackResult::refused(message);
        }
        if job.live() {
            let mut result = StackResult::refused(job.pid.map_or_else(
                || "the service manager reports the service live".into(),
                |pid| format!("the service manager reports the service live (pid {pid})"),
            ));
            if changes != StateChanges::Neither {
                remove_marker(self.stack, &mut result);
            }
            if changes == StateChanges::MarkerAndLoginStart {
                if let Err(state) = self.stack.set_login_start(true, manager.unbounded()) {
                    result.note(format!(
                        "Could not turn login start on; login start is {state}."
                    ));
                }
            }
            return result;
        }
        if host.connects(budget.remaining().min(DAEMON_REQUEST_BOUND)) {
            return StackResult::refused("the service is already answering connections");
        }
        if budget.remaining().is_zero() {
            return StackResult::refused("deadline passed before starting the stack");
        }
        let checked = manager::check_start(platform, &self.stack.paths, job, &mut manager);
        if checked.is_err() || manager.overrun.is_some() {
            return StackResult {
                exit: 1,
                manager_error: checked.err(),
                message: manager.overrun,
                ..StackResult::default()
            };
        }
        if budget.remaining().is_zero() {
            return StackResult::refused("deadline passed before starting the stack");
        }

        if let Some(message) = named_port::in_use(&self.stack.config) {
            return StackResult::refused(message);
        }

        let mut restore_off = false;
        if changes == StateChanges::MarkerAndLoginStart {
            restore_off = fs::symlink_metadata(self.stack.marker()).is_ok();
            if let Err(state) = self.stack.set_login_start(true, manager.unbounded()) {
                return StackResult {
                    exit: 1,
                    message: Some(format!(
                        "CortexKit did not start: could not turn login start on; login start is {state}."
                    )),
                    ..StackResult::default()
                };
            }
        }
        let started_after = SystemTime::now();
        let started = manager::start(platform, &self.stack.paths, job, &mut manager);
        if let Err(error) = started {
            let mut result = StackResult {
                exit: 1,
                manager_error: Some(error),
                ..StackResult::default()
            };
            if let Some(overrun) = manager.overrun.take() {
                result.note(overrun);
            }
            if restore_off {
                if let Err(state) = self.stack.set_login_start(false, manager.unbounded()) {
                    result.note(if state == LoginStartState::On {
                        "CortexKit did not start and will start at the next sign-in."
                    } else {
                        "CortexKit did not start; whether it starts at the next sign-in could not be read."
                    });
                }
            }
            return result;
        }
        let mut result = StackResult::default();
        if changes != StateChanges::Neither {
            remove_marker(self.stack, &mut result);
        }
        if let Some(overrun) = manager.overrun.take() {
            result.exit = 1;
            result.note(overrun);
            return result;
        }

        waiting();
        self.stack.wait_for_health(
            budget,
            host,
            Some((&mut manager, started_after)),
            result,
            false,
            &mut |_| (),
        )
    }
}

impl Stack {
    fn wait_for_health(
        &self,
        budget: Budget<'_>,
        host: &mut impl Host,
        mut start: Option<(&mut BoundedRunner<'_>, SystemTime)>,
        mut result: StackResult,
        sign_in: bool,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult {
        let config = host.configured();
        let mut read = false;
        let mut details = Vec::new();
        let mut degraded_notes: Option<BTreeMap<String, String>> = None;
        let mut only_degraded: Option<(Vec<String>, Duration)> = None;
        loop {
            if let Some(list) = host.list(budget.remaining().min(DAEMON_REQUEST_BOUND)) {
                read = true;
                let (roster, error) = module_roster(host);
                result.roster_error = error;
                result.unhealthy.clear();
                result.not_health_checked.clear();
                result.degraded.clear();
                details.clear();
                for module in list
                    .modules
                    .iter()
                    .filter(|module| module.configured_enabled.unwrap_or(module.enabled))
                    .filter(|module| !sign_in || Held::of_entry(module) != Some(Held::NeedsSignIn))
                {
                    let (state, detail) =
                        combined_state(module, &roster, result.roster_error.as_ref());
                    if let Some(detail) = detail {
                        details.push(format!("{}: {detail}", module.module_id));
                    }
                    match health_class(module, state, config.as_ref().ok()) {
                        HealthClass::Healthy => {}
                        HealthClass::Unhealthy => result.unhealthy.push(module.module_id.clone()),
                        HealthClass::NotChecked => {
                            result.not_health_checked.push(module.module_id.clone())
                        }
                        HealthClass::Degraded => result.degraded.push(DegradedModule {
                            name: module.module_id.clone(),
                            detail: None,
                        }),
                    }
                }
                if result.unhealthy.is_empty()
                    && result.not_health_checked.is_empty()
                    && result.degraded.is_empty()
                {
                    seen(&result);
                    return result;
                }
                seen(&result);
                if let Some(held) = Held::in_entries(&list.modules)
                    .filter(|held| !sign_in || *held != Held::NeedsSignIn)
                {
                    // This command cannot release a computer hold.
                    result.note(held.line());
                    break;
                }
                let limit = budget.remaining().min(DAEMON_REQUEST_BOUND);
                if !result.degraded.is_empty() && degraded_notes.is_none() && !limit.is_zero() {
                    // The list determines the health class but does not carry
                    // the module's note. A separate cached read can supply prose,
                    // never a replacement verdict.
                    degraded_notes = Some(
                        host.cached_health(limit)
                            .into_iter()
                            .map(subc_control::SupervisorHealthReport::into_entry)
                            .filter(|entry| entry.status == SupervisorHealthStatus::Degraded)
                            .filter_map(|entry| Some((entry.module_id, entry.detail?)))
                            .collect(),
                    );
                }
                if result.unhealthy.is_empty() && result.not_health_checked.is_empty() {
                    let names: Vec<_> = result.degraded.iter().map(|m| m.name.clone()).collect();
                    let now = budget.clock.elapsed();
                    match &only_degraded {
                        Some((same, since)) if *same == names => {
                            if now.saturating_sub(*since) >= DEGRADED_SETTLE {
                                break;
                            }
                        }
                        _ => only_degraded = Some((names, now)),
                    }
                } else {
                    only_degraded = None;
                }
            } else {
                // The service may have ended meanwhile, so the wait begins again.
                only_degraded = None;
                if let Some((manager, started_after)) = &mut start {
                    if let Some(reason) = self.failed_start(*started_after, manager) {
                        result.start_failed = true;
                        result.note(reason);
                        break;
                    }
                }
            }
            if !budget.tick() {
                break;
            }
        }
        if !read {
            result.daemon_unreachable = true;
        }
        if result.daemon_unreachable || !result.unhealthy.is_empty() {
            result.exit = 1;
        }
        if let Some(mut notes) = degraded_notes {
            for module in &mut result.degraded {
                module.detail = notes.remove(&module.name);
            }
        }
        for detail in details {
            result.note(detail);
        }
        if let Err(error) = config {
            result.note(format!(
                "could not read module health configuration: {error}"
            ));
        }
        result
    }

    /// Why the service that was started after `started_after` won't come up, once
    /// the service manager has given up.
    fn failed_start(
        &self,
        started_after: SystemTime,
        manager: &mut BoundedRunner<'_>,
    ) -> Option<String> {
        let platform = self.platform;
        if !start_failure::gave_up(platform, manager) {
            return None;
        }
        let error = start_failure::explain(
            platform,
            &self.paths,
            manager,
            started_after,
            "The CortexKit service couldn't start. Run ck doctor to see more.".into(),
        );
        Some(start_failure::sentence(&error, "run ck stack start again").unwrap_or(error))
    }
}

fn window_refusal(window: WindowCheck) -> Option<String> {
    match window {
        WindowCheck::NoWindow | WindowCheck::Open => None,
        WindowCheck::Reverting { id } => Some(format!("window {id} is reverting")),
        WindowCheck::RevertInterrupted { id } => Some(format!(
            "window {id} has an interrupted revert; run `ck upgrade --undo` to finish it"
        )),
        WindowCheck::Unreadable { id, error } => {
            Some(format!("window {id} is unreadable: {error}"))
        }
    }
}

fn remove_marker(stack: &Stack, result: &mut StackResult) {
    match fs::remove_file(stack.marker()) {
        Ok(()) => result.marker_removed = true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            if result.exit == 0 {
                result.exit = 1;
            }
            result.note(format!("could not remove the stopped marker: {error}"));
        }
    }
}

fn snapshot_roster(
    host: &mut impl Host,
    children: &mut Vec<(LiveChild, bool)>,
    result: &mut StackResult,
) {
    match host.roster() {
        Ok(Some(roster)) => {
            for child in roster.children {
                let retained = roster.retained_reasons.contains_key(&child.pid);
                if let Some((_, earlier)) =
                    children.iter_mut().find(|(snapshot, _)| *snapshot == child)
                {
                    *earlier |= retained;
                } else {
                    children.push((child, retained));
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            let error = RosterError::from(error);
            if let Some(earlier) = &result.roster_error {
                result.note(format!("Earlier roster error: {}", earlier.message));
            }
            result.roster_error = Some(error);
        }
    }
}

/// A module that keeps its container across restarts has two rows: one for the
/// container and one for the running process, and only the first says where the
/// container is. The cgroup name belongs to one container, so the process's row
/// takes it from there.
fn share_containers(children: &mut [(LiveChild, bool)]) {
    let containers: Vec<_> = children
        .iter()
        .filter(|(child, _)| child.cgroup_name.is_some() && child.container.is_some())
        .map(|(child, _)| child.clone())
        .collect();
    for (child, _) in children {
        if child.container.is_none() && child.cgroup_name.is_some() {
            child.container = containers
                .iter()
                .find(|row| {
                    row.module_id == child.module_id && row.cgroup_name == child.cgroup_name
                })
                .and_then(|row| row.container.clone());
        }
    }
}

fn survivor_reason(
    host: &mut impl Host,
    child: &LiveChild,
    retained: bool,
    ended_with_service: bool,
) -> Option<Option<SurvivorReason>> {
    let process = match host::roster_liveness(host, child) {
        ProcessReading::Gone => None,
        ProcessReading::Unreadable => Some(Some(SurvivorReason::IdentityUnreadable)),
        ProcessReading::Alive(_) => Some(host.executable(child)),
    };
    if let Some(Some(reason)) = process {
        return Some(Some(reason));
    }
    if !ended_with_service
        && (retained || child.container.is_some() || child.cgroup_name.is_some())
        && !host.container_empty(child)
    {
        return Some(Some(SurvivorReason::ContainerUnproven));
    }
    process
}

fn module_roster(host: &mut impl Host) -> (BTreeMap<String, ModuleState>, Option<RosterError>) {
    let roster = match host.roster() {
        Ok(Some(roster)) => roster,
        Ok(None) => return (BTreeMap::new(), None),
        Err(error) => return (BTreeMap::new(), Some(error.into())),
    };
    (roster_states(host, roster), None)
}

fn roster_states(
    host: &mut impl Host,
    roster: LiveChildrenRoster,
) -> BTreeMap<String, ModuleState> {
    let mut states = BTreeMap::new();
    for child in roster.children {
        let state = match host::roster_liveness(host, &child) {
            ProcessReading::Alive(_) => ModuleState::Running,
            ProcessReading::Gone => ModuleState::Stopped,
            ProcessReading::Unreadable => ModuleState::Indeterminate,
        };
        let existing = states.entry(child.module_id).or_insert(state);
        if matches!(
            (*existing, state),
            (_, ModuleState::Indeterminate) | (ModuleState::Stopped, ModuleState::Running)
        ) {
            *existing = state;
        }
    }
    states
}

fn combined_state(
    module: &SupervisorEntry,
    roster: &BTreeMap<String, ModuleState>,
    error: Option<&RosterError>,
) -> (ModuleState, Option<String>) {
    // supervisor.list has no module PID, and its live bit means serving, not
    // process existence. Confirm process identity in the roster read after it.
    let state = roster
        .get(&module.module_id)
        .copied()
        .unwrap_or(ModuleState::Stopped);
    let daemon = if module.live {
        "serving"
    } else if module.tree_unavailable.as_deref() == Some("not_running") {
        "not running"
    } else {
        "not serving"
    };
    if error.is_some()
        || state == ModuleState::Indeterminate
        || (module.live && state != ModuleState::Running)
        || (daemon == "not running" && state == ModuleState::Running)
    {
        let roster = if error.is_some() {
            "unreadable"
        } else {
            match state {
                ModuleState::Running => "running",
                ModuleState::Stopped => "no live entry",
                ModuleState::Indeterminate => "identity unreadable",
            }
        };
        return (
            ModuleState::Indeterminate,
            Some(format!(
                "inconclusive: supervisor.list reports {daemon}; roster reports {roster}"
            )),
        );
    }
    (state, None)
}

#[derive(PartialEq, Eq)]
enum HealthClass {
    Healthy,
    NotChecked,
    Degraded,
    Unhealthy,
}

fn health_class(
    module: &SupervisorEntry,
    state: ModuleState,
    config: Option<&BTreeMap<String, bool>>,
) -> HealthClass {
    if state != ModuleState::Running {
        return HealthClass::Unhealthy;
    }
    if module.last_probe_ms.is_some() {
        return match module.health {
            SupervisorHealthStatus::Ok => HealthClass::Healthy,
            SupervisorHealthStatus::Degraded => HealthClass::Degraded,
            SupervisorHealthStatus::Failing
            | SupervisorHealthStatus::Unresponsive
            | SupervisorHealthStatus::Unknown => HealthClass::Unhealthy,
        };
    }
    if module.protocol != ModuleProtocol::None {
        return HealthClass::NotChecked;
    }
    if config.is_some_and(|config| !config.get(&module.module_id).copied().unwrap_or(false)) {
        HealthClass::Healthy
    } else {
        HealthClass::Unhealthy
    }
}

/// Read the service manager and the stopped marker. The error string describes
/// why the manager could not be queried or its response was inconclusive. The
/// marker is read even when the manager observation fails.
pub(crate) fn observe_manager_and_marker(
    platform: RuntimePlatform,
    runner: &mut dyn CommandRunner,
    marker_root: &Path,
) -> (Result<Job, String>, MarkerState) {
    let clock = RealClock::new();
    let observed = manager::observe(
        platform,
        &mut BoundedRunner::new(runner, Budget::new(&clock, Duration::MAX)),
    );
    let marker = match fs::symlink_metadata(marker_root.join(STOPPED_MARKER)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MarkerState::Absent,
        Err(_) => MarkerState::Unknown,
        Ok(_) => match observed.as_ref().map(|job| job.state) {
            Ok(ManagerState::Running) => MarkerState::Stale,
            Ok(ManagerState::Loaded | ManagerState::NotLoaded) => MarkerState::Present,
            Ok(ManagerState::Unknown) | Err(_) => MarkerState::Unknown,
        },
    };
    (observed, marker)
}

impl Stack {
    fn status_inner(
        &self,
        clock: &dyn Clock,
        timeout: Duration,
        host: &mut impl Host,
        runner: &mut dyn CommandRunner,
    ) -> StackStatus {
        // The status timeout governs the daemon wait, not the manager, marker or login-start reads.
        let (observed, marker) = observe_manager_and_marker(self.platform, runner, &self.root);
        let login_start = login_start::read(self.platform, &self.paths, runner);
        let budget = Budget::new(clock, timeout);
        let manager = observed
            .as_ref()
            .map_or(ManagerState::Unknown, |job| job.state);
        let mut report = StackStatus::new(manager, marker, login_start);
        report.daemon_pid = observed.as_ref().ok().and_then(|job| job.pid);
        report.manager_error = observed.err();
        let list = loop {
            let list = host.list(budget.remaining());
            if list.is_some() || !budget.tick() {
                break list;
            }
        };
        let (mut roster, error) = module_roster(host);
        report.roster_error = error;
        if let Some(list) = list {
            report.source = Source::Daemon;
            report.held = Held::in_entries(&list.modules);
            if let Some(daemon) = list.daemon.filter(|daemon| daemon.pid > 0) {
                report.daemon_pid = Some(daemon.pid);
                report.daemon_start_time = Some(daemon.start_time_ms);
                report.daemon_version = daemon.version;
            }
            report.menu = Some(MenuView {
                modules: list.modules.iter().map(MenuModule::from).collect(),
            });
            for module in list.modules {
                let (state, detail) =
                    combined_state(&module, &roster, report.roster_error.as_ref());
                let health = if state != ModuleState::Running {
                    Health::Unknown
                } else {
                    match module.health {
                        SupervisorHealthStatus::Ok => Health::Healthy,
                        SupervisorHealthStatus::Unknown => Health::Unknown,
                        _ => Health::Unhealthy,
                    }
                };
                report.modules.push(ModuleStatus {
                    name: module.module_id,
                    state,
                    health,
                    detail,
                });
            }
        } else {
            if matches!(manager, ManagerState::Loaded | ManagerState::NotLoaded) {
                report.port_in_use = named_port::in_use(&self.config);
            }
            if let Ok(config) = host.configured() {
                for name in config.into_keys() {
                    roster.entry(name).or_insert(ModuleState::Stopped);
                }
            }
            for (name, state) in roster {
                let state = if report.roster_error.is_some() {
                    ModuleState::Indeterminate
                } else {
                    state
                };
                report.modules.push(ModuleStatus {
                    name,
                    state,
                    health: Health::Unknown,
                    detail: None,
                });
            }
        }
        report
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
