use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use subc_control::config::SafetyLevel;
use subc_core::setup::fresh_start::FreshStart;
use subc_core::setup::text::human_blocking_outcome;
use subc_core::setup::{self, CommandResult, CommandRunner, SystemCommandRunner};

use super::{
    ck_hub_setup, ck_startup, discover_connection_file, machine_cli, open_management,
    preview_rescan_restart_required, running_executable, safety_cli, setup_no_change_summary,
    setup_unavailable_message,
    stack_cli::unfinished::Installation,
    vault_lock::{self, Vault},
    CkArgs, CkClient, CkError, Command,
};

mod app_offer;
pub(super) mod installation_use;
pub(super) mod interaction;
mod invocation;
mod newer_parts;
mod opening;
mod operator_prompt;
mod protection;
mod questions;
pub(super) mod recovery;
pub(super) mod synapse;
mod update_first;
use interaction::{ckni_refuses_to_ask, confirm_setup, setup_would_ask};
pub(super) use invocation::{parent_window_value, stream_invocation};

pub(super) const SETUP_HELP: &str = "ck setup — plan managed CortexKit installation

usage:
  ck setup [<component> | --with <component>,<component>] [--dry-run] [--verbose] [--yes|-y]
           [--first-computer | --add-computer] [--safety-level open|balanced|careful|locked]
  ck setup aft --convert [--confirm]
  ck setup --uninstall [--dry-run]
  ck setup --choose [--dry-run] [--stream [--parent-window <handle>]]
  ck setup --stream [<component> | --with <component>,<component>] [--dry-run]
  ck setup --uninstall --stream [--dry-run]
  ck setup operator-prompt [--uninstall]
  ck setup operator-prompt --stream
  ck setup share-keys --with <paired-computer>
  ck setup join

  Components: aft, mc, insula, claustrum, account, synapse, fusiform, cingulate,
  entorhinal, astrocyte, striatum, broca, cerebellum, plexus, basal,
  callosum, thalamus, prefrontal, occipital, colliculus, engram, motor, wernicke, alfonso-desktop.

  Bare setup installs CortexKit and the available standard components. The plan with
  --verbose says why a component was left out. Explicit picks also install their
  needs: for example, ck setup --with basal adds cingulate and entorhinal (and
  their needs).
  Add Remote Builds with ck setup motor or Chat Bots with ck setup wernicke.
  You can also select them in ck setup --choose.
  Setup always includes Credential Vault and CortexKit account.
  On a computer with a desktop, bare setup also asks whether to install the
  Alfonso app. --yes includes it; without a terminal it's left out. After a No,
  bare setup leaves it out; ck setup alfonso-desktop installs it at any time.
  share-keys exchanges Broca deployment keys. Run it on both computers after pairing.
  join adds this computer to your others: it shows a code for your phone or Alfonso.
  Module settings live in per-module JSONC files. On macOS the Cerebellum
  browser extension is a separate release asset, not a binary.

  --dry-run shows the parts without changing anything. Interactive setup shows
  that list and asks before it changes anything; --yes (-y) skips that question.
  Then setup asks if this is your first computer. With --yes, in ckni, or
  without a terminal, setup makes this computer its own hub if it has no hub and
  has never linked to one. Pass --add-computer to join your other computers
  instead.
  --safety-level picks a safety level; --yes picks Balanced if the safety
  question is still open. Neither skips a question about CortexKit's settings.
  --convert requires --confirm before applying a conversion. --verbose shows the
  full operation list, settings diffs, diagnostics and child-process output.";

const SHARE_HELP: &str = "usage: ck setup share-keys --with <paired-computer>\n\nExchange Broca deployment keys after pairing two separately set-up computers. Run on both computers, naming the other by its name, fingerprint, or fed-computer member ID.";
const JOIN_HELP: &str = "usage: ck setup join [--yes|-y]\n\nAdd this computer to your others. It shows a code: scan it with your phone, or type its digits in Alfonso on another computer, and say yes there. Without such a device, choose \"Sign in instead\". An older CortexKit account program asks you to sign in and to pair instead. Steps already finished are skipped. With --yes, or without an interactive terminal, only show how to continue.";

#[derive(Debug)]
pub(super) enum Extra {
    Continue { retry: bool },
    OperatorPrompt { uninstall: bool },
    ShareKeys(String),
    Join { yes: bool },
}

/// Said instead of "Nothing was changed." when the person stops a run that has
/// already put an empty vault in place of the old one.
const NEW_VAULT_NOT_FINISHED: &str =
    "Your vault is new and empty. Run `ck setup` again, so that your modules can use it.";
const PLAN_CHANGED: &str =
    "The installation changed while the question was open. Run setup again to review the new plan.";
const UPDATED_INTO_ANOTHER_PLAN: &str = "refusal: the setup plan changed while waiting for confirmation; the update left another plan than the confirmed one";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SetupCompletion {
    Completed,
    Skipped,
    /// The person can't open the vault any more and starts from the beginning.
    /// The command does that, so no caller outside this module gets this.
    FreshStart,
    /// Nothing was done yet: an installed part is too old, and the update may
    /// run now. The command does that and starts setup over, so no caller
    /// outside this module gets this.
    UpdateFirst,
}

pub(super) async fn setup_command(
    program: &Path,
    request: &setup::SetupRequest,
    ckni: bool,
    json: bool,
) -> Result<SetupCompletion, CkError> {
    setup_command_inner(program, request, ckni, json, None, None).await
}

pub(super) async fn setup_command_at(
    program: &Path,
    request: &setup::SetupRequest,
    level: Option<SafetyLevel>,
    ckni: bool,
    args: &CkArgs,
) -> Result<SetupCompletion, CkError> {
    setup_command_inner(
        program,
        request,
        ckni,
        args.json,
        args.subc.as_deref(),
        level,
    )
    .await
}

async fn setup_command_inner(
    program: &Path,
    request: &setup::SetupRequest,
    ckni: bool,
    json: bool,
    connection: Option<&Path>,
    level: Option<SafetyLevel>,
) -> Result<SetupCompletion, CkError> {
    use subc_core::setup::presentation;

    // Before setup opens its screen and its log.
    if let Some(old) = unsupported_macos(request) {
        return Err(CkError::rejected(old.for_setup()));
    }
    let checked_index =
        setup::intel_setup_preflight(request).map_err(|error| CkError::Rejected {
            message: error.sentence().into_owned(),
            code: Some(error.code().into()),
        })?;
    if installs(request) {
        machine_cli::refuse_if_held(connection).await?;
    }
    let stdin_terminal = io::stdin().is_terminal();
    let stdout_terminal = io::stdout().is_terminal();
    if request.choose {
        interaction::check_choice_terminal(ckni, stdin_terminal, stdout_terminal)?;
    }
    let term = std::env::var("TERM").ok();
    let full_screen = presentation::full_screen_wanted(
        stdin_terminal,
        stdout_terminal,
        json,
        ckni,
        term.as_deref(),
    );
    let session = if request.choose {
        presentation::SetupSession::start_choice_terminal(request.verbose, full_screen)
    } else {
        presentation::SetupSession::start(request.verbose, full_screen)
    }
    .map_err(CkError::Message)?;
    let mut updated = None;
    let mut fresh_start = None;
    let result = loop {
        let _lender = if super::ck_terminal_confirm::asks_here_first() {
            Some(session.lend_terminal_to_questions())
        } else {
            if session.screen().is_some() {
                // The desktop's window asks. If it can't, a question in the terminal
                // would write over setup's screen.
                super::ck_terminal_confirm::finish();
            }
            None
        };
        let mut chosen = None;
        let result = {
            let _events = session.event_scope();
            run_setup(
                program,
                request,
                &session,
                SetupRunOptions {
                    ckni,
                    json,
                    connection,
                    level,
                    expected_archive: None,
                    checked_index: checked_index.as_ref(),
                    updated: updated.as_ref(),
                    chosen: Some(&mut chosen),
                    fresh_start: Some(&mut fresh_start),
                },
            )
            .await
        };
        if let Some(fresh_start) = fresh_start.take() {
            drop(_lender);
            let terminal = session.release_terminal().map_err(CkError::Message)?;
            println!("{}", moving_aside(&fresh_start));
            let sentence = {
                // The log gets the reason if it doesn't work.
                let _events = session.event_scope();
                start_from_the_beginning(program, connection, &fresh_start)
            };
            drop(terminal);
            break Err(CkError::Message(sentence));
        }
        if !matches!(result, Ok(SetupCompletion::UpdateFirst)) {
            break result;
        }
        // Setup's own events and its loan of the terminal end here: the update
        // prints for itself and may ask in the terminal.
        drop(_lender);
        let unattended = !setup_would_ask(request, stdin_terminal, stdout_terminal);
        let terminal = session.release_terminal().map_err(CkError::Message)?;
        // Without a summary on the screen, so that the reason stays readable.
        update_first::run_here(program, connection, request.verbose, unattended).await?;
        drop(terminal);
        updated = Some(update_first::Updated {
            chosen,
            ..Default::default()
        });
    };
    let result = if matches!(result, Ok(SetupCompletion::Completed)) && session.summary_incomplete()
    {
        Err(CkError::RenderedExit { exit_code: 1 })
    } else {
        result
    };
    // The screen shows an error until it closes; ck prints it afterwards.
    let error = match &result {
        Ok(_) | Err(CkError::RenderedExit { .. }) => None,
        Err(error) => Some(error.to_string()),
    };
    session.finish(error.as_deref());
    result
}

/// What the person reads while the old folders move aside.
fn moving_aside(fresh_start: &FreshStart) -> String {
    let account = fresh_start
        .account_moves_to()
        .map_or_else(String::new, |to| {
            format!(
                " The folder with your account's sign-in moves to {}.",
                to.display()
            )
        });
    format!(
        "CortexKit stops now, and its old folder moves to {}.{account} This can take a minute.",
        fresh_start.moves_to().display()
    )
}

/// Move the old data folder aside and become `ck setup` with the arguments of
/// this run. Returns only when that didn't work, with the reason.
fn start_from_the_beginning(
    program: &Path,
    connection: Option<&Path>,
    fresh_start: &FreshStart,
) -> String {
    // While somebody listens for Ctrl-C, it doesn't end this process between the
    // steps. The setup that follows has its usual way with it.
    #[cfg(unix)]
    let _interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    let args = std::env::args_os().skip(1).collect();
    tokio::task::block_in_place(|| fresh_start.run(program, args, connection))
}

