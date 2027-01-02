//! The setup JSON Lines presentation and its one-open-question input state.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

use ck_ui::setup::{Question, SafetyChoice, SafetyStatus, SAFETY_QUESTION};
use cortexkit_causes::Causes;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use super::{
    incomplete_parts, listen_with_stream, part_name, unsettled_part, EventScope, PartState,
    PresentationSink, SetupEvent, SetupLog, SetupPart, ALREADY_CURRENT,
};
use crate::causes::{self, setup as words};
use crate::setup::{first_app::InstalledApp, setup_steps, Component, SetupChecklist};

/// Setup's last part in the stream's `component` members.
pub(in crate::setup) const OPERATOR_PROMPT: &str = "operator_prompt";
const OPERATOR_PROMPT_PLANNED: &str = "would set up";
const MAX_LINE: usize = 64 * 1024;
const BAD_COMMAND: &str = "That command is not valid for the current setup step.";
const CANNOT_STOP: &str = "This run can't be stopped from the stream.";

/// Copy and actions shared with the terminal question, plus its stream metadata.
pub struct StreamQuestion {
    pub kind: &'static str,
    pub leave: &'static str,
    pub danger: Option<usize>,
    /// Which lines of the question's body are headings.
    pub headings: Vec<usize>,
}

impl StreamQuestion {
    pub fn new(kind: &'static str, leave: &'static str) -> Self {
        Self {
            kind,
            leave,
            danger: None,
            headings: Vec::new(),
        }
    }
}

const SETUP_SCHEMA: &str = "ck.setup.event/v1";

/// Say how far the first download is, for an app that has only a small `ck` and
/// fetches CortexKit with it. The downloaded program opens the stream itself
/// with `start`. This line comes before it, so its number is zero.
pub fn write_first_download(out: &mut dyn Write, done_bytes: u64, total_bytes: u64) {
    let line = json!({
        "schema": SETUP_SCHEMA, "seq": 0, "type": "download",
        "done_bytes": done_bytes, "total_bytes": total_bytes,
    });
    // An app that no longer reads finds out what became of setup by itself.
    let _ = writeln!(out, "{}", sorted(line)).and_then(|()| out.flush());
}

#[derive(Clone)]
pub struct SetupStream(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    input: Condvar,
}

