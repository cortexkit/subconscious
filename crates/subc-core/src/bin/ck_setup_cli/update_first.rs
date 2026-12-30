//! The update that comes first when an installed part is too old for setup.
//!
//! In a terminal it is the code of `ck upgrade` itself, in this process, so its
//! questions, its lock, its backup and its messages are the ones people know.
//! On macOS this process answers for itself already, as `ck upgrade` does,
//! because `ck_startup::prepare` lists both commands. Without that, the system
//! would hold the terminal responsible for the app that an update replaces.
//!
//! For the desktop app it is the process that `ck upgrade --stream` starts, which
//! prepares itself in the same way. Its lines become lines of setup's stream.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
};

use serde_json::Value;
use subc_core::setup::{
    self,
    presentation::{self, PartState, SetupEvent, SetupPart, SetupSession, SetupStream},
    update_row_component, Component, UpdateFirst,
};

use super::super::{ck_terminal_confirm, ck_upgrade_cli, CkError};
use super::{ask_on_terminal, interaction, SetupCompletion};

/// What to do once the reason has been said.
const RUN_AGAIN: &str =
    "Setup itself hasn't changed anything. Run `ck setup` again when you want to go on.";
const TRY_AGAIN: &str = "Setup itself hasn't changed anything. Try again when you want to go on.";

/// What a run of setup knows from an update before it.
#[derive(Default)]
pub(super) struct Updated {
    /// The parts that the person ticked in the checklist.
    pub(super) chosen: Option<BTreeSet<Component>>,
    /// The plan that the person confirmed in the stream before the update.
    pub(super) confirmed: Option<Vec<SetupPart>>,
    /// How the update ended for its parts. Setup may still work on them, so
    /// their last line comes only when it has a plan.
    pub(super) settled: BTreeMap<Component, PartState>,
}

impl Updated {
    /// Whether the fresh `plan` does only what the person has confirmed.
    pub(super) fn covers(&self, plan: &[SetupPart]) -> bool {
        self.confirmed.as_ref().is_none_or(|confirmed| {
            plan.iter().all(|part| {
                confirmed.iter().any(|known| {
                    known.component == part.component
                        && (!matches!(part.action, "install" | "remove")
                            || (known.action == part.action && known.version == part.version))
                })
            })
        })
    }

    /// Report the updated parts that setup doesn't work on any more.
    pub(super) fn settle_others(&self, plan: &[SetupPart]) {
        for (component, state) in &self.settled {
            if plan.iter().all(|part| part.component != *component) {
                presentation::emit(SetupEvent::Part {
                    component: *component,
                    state: state.clone(),
                });
            }
        }
    }
}

/// The update that has to come before this run. A run that comes after one never
/// gets another: if the first didn't help, a second wouldn't either, and setup
/// would update for ever.
pub(super) fn needed(
    observed: &setup::SetupObserved,
    request: &setup::SetupRequest,
    updated: Option<&Updated>,
) -> Option<UpdateFirst> {
    if updated.is_some() {
        return None;
    }
    UpdateFirst::needed(observed, request)
}

/// Ask on the terminal, or say it when nobody can be asked. The caller runs the
/// update after setup has let go of the lock and of the terminal.
pub(super) fn offer(
    session: &SetupSession,
    update: &UpdateFirst,
    request: &setup::SetupRequest,
    ckni: bool,
    terminals: (bool, bool),
    vault_is_new: bool,
) -> Result<SetupCompletion, CkError> {
    interaction::ckni_refuses_to_ask(ckni, request, terminals.0, terminals.1)?;
    let sentence = update.sentence(false);
    if !interaction::setup_would_ask(request, terminals.0, terminals.1) {
        session.important(&sentence);
        return Ok(SetupCompletion::UpdateFirst);
    }
    let question = ck_ui::setup::Question::new(
        "Update CortexKit first?",
        &[&sentence],
        &["Update", "Cancel"],
    );
    if ask_on_terminal(Some(session), &question) == Some(0) {
        return Ok(SetupCompletion::UpdateFirst);
    }
    session.important("Setup needs this update. Run `ck setup` again when you want to go on.");
    if vault_is_new {
        return Err(CkError::Message(super::NEW_VAULT_NOT_FINISHED.into()));
    }
    presentation::emit(SetupEvent::NothingChanged);
    session
        .check()
        .map(|()| SetupCompletion::Skipped)
        .map_err(CkError::Message)
}