/// Ask on the terminal, in setup's screen or as numbered lines.
fn ask_on_terminal(
    session: Option<&setup::presentation::SetupSession>,
    question: &ck_ui::setup::Question,
) -> Option<usize> {
    let size = terminal_size::terminal_size();
    let ask_plain = || {
        setup::presentation::ask_paragraph_question(
            question,
            size.map_or(100, |(width, _)| width.0),
            &mut io::stdin().lock(),
            &mut io::stdout().lock(),
        )
    };
    let answer = match session {
        None => ask_plain(),
        Some(session) => match session.screen() {
            Some(screen)
                if size.is_none_or(|(width, height)| {
                    ck_ui::screens::setup::paragraph_question_fits(question, width.0, height.0)
                }) =>
            {
                return screen.ask(question.clone());
            }
            // A small window would cut the text off.
            Some(_) => session.with_terminal(ask_plain).and_then(|answer| answer),
            None => {
                session.before_question();
                ask_plain()
            }
        },
    };
    answer.unwrap_or_else(|error| {
        setup::presentation::log(format!("could not ask: {error}"));
        None
    })
}

/// Ask on the terminal whether the plan on the page may run. `opening` is what the
/// page says above the parts.
fn confirm_on_terminal(
    session: &setup::presentation::SetupSession,
    question: ck_ui::setup::Question,
    opening: &[String],
) -> Result<bool, CkError> {
    if let Some(screen) = session.screen() {
        let whole_page = terminal_size::terminal_size().is_none_or(|(width, height)| {
            ck_ui::screens::setup::header_fits(&opening.join("\n"), &question, width.0, height.0)
        });
        return Ok(if whole_page {
            screen.ask(question)
        } else {
            ask_on_terminal(Some(session), &opening::question(opening))
        } == Some(0));
    }
    let answer = confirm_setup(&mut io::stdin().lock(), &mut io::stdout().lock())
        .map_err(|error| CkError::Message(format!("could not confirm setup: {error}")));
    session.account_for_answer_line();
    answer
}

/// End a run whose plan the person declined.
fn declined(
    session: &setup::presentation::SetupSession,
    vault: &Vault,
) -> Result<SetupCompletion, CkError> {
    if *vault == Vault::New {
        return Err(CkError::Message(NEW_VAULT_NOT_FINISHED.into()));
    }
    setup::presentation::emit(setup::presentation::SetupEvent::NothingChanged);
    session
        .check()
        .map(|()| SetupCompletion::Skipped)
        .map_err(CkError::Message)
}

/// Whether the run puts something on this computer. Removing CortexKit and a look
/// at the plan also work where nothing may run.
fn installs(request: &setup::SetupRequest) -> bool {
    !request.uninstall && !request.dry_run
}

async fn check_restore_before_setup(
    connection: Option<&Path>,
    request: &setup::SetupRequest,
    plan: &setup::SetupPlan,
) -> Result<(), CkError> {
    if installs(request) && plan.operations.iter().any(changes_programs) {
        subc_core::restore::refuse_program_change(connection, false)
            .await
            .map_err(CkError::rejected)?;
    }
    Ok(())
}

fn changes_programs(operation: &setup::SetupOperation) -> bool {
    use setup::SetupOperation::*;
    matches!(
        operation,
        InstallComponent { .. }
            | RepairProgramFiles { .. }
            | AdoptRunningCk { .. }
            | LinkCkni { .. }
            | RemoveComponent { .. }
            | RemoveManagedComponent { .. }
            | InstallLocalMcp
    )
}

#[cfg(test)]
#[test]
fn restore_gate_applies_to_setup_program_changes_but_not_program_checks() {
    use subc_core::setup::{Component, SetupOperation};
    let component = Component::Basal;
    assert!(changes_programs(&SetupOperation::InstallComponent {
        component
    }));
    assert!(changes_programs(&SetupOperation::InstallLocalMcp));
    assert!(!changes_programs(&SetupOperation::CheckProgramFiles {
        component
    }));
    assert!(!changes_programs(&SetupOperation::ConfigureComponent {
        component
    }));
}

/// What the person should know before CortexKit goes. A copy shares the entry in
/// the account with the computer that it came from, so removing that entry would
/// hit the good one.
fn before_removal(held: bool) -> &'static str {
    if held {
        "Your account and the other computer aren't changed."
    } else {
        setup::BEFORE_REMOVAL
    }
}

/// The entry in the account belongs to the good computer, too.
#[cfg(test)]
#[test]
fn removing_a_copy_doesnt_send_anybody_to_the_account() {
    let copy = before_removal(true);
    assert_eq!(copy, "Your account and the other computer aren't changed.");
    assert!(!copy.contains("devices remove"));
    assert!(before_removal(false).contains("devices remove"));
}

/// Why setup can't run on this Mac. Removing CortexKit works on every macOS.
fn unsupported_macos(request: &setup::SetupRequest) -> Option<setup::MacosTooOld> {
    (!request.uninstall).then(setup::macos_too_old).flatten()
}

struct SetupRunOptions<'a> {
    ckni: bool,
    json: bool,
    connection: Option<&'a Path>,
    level: Option<SafetyLevel>,
    expected_archive: Option<&'a str>,
    checked_index: Option<&'a setup::SignedIndex>,
    /// Set for the run after an update. It doesn't offer another one.
    updated: Option<&'a update_first::Updated>,
    /// Where a checklist run leaves its answer for the run after an update.
    chosen: Option<&'a mut Option<BTreeSet<setup::Component>>>,
    /// Where a run leaves it that the person starts from the beginning. Without
    /// it nobody is asked about that.
    fresh_start: Option<&'a mut Option<FreshStart>>,
}