struct State {
    out: Option<Box<dyn Write + Send>>,
    schema: &'static str,
    /// What `start` says in a stream of another command. Setup's own is `None`.
    start_fields: Option<Value>,
    /// What `stopping` says besides that.
    stop_fields: Value,
    log: Option<SetupLog>,
    mode: &'static str,
    dry_run: bool,
    seq: u64,
    id: u64,
    started: bool,
    ended: bool,
    stopping: bool,
    choosing: bool,
    recovering: bool,
    closed: bool,
    queued: Vec<(&'static str, Value)>,
    early_bad: [u64; 2],
    pending: Option<Pending>,
    installed_app: Option<InstalledApp>,
    plans_operator_prompt: bool,
    opening: Vec<String>,
    unlock_after_restart: bool,
    repairs_found: Option<&'static str>,
    settings_protection: Option<Value>,
    parts: Vec<SetupPart>,
    states: BTreeMap<Component, PartState>,
    unfinished: bool,
    summary_incomplete: bool,
    /// What an update before this setup did with its parts.
    updated: BTreeMap<Component, PartState>,
}

struct Pending {
    id: u64,
    expected: Expected,
    reply: Option<Reply>,
}

enum Expected {
    Choice(usize),
    Choices(usize),
    ConfirmMap(MapChoices),
    Secret,
}

enum Reply {
    Choice(usize),
    Choices(BTreeSet<usize>),
    ChoiceMap(BTreeMap<String, String>),
    Secret(SecretWords),
    Leave,
}

/// Choices offered by a confirmation that refers to rows by id rather than by index.
pub struct MapChoices {
    pub offered: BTreeMap<String, BTreeSet<String>>,
    pub required: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ChoiceSet {
    Indexes(Vec<usize>),
    Map(BTreeMap<String, String>),
}

/// The answer is consumed by the import subprocess, not by the renderer.
pub struct SecretWords(Vec<u8>);

impl AsRef<[u8]> for SecretWords {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretWords {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// Keeps setup alive until the vault is running again after an import.
pub struct RecoveryStop<'a>(Option<&'a SetupStream>);

impl RecoveryStop<'_> {
    pub fn finish(mut self) -> bool {
        let mut state = self.0.take().expect("active recovery guard").state();
        state.recovering = false;
        state.stopping
    }
}

impl Drop for RecoveryStop<'_> {
    fn drop(&mut self) {
        if let Some(stream) = self.0 {
            stream.state().recovering = false;
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Answer {
        id: u64,
        #[serde(default, deserialize_with = "present")]
        choice: Option<Nullable<usize>>,
        #[serde(default, deserialize_with = "present")]
        choices: Option<Nullable<ChoiceSet>>,
    },
    Secret {
        id: u64,
        words: Nullable<String>,
    },
    Stop {},
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Nullable<T> {
    Value(T),
    Null,
}

// Keep explicit null distinct from a missing field: only null can leave a question.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Nullable<T>>, D::Error> {
    Nullable::deserialize(deserializer).map(Some)
}

impl SetupStream {
    pub fn new(
        out: impl Write + Send + 'static,
        log: Option<SetupLog>,
        removing: bool,
        dry_run: bool,
    ) -> Self {
        let mode = if removing { "remove" } else { "install" };
        Self::in_mode(out, log, mode, dry_run)
    }

    /// The stream of a run that does only setup's last part.
    pub fn for_operator_prompt(out: impl Write + Send + 'static, log: Option<SetupLog>) -> Self {
        Self::in_mode(out, log, OPERATOR_PROMPT, false)
    }

    fn in_mode(
        out: impl Write + Send + 'static,
        log: Option<SetupLog>,
        mode: &'static str,
        dry_run: bool,
    ) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                out: Some(Box::new(out)),
                schema: SETUP_SCHEMA,
                start_fields: None,
                stop_fields: json!({}),
                log,
                mode,
                dry_run,
                seq: 0,
                id: 0,
                started: false,
                ended: false,
                stopping: false,
                choosing: false,
                recovering: false,
                closed: false,
                queued: Vec::new(),
                early_bad: [0; 2],
                pending: None,
                installed_app: None,
                plans_operator_prompt: false,
                opening: Vec::new(),
                unlock_after_restart: false,
                repairs_found: None,
                settings_protection: None,
                parts: Vec::new(),
                states: BTreeMap::new(),
                unfinished: false,
                summary_incomplete: false,
                updated: BTreeMap::new(),
            }),
            input: Condvar::new(),
        }))
    }

    /// The stream of another command. It shares setup's envelope, questions and
    /// input lines, and has its own `schema` and its own fields in `start`.
    pub fn for_command(
        out: impl Write + Send + 'static,
        schema: &'static str,
        start: Value,
    ) -> Self {
        let stream = Self::new(out, None, false, false);
        {
            let mut state = stream.state();
            state.schema = schema;
            state.start_fields = Some(start);
        }
        stream
    }

    /// Start a stream made with [`for_command`](Self::for_command), now that more
    /// is known than when it was made.
    pub fn start_with(&self, start: Value) {
        let mut state = self.state();
        state.start_fields = Some(start);
        state.start(None);
    }

    /// Write an event of a command that isn't setup.
    pub fn send(&self, kind: &'static str, fields: Value) {
        self.state().event(kind, fields);
    }

    /// What a `stop` from now on says in its `stopping` line.
    pub fn set_stop_fields(&self, fields: Value) {
        self.state().stop_fields = fields;
    }

    /// End the stream as a `stop` line does, for Ctrl-C. Nothing can be written
    /// while `exit` runs, and it doesn't run when the stream has ended already.
    pub fn interrupt(&self, exit: impl FnOnce()) {
        let mut state = self.state();
        if !state.ended && !state.stopping {
            state.begin_stop();
            state.end(130);
            exit();
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("setup stream lock poisoned")
    }

    /// Create the log unless the stream has one or has already said that it
    /// has none.
    pub fn enable_log(&self) -> Result<(), String> {
        let mut state = self.state();
        if !state.started && state.log.is_none() {
            state.log = Some(SetupLog::create()?);
        }
        Ok(())
    }

    /// Name the app that this first install placed in the line that ends a
    /// successful run.
    pub fn set_installed_app(&self, app: Option<&InstalledApp>) {
        self.state().installed_app = app.cloned();
    }

    /// Name setup's last part in the plan. Call it before the plan goes out.
    pub fn plan_operator_prompt(&self) {
        self.state().plans_operator_prompt = true;
    }

    /// The plan of a run that does only this part. `missing`: there is something to do.
    pub fn plan_only_operator_prompt(&self, missing: bool) {
        let row = if missing {
            operator_prompt_row("configure", OPERATOR_PROMPT_PLANNED)
        } else {
            operator_prompt_row("keep", ALREADY_CURRENT)
        };
        self.state()
            .event("plan", json!({"parts": [row], "total_download_bytes": 0}));
    }

    /// Report the last part's state. It isn't a component that setup installs,
    /// so it has no place among the engine's own events.
    pub fn operator_prompt(&self, state: &'static str, text: &str) {
        self.operator_prompt_result(state, text, None);
    }

    pub fn operator_prompt_result(&self, state: &'static str, text: &str, causes: Option<&Causes>) {
        let mut stream = self.state();
        stream.log(&format!("{OPERATOR_PROMPT}: {state}: {text}"));
        let mut fields =
            json!({"component": OPERATOR_PROMPT, "state": state, "text": plain(text, 500)});
        if state == "working" {
            fields["done_bytes"] = Value::Null;
            fields["total_bytes"] = Value::Null;
        }
        if let Some(causes) = causes {
            fields["causes"] = crate::causes::wire(causes);
        }
        stream.event("part", fields);
    }

    /// This account can't do the last part, and `command` is what an administrator runs.
    /// It goes out unchanged, because a person copies it whole.
    pub fn operator_prompt_needs_administrator(&self, text: &str, command: &str) {
        let mut stream = self.state();
        stream.log(&format!("{OPERATOR_PROMPT}: limited: {text}"));
        stream.event(
            "part",
            json!({
                "component": OPERATOR_PROMPT, "state": "limited", "text": plain(text, 500),
                "reason": "needs_administrator", "command": command,
                "causes": causes::wire(&causes::one(causes::new(words::ADMINISTRATOR_NEEDED))),
            }),
        );
    }

    pub fn start(&self, version: Option<&str>) {
        self.state().start(version);
    }

    pub fn error(&self, code: &'static str, sentence: &str, retry: bool) {
        self.state().event("error", error(code, sentence, retry));
    }

    pub fn error_with_causes(&self, code: &str, sentence: &str, retry: bool, causes: &Causes) {
        self.state().event(
            "error",
            causes.add_to_object(Some(error(code, sentence, retry))),
        );
    }

    /// The error of an update that setup ran. Its code is one of the update's.
    #[doc(hidden)]
    pub fn forward_error(&self, code: &str, sentence: &str, retry: bool, origin: Option<&Causes>) {
        let fields = error(code, sentence, retry);
        let fields = match origin {
            Some(origin) => origin.add_to_object(Some(fields)),
            None => fields,
        };
        self.state().event("error", fields);
    }

    /// Bootstrap errors retain diagnostics separately from the sentence shown to a person.
    pub fn error_with_detail(
        &self,
        code: &'static str,
        sentence: &str,
        retry: bool,
        detail: &str,
        causes: &Causes,
    ) {
        let mut fields = causes.add_to_object(Some(error(code, sentence, retry)));
        fields["detail"] = json!(technical_detail(detail));
        self.state().event("error", fields);
    }

    pub fn end(&self, exit_code: i32) {
        self.finish(exit_code);
    }

    /// End the stream and return the exit code to use for the process.
    /// A deferred selection stop can override the tentative code until the stream ends.
    pub fn finish(&self, exit_code: i32) -> i32 {
        let mut state = self.state();
        let exit_code = if state.choice_stopping() {
            130
        } else if exit_code == 0 && state.summary_incomplete {
            1
        } else {
            exit_code
        };
        state.end(exit_code);
        exit_code
    }

    pub(super) fn summary_incomplete(&self) -> bool {
        self.state().summary_incomplete
    }

    pub fn event_scope(&self) -> EventScope {
        listen_with_stream(self.event_sink())
    }

    fn event_sink(&self) -> PresentationSink {
        let stream = self.clone();
        Arc::new(move |event, display, causes| {
            stream.state().handle(event, display, causes.as_ref());
            stream.0.input.notify_all();
        })
    }

    #[cfg(test)]
    pub(in crate::setup) fn with_test_events<T>(&self, run: impl FnOnce() -> T) -> T {
        super::with_test_sink(self.event_sink(), run)
    }

    /// Setup finds a part that an update has just brought up to date, and has
    /// nothing to do there. Its last line says then what the update did.
    pub fn after_update(&self, parts: BTreeMap<Component, PartState>) {
        self.state().updated = parts;
    }

    pub fn important(&self, line: &str) {
        self.state()
            .handle(SetupEvent::Notice { line: line.into() }, None, None);
    }

    pub fn ask(&self, question: Question, meta: StreamQuestion) -> Option<usize> {
        self.try_ask(question, meta).ok().flatten()
    }

    #[doc(hidden)]
    pub fn ask_connect(&self, question: crate::setup::own_apps::Question) -> Option<Vec<usize>> {
        let rows: Vec<_> = question
            .choices
            .iter()
            .map(|row| {
                json!({
                    "label":plain(&row.label, 80), "detail":sentences(&row.detail), "tone":null,
                })
            })
            .collect();
        let mut fields = json!({
            "kind":question.kind, "title":question.title, "body":sentences(&question.body),
            "choices":rows, "selected":0, "leave":"Not now",
        });
        let expected = if question.select_many {
            fields["select"] = json!("many");
            fields["continue"] = json!("Continue");
            Expected::Choices(rows.len())
        } else {
            Expected::Choice(rows.len())
        };
        match self.wait("question", expected, fields) {
            Some(Reply::Choice(index)) => Some(vec![index]),
            Some(Reply::Choices(indexes)) => Some(indexes.into_iter().collect()),
            _ => None,
        }
    }

    /// Asks over the stream, reporting a closed stream separately from an explicit leave answer.
    pub fn try_ask(&self, question: Question, meta: StreamQuestion) -> io::Result<Option<usize>> {
        self.try_ask_question(question, meta, None)
    }

    #[doc(hidden)]
    pub fn ask_with_computer(
        &self,
        question: Question,
        meta: StreamQuestion,
        computer: Option<Value>,
    ) -> Option<usize> {
        self.try_ask_question(question, meta, computer)
            .ok()
            .flatten()
    }

    fn try_ask_question(
        &self,
        question: Question,
        meta: StreamQuestion,
        computer: Option<Value>,
    ) -> io::Result<Option<usize>> {
        let choices = question
            .choices
            .iter()
            .enumerate()
            .map(|(index, label)| {
                json!({
                    "label": plain(label, 80), "detail": [],
                    "tone": (meta.danger == Some(index)).then_some("danger"),
                })
            })
            .collect::<Vec<_>>();
        let mut members = json!({
            "kind": meta.kind, "title": plain(&question.title, 80), "body": sentences(&question.body),
            "choices": choices, "selected": question.selected, "leave": meta.leave,
        });
        if !meta.headings.is_empty() {
            members["headings"] = json!(meta.headings);
        }
        if let Some(computer) = computer {
            members["computer"] = computer;
        }
        match self.wait("question", Expected::Choice(choices.len()), members) {
            Some(Reply::Choice(index)) => Ok(Some(index)),
            Some(Reply::Leave) => Ok(None),
            _ => Err(io::Error::other(
                "the setup stream closed before receiving an answer",
            )),
        }
    }

    /// Ask for confirmation with optional row choices. An invalid map keeps the question open.
    pub fn confirm_map(
        &self,
        fields: Value,
        choices: MapChoices,
    ) -> Option<BTreeMap<String, String>> {
        match self.wait("question", Expected::ConfirmMap(choices), fields) {
            Some(Reply::ChoiceMap(map)) => Some(map),
            _ => None,
        }
    }

    /// Ask for the safety level with the content of the terminal's page. `detail` stays short,
    /// because a reader without the other members shows all of it to the person at once.
    /// Reports a closed stream like [`try_ask`](Self::try_ask).
    pub fn try_ask_safety(
        &self,
        choices: &[SafetyChoice],
        selected: usize,
        status: SafetyStatus,
    ) -> io::Result<Option<usize>> {
        let rows = choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let now = status
                    .mark()
                    .and_then(|(marked, word)| (marked == index).then_some(word));
                let points = choice
                    .highlight_groups(usize::MAX)
                    .map(|(name, lines)| {
                        json!({
                            "name": plain(name, 80),
                            "lines": lines.iter().map(|line| plain(line, 500)).collect::<Vec<_>>(),
                        })
                    })
                    .collect::<Vec<_>>();
                json!({
                    "label": plain(&choice.label, 80), "tone": null,
                    "detail": sentences(&[choice.sentence.clone(), choice.summary()]),
                    "recommended": choice.recommended, "now": now,
                    "points": points, "every_setting": sentences(&choice.details),
                })
            })
            .collect::<Vec<_>>();
        let body = [
            SAFETY_QUESTION.to_string(),
            format!(
                "{} You can change this later in Settings.",
                status.sentence(choices)
            ),
        ];
        match self.wait(
            "question",
            Expected::Choice(rows.len()),
            json!({
                "kind": "safety_level", "title": "Safety level", "body": sentences(&body),
                "choices": rows, "selected": selected.min(choices.len().saturating_sub(1)),
                "leave": status.leave(),
            }),
        ) {
            Some(Reply::Choice(index)) => Ok(Some(index)),
            Some(Reply::Leave) => Ok(None),
            _ => Err(io::Error::other(
                "the setup stream closed before receiving an answer",
            )),
        }
    }

    /// Ask for the complete set of parts, retrying a refused set with the original ticks.
    /// `download_bytes` is called once per uninstalled row; `None` means the size is unknown.
    /// Returns `None` when the question is left, or a set that passed `SetupChecklist::validate`.
    pub fn ask_components(
        &self,
        checklist: &SetupChecklist,
        mut download_bytes: impl FnMut(Component) -> Option<u64>,
    ) -> Option<BTreeSet<Component>> {
        let rows = checklist.rows();
        let selected = rows.iter().position(|row| !row.locked).unwrap_or(0);
        let choices = rows
            .iter()
            .map(|row| {
                let bytes = if row.installed {
                    None
                } else {
                    download_bytes(row.component)
                };
                json!({
                    "label": plain(&part_name(row.component), 80),
                    "detail": row.component.checklist_description().into_iter().collect::<Vec<_>>(),
                    "tone": null,
                    "component": row.component.label(), "installed": row.installed,
                    "ticked": row.ticked, "locked": row.locked, "requires": row.requires,
                    "download_bytes": bytes,
                })
            })
            .collect::<Vec<_>>();
        let question = json!({
            "kind": "components", "select": "many", "title": "Choose modules",
            "body": sentences(checklist.body()), "choices": choices, "selected": selected,
            "leave": "Cancel setup",
        });
        loop {
            let Some(Reply::Choices(indexes)) =
                self.wait("question", Expected::Choices(rows.len()), question.clone())
            else {
                return None;
            };
            let chosen = indexes
                .into_iter()
                .map(|index| rows[index].component)
                .collect();
            let Some((sentence, cause)) = checklist.choice_refusal(&chosen) else {
                return Some(chosen);
            };
            self.error_with_causes("choice_refused", &sentence, false, &causes::one(cause));
        }
    }

    pub fn recovery_words(&self, body: &str) -> Option<SecretWords> {
        match self.wait("secret_needed", Expected::Secret, json!({
            "kind": "recovery_words", "title": "Recovery words", "body": [plain(body, 500)], "word_count": 24,
        })) {
            Some(Reply::Secret(words)) => Some(words),
            _ => None,
        }
    }

    pub fn defer_stop_for_recovery(&self) -> RecoveryStop<'_> {
        self.state().recovering = true;
        RecoveryStop(Some(self))
    }

    /// Arm deferred stopping before reading any commands in a module selection run.
    /// The caller ends the stream only once the work in flight has finished or undone itself.
    pub fn defer_stop_for_choice(&self) {
        self.state().choosing = true;
    }

    /// Treat a local interrupt in a module selection run like an input `stop`.
    pub fn stop_choice(&self) {
        let mut state = self.state();
        if state.choosing && !state.ended && !state.stopping {
            state.begin_stop();
            self.0.input.notify_all();
        }
    }

    pub fn stopping(&self) -> bool {
        self.state().stopping
    }

    /// Do not start the import after the stdin thread accepts a stop command.
    /// On Unix the lock keeps SIGINT from reaching the setup process group
    /// just before the import child joins it.
    pub fn spawn_recovery_child<T>(
        &self,
        spawn: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let state = self.state();
        if state.stopping {
            Ok(None)
        } else {
            spawn().map(Some)
        }
    }

    fn wait(&self, kind: &'static str, expected: Expected, mut fields: Value) -> Option<Reply> {
        let mut state = self.state();
        state.id += 1;
        let id = state.id;
        fields["id"] = json!(id);
        state.pending = Some(Pending {
            id,
            expected,
            reply: None,
        });
        state.event(kind, fields);
        let mut state = self
            .0
            .input
            .wait_while(state, |state| {
                !state.closed
                    && !state.choice_stopping()
                    && state.out.is_some()
                    && state.pending.as_ref().is_some_and(|p| p.reply.is_none())
            })
            .expect("setup stream lock poisoned");
        let pending = state.pending.take();
        if state.choice_stopping() {
            Some(Reply::Leave)
        } else {
            pending.and_then(|pending| pending.reply)
        }
    }

    /// Runs on a separate thread so stop works even during a blocking install step.
    pub fn read_commands(
        &self,
        mut input: impl BufRead,
        stop_allowed: bool,
        stop: impl FnOnce(bool),
    ) {
        let mut line = Vec::with_capacity(MAX_LINE);
        loop {
            let parsed = match read_line(&mut input, &mut line) {
                Ok(Some(true)) => serde_json::from_slice::<Command>(&line).ok(),
                Ok(Some(false)) => None,
                Ok(None) | Err(_) => {
                    line.fill(0);
                    self.state().closed = true;
                    self.0.input.notify_all();
                    break;
                }
            };
            line.fill(0);
            line.clear();
            let mut state = self.state();
            if state.ended || state.stopping {
                break;
            }
            let invalid = match parsed {
                Some(Command::Stop {}) if stop_allowed => {
                    state.begin_stop();
                    let defer_exit = state.recovering || state.choosing;
                    if !defer_exit {
                        state.end(130);
                    }
                    // Keep the lock until the interrupt exits so setup cannot
                    // write after end or spawn a child just after the signal.
                    stop(defer_exit);
                    self.0.input.notify_all();
                    break;
                }
                Some(Command::Stop {}) => Some(1),
                Some(command) => (!state.answer(command)).then_some(0),
                None => Some(0),
            };
            if let Some(index) = invalid {
                if state.started {
                    state.event(
                        "error",
                        error("bad_command", [BAD_COMMAND, CANNOT_STOP][index], false),
                    );
                } else {
                    state.early_bad[index] += 1;
                }
            }
            self.0.input.notify_all();
        }
    }
}