/// Run `ck upgrade` here. `unattended` is for a run whose questions were waived:
/// it takes the backup without asking, and never goes on without one.
pub(super) async fn run_here(
    program: &Path,
    connection: Option<&Path>,
    verbose: bool,
    unattended: bool,
) -> Result<(), CkError> {
    // The setup screen ends the terminal's own "Verify it's you", because it
    // would write over the screen. The screen is away now.
    ck_terminal_confirm::ensure_ready();
    let options = ck_upgrade_cli::Options {
        check: false,
        changes: false,
        verbose,
        dry_run: false,
        backup: unattended.then_some(true),
        json: false,
    };
    let Err(error) = ck_upgrade_cli::upgrade_command(program, connection, options, None).await
    else {
        return Ok(());
    };
    // Some errors have said their reason already.
    if !matches!(error, CkError::RenderedExit { .. }) {
        eprintln!("{error}");
    }
    eprintln!("{RUN_AGAIN}");
    Err(CkError::RenderedExit {
        exit_code: error.exit_code(),
    })
}

/// The rows of the update's review, or its error.
pub(super) async fn review(
    program: &Path,
    connection: Option<&Path>,
) -> Result<(String, Vec<Value>), Value> {
    let plan = ck_upgrade_cli::review(program, connection).await?;
    let digest = plan["digest"].as_str().unwrap_or_default().to_owned();
    let rows = plan["parts"].as_array().cloned().unwrap_or_default();
    Ok((digest, rows))
}

/// End a run whose update can't even be planned.
pub(super) fn cannot_plan(
    session: &SetupSession,
    update: &UpdateFirst,
    error: &Value,
) -> Result<SetupCompletion, CkError> {
    session.important(&update.sentence(true));
    let sentence = error["sentence"].as_str().unwrap_or_default();
    let Some(stream) = session.stream() else {
        return Err(CkError::Message(sentence.to_owned()));
    };
    forward_error(stream, error);
    Err(CkError::RenderedExit { exit_code: 1 })
}

fn forward_error(stream: &SetupStream, error: &Value) {
    if let Some(detail) = error["detail"].as_str() {
        presentation::log(detail);
    }
    if error["code"] == "plan_stale" {
        // The person confirmed setup's plan, not a list of updates.
        if let Some(causes) = cortexkit_causes::Causes::from_object(error) {
            stream.error_with_causes("plan_changed", super::PLAN_CHANGED, true, &causes);
        } else {
            stream.error_with_causes(
                "plan_changed",
                super::PLAN_CHANGED,
                true,
                &super::not_started(subc_core::causes::setup::PLAN_CHANGED),
            );
        }
        return;
    }
    stream.forward_error(
        error["code"].as_str().unwrap_or("update_failed"),
        error["sentence"].as_str().unwrap_or_default(),
        error["retry"].as_bool().unwrap_or(true),
        cortexkit_causes::Causes::from_object(error).as_ref(),
    );
}

