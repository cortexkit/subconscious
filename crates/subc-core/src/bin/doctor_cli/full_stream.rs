use std::{
    cell::RefCell,
    io::{self, IsTerminal, Read, Write},
    sync::Arc,
    thread,
};

use cortexkit_causes::{Causes, Started, Value};
use serde_json::json;
use subc_core::causes::{doctor::*, new};
use subc_core::doctor::{
    self, FullCheckProgress, FullCheckRefusal, FullCheckRun, Interrupt, ModuleOutcome,
    ModuleRestart, Programs,
};

use super::{
    interrupt,
    invocation::Mode,
    plain,
    presence::{self, Confirmation},
    response_budget,
    stream::{self, Check, Events},
    Terminal,
};

pub(super) fn run(
    events: &mut Events<impl Write>,
    id: &str,
    evidence: bool,
    owner: Option<u64>,
) -> io::Result<i32> {
    let interrupt = Arc::new(Interrupt::default());
    interrupt::listen_stream(interrupt.clone());
    // At a terminal, stdin belongs to the system's credential prompt. An app
    // keeps its pipe open from launch until it wants to cancel the check.
    if !io::stdin().is_terminal() {
        watch_stdin(io::stdin(), interrupt.clone())?;
    }
    let programs = Programs {
        prompter: &Terminal::default(),
        interrupt: &interrupt,
        operator_budget: response_budget::operator(),
        mode: cortexkit_doctor::Mode::Full,
        full_feedback: false,
    };
    // A failed write must cancel the helper but still let a stopped module restart.
    events.allow_detach();
    let state = RefCell::new(Presentation {
        check: Check::new(events, None, evidence, false),
        title: plain::module_name(id).to_owned(),
        confirmation: None,
        output_error: None,
    });
    let result = doctor::full_check_with_progress(&programs, id, &|progress| {
        let mut state = state.borrow_mut();
        match state.progress(id, progress, &interrupt, |text| {
            crate::doctor_cli::confirm_full_check(text, owner, &interrupt)
        }) {
            Ok(answer) => answer,
            Err(error) => {
                state.output_error = Some(error);
                interrupt.cancel();
                false
            }
        }
    });
    let mut state = state.into_inner();
    if let Some(error) = state.output_error.take() {
        return Err(error);
    }
    let exit = state.finish(id, &interrupt, result)?;
    let events = state.check.events;
    if events.is_detached() {
        return Ok(2);
    }
    events.emit("end", json!({"exit_code":exit}))?;
    Ok(if events.is_detached() { 2 } else { exit })
}

fn watch_stdin(mut input: impl Read + Send + 'static, interrupt: Arc<Interrupt>) -> io::Result<()> {
    thread::Builder::new()
        .name("doctor-stdin".into())
        .spawn(move || {
            let _ = io::copy(&mut input, &mut io::sink());
            interrupt.cancel();
        })?;
    Ok(())
}

struct Presentation<'a, W> {
    check: Check<'a, W>,
    title: String,
    confirmation: Option<Confirmation>,
    output_error: Option<io::Error>,
}

