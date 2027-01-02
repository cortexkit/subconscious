//! "Verify it's you" in the terminal of a `ck` command, on Linux.
//!
//! See [`subc_client_rs::terminal_confirm`] for how it works. This decides which
//! commands get it, and ends it before `ck` prints a result and exits.

use std::sync::{Mutex, MutexGuard, PoisonError};

use subc_client_rs::terminal_confirm::{self, TerminalConfirm};
use subc_control::config::ConfigControlRequest;
use subc_control::operator_prompt::{self, OperatorPrompt, OperatorPromptState};

use super::{app_cli, ck_hub, ck_setup_cli, config_cli, safety_cli, stack_cli};
use super::{CkError, Command, ModuleCommand};

/// Module commands (`ck <name>`) that `ck` hands its process over to with the
/// terminal ready for a question.
///
/// Every name here was checked with the owner of its command. A command that
/// reads the terminal while its request is open would lose part of what the
/// person types to the question, and the question part of what was meant for the
/// command. So before a name goes in here, its command must
///
/// * send its requests to the service from the process that `ck` started, not
///   from a child of it,
/// * neither read the terminal nor draw on it while such a request is open, and
/// * end when its request is refused, because a question that nobody answered in
///   time stays on the terminal until the command ends.
const HANDED_OVER: &[&str] = &[
    "agents",
    "auth",
    "callosum",
    "harness",
    "packages",
    "plexus-admin",
    "projects",
    "roles",
    "workspaces",
];

static ACTIVE: Mutex<Option<TerminalConfirm>> = Mutex::new(None);

fn active() -> MutexGuard<'static, Option<TerminalConfirm>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the command can end up asking whether it's you. The full-screen app
/// isn't here: it gets the terminal ready itself, while it is off the screen (see
/// [`for_app`]).
fn may_ask(command: &Command) -> bool {
    match command {
        Command::Module(module) => matches!(
            module,
            ModuleCommand::Start { .. }
                | ModuleCommand::Stop { .. }
                | ModuleCommand::Restart { .. }
                | ModuleCommand::Swap { .. }
                | ModuleCommand::Rescan { preview: false }
                | ModuleCommand::ReleaseReserved { .. }
        ),
        Command::Config(
            config_cli::Action::Protect { .. }
            | config_cli::Action::ApproveProgram { .. }
            | config_cli::Action::StartApproversAnew,
        ) => true,
        Command::Config(config_cli::Action::Approvers { decision }) => {
            matches!(decision, Some((true, _)))
        }
        Command::Config(config_cli::Action::Ask(request)) => matches!(
            request,
            ConfigControlRequest::Apply { .. }
                | ConfigControlRequest::Revert { .. }
                | ConfigControlRequest::Rollback { .. }
                | ConfigControlRequest::Stamp {}
                | ConfigControlRequest::Unstamp {}
                | ConfigControlRequest::PlaceProgram { .. }
        ),
        Command::Safety(action) => matches!(action, safety_cli::Action::Set(_)),
        Command::Mcp(action) => matches!(action, super::mcp_cli::Action::Change { .. }),
        Command::Connect(_) => false,
        Command::App(action) => matches!(
            action,
            app_cli::Action::Open(_) | app_cli::Action::Trust(_) | app_cli::Action::Untrust(_)
        ),
        Command::Machine(action) => action.may_ask(),
        Command::Backup(action) => action.may_ask(),
        Command::Stack(action) => !matches!(action, stack_cli::Action::Status { .. }),
        Command::Hub(action) => !matches!(action, ck_hub::Action::Status),
        Command::DaemonUpgradeInPlace => true,
        Command::Setup(request, _) => !request.dry_run,
        Command::SetupExtra(action) => matches!(
            action,
            ck_setup_cli::Extra::Join { .. } | ck_setup_cli::Extra::ShareKeys(_)
        ),
        Command::Upgrade { check, dry_run, .. } => !check && !dry_run,
        Command::UpgradeRecord(_) => true,
        Command::External { domain, .. } => HANDED_OVER.contains(&domain.as_str()),
        Command::DaemonAnnounceRestart
        | Command::BuildShape
        | Command::CliFaceReservedNames
        | Command::Dashboard
        | Command::UpgradeShow(_)
        | Command::Activity(_)
        | Command::Routes { .. }
        | Command::Catalog { .. }
        | Command::Provenance { .. }
        | Command::Health
        | Command::HealthDetail { .. }
        | Command::Daemon
        | Command::DaemonTriage
        | Command::Doctor(_)
        | Command::Quota { .. }
        | Command::FleetLint { .. }
        | Command::Help(_) => false,
    }
}