/// Run the update with the plan `digest`, and show it in setup's stream. `rows`
/// are the parts that it updates.
pub(super) fn run_in_stream(
    stream: &SetupStream,
    program: &Path,
    connection: Option<&Path>,
    digest: &str,
    rows: &[Value],
) -> Result<Updated, CkError> {
    let mut relay = Relay {
        stream,
        core: rows.iter().any(|row| row["component"] == "core"),
        first: rows
            .iter()
            .find_map(|row| update_row_component(row["component"].as_str()?)),
        settled: BTreeMap::new(),
        doing: None,
        error: None,
        not_approved: false,
    };
    let code = tokio::task::block_in_place(|| {
        ck_upgrade_cli::stream::run_reviewed(program, connection, digest, &mut relay)
    });
    if stream.stopping() {
        // The update goes on by itself, as it would for `ck upgrade --stream`.
        return Err(CkError::RenderedExit { exit_code: 130 });
    }
    let code = match code {
        Ok(code) => code,
        Err(cause) => {
            presentation::log(cause);
            stream.error_with_causes(
                "not_started",
                "The update couldn't be started or followed. See the log, then try again.",
                true,
                &subc_core::causes::one(subc_core::causes::new(
                    subc_core::causes::setup::UPDATE_DID_NOT_START,
                )),
            );
            2
        }
    };
    if relay.not_approved {
        stream.important("The update wasn't approved.");
        stream.important(TRY_AGAIN);
        presentation::emit(SetupEvent::NothingChanged);
        return Err(CkError::RenderedExit { exit_code: 0 });
    }
    if code == 0 {
        stream.after_update(relay.settled.clone());
        return Ok(Updated {
            settled: relay.settled,
            ..Updated::default()
        });
    }
    if let Some(error) = &relay.error {
        forward_error(stream, error);
    }
    // The error may have said already that nothing was changed, and what to do.
    let said = |error: &Value| {
        let sentence = error["sentence"].as_str();
        sentence.is_some_and(|sentence| sentence.contains("nothing was changed"))
    };
    if !relay.error.as_ref().is_some_and(said) {
        stream.important(TRY_AGAIN);
    }
    if code == 1 {
        presentation::emit(SetupEvent::Summary {
            settings_path: subc_daemon::daemon_config::default_config_path(),
        });
    }
    Err(CkError::RenderedExit { exit_code: code })
}

/// Turns each line of the update into what setup's stream has for it.
struct Relay<'a> {
    stream: &'a SetupStream,
    core: bool,
    first: Option<Component>,
    settled: BTreeMap<Component, PartState>,
    /// The last thing that the whole update did, and the row that it stands on.
    doing: Option<(Component, String)>,
    error: Option<Value>,
    not_approved: bool,
}

/// What the whole update does, in the form of the lines on setup's rows:
/// "installing" instead of "Installing.". Whole sentences stay.
fn as_on_a_row(text: &str) -> String {
    let one = text.strip_suffix('.').filter(|text| !text.contains(". "));
    let doing = one.filter(|text| {
        let first = text.split(' ').next().unwrap_or_default();
        first.ends_with("ing")
    });
    let mut letters = doing.unwrap_or(text).chars();
    match letters.next() {
        Some(first) if doing.is_some() => first.to_lowercase().chain(letters).collect(),
        _ => text.to_owned(),
    }
}

impl io::Write for Relay<'_> {
    /// The update writes whole lines.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.stream.stopping() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        for line in bytes.split(|byte| *byte == b'\n') {
            if let Ok(line) = serde_json::from_slice::<Value>(line) {
                self.line(line);
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Relay<'_> {
    fn line(&mut self, line: Value) {
        let text = |key: &str| line[key].as_str().unwrap_or_default().to_owned();
        match line["type"].as_str().unwrap_or_default() {
            "start" => {
                if let Some(path) = line["log_path"].as_str() {
                    presentation::log(format!("The update writes its own log: {path}"));
                }
            }
            // Setup's stream has no phases. What the whole update does now goes
            // on the row of the service, which most of it is about.
            "phase" => {
                if let Some(component) = self.core.then_some(Component::Core).or(self.first) {
                    let doing = as_on_a_row(&text("text"));
                    presentation::working(component, doing.clone());
                    self.doing = Some((component, doing));
                }
            }
            "prompt" => presentation::prompt(text("sentence")),
            "prompt_end" => presentation::prompt_ended(),
            "notice" => relay_causes(SetupEvent::Notice { line: text("text") }, &line),
            "nothing_changed" => self.not_approved = line["reason"] == "not_approved",
            "error" => self.error = Some(line),
            "part" => {
                if let Some(component) = line["component"].as_str().and_then(update_row_component) {
                    self.part(component, &line, text("text"));
                }
            }
            _ => {}
        }
    }

    fn part(&mut self, component: Component, line: &Value, text: String) {
        let state = match line["state"].as_str().unwrap_or_default() {
            "failed" => PartState::Failed { reason: text },
            "skipped" => PartState::Skipped {
                reason: text,
                code: (line["reason"] == setup::waiting_app::APP_NEEDS_NEWER_SYSTEM)
                    .then_some(setup::waiting_app::APP_NEEDS_NEWER_SYSTEM),
            },
            "done" => PartState::Done { result: text },
            _ => {
                if self.doing.as_ref() == Some(&(component, text.clone())) {
                    // The row says it already.
                    return;
                }
                presentation::emit(SetupEvent::DownloadProgress {
                    component,
                    state: PartState::Working { phrase: text },
                    done_bytes: line["done_bytes"].as_u64(),
                    total_bytes: line["total_bytes"].as_u64(),
                    redraw_terminal: false,
                });
                return;
            }
        };
        if let PartState::Failed { .. } = state {
            relay_causes(SetupEvent::Part { component, state }, line);
            return;
        }
        self.settled.insert(component, state);
    }
}