async fn run_setup(
    program: &Path,
    request: &setup::SetupRequest,
    session: &subc_core::setup::presentation::SetupSession,
    options: SetupRunOptions<'_>,
) -> Result<SetupCompletion, CkError> {
    use subc_core::setup::presentation::{self, SetupEvent};

    let SetupRunOptions {
        ckni,
        json,
        connection,
        level,
        expected_archive,
        checked_index,
        updated,
        chosen,
        fresh_start,
    } = options;
    if updated.is_none() && !request.uninstall {
        if let Some(line) = setup::unreadable_macos() {
            presentation::log(line);
        }
    }
    let settings_path = subc_daemon::daemon_config::default_config_path();
    let stream = session.stream();
    let (stdin_terminal, stdout_terminal) = (
        stream.is_some() || io::stdin().is_terminal(),
        stream.is_some() || io::stdout().is_terminal(),
    );
    let may_ask = !ckni && setup_would_ask(request, stdin_terminal, stdout_terminal);
    // Only a terminal asks for the vault's password. The stream has none.
    let password_prompt = (may_ask && !json)
        .then(|| session.password_prompt())
        .flatten();
    // The offer to start again with an empty vault, for the same person.
    let question_prompt = password_prompt
        .as_ref()
        .filter(|_| setup::renews_vault(request))
        .and_then(|_| session.question_prompt());
    let mut wanted = None;
    // A preview changes nothing, and uninstalling must work without the password.
    let needs_vault = !request.dry_run && !request.uninstall;
    if request.uninstall && !request.dry_run {
        subc_core::restore::refuse_program_change(connection, true)
            .await
            .map_err(CkError::rejected)?;
    }
    let health = if needs_vault {
        Some(vault_lock::look_with_causes(connection).await)
    } else {
        None
    };
    let early_page = may_ask && !json && !request.dry_run;
    let installation = opening::installation(request);
    let compact_opening = stdin_terminal
        && stdout_terminal
        && !json
        && !request.dry_run
        && stream.is_none()
        && installation.is_some()
        && setup::is_bare_setup(request);
    // Let an unattended run refuse a locked vault before looking at other parts.
    let mut resuming = None;
    let mut asked_about_points = false;
    if early_page && stream.is_none() && expected_archive.is_none() && updated.is_none() {
        if let Some(installation) = installation {
            let mut left = opening::pending(
                installation,
                connection,
                health.as_ref().map(|(vault, _)| vault),
            )
            .await;
            if opening::asks_about_pending(&left) {
                let page = opening::page_without_plan(
                    program,
                    connection,
                    request,
                    session,
                    &mut left,
                    compact_opening,
                )
                .await;
                if compact_opening {
                    // A password, app choice, or update can come before the plan.
                    // Put the opening above it instead of asking for a second yes.
                    presentation::emit(SetupEvent::TerminalOpening {
                        lines: page.unwrap_or_else(|| opening::points(&left, true)),
                    });
                } else if let Some(lines) = page {
                    asked_about_points = true;
                    if ask_on_terminal(Some(session), &opening::question(&lines)) != Some(0) {
                        presentation::emit(SetupEvent::NothingChanged);
                        return Ok(SetupCompletion::Skipped);
                    }
                    // Without the screen, these lines still stand above the next question.
                    if session.screen().is_some() {
                        presentation::emit(SetupEvent::Opening { lines });
                    }
                } else {
                    presentation::emit(SetupEvent::Opening {
                        lines: opening::points(&left, false),
                    });
                }
            }
            resuming = Some(left);
        }
    }
    let mut vault = Vault::Unknown;
    if let Some(health) = health {
        let start_again = start_again(&question_prompt, None, &mut wanted);
        vault =
            match vault_lock::open_seen(connection, health, password_prompt.as_ref(), start_again)
                .await
            {
                Ok(vault) => vault,
                Err(refusal) => return locked_vault(session, refusal, wanted, fresh_start),
            };
    }
    if resuming.is_none() && expected_archive.is_none() && updated.is_none() {
        if let Some(installation) = installation {
            resuming = Some(if early_page && stream.is_some() {
                opening::pending(installation, connection, Some(&vault)).await
            } else {
                installation.left_over().into_iter().collect()
            });
        }
    }
    let installed = matches!(installation, Some(Installation::Installed { vault: true }));
    let pending_after_update = if installed
        && updated.is_some()
        && early_page
        && !request.optional_components.is_empty()
    {
        opening::pending(
            installation.expect("installed before update"),
            connection,
            Some(&vault),
        )
        .await
    } else {
        Vec::new()
    };
    let backend = match (expected_archive, stream) {
        (Some(archive), Some(stream)) => setup::SetupBackend::current_for_bootstrap_handoff(
            program,
            archive,
            stream,
            env!("CARGO_BIN_NAME") == "ck-under-test",
        ),
        (None, _) => setup::SetupBackend::current_for_request_with_index(
            program,
            request,
            connection,
            checked_index,
        ),
        (Some(_), None) => unreachable!("only stream setup parses an expected archive"),
    };
    if let Err(error) = &backend {
        if installs(request) && error.starts_with(setup::INSTALLER_BUSY) {
            subc_core::restore::refuse_program_change(connection, false)
                .await
                .map_err(CkError::rejected)?;
        }
    }
    let mut backend = backend.map_err(|error| {
        if request.choose {
            choice_preflight_error(stream, error)
        } else {
            setup_preflight_error(stream, error)
        }
    })?;
    // The step above can have started the service, and the vault with it.
    if needs_vault && vault == Vault::Unknown {
        let control = backend.vault_recovery_control();
        let start_again = start_again(&question_prompt, control, &mut wanted);
        vault = match vault_lock::open(connection, password_prompt.as_ref(), start_again).await {
            Ok(vault) => vault,
            Err(refusal) => return locked_vault(session, refusal, wanted, fresh_start),
        };
    }
    if let Some(prompt) = password_prompt {
        backend.set_password_prompt(prompt);
    }
    if let Some(prompt) = question_prompt {
        backend.set_question_prompt(prompt);
    }
    backend.set_rescan_preview(preview_rescan_restart_required);
    if stream.is_none() {
        backend.set_rescan_renderer(super::ck_rescan_text::print_rescan_table);
    }
    if request.choose {
        let (update, answer) = run_choice_setup(
            backend, program, connection, request, session, updated, chosen,
        )
        .await?;
        let Some(update) = update else {
            return Ok(answer);
        };
        return Box::pin(run_setup(
            program,
            request,
            session,
            SetupRunOptions {
                ckni,
                json,
                connection,
                level,
                expected_archive,
                checked_index,
                updated: Some(&update),
                chosen: None,
                fresh_start: None,
            },
        ))
        .await;
    }
    let mut resolved = request.clone();
    if !installation_use::prepare(&mut backend, session, &mut resolved, may_ask && !json)? {
        presentation::emit(SetupEvent::NothingChanged);
        return Ok(SetupCompletion::Skipped);
    }
    let chosen_app = app_offer::App::chosen(&mut backend, &mut resolved);
    let request = &resolved;
    let mut observed = backend.observe(request).map_err(CkError::Message)?;
    if let Some(stream) = stream {
        stream.start(observed.available_core_version.as_deref());
    }
    // A first install that has just placed this `ck` has nothing older.
    let mut update = expected_archive
        .is_none()
        .then(|| update_first::needed(&observed, request, updated))
        .flatten();
    let mut update_rows = Vec::new();
    if let Some(needed) = &update {
        if !request.dry_run {
            subc_core::restore::refuse_program_change(connection, false)
                .await
                .map_err(CkError::rejected)?;
        }
        if stream.is_none() && !request.dry_run {
            return update_first::offer(
                session,
                needed,
                request,
                ckni,
                (stdin_terminal, stdout_terminal),
                vault == Vault::New,
            );
        }
        let (digest, rows) = match update_first::review(program, connection).await {
            Ok(reviewed) => reviewed,
            Err(error) => return update_first::cannot_plan(session, needed, &error),
        };
        if !needed.is_done_by(&rows) {
            // The update leaves out what is in the way.
            update = None;
        } else if let (Some(stream), false) = (stream, request.dry_run) {
            let plan = setup::plan_setup(needed.after(), request);
            operator_prompt::plan(request, &plan, session);
            let mut started = backend.presentation_start(needed.after(), &plan, request);
            setup::UpdateFirst::add_to_plan(&mut started, &rows);
            let SetupEvent::Started { parts, .. } = &started else {
                unreachable!("presentation_start always returns Started");
            };
            let confirmed = parts.clone();
            let mut question = if let Some(left) = &resuming {
                let lines = opening::for_plan(left, &started, &plan).lines;
                let question = opening::question(&lines);
                presentation::emit(SetupEvent::Opening { lines });
                question
            } else {
                presentation::confirm_question(false)
            };
            backend.show_plan(started);
            // Neither the question nor the update may find the lock taken.
            drop(backend);
            question.body.insert(0, needed.sentence(false));
            let meta = presentation::StreamQuestion::new("confirm_plan", "Cancel setup");
            if stream.ask(question, meta) != Some(0) {
                presentation::emit(SetupEvent::NothingChanged);
                return Ok(SetupCompletion::Skipped);
            }
            let update = update_first::run_in_stream(stream, program, connection, &digest, &rows)?;
            let update = update_first::Updated {
                confirmed: Some(confirmed),
                ..update
            };
            return Box::pin(run_setup(
                program,
                request,
                session,
                SetupRunOptions {
                    ckni,
                    json,
                    connection,
                    level,
                    expected_archive,
                    checked_index,
                    updated: Some(&update),
                    chosen: None,
                    fresh_start: None,
                },
            ))
            .await;
        } else {
            session.important(&needed.sentence(true));
            observed = needed.after().clone();
            update_rows = rows;
        }
    }
    let mut plan = setup::plan_setup(&observed, request);

    if let Some(refusal) = setup_plan_refusal(session, &observed, &plan, request) {
        return refusal;
    }
    let mut request = request.clone();
    let app = match chosen_app {
        Some(app) => app,
        None => app_offer::App::offer(
            session,
            &mut backend,
            &mut request,
            &mut observed,
            may_ask && !json,
        )?,
    };
    let request = &request;
    if let Some(left) = &mut resuming {
        left.retain(|item| match item {
            setup::left_over::LeftOver::NoAlfonso => false,
            setup::left_over::LeftOver::VaultLocked => !matches!(vault, Vault::Open | Vault::New),
            _ => true,
        });
        if early_page && stream.is_none() {
            left.extend(app.missing_at_opening(request));
        }
    }
    if request.with_app {
        plan = setup::plan_setup(&observed, request);
        if let Some(refusal) = setup_plan_refusal(session, &observed, &plan, request) {
            return refusal;
        }
    }
    check_restore_before_setup(connection, request, &plan).await?;

    let questions = questions::FollowUps::for_request(
        request,
        installed,
        resuming.as_deref().unwrap_or(&pending_after_update),
    );
    // The local message bus doesn't need Connected Devices. Making or joining
    // a hub shared with other computers does.
    let federation = !installation_use::small(request)
        || observed.component_state(setup::Component::Callosum) != setup::ComponentState::Missing;
    let mut computer = request.computer.filter(|_| federation);
    let alfonso = app_offer::alfonso_is_there(request);
    let mut recovery = recovery::Offer::new(
        session,
        program,
        connection,
        backend.vault_recovery_control(),
        may_ask && !json && !request.dry_run && !request.uninstall,
        installation_use::small(request),
        alfonso,
    );
    // The recovery key's step treats a vault that this run made as a first one.
    let vault_installed = vault != Vault::New
        && observed.component_state(setup::Component::Claustrum) != setup::ComponentState::Missing;

    if plan.mutation_count() == 0 && request.uninstall {
        if !request.dry_run {
            backend
                .finish_unchanged_install(true)
                .map_err(CkError::Message)?;
        }
        if stream.is_some() {
            let started = backend.presentation_start(&observed, &plan, request);
            backend.show_plan(started);
        }
        for line in setup_no_change_summary(&observed, request) {
            session.important(&line);
        }
        for line in backend.unmanaged_uninstall_notes() {
            session.important(&line);
        }
        if !request.dry_run && !json {
            backend.show_uninstall_data_summary();
        }
        log_setup_outcomes(&plan);
        if stream.is_some() {
            presentation::emit(SetupEvent::Summary { settings_path });
        }
        return session
            .check()
            .map(|()| SetupCompletion::Skipped)
            .map_err(CkError::Message);
    }

    let mut operator_prompt = operator_prompt::plan(request, &plan, session);
    let mut started = backend.presentation_start(&observed, &plan, request);
    setup::UpdateFirst::add_to_plan(&mut started, &update_rows);
    let parts = match &started {
        SetupEvent::Started { parts, .. } => parts.clone(),
        _ => unreachable!("presentation_start always returns Started"),
    };
    let confirmed_before_update = updated.is_some_and(|update| update.confirmed.is_some());
    let opening_page = resuming
        .as_ref()
        .map(|left| opening::plan_page(left, &started, &plan, compact_opening));
    if let Some(update) = updated.filter(|_| confirmed_before_update) {
        // The stream names its plan once. That was before the update.
        if !update.covers(&parts) {
            return Err(setup_preflight_error(
                stream,
                UPDATED_INTO_ANOTHER_PLAN.into(),
            ));
        }
        backend.show_kept_key_notice();
        update.settle_others(&parts);
    } else {
        if let Some(page) = &opening_page {
            let lines = page.lines.clone();
            presentation::emit(if compact_opening {
                SetupEvent::TerminalOpening { lines }
            } else {
                SetupEvent::Opening { lines }
            });
        } else if compact_opening && updated.is_some() {
            // The first page described what would happen before the update.
            presentation::emit(SetupEvent::Opening { lines: Vec::new() });
        }
        backend.show_plan(started);
    }
    if request.uninstall {
        let line = match subc_core::machine::look_checked(connection).await {
            Ok(held) => before_removal(held.is_some()),
            Err(_) => subc_core::machine::UNKNOWN_COMPUTER,
        };
        session.important(line);
    }
    log_setup_outcomes(&plan);
    if !json || stream.is_some() {
        backend.show_kept_part_notices(request, &observed, &plan);
    }
    if stream.is_some() {
        if let Some(line) = setup::parts_waiting_for_update(&observed, request) {
            presentation::emit(SetupEvent::StreamNote {
                kind: "text",
                line,
                lines: Vec::new(),
            });
        }
    }
    let checks_only = opening_page.as_ref().is_some_and(|page| !page.changes);
    // A plan that changes nothing needs no yes. The open points do, because the
    // questions about them come next.
    if let (Some(left), Some(page)) = (&resuming, &opening_page) {
        if opening::asks_about_pending(left) && early_page && checks_only && !asked_about_points {
            let paused = backend
                .pause_confirmation(&plan, request)
                .map_err(CkError::Message)?;
            let confirmed = match stream {
                Some(stream) => {
                    stream.ask(
                        opening::question(&page.lines),
                        presentation::StreamQuestion::new("confirm_plan", "Cancel setup"),
                    ) == Some(0)
                }
                None => confirm_on_terminal(session, opening::confirm_plan(), &page.lines)?,
            };
            if !confirmed {
                return declined(session, &vault);
            }
            backend
                .resume_confirmation(paused, request, &observed, &plan)
                .map_err(|error| setup_preflight_error(stream, error))?;
        }
    }
    let checks_program_files = plan.checks_program_files();
    if checks_program_files {
        for outcome in &plan.outcomes {
            if let setup::PlanOutcome::SetupNote { message } = outcome {
                if stream.is_some() {
                    presentation::log(message);
                } else {
                    session.important(message);
                }
            }
        }
        if plan.mutation_count() == 0 {
            if !request.dry_run && backend.check_existing_parts(&plan).is_err() {
                presentation::emit(SetupEvent::Unfinished);
                presentation::emit(SetupEvent::Summary { settings_path });
                return Err(CkError::RenderedExit { exit_code: 1 });
            }
            for part in parts {
                presentation::working(part.component, "checking program files");
                backend.complete_checked_programs(part.component);
            }
            if !request.dry_run {
                backend.note_vault_key();
                drop(backend);
                protection::finish(connection, true, alfonso);
            }
            app_offer::say_what_is_missing(
                session,
                connection,
                request,
                &app,
                app_offer::Told::default(),
            )
            .await;
            presentation::emit(SetupEvent::Summary { settings_path });
            return session
                .check()
                .map(|()| SetupCompletion::Completed)
                .map_err(CkError::Message);
        }
    }
    let has_synapse = !request.uninstall
        && !request.dry_run
        && !checks_program_files
        && (questions.pending_search_models
            || questions.models
                && parts
                    .iter()
                    .any(|part| part.component == setup::Component::Synapse));
    let has_vault = parts
        .iter()
        .any(|part| part.component == setup::Component::Claustrum)
        && !checks_program_files;
    let may_offer_model = may_ask && !json;
    let may_join = may_ask && !json;
    let safety_interactive = stream.is_some() || safety_cli::interactive(ckni, json);
    if request.dry_run && (has_vault || request.uninstall) {
        recovery.note_only(vault_installed);
    }

    if plan.mutation_count() == 0 && update.is_none() {
        if !request.dry_run {
            backend
                .finish_unchanged_install(false)
                .map_err(CkError::Message)?;
            app.note_answer(&mut backend);
            if backend.check_existing_parts(&plan).is_err() {
                presentation::emit(SetupEvent::Unfinished);
                presentation::emit(SetupEvent::Summary { settings_path });
                return Err(CkError::RenderedExit { exit_code: 1 });
            }
        }
        for part in parts {
            presentation::working(part.component, "checking");
            backend.complete_unchanged_part(part.component);
        }
        let synapse = (has_synapse && !backend.part_has_health_problem(setup::Component::Synapse))
            .then(|| backend.synapse_backend_check());
        if !request.dry_run {
            backend.note_vault_key();
        }
        let window_can_add = stream.is_some_and(|_| {
            !request.dry_run && federation && backend.add_computer_parts_installed()
        });
        drop(backend);
        let mut well = true;
        if !request.dry_run {
            if let Some(answer) = computer {
                setup::remember_computer(answer);
            }
            let offers_code = may_join && stream.is_none() && federation;
            let mut adding = None;
            if offers_code && computer == Some(setup::SetupComputer::Additional) {
                adding = Some(ck_hub_setup::Adding::begin(program, connection).await);
            } else if offers_code
                && computer.is_none()
                && questions.computers
                && setup::joins_other_computers()
                && !ck_hub_setup::has_joined_others(connection).await
            {
                // The person said that this computer joins others, and it hasn't. It
                // can even be in their account already, waiting for their "Continue".
                let begun = ck_hub_setup::Adding::begin(program, connection).await;
                if !matches!(begun, ck_hub_setup::AddCode::Unavailable) {
                    adding = Some(begun);
                    computer = Some(setup::SetupComputer::Additional);
                }
            }
            if let Some(stream) = stream.filter(|_| window_can_add) {
                let additional = computer == Some(setup::SetupComputer::Additional)
                    || (computer.is_none()
                        && questions.computers
                        && setup::joins_other_computers()
                        && !ck_hub_setup::has_joined_others(connection).await);
                if additional
                    && operator_prompt::before_a_confirmation(
                        session,
                        &mut operator_prompt,
                        may_ask && !json,
                    )
                    .await
                    && offer_add_computer(stream, program, connection).await
                {
                    computer = Some(setup::SetupComputer::Additional);
                }
            }
            let joining = computer == Some(setup::SetupComputer::Additional);
            let recovery_result = async {
                let recovery_done = !has_vault
                    || !questions.recovery_key
                    || recovery.at_vault_boundary(vault_installed, computer)?;
                if joining {
                    if may_join && stream.is_none() {
                        // Pairing needs it: a person confirms it on this computer.
                        operator_prompt::finish(session, operator_prompt.take(), true).await;
                    }
                    well &= join_summary(session, program, may_join, adding.take()).await;
                } else if federation && computer.is_none() && !may_ask {
                    well = !ck_hub_setup::failed(
                        ck_hub_setup::run_automatic(
                            connection,
                            plan.configures_message_bus(),
                            true,
                            false,
                        )
                        .await,
                    );
                }
                if !recovery_done {
                    recovery.after_join()?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = recovery_result {
                presentation::emit(SetupEvent::Unfinished);
                presentation::emit(SetupEvent::Summary { settings_path });
                return Err(recovery_error(&recovery, error));
            }
        }
        if let Some(check) = synapse.filter(|_| !installation_use::small(request)) {
            synapse::offer(
                session,
                connection,
                may_offer_model,
                true,
                questions.speech,
                check,
                false,
            )
            .await?;
        }
        let mut safety =
            safety_cli::after_setup(connection, request, level, safety_interactive, session).await;
        well &= safety.well;
        operator_prompt::finish(session, operator_prompt, may_ask && !json).await;
        let protected = !request.dry_run && protection::finish(connection, well, alfonso);
        safety.finish(connection, protected, session).await;
        let told = app_offer::Told {
            safety: safety.told,
            ..app_offer::Told::default()
        };
        app_offer::say_what_is_missing(session, connection, request, &app, told).await;
        if !installation_use::small(request) {
            setup::report_engine_omission(&observed, request);
        }
        if well && !ckni {
            super::connect_cli::after_setup(
                request,
                session,
                connection,
                stdin_terminal && stdout_terminal && !json,
            )
            .await?;
        }
        if !request.dry_run {
            newer_parts::note_service_update(&observed);
        }
        presentation::emit(SetupEvent::Summary { settings_path });
        return session
            .check()
            .map(|()| SetupCompletion::Completed)
            .map_err(CkError::Message);
    }

    if request.dry_run {
        // The established detailed renderers are the verbose view and the log;
        // the normal dry run shows only the part rows from the same plan.
        backend.print_dry_run(&plan).map_err(CkError::Message)?;
        backend
            .print_proposed_diffs(&plan, request)
            .map_err(CkError::Message)?;
        setup::report_engine_omission(&observed, request);
        presentation::emit(SetupEvent::Summary { settings_path });
        return session
            .check()
            .map(|()| SetupCompletion::Skipped)
            .map_err(CkError::Message);
    }

    let confirmed = confirmed_before_update || checks_only;
    if !confirmed {
        ckni_refuses_to_ask(ckni, request, stdin_terminal, stdout_terminal)?;
    }
    let asks = !confirmed && setup_would_ask(request, stdin_terminal, stdout_terminal);
    let back_root = (request.uninstall && super::connect_cli::OFFERED)
        .then(setup::data_directory)
        .transpose()
        .map_err(CkError::Message)?;
    let back_summary = back_root
        .as_deref()
        .map(setup::own_apps::back_summary)
        .transpose()
        .map_err(super::connect_cli::setup_error)?
        .flatten();
    let back_note = back_summary
        .as_ref()
        .map(|summary| summary.before_removal(false));
    let mut paused = asks
        .then(|| backend.pause_confirmation(&plan, request))
        .transpose()
        .map_err(CkError::Message)?;
    let confirmed = confirmed
        || interaction::confirm_setup_if_interactive(
            request,
            stdin_terminal,
            stdout_terminal,
            || {
                if let Some(stream) = stream {
                    let mut meta =
                        presentation::StreamQuestion::new("confirm_plan", "Cancel setup");
                    meta.danger = request.uninstall.then_some(0);
                    let mut question = opening_page.as_ref().map_or_else(
                        || presentation::confirm_question(request.uninstall),
                        |page| opening::question(&page.lines),
                    );
                    question.body.extend(back_note.iter().cloned());
                    return Ok(stream.ask(question, meta) == Some(0));
                }
                let mut question = if request.uninstall {
                    presentation::uninstall_question(vault_installed)
                } else if resuming.is_some() || updated.is_some() {
                    opening::confirm_plan()
                } else {
                    presentation::confirm_question(false)
                };
                question.body.extend(back_note.iter().cloned());
                if session.screen().is_none() && request.uninstall && !json {
                    for line in &question.body {
                        session.important(line);
                    }
                }
                let opening = opening_page.as_ref().map_or(&[][..], |page| &page.lines);
                confirm_on_terminal(session, question, opening)
            },
        )?;
    if !confirmed {
        return declined(session, &vault);
    }
    // A computer that already belongs to others isn't asked whether it is the first.
    // Only a Connected Devices that was here before this run can know about others.
    let joined = federation
        && observed.component_state(setup::Component::Callosum) != setup::ComponentState::Missing
        && may_ask
        && computer.is_none()
        && plan.configures_message_bus()
        && questions.computers
        && ck_hub_setup::has_joined_others(connection).await;
    // A new computer must join before the vault can see the other computer's key.
    // Ask before applying so a first computer can set up recovery at the vault step.
    if federation && has_vault && plan.configures_message_bus() && questions.computers {
        computer = computer.or_else(|| ask_computer(session, may_ask && !joined));
    }
    let back_guard = if let Some(root) = back_root.as_deref() {
        if paused.is_none() {
            paused = Some(backend.begin_question().map_err(CkError::Message)?);
        }
        Some(
            super::connect_cli::before_removal(
                root,
                back_summary.as_ref(),
                Some(session),
                connection,
                stdin_terminal && stdout_terminal,
                json,
            )
            .await?,
        )
    } else {
        None
    };
    if let Some(paused) = paused {
        backend
            .resume_confirmation(paused, request, &observed, &plan)
            .map_err(|error| setup_preflight_error(stream, error))?;
    }
    let joining = computer == Some(setup::SetupComputer::Additional);
    let mut recovered_before_join = false;
    let replaced = backend.vault_replaced();
    let data_existed = backend.vault_data_existed();
    backend.allow_desktop_placement_prompt(
        !ckni && (stream.is_some() || (stdin_terminal && stdout_terminal)),
        request.optional_components == [setup::Component::AlfonsoDesktop] && !request.choose,
    );
    if let Err(error) = backend.apply_plan_with_vault_ready(&plan, request, || {
        if !questions.recovery_key {
            return Ok(());
        }
        let existing = vault_existed_for_recovery(
            vault_installed,
            data_existed.load(Ordering::Relaxed),
            vault == Vault::New || replaced.load(Ordering::Relaxed),
        );
        recovered_before_join = recovery.at_vault_boundary(existing, computer)?;
        Ok(())
    }) {
        presentation::log(format!("setup stopped: {error}"));
        if let (Some(wanted), Some(slot)) = (backend.take_fresh_start(), fresh_start) {
            *slot = Some(wanted);
            return Ok(SetupCompletion::FreshStart);
        }
        session.freeze();
        presentation::emit(SetupEvent::Unfinished);
        presentation::emit(SetupEvent::Summary { settings_path });
        session.check().map_err(CkError::Message)?;
        return Err(CkError::RenderedExit {
            exit_code: if recovery.interrupted { 130 } else { 1 },
        });
    }
    if checks_program_files {
        drop(backend);
        protection::finish(connection, true, alfonso);
        app_offer::say_what_is_missing(
            session,
            connection,
            request,
            &app,
            app_offer::Told::default(),
        )
        .await;
        presentation::emit(SetupEvent::Summary { settings_path });
        return session
            .check()
            .map(|()| SetupCompletion::Completed)
            .map_err(CkError::Message);
    }
    if let Some(guard) = back_guard {
        guard
            .forget_journal()
            .map_err(super::connect_cli::setup_error)?;
    }
    if checks_only {
        backend.note_repairs_found();
    }
    if let Some(stream) = stream {
        stream.set_installed_app(backend.installed_app());
    }
    // Before `ck account` has a code to show, it makes this computer's keys, and that
    // can take a minute. It does so while setup goes on with its other steps.
    // Dropping this ends the program, so an early end of setup does, too.
    let devices = setup::Component::Callosum;
    let mut adding = if joining
        && may_join
        && stream.is_none()
        && federation
        && !request.uninstall
        && !backend.part_install_failed(devices)
        && !backend.part_has_health_problem(devices)
    {
        Some(ck_hub_setup::Adding::begin(program, connection).await)
    } else {
        None
    };
    let window_can_add = stream.is_some_and(|_| {
        federation && !request.uninstall && backend.add_computer_parts_installed()
    });
    let app_opening_hint = !request.uninstall
        && backend.app_placed()
        && !(stream.is_some() && backend.installed_app().is_some());
    app.note_answer(&mut backend);
    let synapse = (has_synapse
        && !backend.part_install_failed(setup::Component::Synapse)
        && !backend.part_has_health_problem(setup::Component::Synapse))
    .then(|| backend.synapse_backend_check());
    let chat_bots = chat_bots_summary(&backend, &plan);
    let mut well = backend.finished_everything();
    let release_recheck =
        if !request.uninstall && !json && (stdout_terminal || stream.is_some()) && well {
            backend.release_recheck(&plan, &observed)
        } else {
            None
        };
    // The install has committed. Do not hold its lock while asking about the model or the hub.
    drop(backend);
    let bus_installed = plan.configures_message_bus();
    if !request.uninstall && federation {
        if bus_installed {
            session.freeze();
            if !has_vault && questions.computers {
                computer = computer.or_else(|| ask_computer(session, may_ask && !joined));
            }
        }
        if let Some(stream) = stream.filter(|_| window_can_add) {
            let additional = computer == Some(setup::SetupComputer::Additional)
                || (computer.is_none()
                    && questions.computers
                    && setup::joins_other_computers()
                    && !ck_hub_setup::has_joined_others(connection).await);
            if additional
                && operator_prompt::before_a_confirmation(
                    session,
                    &mut operator_prompt,
                    may_ask && !json,
                )
                .await
                && offer_add_computer(stream, program, connection).await
            {
                computer = Some(setup::SetupComputer::Additional);
            }
        }
        if let Some(answer) = computer {
            setup::remember_computer(answer);
        }
        match computer {
            Some(setup::SetupComputer::Additional) => {
                if may_join && stream.is_none() {
                    // Pairing needs it: a person confirms it on this computer.
                    operator_prompt::finish(session, operator_prompt.take(), true).await;
                }
                well &= join_summary(session, program, may_join, adding.take()).await;
            }
            None if !may_ask || joined => {
                well &= !ck_hub_setup::failed(
                    ck_hub_setup::run_automatic(connection, bus_installed, true, false).await,
                );
            }
            _ if bus_installed => {
                well &= ck_hub_setup::run_first_computer(
                    connection,
                    computer == Some(setup::SetupComputer::First),
                )
                .await;
            }
            _ => {}
        }
    }
    if has_vault
        && questions.recovery_key
        && !request.uninstall
        && joining
        && !recovered_before_join
    {
        if let Err(error) = recovery.after_join() {
            presentation::emit(SetupEvent::Unfinished);
            presentation::emit(SetupEvent::Summary { settings_path });
            return Err(recovery_error(&recovery, error));
        }
    }
    if let Some(check) = synapse.filter(|_| !installation_use::small(request)) {
        synapse::offer(
            session,
            connection,
            may_offer_model,
            true,
            questions.speech,
            check,
            installs_engine(&plan, &observed),
        )
        .await?;
    }
    let mut safety =
        safety_cli::after_setup(connection, request, level, safety_interactive, session).await;
    well &= safety.well;
    operator_prompt::finish(session, operator_prompt, may_ask && !json).await;
    let protected = !request.uninstall && protection::finish(connection, well, alfonso);
    safety.finish(connection, protected, session).await;
    let told = app_offer::Told {
        safety: safety.told,
        // The summary of the join names every step that is left.
        sign_in: computer == Some(setup::SetupComputer::Additional),
    };
    app_offer::say_what_is_missing(session, connection, request, &app, told).await;
    if app_opening_hint {
        let place = if cfg!(target_os = "macos") {
            "Alfonso is in your Applications folder. Open it there, or run ck app open alfonso-desktop."
        } else if cfg!(windows) {
            "Open Alfonso from the Start menu."
        } else {
            "Open Alfonso from your applications menu."
        };
        // An app that shows Setup says this with its own pages.
        if stream.is_some() {
            presentation::notice(place);
        } else {
            presentation::important(place);
        }
    }
    if !installation_use::small(request) {
        setup::report_engine_omission(&observed, request);
    }
    newer_parts::say_if_newer(release_recheck, alfonso).await;
    if well && !ckni {
        super::connect_cli::after_setup(
            request,
            session,
            connection,
            stdin_terminal && stdout_terminal && !json,
        )
        .await?;
    }
    if !request.uninstall {
        newer_parts::note_service_update(&observed);
    }
    if let Some(note) = chat_bots {
        presentation::emit(note);
    }
    presentation::emit(SetupEvent::Summary { settings_path });
    session
        .check()
        .map(|()| SetupCompletion::Completed)
        .map_err(CkError::Message)
}

fn vault_existed_for_recovery(installed: bool, data_existed: bool, replaced: bool) -> bool {
    // Uninstall can keep the vault data without keeping the program.
    (installed || data_existed) && !replaced
}

fn start_again<'a>(
    ask: &Option<setup::vault_password::QuestionPrompt>,
    control: Option<setup::ModuleControl>,
    fresh_start: &'a mut Option<FreshStart>,
) -> Option<vault_lock::StartAgain<'a>> {
    ask.clone().map(|ask| vault_lock::StartAgain {
        ask,
        fresh_start,
        control,
    })
}