impl State {
    fn choice_stopping(&self) -> bool {
        self.choosing && self.stopping
    }

    fn begin_stop(&mut self) {
        self.start(None);
        let fields = self.stop_fields.clone();
        self.event("stopping", fields);
        self.stopping = true;
    }

    fn answer(&mut self, command: Command) -> bool {
        let Some(pending) = self.pending.as_mut().filter(|p| p.reply.is_none()) else {
            return false;
        };
        let reply = match (command, &pending.expected) {
            (
                Command::Answer {
                    id,
                    choice,
                    choices,
                },
                expected,
            ) if id == pending.id => match (expected, choice, choices) {
                (Expected::Choice(count), Some(Nullable::Value(index)), None) if index < *count => {
                    Reply::Choice(index)
                }
                (Expected::Choice(_) | Expected::Choices(_), Some(Nullable::Null), None)
                | (Expected::Choices(_), None, Some(Nullable::Null)) => Reply::Leave,
                (
                    Expected::Choices(count),
                    None,
                    Some(Nullable::Value(ChoiceSet::Indexes(indexes))),
                ) => {
                    let mut chosen = BTreeSet::new();
                    if indexes
                        .into_iter()
                        .any(|index| index >= *count || !chosen.insert(index))
                    {
                        return false;
                    }
                    Reply::Choices(chosen)
                }
                (Expected::ConfirmMap(_), Some(Nullable::Null | Nullable::Value(1)), None) => {
                    Reply::Leave
                }
                (Expected::ConfirmMap(rules), Some(Nullable::Value(0)), choices) => {
                    let map = match choices {
                        None => BTreeMap::new(),
                        Some(Nullable::Value(ChoiceSet::Map(map))) => map,
                        _ => return false,
                    };
                    if !rules.required.iter().all(|id| map.contains_key(id))
                        || !map.iter().all(|(id, choice)| {
                            rules
                                .offered
                                .get(id)
                                .is_some_and(|offered| offered.contains(choice))
                        })
                    {
                        return false;
                    }
                    Reply::ChoiceMap(map)
                }
                _ => return false,
            },
            (Command::Secret { id, words }, Expected::Secret) if id == pending.id => match words {
                Nullable::Value(words) => Reply::Secret(SecretWords(words.into_bytes())),
                Nullable::Null => Reply::Leave,
            },
            _ => return false,
        };
        pending.reply = Some(reply);
        true
    }