fn relay_causes(event: SetupEvent, line: &Value) {
    if let Some(causes) = cortexkit_causes::Causes::from_object(line) {
        presentation::emit_with_causes(event, causes);
    } else {
        presentation::emit(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_core::setup::{ComponentState, SetupObserved, SetupRequest};

    fn part(component: Component, action: &'static str, version: Option<&str>) -> SetupPart {
        SetupPart {
            component,
            name: String::new(),
            planned: String::new(),
            download_bytes: 0,
            limit: None,
            action,
            version: version.map(str::to_owned),
            from_version: None,
        }
    }

    #[test]
    fn what_the_update_does_reads_like_setups_own_lines() {
        for (sentence, row) in [
            ("Installing.", "installing"),
            ("Downloading 2 parts.", "downloading 2 parts"),
            (
                "Checking that every part works.",
                "checking that every part works",
            ),
            (
                "CortexKit restarts now. Your chats wait until it's back.",
                "CortexKit restarts now. Your chats wait until it's back.",
            ),
            ("CortexKit restarts now.", "CortexKit restarts now."),
            ("", ""),
        ] {
            assert_eq!(as_on_a_row(sentence), row);
        }
    }

    #[test]
    fn a_run_after_an_update_offers_no_second_one() {
        // A part needs a newer service, and the release list has it.
        let mut observed = SetupObserved::unconfigured_current_host();
        for part in [Component::Core, Component::Claustrum, Component::Account] {
            observed.components.insert(part, ComponentState::Correct);
        }
        observed.core_binary_present = true;
        observed.installed_core_version = Some("0.24.99".into());
        observed.available_core_version = Some("0.25.33".into());
        observed
            .requires_core
            .insert(Component::Occipital, "0.25.0".into());
        let request = SetupRequest::install(vec![Component::Occipital]);
        let refused = setup::plan_setup(&observed, &request);
        assert!(needed(&observed, &request, None).is_some(), "{refused:?}");
        assert!(needed(&observed, &request, Some(&Updated::default())).is_none());
    }

    #[test]
    fn the_plan_after_an_update_may_do_only_what_the_person_confirmed() {
        use Component::{Aft, Occipital};
        let updated = Updated {
            confirmed: Some(vec![
                part(Occipital, "install", Some("0.1.0")),
                part(Aft, "keep", None),
            ]),
            ..Updated::default()
        };
        let covers = |plan: &[SetupPart]| updated.covers(plan);
        assert!(covers(&[part(Occipital, "install", Some("0.1.0"))]));
        // The update did a part of it already, or it is only looked at.
        assert!(covers(&[]));
        assert!(covers(&[
            part(Occipital, "keep", None),
            part(Aft, "repair", None)
        ]));
        for other in [
            part(Occipital, "install", Some("0.2.0")),
            part(Occipital, "remove", Some("0.1.0")),
            part(Aft, "install", Some("0.1.0")),
            part(Component::Engram, "install", Some("0.1.0")),
        ] {
            let plan = [part(Occipital, "install", Some("0.1.0")), other];
            assert!(!covers(&plan), "{plan:?}");
        }
        // In a terminal the person confirms the plan after the update.
        assert!(Updated::default().covers(&[part(Aft, "install", Some("0.1.0"))]));
    }
}