/// Get the terminal ready if `command` may ask. Call it on the main thread,
/// before anything connects to the service.
pub(super) fn prepare(command: &Command, ckni: bool) -> Result<(), CkError> {
    if ckni
        && matches!(
            command,
            Command::Config(config_cli::Action::ApproveProgram { .. })
        )
    {
        return Err(CkError::Usage(
            "ckni can't ask whether it's you. Run ck config approve-program in a terminal.".into(),
        ));
    }
    if may_ask(command) {
        prepare_for_request();
    }
    Ok(())
}

/// [`prepare`] for a request that is known to ask.
pub(super) fn prepare_for_request() {
    #[cfg(feature = "test-support")]
    if let Some(agent) = std::env::var_os("CK_TEST_PKTTYAGENT") {
        *active() = Some(terminal_confirm::enable_with_agent(agent.as_ref()));
        return;
    }
    *active() = Some(terminal_confirm::enable());
}

/// Run `work`, which starts one program that asks by itself, with the terminal ready
/// for that question. See [`terminal_confirm::while_program_asks`].
pub(super) fn while_program_asks(work: impl FnOnce() + Send) {
    #[cfg(feature = "test-support")]
    if let Some(agent) = std::env::var_os("CK_TEST_PKTTYAGENT") {
        return terminal_confirm::while_program_asks_with_agent(agent.as_ref(), work);
    }
    terminal_confirm::while_program_asks(work);
}

/// The same, unless the terminal is ready already.
pub(super) fn ensure_ready() {
    if active().is_none() {
        prepare_for_request();
    }
}

/// The question is over, or there was none. The terminal shows typing again, and
/// what `ck` prints next starts on a clean line.
pub(super) fn finish() {
    drop(active().take());
}

/// For the full-screen app, before it sends a request that asks: `None` when a
/// desktop window takes the question, so that the app can stay on screen. The
/// question is over when the returned value is dropped.
pub(super) fn for_app() -> Option<Box<dyn std::any::Any + Send>> {
    struct Finish;
    impl Drop for Finish {
        fn drop(&mut self) {
            finish();
        }
    }
    prepare_for_request();
    let ready = Finish;
    asks_here_first().then(|| Box::new(ready) as Box<dyn std::any::Any + Send>)
}

/// See [`TerminalConfirm::asks_here_first`].
pub(super) fn asks_here_first() -> bool {
    active()
        .as_ref()
        .is_some_and(TerminalConfirm::asks_here_first)
}

/// Whether the question of a program that this command starts will appear in this
/// terminal for certain. Then a full screen has to leave the terminal for it. When
/// it won't, a full screen doesn't leave room for one at all.
pub(super) fn a_child_asks_here(full_screen: bool) -> bool {
    ensure_ready();
    let here = asks_here_first();
    if full_screen && !here {
        finish();
    }
    here
}

/// The question of a program that this command started is over. Shows typing again
/// if that program ended while its question still hid it.
pub(super) fn after_a_childs_question() {
    if is_asking() {
        finish();
        prepare_for_request();
    }
}