    fn log(&mut self, line: &str) {
        if let Some(log) = self.log.as_mut() {
            if let Err(error) = log.line(line) {
                eprintln!("could not write setup log: {error}");
                self.log = None;
            }
        }
    }

    fn start(&mut self, version: Option<&str>) {
        if self.started {
            return;
        }
        self.started = true;
        let fields = self.start_fields.take().unwrap_or_else(|| {
            json!({
                "mode": self.mode,
                "dry_run": self.dry_run, "version": version,
                "log_path": self.log.as_ref().map(SetupLog::path),
            })
        });
        self.write("start", fields);
        for (kind, fields) in std::mem::take(&mut self.queued) {
            self.write(kind, fields);
        }
        for (count, sentence) in std::mem::take(&mut self.early_bad)
            .into_iter()
            .zip([BAD_COMMAND, CANNOT_STOP])
        {
            for _ in 0..count {
                if self.out.is_none() {
                    break;
                }
                self.write("error", error("bad_command", sentence, false));
            }
        }
    }

    fn event(&mut self, kind: &'static str, fields: Value) {
        if self.stopping && (self.choosing || kind != "error") {
            return;
        }
        if self.started {
            self.write(kind, fields);
        } else {
            self.queued.push((kind, fields));
        }
    }

    fn write(&mut self, kind: &'static str, mut fields: Value) {
        let Some(out) = self.out.as_mut().filter(|_| !self.ended) else {
            return;
        };
        self.seq += 1;
        fields["schema"] = json!(self.schema);
        fields["seq"] = json!(self.seq);
        fields["type"] = json!(kind);
        // The entire envelope and all nested objects sort even if another
        // workspace crate enables serde_json's preserve_order feature.
        let result = serde_json::to_writer(&mut *out, &sorted(fields))
            .map_err(io::Error::from)
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| out.flush());
        if result.is_err() {
            self.out = None;
        }
    }

    fn end(&mut self, exit_code: i32) {
        self.start(None);
        if let Some(log) = self.log.as_mut() {
            let _ = log.flush();
        }
        let mut end = json!({"exit_code": exit_code});
        if let Some(app) = self.installed_app.take().filter(|_| exit_code == 0) {
            end["installed_app"] = json!(app);
        }
        let problems: Vec<_> = self
            .states
            .iter()
            .filter_map(|(component, state)| match state {
                PartState::InstalledWithProblem { running, sentence } => Some(json!({
                    "component": component.label(),
                    "running": running,
                    "sentence": plain(sentence, 500),
                })),
                _ => None,
            })
            .collect();
        if !problems.is_empty() {
            end["installed_with_problems"] = json!(problems);
        }
        let failed: Vec<_> = self
            .states
            .iter()
            .filter_map(|(component, state)| match state {
                PartState::InstallFailed { kept, sentence } => Some(json!({
                    "component": component.label(),
                    "kept": kept,
                    "sentence": plain(sentence, 500),
                })),
                _ => None,
            })
            .collect();
        if !failed.is_empty() {
            end["failed_parts"] = json!(failed);
        }
        self.write("end", end);
        self.ended = true;
    }

    fn handle(&mut self, event: SetupEvent, display: Option<SetupEvent>, causes: Option<&Causes>) {
        match &event {
            SetupEvent::SettingsProtection {
                line: Some(line), ..
            }
            | SetupEvent::Notice { line }
            | SetupEvent::SummaryNote { line }
            | SetupEvent::SummaryCommand { line, .. }
            | SetupEvent::StreamNote { line, .. }
            | SetupEvent::Log { line } => self.log(line),
            SetupEvent::Part { component, state }
            | SetupEvent::DownloadProgress {
                component, state, ..
            } => {
                self.log(&format!("{}: {}", component.label(), part_text(state).1));
            }
            _ => {}
        }
        match display.unwrap_or(event) {
            SetupEvent::Opening { lines } => self.opening = lines,
            SetupEvent::TerminalOpening { .. } => {}
            SetupEvent::Started {
                parts,
                total_download_bytes,
                ..
            } => {
                self.states.clear();
                self.parts = parts.clone();
                let parts = parts
                    .into_iter()
                    .map(plan_part_row)
                    .chain(
                        self.plans_operator_prompt
                            .then(|| operator_prompt_row("configure", OPERATOR_PROMPT_PLANNED)),
                    )
                    .collect::<Vec<_>>();
                let mut plan =
                    json!({"parts": parts, "total_download_bytes": total_download_bytes});
                if !self.opening.is_empty() {
                    plan["opening"] = json!(sentences(&std::mem::take(&mut self.opening)));
                }
                self.event("plan", plan);
            }
            SetupEvent::Part { component, state } => {
                let state = match (&state, self.updated.get(&component)) {
                    (PartState::Done { result }, Some(done @ PartState::Done { .. }))
                        if result == ALREADY_CURRENT =>
                    {
                        done.clone()
                    }
                    _ => state,
                };
                self.part(component, state, None, None, causes);
            }
            SetupEvent::DownloadProgress {
                component,
                state,
                done_bytes,
                total_bytes,
                ..
            } => self.part(component, state, done_bytes, total_bytes, causes),
            SetupEvent::Prompt { sentence } => {
                self.event("prompt", json!({"sentence": plain(&sentence, 500)}))
            }
            SetupEvent::SettingsPrompt {
                sentence,
                other_changes,
            } => {
                // Leave room for the disclosure even if Setup has a long list
                // of its own parts to name.
                let also = super::MIXED_APPROVAL;
                let sentence = plain(&sentence, 499 - also.len());
                self.event("prompt", json!({
                    "sentence": format!("{sentence} {also}"), "other_changes": sentences(&other_changes)
                }))
            }
            SetupEvent::PromptEnded => self.event("prompt_end", json!({})),
            SetupEvent::Notice { line } => {
                let mut fields = json!({"text": plain(&line, 500)});
                if let Some(causes) = causes {
                    fields["causes"] = crate::causes::wire(causes);
                }
                self.event("notice", fields);
            }
            SetupEvent::SummaryNote { line } => self.note("text", &line, &[], causes),
            SetupEvent::UnlockAfterRestart => {
                self.log(super::UNLOCK_AFTER_RESTART);
                self.unlock_after_restart = true;
            }
            SetupEvent::RepairsFound { line } => {
                self.log(line);
                self.repairs_found = Some(line);
            }
            SetupEvent::StreamNote { kind, line, lines } => self.note(kind, &line, &lines, causes),
            // The terminal's own. The app has `command` in the part's line.
            SetupEvent::SummaryCommand { .. }
            | SetupEvent::UninstallSummary { .. }
            | SetupEvent::Log { .. } => {}
            SetupEvent::Unfinished | SetupEvent::HealthUnknown => self.unfinished = true,
            SetupEvent::NothingChanged => self.event("nothing_changed", json!({})),
            SetupEvent::SettingsProtection { on, reason, .. } => {
                let mut member = json!({"state": if on { "on" } else { "off" }});
                if let Some(reason) = reason {
                    member["reason"] = json!(plain(&reason, 500));
                }
                if let Some(causes) = causes {
                    member["causes"] = crate::causes::wire(causes);
                }
                self.settings_protection = Some(member);
            }
            SetupEvent::Summary { settings_path } => {
                if !self.dry_run {
                    self.summary_incomplete = self.unfinished
                        || incomplete_parts(&self.parts, &self.states, self.choosing);
                    let notes: Vec<_> = self
                        .parts
                        .iter()
                        .filter_map(|part| {
                            let state = self.states.get(&part.component);
                            match state {
                                Some(
                                    PartState::InstalledWithProblem { sentence, .. }
                                    | PartState::InstallFailed { sentence, .. },
                                ) => Some(sentence.clone()),
                                _ => unsettled_part(part, state, self.choosing),
                            }
                        })
                        .collect();
                    for note in notes {
                        self.note("text", &note, &[], None);
                    }
                }
                let mut summary = json!({
                    "settings_path": settings_path,
                    "log_path": self.log.as_ref().map(SetupLog::path),
                });
                if let Some(member) = self.settings_protection.take() {
                    summary["settings_protection"] = member;
                }
                if std::mem::take(&mut self.unlock_after_restart) {
                    summary["unlock_after_restart"] = json!(true);
                }
                if let Some(line) = self.repairs_found.take() {
                    summary["repairs_found"] = json!(line);
                }
                self.event("summary", summary);
            }
        }
    }

    fn note(&mut self, kind: &'static str, line: &str, lines: &[String], causes: Option<&Causes>) {
        let mut note = json!({"kind": kind, "text": plain(line, 500)});
        if !lines.is_empty() {
            note["lines"] = json!(sentences(lines));
        }
        if let Some(causes) = causes {
            note["causes"] = crate::causes::wire(causes);
        }
        self.event("summary_note", note);
    }

    fn part(
        &mut self,
        component: Component,
        state: PartState,
        done_bytes: Option<u64>,
        total_bytes: Option<u64>,
        causes: Option<&Causes>,
    ) {
        self.states.insert(component, state.clone());
        let (code, default) = match &state {
            PartState::Skipped { code, .. } => (*code, Some(words::SETUP_PART_SKIPPED)),
            PartState::Limited { .. } => (None, Some(words::SETUP_PART_LIMITED)),
            PartState::Failed { .. } | PartState::InstallFailed { .. } => {
                (None, Some(words::SETUP_PART_FAILED))
            }
            PartState::Waiting
            | PartState::Working { .. }
            | PartState::ModelDownload { .. }
            | PartState::InstalledWithProblem { .. }
            | PartState::Done { .. } => (None, None),
        };
        let problem = match &state {
            PartState::InstalledWithProblem { running, sentence } => Some((*running, sentence)),
            _ => None,
        };
        let (state, text) = part_text(&state);
        let mut fields =
            json!({"component": component.label(), "state": state, "text": plain(text, 500)});
        if let Some((running, sentence)) = problem {
            fields["running"] = json!(running);
            fields["sentence"] = json!(plain(sentence, 500));
        }
        if let Some(code) = code {
            fields["reason"] = json!(code);
        }
        let default = default.map(|definition| crate::causes::one(crate::causes::new(definition)));
        if let Some(causes) = causes.or(default.as_ref()) {
            fields["causes"] = crate::causes::wire(causes);
        }
        if matches!(state, "working" | "model_download") {
            fields["done_bytes"] = json!(done_bytes);
            fields["total_bytes"] = json!(total_bytes);
        }
        self.event("part", fields);
    }
}