/// The end of a run that found the vault locked. It changed nothing. `wanted`
/// is there when the person starts from the beginning, and `slot` takes it.
fn locked_vault(
    session: &setup::presentation::SetupSession,
    refusal: vault_lock::Refusal,
    wanted: Option<FreshStart>,
    slot: Option<&mut Option<FreshStart>>,
) -> Result<SetupCompletion, CkError> {
    match (wanted, slot) {
        (Some(wanted), Some(slot)) => {
            *slot = Some(wanted);
            Ok(SetupCompletion::FreshStart)
        }
        _ => Err(locked_vault_error(session, refusal)),
    }
}

/// What a run that found the vault locked says, and to whom.
fn locked_vault_error(
    session: &setup::presentation::SetupSession,
    refusal: vault_lock::Refusal,
) -> CkError {
    let (sentence, origin) = match refusal {
        vault_lock::Refusal::Say(sentence) => (sentence, None),
        vault_lock::Refusal::Reported(sentence, origin) => (sentence, Some(origin)),
        vault_lock::Refusal::Unanswered if session.choice_stopping() => {
            return CkError::RenderedExit { exit_code: 130 };
        }
        vault_lock::Refusal::Unanswered => (vault_lock::locked(), None),
    };
    let Some(stream) = session.stream() else {
        return CkError::Message(sentence);
    };
    stream.start(None);
    let causes =
        origin.unwrap_or_else(|| not_started(subc_core::causes::setup::VAULT_WAITS_FOR_PASSWORD));
    stream.error_with_causes("vault_locked", &sentence, true, &causes);
    CkError::RenderedExit { exit_code: 1 }
}