impl<W: Write> Presentation<'_, W> {
    fn progress(
        &mut self,
        id: &str,
        progress: FullCheckProgress<'_>,
        interrupt: &Interrupt,
        confirm: impl FnOnce(&str) -> Confirmation,
    ) -> io::Result<bool> {
        let events = &mut self.check.events;
        match progress {
            FullCheckProgress::Start { title, limit } => {
                if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                    self.title = title.into();
                }
                events.emit("start", json!({"mode":Mode::Full,"module":id,"title":self.title,"limit_ms":limit.as_millis()}))?;
                self.check.start_module(id)?;
            }
            FullCheckProgress::ConfirmStop => {
                // Within the 200 characters that the system's question holds.
                let prompt = format!(
                    "Stop {} for up to 30 minutes to finish its full check? Fonsos that use it wait until it is back.",
                    presence::prompt_label(&self.title, 80)
                );
                events.emit("confirm_wait", json!({"prompt":prompt}))?;
                let answer = if events.is_detached() || interrupt.signal().is_some() {
                    Confirmation::Cancelled
                } else {
                    confirm(&prompt)
                };
                self.confirmation = Some(answer);
                events.emit("confirm_result", answer.fields())?;
            }
            phase => {
                let phase = match phase {
                    FullCheckProgress::Stopping => "stopping",
                    FullCheckProgress::Checking => "checking",
                    FullCheckProgress::Starting => "starting",
                    _ => unreachable!("handled non-phase progress"),
                };
                events.emit("phase", json!({"phase":phase}))?;
            }
        }
        if self.check.events.is_detached() {
            interrupt.cancel();
        }
        Ok(self.confirmation == Some(Confirmation::Approved) && interrupt.signal().is_none())
    }

    fn finish(
        &mut self,
        id: &str,
        interrupt: &Interrupt,
        result: Result<FullCheckRun, FullCheckRefusal>,
    ) -> io::Result<i32> {
        let run = match result {
            Ok(run) => run,
            Err(refusal) => {
                self.check.events.emit(
                    "start",
                    json!({"mode":Mode::Full,"module":null,"title":null,"limit_ms":null}),
                )?;
                refuse(self.check.events, id, refusal)?;
                return Ok(2);
            }
        };
        let exit = if interrupt.signal().is_some()
            || self.confirmation == Some(Confirmation::Cancelled)
            || run.row.outcome == ModuleOutcome::Interrupted
        {
            self.check.cancel_module(id)?;
            2
        } else if self
            .confirmation
            .is_some_and(|answer| answer != Confirmation::Approved)
        {
            self.check.skip_module(id)?;
            2
        } else if run.retry_skipped.is_some() {
            self.check
                .fail_module(id, "The module could not be stopped and checked")?;
            2
        } else if run.row.outcome == ModuleOutcome::NoChecks {
            refuse(self.check.events, id, FullCheckRefusal::NoChecks)?;
            self.check
                .module_with_title(run.row, run.findings, Some(&self.title))?;
            2
        } else {
            self.check
                .module_with_title(run.row, run.findings, Some(&self.title))?;
            i32::from(self.check.errors || run.restart == Some(ModuleRestart::Failed))
        };
        match run.restart {
            Some(ModuleRestart::Enabled) => self.check.events.emit("started_again", json!({"ok":true}))?,
            Some(ModuleRestart::Failed) => self.check.events.emit("started_again", json!({
                "ok":false,
                "sentence":"Could not start the module again.",
                "causes": Causes::pass_on(new(MODULE_FAILED).with_value("module", Value::thing(id)).with_started(Started::YES), run.service_causes.as_ref(), "subc"),
            }))?,
            None => (),
        }
        Ok(exit)
    }
}

fn refuse(events: &mut Events<impl Write>, id: &str, refusal: FullCheckRefusal) -> io::Result<()> {
    let (code, message, definition, value) = match refusal {
        FullCheckRefusal::UnknownModule => (
            "unknown_module",
            "That module is not on this computer.",
            UNKNOWN_MODULE,
            // The id is caller text, not a module identifier we can vouch for.
            Value::quote(
                id.chars()
                    .take(400)
                    .map(|ch| if ch.is_control() { ' ' } else { ch })
                    .collect::<String>(),
            ),
        ),
        FullCheckRefusal::NoChecks => (
            "no_checks",
            "The module has no check program that can run.",
            NO_MODULE_CHECKS,
            Value::thing(id),
        ),
        FullCheckRefusal::ModuleStopped => (
            "module_stopped",
            "Someone already stopped the module.",
            MODULE_STOPPED_BY_OPERATOR,
            Value::thing(id),
        ),
    };
    events.emit(
        "error",
        stream::with_cause(
            json!({"code":code,"sentence":message}),
            new(definition)
                .with_value("module", value)
                .with_started(Started::NO),
        ),
    )
}