fn plan_part_row(part: SetupPart) -> Value {
    let mut row = json!({
        // The app shows `name` as given, so it is the plain name; the
        // terminal's "Name (id)" label stays in `SetupPart::name`.
        "component": part.component.label(),
        "name": super::part_plain_name(part.component),
        "module_id": super::part_module_id(part.component),
        "action": part.action,
        "version": part.version, "from_version": part.from_version,
        "planned": plain(&part.planned, 500), "download_bytes": part.download_bytes,
        "limit": part.limit.map(|line| plain(&line, 500)),
    });
    if part.component.is_optional() {
        row["optional"] = json!(true);
    }
    row
}

fn operator_prompt_row(action: &str, planned: &str) -> Value {
    json!({
        "component": OPERATOR_PROMPT, "name": setup_steps::part_name(), "module_id": null,
        "action": action, "version": null, "from_version": null,
        "planned": planned, "download_bytes": 0, "limit": null,
    })
}

fn part_text(state: &PartState) -> (&'static str, &str) {
    match state {
        PartState::Waiting => ("waiting", "waiting"),
        PartState::Working { phrase } => ("working", phrase),
        PartState::ModelDownload { phrase } => ("model_download", phrase),
        PartState::Done { result } => ("done", result),
        PartState::InstalledWithProblem { .. } => ("done", "installed"),
        PartState::InstallFailed { sentence, .. } => ("failed", sentence),
        PartState::Skipped { reason, .. } => ("skipped", reason),
        PartState::Limited { reason } => ("limited", reason),
        PartState::Failed { reason } => ("failed", reason),
    }
}