fn setup_blocking_notice(plan: &setup::SetupPlan) -> Option<String> {
    (!plan.is_authorized()).then(|| {
        plan.blocking_outcome()
            .map(human_blocking_outcome)
            .unwrap_or_else(|| "setup could not continue; nothing was installed".to_string())
    })
}

/// Changes the modules that the person ticks. With an update that ran in the
/// stream, setup has to start over with it.
async fn run_choice_setup(
    mut backend: setup::SetupBackend,
    program: &Path,
    connection: Option<&Path>,
    initial_request: &setup::SetupRequest,
    session: &setup::presentation::SetupSession,
    updated: Option<&update_first::Updated>,
    answer: Option<&mut Option<BTreeSet<setup::Component>>>,
) -> Result<(Option<update_first::Updated>, SetupCompletion), CkError> {
    use setup::presentation::{self, SetupEvent};
    use setup::{SetupApplyError, SetupChoiceError};

    let stream = session.stream();
    let stopping = || session.choice_stopping();
    let skipped = || {
        presentation::emit(SetupEvent::NothingChanged);
        session.check().map_err(CkError::Message)?;
        Ok((None, SetupCompletion::Skipped))
    };
    let stopped = || CkError::RenderedExit { exit_code: 130 };
    if stopping() {
        return Err(stopped());
    }
    let initial = backend.observe_checklist().map_err(CkError::Message)?;
    if let Some(stream) = stream {
        stream.start(initial.available_core_version.as_deref());
    }
    let app = app_offer::App::look(session, &mut backend);
    let checklist = setup::SetupChecklist::from_observed(&initial);
    let sizes: std::collections::BTreeMap<_, _> = checklist
        .rows()
        .iter()
        .filter(|row| !row.installed)
        .filter_map(|row| {
            backend
                .install_download_bytes(row.component)
                .map(|size| (row.component, size))
        })
        .collect();
    backend.pause_checklist();
    let chosen = match updated.and_then(|update| update.chosen.clone()) {
        // Ticked before the update.
        Some(chosen) => Some(chosen),
        None => session
            .ask_components(&checklist, |part| sizes.get(&part).copied())
            .map_err(CkError::Message)?,
    };
    let Some(chosen) = chosen else {
        return if stopping() {
            Err(stopped())
        } else {
            skipped()
        };
    };
    if stopping() {
        return Err(stopped());
    }

    let mut request = checklist.request(&chosen);
    request.choose = true;
    request.dry_run = initial_request.dry_run;
    let mut observed = backend
        .resume_checklist(&request)
        .map_err(|error| setup_preflight_error(stream, error))?;
    let mut update = update_first::needed(&observed, &request, updated);
    let mut digest = String::new();
    let mut update_rows = Vec::new();
    if let Some(needed) = &update {
        if stream.is_none() && !request.dry_run {
            let offered =
                update_first::offer(session, needed, &request, false, (true, true), false)?;
            if let Some(answer) = answer {
                *answer = Some(chosen);
            }
            return Ok((None, offered));
        }
        let reviewed = match update_first::review(program, connection).await {
            Ok(reviewed) => reviewed,
            Err(error) => {
                return update_first::cannot_plan(session, needed, &error).map(|end| (None, end))
            }
        };
        if needed.is_done_by(&reviewed.1) {
            if request.dry_run {
                session.important(&needed.sentence(true));
            }
            observed = needed.after().clone();
            (digest, update_rows) = reviewed;
        } else {
            // The update leaves out what is in the way.
            update = None;
        }
    }
    let plan = checklist.plan(&observed, &chosen).map_err(|error| match error {
        SetupChoiceError::PlanChanged => setup_preflight_error(
            stream,
            "refusal: the installed modules changed while waiting for confirmation; rerun ck setup to review the new plan".into(),
        ),
        SetupChoiceError::Refused(message) => CkError::Message(message),
    })?;
    if checklist
        .rows()
        .iter()
        .all(|row| row.installed == chosen.contains(&row.component))
    {
        return skipped();
    }
    if let Some(refusal) = setup_plan_refusal(session, &observed, &plan, &request) {
        return refusal.map(|end| (None, end));
    }
    check_restore_before_setup(connection, &request, &plan).await?;

    let mut started = backend.presentation_start(&observed, &plan, &request);
    setup::UpdateFirst::add_to_plan(&mut started, &update_rows);
    let SetupEvent::Started { parts, .. } = &started else {
        unreachable!("presentation_start always returns Started");
    };
    let parts = parts.clone();
    let confirmed_before_update = updated.is_some_and(|update| update.confirmed.is_some());
    if let Some(update) = updated.filter(|_| confirmed_before_update) {
        // The stream names its plan once. That was before the update.
        if !update.covers(&parts) {
            return Err(setup_preflight_error(
                stream,
                UPDATED_INTO_ANOTHER_PLAN.into(),
            ));
        }
        update.settle_others(&parts);
    } else {
        backend.show_plan(started);
    }
    log_setup_outcomes(&plan);
    let settings_path = subc_daemon::daemon_config::default_config_path();
    if request.dry_run {
        backend.print_dry_run(&plan).map_err(CkError::Message)?;
        backend
            .print_proposed_diffs(&plan, &request)
            .map_err(CkError::Message)?;
        presentation::emit(SetupEvent::Summary { settings_path });
        session.check().map_err(CkError::Message)?;
        return Ok((None, SetupCompletion::Skipped));
    }
    if !confirmed_before_update {
        let paused = backend
            .pause_confirmation(&plan, &request)
            .map_err(CkError::Message)?;
        let first = update.as_ref().map(|update| update.sentence(false));
        let confirmed = session
            .confirm_choices(&parts, first)
            .map_err(CkError::Message)?;
        if stopping() {
            return Err(stopped());
        }
        if !confirmed {
            return skipped();
        }
        if let (Some(stream), Some(_)) = (stream, &update) {
            // The update must not find the lock taken.
            drop(backend);
            let update =
                update_first::run_in_stream(stream, program, connection, &digest, &update_rows)?;
            let update = update_first::Updated {
                chosen: Some(chosen),
                confirmed: Some(parts),
                ..update
            };
            return Ok((Some(update), SetupCompletion::UpdateFirst));
        }
        backend
            .resume_choice_confirmation(paused, &request, &observed, &plan, &checklist, &chosen)
            .map_err(|error| setup_preflight_error(stream, error))?;
    }

    match backend.apply_choice_plan(&plan, &request, &observed, &stopping) {
        Ok(()) => {}
        Err(SetupApplyError::Interrupted) => return Err(stopped()),
        Err(SetupApplyError::Blocked(outcome)) => {
            session.important(&human_blocking_outcome(&outcome));
            session.check().map_err(CkError::Message)?;
            return Err(CkError::RenderedExit { exit_code: 1 });
        }
        Err(SetupApplyError::Step(error)) => {
            presentation::log(format!("setup stopped: {error}"));
            presentation::emit(SetupEvent::Summary { settings_path });
            session.check().map_err(CkError::Message)?;
            return Err(CkError::RenderedExit { exit_code: 1 });
        }
    }
    let added_synapse = request
        .optional_components
        .contains(&setup::Component::Synapse);
    let synapse = ((added_synapse
        || request
            .optional_components
            .contains(&setup::Component::Colliculus))
        && !backend.part_has_health_problem(setup::Component::Synapse))
    .then(|| backend.synapse_backend_check());
    let chat_bots = chat_bots_summary(&backend, &plan);
    let well = backend.finished_everything();
    let release_recheck = if well {
        backend.release_recheck(&plan, &observed)
    } else {
        None
    };
    // Install changes are committed. A model question must not hold the lock.
    drop(backend);
    if stopping() {
        return Err(stopped());
    }
    if let Some(check) = synapse {
        // A model download may keep running in the daemon, but setup must
        // stop waiting for it once its own changes have committed.
        tokio::select! {
            result = synapse::offer(session, connection, true, added_synapse, true, check, installs_engine(&plan, &observed)) => result?,
            () = async {
                while !stopping() {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            } => return Err(stopped()),
        }
    }
    if stopping() {
        return Err(stopped());
    }
    let alfonso = app_offer::alfonso_is_there(&request);
    protection::finish(connection, well, alfonso);
    app_offer::say_what_is_missing(
        session,
        connection,
        &request,
        &app,
        app_offer::Told::default(),
    )
    .await;
    newer_parts::say_if_newer(release_recheck, alfonso).await;
    if let Some(note) = chat_bots {
        presentation::emit(note);
    }
    presentation::emit(SetupEvent::Summary { settings_path });
    session.check().map_err(CkError::Message)?;
    Ok((None, SetupCompletion::Completed))
}

fn chat_bots_summary(
    backend: &setup::SetupBackend,
    plan: &setup::SetupPlan,
) -> Option<setup::presentation::SetupEvent> {
    backend
        .newly_added_module_is_ready(setup::Component::Wernicke, plan)
        .then(|| setup::presentation::SetupEvent::SummaryNote {
            line: "Chat Bots is ready. To connect a bot, open a Fonso's details in Alfonso and choose Bot links.".into(),
        })
}

fn installs_engine(plan: &setup::SetupPlan, observed: &setup::SetupObserved) -> bool {
    let component = setup::Component::Synapse;
    observed.component_state(component) == setup::ComponentState::Missing
        && plan
            .operations
            .contains(&setup::SetupOperation::InstallComponent { component })
}

fn setup_plan_refusal(
    session: &setup::presentation::SetupSession,
    observed: &setup::SetupObserved,
    plan: &setup::SetupPlan,
    request: &setup::SetupRequest,
) -> Option<Result<SetupCompletion, CkError>> {
    use setup::presentation::{self, SetupEvent};

    let message =
        setup_unavailable_message(plan, observed).or_else(|| setup_blocking_notice(plan))?;
    if !presentation::clock_failure_notice(&message) {
        if session.stream().is_some() {
            let app_plan = setup::plan_setup_for_stream(observed, request);
            let app = setup_unavailable_message(&app_plan, observed)
                .or_else(|| setup_blocking_notice(&app_plan))
                .unwrap_or_else(|| message.clone());
            presentation::emit_with_stream(
                SetupEvent::Notice { line: message },
                SetupEvent::Notice { line: app },
            );
        } else {
            session.important(&message);
        }
    }
    log_setup_outcomes(plan);
    Some(session.check().map_err(CkError::Message).and_then(|()| {
        if plan.is_authorized() {
            Ok(SetupCompletion::Skipped)
        } else {
            Err(CkError::RenderedExit { exit_code: 1 })
        }
    }))
}

fn choice_preflight_error(
    stream: Option<&setup::presentation::SetupStream>,
    error: String,
) -> CkError {
    use setup::SetupBackend;
    use subc_core::causes::setup as words;
    if let Some((code, retry, sentence, definition)) = match error.as_str() {
        SetupBackend::CHOICE_NOT_INSTALLED => Some((
            "not_installed",
            false,
            "CortexKit isn't set up yet. Finish setup, then choose modules again.",
            words::NOT_INSTALLED,
        )),
        SetupBackend::CHOICE_DAEMON_DOWN => Some((
            "daemon_not_running",
            true,
            "The CortexKit service isn't running. Start it, then try again.",
            words::SERVICE_NOT_RUNNING,
        )),
        SetupBackend::CHOICE_NEEDS_REPAIR => Some((
            "needs_repair",
            false,
            "CortexKit needs repair. Use Repair with setup, then try again.",
            words::INSTALLATION_NEEDS_REPAIR,
        )),
        _ => None,
    } {
        if let Some(stream) = stream {
            stream.start(None);
            setup::presentation::log(error);
            stream.error_with_causes(code, sentence, retry, &not_started(definition));
        } else {
            return CkError::Message(error);
        }
        return CkError::RenderedExit { exit_code: 1 };
    }
    setup_preflight_error(stream, error)
}

fn setup_preflight_error(
    stream: Option<&setup::presentation::SetupStream>,
    error: String,
) -> CkError {
    use subc_core::causes::setup as words;
    if let Some(stream) = stream {
        if error.starts_with(setup::SetupBackend::BOOTSTRAP_EXPECTATION_REFUSAL) {
            setup::presentation::log(error);
            stream.error_with_causes(
                "bootstrap_release_mismatch",
                "Setup could not verify that this installation matches the expected CortexKit release.",
                false,
                &not_started(words::BOOTSTRAP_RELEASE_MISMATCH),
            );
            return CkError::RenderedExit { exit_code: 2 };
        }
        let refusal = if error.starts_with(setup::INSTALLER_BUSY) {
            Some((
                "setup_running",
                setup::SETUP_RUNNING,
                words::OTHER_INSTALLER_RUNNING,
            ))
        } else if error.starts_with("refusal:")
            && error.contains("changed while waiting for confirmation;")
        {
            Some(("plan_changed", PLAN_CHANGED, words::PLAN_CHANGED))
        } else {
            None
        };
        if let Some((code, sentence, definition)) = refusal {
            setup::presentation::log(error);
            stream.error_with_causes(code, sentence, true, &not_started(definition));
            return CkError::RenderedExit { exit_code: 2 };
        }
    }
    CkError::Message(error)
}

fn not_started(definition: cortexkit_causes::StaticCauseDefinition) -> cortexkit_causes::Causes {
    subc_core::causes::one(subc_core::causes::new(definition).with_started("no"))
}

fn ask_computer(
    session: &setup::presentation::SetupSession,
    may_ask: bool,
) -> Option<setup::SetupComputer> {
    if !may_ask {
        return None;
    }
    session.freeze();
    let mut question = ck_ui::setup::Question::new(
        "Your computers",
        &[ck_hub_setup::HUB_QUESTION],
        &ck_hub_setup::HUB_CHOICES,
    );
    question.selected = ck_hub_setup::hub_answer_before();
    if let Some(stream) = session.stream() {
        return stream
            .ask(
                question,
                setup::presentation::StreamQuestion::new("computer", "Skip"),
            )
            .and_then(ck_hub_setup::hub_choice);
    }
    match session.screen() {
        Some(screen) => screen.ask(question).and_then(ck_hub_setup::hub_choice),
        None => ck_hub_setup::ask_on_terminal(),
    }
}

fn recovery_error(offer: &recovery::Offer<'_>, error: String) -> CkError {
    if offer.interrupted {
        CkError::RenderedExit { exit_code: 130 }
    } else {
        CkError::Message(error)
    }
}

/// Read only health and capability; the window owns the account sign-in process.
async fn offer_add_computer(
    stream: &setup::presentation::SetupStream,
    program: &Path,
    subc: Option<&Path>,
) -> bool {
    use subc_control::ClientControlRequest;

    let Ok(connection) = discover_connection_file(subc) else {
        return false;
    };
    let Ok(mut calls) = CkClient::connect(connection).await else {
        return false;
    };
    for module_id in ["claustrum", "callosum"] {
        let health = calls
            .rpc_value(ClientControlRequest::SupervisorHealthProbe {
                module_id: module_id.into(),
            })
            .await;
        if !health.is_ok_and(|health| {
            matches!(
                health["status"].as_str(),
                Some("ok" | "healthy" | "degraded")
            )
        }) {
            return false;
        }
    }
    let Some(way) = ck_hub_setup::Adding::window_way(program, subc, &mut calls).await else {
        return false;
    };
    stream.send("add_computer", serde_json::json!({"way": way}));
    true
}

/// Returns false when this computer was to be its own hub and that failed, as for a
/// first computer.
async fn join_summary(
    session: &setup::presentation::SetupSession,
    program: &Path,
    interactive: bool,
    adding: Option<ck_hub_setup::AddCode>,
) -> bool {
    if session.stream().is_some() {
        setup::presentation::emit(setup::presentation::SetupEvent::StreamNote {
            kind: "join_computers",
            line: "Join your other computers in the app.".into(),
            lines: Vec::new(),
        });
        return true;
    }
    let (line, well) = if interactive {
        ck_hub_setup::join_other_computers(session, program, None, adding).await
    } else {
        (ck_hub_setup::JOIN_REMINDER.to_owned(), true)
    };
    setup::presentation::emit(setup::presentation::SetupEvent::SummaryNote { line });
    well
}

fn log_setup_outcomes(plan: &setup::SetupPlan) {
    for outcome in &plan.outcomes {
        setup::presentation::log(format!("  outcome: {outcome}"));
    }
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    if tail.iter().any(|arg| arg == "--choose") {
        let request = parse_choice_options(tail)?;
        return Ok(Command::Setup(request, None));
    }
    if let Some((verb, rest)) = tail.split_first() {
        if verb == "join" {
            return match rest {
                [] => Ok(Command::SetupExtra(Extra::Join { yes: false })),
                [arg] if arg == "--continue" => {
                    Ok(Command::SetupExtra(Extra::Continue { retry: false }))
                }
                [a, b]
                    if (a == "--continue" && b == "--retry")
                        || (a == "--retry" && b == "--continue") =>
                {
                    Ok(Command::SetupExtra(Extra::Continue { retry: true }))
                }
                [arg] if matches!(arg.to_str(), Some("--yes" | "-y")) => {
                    Ok(Command::SetupExtra(Extra::Join { yes: true }))
                }
                [arg] if matches!(arg.to_str(), Some("help" | "--help" | "-h")) => {
                    Ok(Command::Help(JOIN_HELP.into()))
                }
                _ => Err(CkError::Usage(JOIN_HELP.into())),
            };
        }
        if verb == "share-keys" {
            return match rest {
                [help] if matches!(help.to_str(), Some("help" | "--help" | "-h")) => {
                    Ok(Command::Help(SHARE_HELP.into()))
                }
                [flag, name] if flag == "--with" => {
                    let name = name
                        .to_str()
                        .filter(|name| !name.is_empty() && !name.starts_with('-'))
                        .ok_or_else(|| CkError::Usage(SHARE_HELP.into()))?;
                    Ok(Command::SetupExtra(Extra::ShareKeys(name.into())))
                }
                _ => Err(CkError::Usage(SHARE_HELP.into())),
            };
        }
    }
    if tail
        .iter()
        .any(|arg| arg == "-h" || arg == "--help" || arg == "help")
    {
        let mut help = SETUP_HELP.to_owned();
        if setup::installation_use::OWN_APPS_OFFERED {
            help.push_str(
                "\n  --for alfonso|own-apps|both chooses where to use CortexKit in a bare setup.",
            );
        }
        return Ok(Command::Help(help));
    }
    if let Some((verb, rest)) = tail.split_first() {
        if verb == "operator-prompt" {
            let uninstall = match rest {
                [] => false,
                [flag] if flag == "--uninstall" => true,
                _ => {
                    return Err(CkError::Usage(
                        "usage: ck setup operator-prompt [--uninstall | --stream]".into(),
                    ))
                }
            };
            return Ok(Command::SetupExtra(Extra::OperatorPrompt { uninstall }));
        }
    }
    let (request, level) = parse_setup_options(tail)?;
    Ok(Command::Setup(request, level))
}

pub(super) async fn run(
    action: Extra,
    subc: Option<PathBuf>,
    ckni: bool,
    json: bool,
) -> Result<(), CkError> {
    // Setting up "Verify it's you" stays possible: the answer itself needs it.
    if !matches!(
        action,
        Extra::OperatorPrompt { .. } | Extra::Continue { .. }
    ) {
        machine_cli::refuse_if_held(subc.as_deref()).await?;
    }
    match action {
        Extra::Continue { retry } => {
            if !json {
                return Err(CkError::Usage("Run `ck setup join` in a terminal, or use `ck setup join --continue --json` from an app.".into()));
            }
            ck_hub_setup::continue_join(&running_executable()?, subc.as_deref(), retry).await
        }
        Extra::Join { yes } => {
            join_command(&running_executable()?, subc.as_deref(), ckni, json, yes).await
        }
        Extra::OperatorPrompt { uninstall } => {
            operator_prompt::command(
                uninstall,
                !ckni && io::stdin().is_terminal() && io::stdout().is_terminal(),
            )
            .map_err(|error| CkError::rejected(format!("Verify it's you setup: {error}")))?;
            if !uninstall {
                protection::after_operator_prompt(subc.as_deref());
            }
            Ok(())
        }
        Extra::ShareKeys(with) => {
            if subc.is_some() {
                // The vault CLI independently discovers the default daemon.
                return Err(CkError::Usage(
                    "ck setup share-keys uses the default local CortexKit service; omit --subc."
                        .into(),
                ));
            }
            let ck = running_executable()?;
            tokio::task::spawn_blocking(move || {
                setup::share_keys(
                    &with,
                    &ck,
                    &mut ShareRunner(tokio::runtime::Handle::current()),
                    |line| println!("{line}"),
                )
            })
            .await
            .map_err(|error| CkError::Message(format!("could not share keys: {error}")))?
            .map_err(CkError::rejected)
        }
    }
}

pub(super) async fn join_command(
    program: &Path,
    subc: Option<&Path>,
    ckni: bool,
    json: bool,
    yes: bool,
) -> Result<(), CkError> {
    if ck_startup::service_status(subc) == ck_ui::model::ServiceStatus::NotInstalled {
        return Err(CkError::NotSetUp { json });
    }
    if ckni || json || yes || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        println!("{}", ck_hub_setup::JOIN_REMINDER);
        return Ok(());
    }
    let term = std::env::var("TERM").ok();
    let full_screen =
        setup::presentation::full_screen_wanted(true, true, false, false, term.as_deref());
    let session =
        setup::presentation::SetupSession::start(false, full_screen).map_err(CkError::Message)?;
    {
        let _events = session.event_scope();
        if let Some(line) = operator_prompt::before_pairing(&session) {
            session.important(&line);
        }
        let (line, _) = ck_hub_setup::join_other_computers(&session, program, subc, None).await;
        session.important(&line);
    }
    session.finish(None);
    session.check().map_err(CkError::Message)
}