/// See [`TerminalConfirm::is_asking`].
pub(super) fn is_asking() -> bool {
    active().as_ref().is_some_and(TerminalConfirm::is_asking)
}

/// Why nobody could be asked, from the `detail` of a module's refusal. Modules can
/// leave the reason out. Their question would have come up on this computer, so
/// then look what keeps it from being asked here.
pub(super) fn why_not_asked(detail: Option<&serde_json::Value>) -> Option<String> {
    if detail.is_some_and(|detail| detail["reason"].is_string()) {
        return operator_prompt::refusal_sentence_in(detail).map(str::to_owned);
    }
    let here = missing_here()?;
    Some(match here.state {
        OperatorPromptState::SetupRequired => operator_prompt::SETUP_REQUIRED_REFUSAL.to_owned(),
        _ => here.message.trim_end_matches('.').to_owned(),
    })
}

/// The `reason` that a refusal would name, for a module that leaves it out.
pub(super) fn reason_here() -> Option<String> {
    let here = missing_here()?;
    match here.state {
        OperatorPromptState::SetupRequired => Some("operator_prompt_setup_required".to_owned()),
        OperatorPromptState::PasswordMissing => {
            Some(operator_prompt::ACCOUNT_WITHOUT_PASSWORD.to_owned())
        }
        _ => here.reason,
    }
}

#[cfg(not(test))]
fn missing_here() -> Option<OperatorPrompt> {
    super::setup::operator_prompt::missing().map(|missing| missing.prompt)
}

/// A test's result must not depend on the computer it runs on.
#[cfg(test)]
fn missing_here() -> Option<OperatorPrompt> {
    MISSING_HERE.with_borrow(Clone::clone)
}

#[cfg(test)]
thread_local! {
    pub(super) static MISSING_HERE: std::cell::RefCell<Option<OperatorPrompt>> =
        const { std::cell::RefCell::new(None) };
}

/// Tell the program that takes over this process that the terminal is ready.
#[cfg(unix)]
pub(super) fn hand_over(command: &mut std::process::Command) {
    if active().as_ref().is_some_and(TerminalConfirm::can_ask_here) {
        command.env(terminal_confirm::AGENT_ENV, std::process::id().to_string());
    } else {
        // Never pass on what this process didn't set itself.
        command.env_remove(terminal_confirm::AGENT_ENV);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn asks(line: &str) -> bool {
        let words = std::iter::once("ck").chain(line.split_whitespace());
        let args = super::super::parse_args(words.map(OsString::from))
            .unwrap_or_else(|error| panic!("{line}: {error}"));
        may_ask(&args.command)
    }

    #[test]
    fn commands_that_change_something_get_the_terminal_ready() {
        for line in [
            "module restart aft",
            "module stop aft",
            "module start aft",
            "module rescan",
            "module release aft",
            "safety set careful",
            "stack stop",
            "stack restart",
            "app open alfonso-desktop",
            "setup",
            "setup join",
            "upgrade",
            "hub move studio",
            "backup on",
            "callosum pair --qr",
            "auth login",
            "packages install @cortexkit/persona-swe-head",
            "plexus-admin status",
        ] {
            assert!(asks(line), "{line}");
        }
    }

    #[test]
    fn commands_that_only_read_start_nothing() {
        for line in [
            "",
            "module list",
            "module status aft",
            "module rescan --dry-run",
            "safety",
            "stack status",
            "app trusted",
            "config status",
            "setup --dry-run",
            "upgrade --check",
            "upgrade --dry-run",
            "hub status",
            "backup",
            "backup off",
            "backup now",
            "quota",
            "health",
        ] {
            assert!(!asks(line), "{line}");
        }
    }

    #[test]
    fn a_module_command_gets_the_terminal_only_when_it_is_listed() {
        for name in HANDED_OVER {
            assert!(asks(&format!("{name} something")), "{name}");
        }
        assert!(!asks("bus status"));
        assert!(!asks("motor run -- true"));
    }
}