pub(in crate::setup) fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.into_iter().map(sorted).collect()),
        scalar => scalar,
    }
}

/// One line of text for a person: no backticks, no control characters, and at
/// most `max_chars` characters.
pub fn plain(text: &str, max_chars: usize) -> String {
    let text = text.replace('`', "");
    let text = text
        .split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .collect::<Vec<_>>()
        .join(" ");
    if text.chars().count() > max_chars {
        text.chars().take(max_chars - 1).chain(['…']).collect()
    } else {
        text
    }
}

fn sentences(lines: &[String]) -> Vec<String> {
    lines.iter().map(|line| plain(line, 500)).collect()
}

fn error(code: &str, sentence: &str, retry: bool) -> Value {
    json!({"code": code, "sentence": plain(sentence, 500), "retry": retry})
}

pub(in crate::setup) fn technical_detail(detail: &str) -> String {
    plain(&redact_urls(detail), 1000)
}

/// Release diagnostics may contain a URL from a fixture or redirect. Keep its
/// scheme, host, port and path, but never expose credentials or a query string.
fn redact_urls(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = next_url(rest) {
        output.push_str(&rest[..start]);
        let url = &rest[start..];
        let end = url
            .char_indices()
            .find(|(_, c)| {
                c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"' | '<' | '>' | '`')
            })
            .map_or(url.len(), |(index, _)| index);
        let (url, tail) = url.split_at(end);
        if let Ok(uri) = url.parse::<ureq::http::Uri>() {
            if let (Some(scheme), Some(host)) = (uri.scheme_str(), uri.host()) {
                output.push_str(scheme);
                output.push_str("://");
                output.push_str(host);
                if let Some(port) = uri.port_u16() {
                    output.push(':');
                    output.push_str(&port.to_string());
                }
                output.push_str(uri.path());
            } else {
                output.push_str("[redacted URL]");
            }
        } else {
            output.push_str("[redacted URL]");
        }
        rest = tail;
    }
    output.push_str(rest);
    output
}

fn next_url(text: &str) -> Option<usize> {
    match (text.find("http://"), text.find("https://")) {
        (Some(http), Some(https)) => Some(http.min(https)),
        (Some(url), None) | (None, Some(url)) => Some(url),
        (None, None) => None,
    }
}