struct ShareRunner(tokio::runtime::Handle);

impl CommandRunner for ShareRunner {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        // Run `ck auth` so the same command lookup and executable checks apply
        // as when the operator invokes it directly.
        let args = std::iter::once("auth".into())
            .chain(args.iter().cloned())
            .collect::<Vec<_>>();
        SystemCommandRunner.run(program, &args)
    }

    fn callosum_devices(&mut self) -> Result<CommandResult, String> {
        let result: Result<_, CkError> = self.0.block_on(async {
            let mut client = CkClient::connect(discover_connection_file(None::<&Path>)?).await?;
            let route = open_management(&mut client, "callosum", "setup-share-keys").await?;
            let reply = client
                .route_request_value(
                    route,
                    serde_json::json!({"method": "callosum.devices_read", "params": {}}),
                )
                .await;
            client.route_goodbye(route).await;
            reply
        });
        let reply = result
            .map_err(|error| format!("Could not read Callosum's paired computers: {error}"))?;
        let body = reply.get("result").unwrap_or(&reply);
        Ok(CommandResult {
            success: true,
            exit_code: Some(0),
            stdout: body.to_string(),
            stderr: String::new(),
        })
    }
}

#[cfg(test)]
pub(super) fn parse_setup_command(tail: &[OsString]) -> Result<setup::SetupRequest, CkError> {
    parse_setup_options(tail).map(|(request, _)| request)
}