// Drain an overlong line without ever allocating more than the protocol cap.
fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<Option<bool>> {
    let mut oversized = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            // Stdin closing mid-record is not an answer, even if the bytes
            // received so far happen to form a complete JSON object.
            return Ok((oversized || !line.is_empty()).then_some(false));
        }
        let lf = chunk.iter().position(|&b| b == b'\n');
        let len = lf.unwrap_or(chunk.len());
        oversized |= line.len() + len > MAX_LINE;
        if !oversized {
            line.extend_from_slice(&chunk[..len]);
        }
        input.consume(len + usize::from(lf.is_some()));
        if lf.is_some() {
            return Ok(Some(!oversized));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{
        model::ReleaseAvailability, AlphaTarget, ComponentState, PlatformObservation, SetupObserved,
    };
    use std::{sync::mpsc, thread, time::Duration};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn read_answer(expected: Expected, command: &str) -> (Option<Reply>, Vec<Value>) {
        let out = Capture::default();
        let stream = SetupStream::new(out.clone(), None, false, false);
        stream.start(None);
        stream.state().pending = Some(Pending {
            id: 1,
            expected,
            reply: None,
        });
        stream.read_commands(format!("{command}\n").as_bytes(), false, |_| unreachable!());
        let pending = stream
            .state()
            .pending
            .take()
            .expect("question remains open");
        assert_eq!(pending.id, 1);
        let events = out
            .0
            .lock()
            .unwrap()
            .as_slice()
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        (pending.reply, events)
    }

    fn safety_choices() -> Vec<SafetyChoice> {
        let highlight =
            |module_id: &str, heading: &str, line: &str| ck_ui::setup::SafetyHighlight {
                module_id: module_id.into(),
                heading: heading.into(),
                line: line.into(),
            };
        vec![
            SafetyChoice {
                label: "Open".into(),
                sentence: "Almost nothing asks you.".into(),
                recommended: false,
                highlights: vec![highlight(
                    "daemon",
                    "CortexKit service",
                    "Settings changes apply without asking",
                )],
                changed_settings: 1,
                details: vec![
                    "CortexKit service /settings_changes: \"prompt_loosening\" → \"no_prompt\" — Settings changes apply without asking".into(),
                ],
            },
            SafetyChoice {
                label: "Balanced".into(),
                sentence: "Widening what Fonsos can do asks you.".into(),
                recommended: true,
                highlights: vec![
                    highlight(
                        "daemon",
                        "CortexKit service",
                        "A settings change that loosens a rule asks you",
                    ),
                    highlight("aft", "Agent Foundational Toolkit", "GitHub access stays read-only"),
                ],
                changed_settings: 2,
                details: vec![
                    "CortexKit service /settings_changes: \"no_prompt\" → \"prompt_loosening\" — A settings change that loosens a rule asks you".into(),
                    "Agent Foundational Toolkit /github/shim: false → true — GitHub access stays read-only".into(),
                ],
            },
        ]
    }

    fn captured_safety_question(status: SafetyStatus) -> Value {
        let out = Capture::default();
        let stream = SetupStream::new(out.clone(), None, false, false);
        stream.start(None);
        stream.read_commands(io::empty(), false, |_| unreachable!());
        assert!(stream.try_ask_safety(&safety_choices(), 1, status).is_err());
        let out = out.0.lock().unwrap();
        let lines = out.as_slice().lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        serde_json::from_str(lines[1].as_ref().unwrap()).unwrap()
    }

    #[test]
    fn setup_stream_safety_question_has_plain_copy_and_all_setting_details_separately() {
        for (status, body_now, open_now, balanced_now) in [
            (
                SafetyStatus::Current(0),
                "Now: Open.",
                Some("current"),
                None,
            ),
            (
                SafetyStatus::Custom { nearest: Some(1) },
                "Now: Custom, closest to Balanced.",
                None,
                Some("closest"),
            ),
            (
                SafetyStatus::Custom { nearest: None },
                "Now: Custom.",
                None,
                None,
            ),
            (
                SafetyStatus::Unanswered,
                "Nothing is chosen yet.",
                None,
                None,
            ),
        ] {
            assert_eq!(
                captured_safety_question(status),
                json!({
                    "schema": "ck.setup.event/v1", "seq": 2, "type": "question", "id": 1,
                    "kind": "safety_level", "title": "Safety level",
                    "body": [
                        "How careful should CortexKit be on this computer?",
                        format!("{body_now} You can change this later in Settings."),
                    ],
                    "selected": 1,
                    "leave": if status == SafetyStatus::Unanswered { "Decide later" } else { "Keep current settings" },
                    "choices": [
                        {
                            "label": "Open", "tone": null,
                            "detail": ["Almost nothing asks you.", "Applying Open changes 1 setting here."],
                            "recommended": false, "now": open_now,
                            "points": [{"name":"CortexKit service", "lines":["Settings changes apply without asking"]}],
                            "every_setting": ["CortexKit service /settings_changes: \"prompt_loosening\" → \"no_prompt\" — Settings changes apply without asking"],
                        },
                        {
                            "label": "Balanced", "tone": null,
                            "detail": ["Widening what Fonsos can do asks you.", "Applying Balanced changes 2 settings here."],
                            "recommended": true, "now": balanced_now,
                            "points": [
                                {"name":"CortexKit service", "lines":["A settings change that loosens a rule asks you"]},
                                {"name":"Agent Foundational Toolkit", "lines":["GitHub access stays read-only"]},
                            ],
                            "every_setting": [
                                "CortexKit service /settings_changes: \"no_prompt\" → \"prompt_loosening\" — A settings change that loosens a rule asks you",
                                "Agent Foundational Toolkit /github/shim: false → true — GitHub access stays read-only",
                            ],
                        },
                    ],
                })
            );
        }
        let question = captured_safety_question(SafetyStatus::Custom { nearest: None });
        for choice in question["choices"].as_array().unwrap() {
            for detail in choice["detail"].as_array().unwrap() {
                let detail = detail.as_str().unwrap();
                assert!(!detail.contains('/'));
                assert!(!detail.contains('→'));
                assert!(!detail.contains("prompt_loosening"));
            }
        }
    }

    #[test]
    fn setup_stream_accepts_complete_ticked_sets_and_either_null_to_leave() {
        for (fields, indexes) in [
            (r#""choices":[2,0]"#, vec![0, 2]),
            (r#""choices":[]"#, vec![]),
        ] {
            let (reply, events) = read_answer(
                Expected::Choices(3),
                &format!(r#"{{"type":"answer","id":1,{fields}}}"#),
            );
            assert!(
                matches!(reply, Some(Reply::Choices(chosen)) if chosen.iter().copied().eq(indexes))
            );
            assert_eq!(events.len(), 1, "{events:?}");
        }
        for field in ["choice", "choices"] {
            let (reply, events) = read_answer(
                Expected::Choices(3),
                &format!(r#"{{"type":"answer","id":1,"{field}":null}}"#),
            );
            assert!(matches!(reply, Some(Reply::Leave)));
            assert_eq!(events.len(), 1, "{events:?}");
        }
        let (reply, events) = read_answer(
            Expected::Choice(3),
            r#"{"type":"answer","id":1,"choice":2}"#,
        );
        assert!(matches!(reply, Some(Reply::Choice(2))));
        assert_eq!(events.len(), 1, "{events:?}");
        let (reply, events) = read_answer(
            Expected::Choice(3),
            r#"{"type":"answer","id":1,"choice":null}"#,
        );
        assert!(matches!(reply, Some(Reply::Leave)));
        assert_eq!(events.len(), 1, "{events:?}");
    }

    #[test]
    fn setup_stream_bad_answers_leave_the_question_open() {
        for (expected, fields) in [
            (Expected::Choices(3), r#""choice":null,"choices":[0]"#),
            (Expected::Choices(3), r#""choice":null,"choices":null"#),
            (Expected::Choices(3), r#""choice":0,"choices":null"#),
            (Expected::Choices(3), r#""choice":0"#),
            (Expected::Choices(3), r#""choices":[0,3]"#),
            (Expected::Choices(3), r#""choices":[0,2,0]"#),
            (Expected::Choices(3), r#""choices":[0,-1]"#),
            (Expected::Choices(3), r#""choices":[0,1.0]"#),
            (Expected::Choices(3), r#""choices":[0,1.5]"#),
            (Expected::Choices(3), r#""choices":[0,"1"]"#),
            (Expected::Choices(3), r#""choices":0"#),
            (Expected::Choice(3), r#""choice":null,"choices":null"#),
            (Expected::Choice(3), r#""choices":null"#),
            (Expected::Choice(3), r#""choices":[0]"#),
            (Expected::Choice(3), r#""choice":3"#),
            (Expected::Choice(3), r#""choice":1.0"#),
            (Expected::Choices(3), ""),
            (Expected::Choice(3), ""),
        ] {
            let comma = if fields.is_empty() { "" } else { "," };
            let command = format!(r#"{{"type":"answer","id":1{comma}{fields}}}"#);
            let (reply, events) = read_answer(expected, &command);
            assert!(reply.is_none(), "{command} answered the question");
            assert_eq!(events.len(), 2, "{command}: {events:?}");
            assert_eq!(events[1]["type"], "error", "{command}");
            assert_eq!(events[1]["code"], "bad_command", "{command}");
        }
    }

    fn installed_base() -> SetupObserved {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
        observed
            .releases
            .values_mut()
            .for_each(|release| *release = ReleaseAvailability::NotRequired);
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Correct);
        observed
            .components
            .insert(Component::Account, ComponentState::Correct);
        observed
    }

    #[test]
    fn setup_stream_components_cursor_starts_at_zero_when_all_rows_are_locked() {
        let out = Capture::default();
        let stream = SetupStream::new(out.clone(), None, false, false);
        stream.start(None);
        stream.read_commands(io::empty(), false, |_| unreachable!());
        let checklist = SetupChecklist::from_observed(&installed_base());
        assert!(stream
            .ask_components(&checklist, |_| panic!("installed part size requested"))
            .is_none());
        assert!(stream
            .ask(
                Question::new("Install?", &[], &["Install"]),
                StreamQuestion::new("confirm_plan", "Cancel setup")
            )
            .is_none());
        let out = out.0.lock().unwrap();
        let events: Vec<Value> = out
            .as_slice()
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(events[1]["kind"], "components");
        assert_eq!(events[1]["selected"], 0);
        assert_eq!(events[2]["kind"], "confirm_plan");
        assert!(events[2].get("select").is_none());
    }

    #[test]
    fn setup_stream_components_reasks_a_refused_set_with_the_original_ticks() {
        struct SendEvents(Vec<u8>, mpsc::Sender<Value>);

        impl Write for SendEvents {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.write(data)
            }

            fn flush(&mut self) -> io::Result<()> {
                let event = serde_json::from_slice(&std::mem::take(&mut self.0))?;
                self.1
                    .send(event)
                    .map_err(|_| io::ErrorKind::BrokenPipe.into())
            }
        }

        let mut observed = installed_base();
        observed
            .components
            .insert(Component::Plexus, ComponentState::Correct);
        observed
            .releases
            .insert(Component::Entorhinal, ReleaseAvailability::Available);
        let checklist = SetupChecklist::from_observed(&observed);
        thread::scope(|scope| {
            let (input, mut commands) = io::pipe().unwrap();
            let (out, events) = mpsc::channel();
            let stream = SetupStream::new(SendEvents(Vec::new(), out), None, false, false);
            stream.start(None);
            let reader = stream.clone();
            scope.spawn(move || {
                reader.read_commands(io::BufReader::new(input), false, |_| unreachable!())
            });
            let answer = scope.spawn(move || {
                let mut estimated = Vec::new();
                let chosen = stream.ask_components(&checklist, |component| {
                    estimated.push(component);
                    Some(42)
                });
                (chosen, estimated)
            });
            let event = || events.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(event()["type"], "start");
            let mut first = event();
            assert_eq!(
                first,
                json!({
                    "type": "question", "schema": "ck.setup.event/v1", "seq": 2, "id": 1,
                    "kind": "components", "select": "many", "title": "Choose modules", "body": [],
                    "selected": 3, "leave": "Cancel setup", "choices": [
                        {"label": part_name(Component::Core), "component": "core", "detail": [], "tone": null,
                         "installed": true, "ticked": true, "locked": true, "requires": [], "download_bytes": null},
                        {"label": part_name(Component::Claustrum), "component": "claustrum", "detail": [], "tone": null,
                         "installed": true, "ticked": true, "locked": true, "requires": [0], "download_bytes": null},
                        {"label": "CortexKit account", "component": "account", "detail": [], "tone": null,
                         "installed": true, "ticked": true, "locked": true, "requires": [1], "download_bytes": null},
                        {"label": part_name(Component::Entorhinal), "component": "entorhinal", "detail": [], "tone": null,
                         "installed": false, "ticked": true, "locked": false, "requires": [0,1], "download_bytes": 42},
                        {"label": part_name(Component::Plexus), "component": "plexus", "detail": [], "tone": null,
                         "installed": true, "ticked": true, "locked": false, "requires": [1,3], "download_bytes": null},
                    ],
                })
            );

            writeln!(
                commands,
                "{}",
                json!({"type":"answer", "id":1, "choices":[0,1,2,4]})
            )
            .unwrap();
            let refusal = event();
            assert_eq!(refusal["type"], "error");
            assert_eq!(refusal["code"], "choice_refused");
            assert_eq!(refusal["retry"], false);
            assert!(refusal["sentence"]
                .as_str()
                .unwrap()
                .contains(&part_name(Component::Entorhinal)));
            first["id"] = json!(2);
            first["seq"] = json!(4);
            assert_eq!(event(), first);

            writeln!(
                commands,
                "{}",
                json!({"type":"answer", "id":2, "choices":[4,3,2,1,0]})
            )
            .unwrap();
            drop(commands);
            let (chosen, estimated) = answer.join().unwrap();
            assert_eq!(
                chosen,
                Some(BTreeSet::from([
                    Component::Core,
                    Component::Claustrum,
                    Component::Account,
                    Component::Entorhinal,
                    Component::Plexus
                ]))
            );
            assert_eq!(estimated, [Component::Entorhinal]);
        });
    }

    #[test]
    fn setup_stream_sorts_all_keys_and_truncates_plain_sentences() {
        let out = Capture::default();
        let stream = SetupStream::new(out.clone(), None, false, false);
        stream.start(Some("1.0"));
        stream.error("bad_command", &format!("`{}`", "é".repeat(501)), false);
        stream.end(0);
        let actual = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert_eq!(actual, format!(concat!(
            "{{\"dry_run\":false,\"log_path\":null,\"mode\":\"install\",\"schema\":\"ck.setup.event/v1\",\"seq\":1,\"type\":\"start\",\"version\":\"1.0\"}}\n",
            "{{\"code\":\"bad_command\",\"retry\":false,\"schema\":\"ck.setup.event/v1\",\"sentence\":\"{}…\",\"seq\":2,\"type\":\"error\"}}\n",
            "{{\"exit_code\":0,\"schema\":\"ck.setup.event/v1\",\"seq\":3,\"type\":\"end\"}}\n"
        ), "é".repeat(499)));
        assert_eq!(
            sorted(json!({"b":[{"c":2,"a":1}],"a":0})).to_string(),
            r#"{"a":0,"b":[{"a":1,"c":2}]}"#
        );
    }

    #[test]
    fn setup_stream_choice_stop_defers_end_and_suppresses_every_later_event() {
        let out = Capture::default();
        let stream = SetupStream::new(out.clone(), None, false, false);
        stream.defer_stop_for_choice();
        stream.read_commands(b"{\"type\":\"stop\"}\n".as_slice(), true, |defer| {
            assert!(defer)
        });
        stream.stop_choice();
        stream.error("plan_changed", "That plan changed.", false);
        stream.with_test_events(|| {
            super::super::failed(Component::Occipital, "injected error");
            super::super::summary_note("Retained data".into());
            super::super::emit(SetupEvent::Summary {
                settings_path: "subc.jsonc".into(),
            });
        });
        let types = || -> Vec<Value> {
            out.0
                .lock()
                .unwrap()
                .as_slice()
                .lines()
                .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
                .collect()
        };
        let events = types();
        assert_eq!(
            events
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["start", "stopping"]
        );
        assert_eq!(stream.finish(1), 130);
        let events = types();
        assert_eq!(events.len(), 3);
        assert_eq!(events[2]["type"], "end");
        assert_eq!(events[2]["exit_code"], 130);
    }

    #[test]
    fn setup_stream_failed_output_uses_the_leave_path_without_waiting_for_stdin() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let stream = SetupStream::new(Closed, None, false, false);
        stream.start(None);
        let answer = stream.ask(
            Question::new("Install?", &[], &["Install"]),
            StreamQuestion::new("confirm_plan", "Cancel setup"),
        );
        assert_eq!(answer, None);
        assert!(stream
            .try_ask(
                Question::new("Safety level", &[], &["Balanced"]),
                StreamQuestion::new("safety_level", "Keep current settings"),
            )
            .is_err());
        assert!(stream.recovery_words("Supply recovery words.").is_none());
        stream.end(0);
    }

    #[test]
    fn bootstrap_detail_is_bounded_single_line_and_hides_url_secrets() {
        let detail = technical_detail(
            "failed\nhttps://person:secret@example.com/core.zip?token=also-secret\u{7} after",
        );
        assert_eq!(
            detail, "failed https://example.com/core.zip after",
            "{detail}"
        );
        assert!(!detail.contains("secret"));
        assert!(!detail.contains('@'));
        assert!(!detail.contains('?'));

        let detail = technical_detail(&format!("prefix\n{}", "é".repeat(1100)));
        assert_eq!(detail.chars().count(), 1000);
        assert!(!detail.contains(['\n', '\r', '\0']));
        assert!(detail.ends_with('…'));
    }
}