#[test]
fn setup_checks_installed_program_files_only_for_the_positional_module_form() {
    let check = |args: &[&str]| {
        parse_setup_command(&args.iter().map(OsString::from).collect::<Vec<_>>())
            .unwrap()
            .check_installed_program_files
    };
    assert!(check(&["basal", "--dry-run"]));
    assert!(!check(&["--with", "basal"]));
    assert!(!check(&["claustrum", "--first-computer"]));
    assert!(!check(&["claustrum", "--add-computer"]));
    assert!(!check(&["claustrum", "--key-path", "my-vault.key"]));
    assert!(!check(&["basal", "--safety-level", "balanced"]));
}

/// A key file is a key in plain text on the disk. It keeps working for those who have
/// one, and nobody is led to make another.
#[test]
fn setup_takes_a_key_file_and_its_help_does_not_speak_of_it() {
    for word in ["--key-path", "openssl"] {
        assert!(!SETUP_HELP.contains(word), "{word}");
    }
    let tail = ["--key-path", "my-vault.key"].map(OsString::from);
    let request = parse_setup_command(&tail).unwrap();
    assert_eq!(
        request.claustrum_key_path,
        Some(PathBuf::from("my-vault.key"))
    );
}

fn parse_setup_options(
    tail: &[OsString],
) -> Result<(setup::SetupRequest, Option<SafetyLevel>), CkError> {
    if tail.iter().any(|arg| arg == "--choose") {
        return parse_choice_options(tail).map(|request| (request, None));
    }
    let mut optional = BTreeSet::new();
    let mut explicit_component = None;
    let mut used_with = false;
    let mut uninstall = false;
    let mut dry_run = false;
    let mut verbose = false;
    let mut yes = false;
    let mut computer = None;
    let mut use_for = None;
    let mut convert = false;
    let mut conversion_confirmed = false;
    let mut claustrum_key_path = None;
    let mut level = None;
    let mut index = 0;

    while let Some(argument) = tail.get(index) {
        let argument = argument.to_string_lossy();
        match argument.as_ref() {
            "--for" if setup::installation_use::OWN_APPS_OFFERED => {
                if use_for.is_some() {
                    return Err(CkError::Usage("ck setup accepts one --for".into()));
                }
                use_for = Some(
                    tail.get(index + 1)
                        .and_then(|value| value.to_str())
                        .and_then(setup::installation_use::UseFor::from_flag)
                        .ok_or_else(|| {
                            CkError::Usage(
                                "ck setup --for requires alfonso, own-apps or both".into(),
                            )
                        })?,
                );
                index += 2;
            }
            "--with" => {
                let Some(value) = tail.get(index + 1) else {
                    return Err(CkError::Usage(format!(
                        "ck setup --with requires a comma-separated component list\n\n{SETUP_HELP}"
                    )));
                };
                if used_with || explicit_component.is_some() {
                    return Err(CkError::Usage(format!(
                        "ck setup accepts either one explicit component or one --with list\n\n{SETUP_HELP}"
                    )));
                }
                used_with = true;
                let value = value.to_string_lossy();
                if value.is_empty() {
                    return Err(CkError::Usage(format!(
                        "ck setup --with requires at least one component\n\n{SETUP_HELP}"
                    )));
                }
                for component in value.split(',') {
                    let component = parse_setup_component(component)?;
                    if !optional.insert(component) {
                        return Err(CkError::Usage(format!(
                            "ck setup --with repeats component '{component}'\n\n{SETUP_HELP}"
                        )));
                    }
                }
                index += 2;
            }
            "--dry-run" => {
                dry_run = true;
                index += 1;
            }
            "--verbose" => {
                verbose = true;
                index += 1;
            }
            "--yes" | "-y" => {
                yes = true;
                index += 1;
            }
            "--safety-level" => {
                if level.is_some() {
                    return Err(CkError::Usage("ck setup accepts one --safety-level".into()));
                }
                level = Some(tail.get(index + 1).and_then(safety_cli::level).ok_or_else(||
                    CkError::Usage("ck setup --safety-level requires open, balanced, careful or locked".into())
                )?);
                index += 2;
            }
            "--first-computer" | "--add-computer" => {
                if computer.is_some() {
                    return Err(CkError::Usage(
                        "ck setup accepts only one of --first-computer or --add-computer".into(),
                    ));
                }
                computer = Some(if argument == "--first-computer" {
                    setup::SetupComputer::First
                } else {
                    setup::SetupComputer::Additional
                });
                index += 1;
            }
            "--uninstall" => {
                uninstall = true;
                index += 1;
            }
            "--convert" => {
                convert = true;
                index += 1;
            }
            "--confirm" => {
                conversion_confirmed = true;
                index += 1;
            }
            "--key-path" => {
                let Some(value) = tail.get(index + 1) else {
                    return Err(CkError::Usage(format!(
                        "ck setup --key-path requires a file path\n\n{SETUP_HELP}"
                    )));
                };
                if claustrum_key_path.is_some() {
                    return Err(CkError::Usage(format!(
                        "ck setup accepts one --key-path\n\n{SETUP_HELP}"
                    )));
                }
                claustrum_key_path = Some(PathBuf::from(value));
                index += 2;
            }
            value if value.starts_with('-') => {
                return Err(CkError::Usage(format!(
                    "unknown setup flag '{value}'\n\n{SETUP_HELP}"
                )));
            }
            value => {
                if used_with || explicit_component.is_some() {
                    return Err(CkError::Usage(format!(
                        "ck setup accepts one optional component\n\n{SETUP_HELP}"
                    )));
                }
                let component = parse_setup_component(value)?;
                optional.insert(component);
                explicit_component = Some(component);
                index += 1;
            }
        }
    }

    if use_for.is_some() && (used_with || explicit_component.is_some() || uninstall) {
        return Err(CkError::Usage(
            "ck setup --for is only for setup without named parts or --uninstall".into(),
        ));
    }
    if level.is_some() && (uninstall || dry_run) {
        return Err(CkError::Usage(
            "ck setup --safety-level cannot be used with --dry-run or --uninstall".into(),
        ));
    }
    if uninstall && (!optional.is_empty() || convert || conversion_confirmed) {
        return Err(CkError::Usage(format!(
            "ck setup --uninstall cannot be combined with component installation or conversion\n\n{SETUP_HELP}"
        )));
    }
    if convert && explicit_component != Some(setup::Component::Aft) {
        return Err(CkError::Usage(format!(
            "ck setup --convert is only valid with 'aft'\n\n{SETUP_HELP}"
        )));
    }
    if conversion_confirmed && !convert {
        return Err(CkError::Usage(format!(
            "ck setup --confirm is only valid with --convert\n\n{SETUP_HELP}"
        )));
    }
    let mut request = setup::SetupRequest::install(optional.into_iter().collect());
    request.check_installed_program_files = explicit_component.is_some()
        && !convert
        && computer.is_none()
        && claustrum_key_path.is_none()
        && level.is_none();
    request.uninstall = uninstall;
    request.dry_run = dry_run;
    request.verbose = verbose;
    request.yes = yes;
    request.use_for = use_for;
    request.computer = computer;
    request.convert = if convert { explicit_component } else { None };
    request.conversion_confirmed = conversion_confirmed;
    if request.needs_claustrum() {
        request.claustrum_key_path = match claustrum_key_path {
            Some(path) => Some(path),
            None => setup::default_claustrum_key_path().map_err(CkError::Message)?,
        };
    } else if claustrum_key_path.is_some() {
        return Err(CkError::Usage(format!(
            "ck setup --key-path is only valid when claustrum is selected\n\n{SETUP_HELP}"
        )));
    }
    Ok((request, level))
}

const CHOICE_OPTIONS: &str =
    "ck setup --choose accepts only --dry-run, plus --stream and --parent-window in stream mode";

fn parse_choice_options(tail: &[OsString]) -> Result<setup::SetupRequest, CkError> {
    if tail.iter().filter(|arg| *arg == "--choose").count() != 1
        || tail
            .iter()
            .any(|arg| arg != "--choose" && arg != "--dry-run")
    {
        return Err(CkError::Usage(CHOICE_OPTIONS.into()));
    }
    let mut request = setup::SetupRequest::install(Vec::new());
    request.choose = true;
    request.dry_run = tail.iter().any(|arg| arg == "--dry-run");
    Ok(request)
}

pub(super) fn parse_setup_component(value: &str) -> Result<setup::Component, CkError> {
    let components = setup::Component::ALL
        .into_iter()
        .filter(|component| *component != setup::Component::Core);
    components
        .clone()
        .find(|component| component.label() == value)
        .ok_or_else(|| {
            let names = components
                .map(setup::Component::label)
                .collect::<Vec<_>>()
                .join(", ");
            CkError::Usage(format!(
                "unknown setup component '{value}'; expected one of: {names}\n\n{SETUP_HELP}"
            ))
        })
}
