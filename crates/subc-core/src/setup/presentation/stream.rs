//! The setup JSON Lines presentation and its one-open-question input state.

use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

use ck_ui::setup::Question;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{EventScope, PartState, SetupEvent, SetupLog};
use crate::setup::Component;

const MAX_LINE: usize = 64 * 1024;
const BAD_COMMAND: &str = "That command is not valid for the current setup step.";
const CANNOT_STOP: &str = "This run can't be stopped from the stream.";

/// Copy and actions shared with the terminal question, plus its stream metadata.
pub struct StreamQuestion<'a> {
    pub kind: &'static str,
    pub leave: &'static str,
    pub danger: Option<usize>,
    pub details: &'a [Vec<String>],
}

impl StreamQuestion<'_> {
    pub fn new(kind: &'static str, leave: &'static str) -> Self {
        Self {
            kind,
            leave,
            danger: None,
            details: &[],
        }
    }
}

#[derive(Clone)]
pub struct SetupStream(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    input: Condvar,
}

struct State {
    out: Option<Box<dyn Write + Send>>,
    log: Option<SetupLog>,
    removing: bool,
    dry_run: bool,
    seq: u64,
    id: u64,
    started: bool,
    ended: bool,
    stopping: bool,
    recovering: bool,
    closed: bool,
    queued: Vec<(&'static str, Value)>,
    early_bad: [u64; 2],
    pending: Option<Pending>,
}

struct Pending {
    id: u64,
    expected: Expected,
    reply: Option<Reply>,
}

enum Expected {
    Choice(usize),
    Secret,
}

enum Reply {
    Choice(usize),
    Secret(SecretWords),
    Leave,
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
    Answer { id: u64, choice: Nullable<usize> },
    Secret { id: u64, words: Nullable<String> },
    Stop {},
}

// A required field that may be null. A missing field must not leave a question.
#[derive(Deserialize)]
#[serde(untagged)]
enum Nullable<T> {
    Value(T),
    Null,
}

impl SetupStream {
    pub fn new(
        out: impl Write + Send + 'static,
        log: Option<SetupLog>,
        removing: bool,
        dry_run: bool,
    ) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                out: Some(Box::new(out)),
                log,
                removing,
                dry_run,
                seq: 0,
                id: 0,
                started: false,
                ended: false,
                stopping: false,
                recovering: false,
                closed: false,
                queued: Vec::new(),
                early_bad: [0; 2],
                pending: None,
            }),
            input: Condvar::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("setup stream lock poisoned")
    }

    pub fn start(&self, version: Option<&str>) {
        self.state().start(version);
    }

    pub fn error(&self, code: &'static str, sentence: &str, retry: bool) {
        self.state().event("error", error(code, sentence, retry));
    }

    pub fn end(&self, exit_code: i32) {
        self.state().end(exit_code);
    }

    pub fn event_scope(&self) -> EventScope {
        let stream = self.clone();
        super::listen_with_stream(Arc::new(move |event, display| {
            stream.state().handle(event, display);
            stream.0.input.notify_all();
        }))
    }

    pub fn important(&self, line: &str) {
        self.state()
            .handle(SetupEvent::Notice { line: line.into() }, None);
    }

    pub fn ask(&self, question: Question, meta: StreamQuestion<'_>) -> Option<usize> {
        self.try_ask(question, meta).ok().flatten()
    }

    /// Asks over the stream, reporting a closed stream separately from an explicit leave answer.
    pub fn try_ask(
        &self,
        question: Question,
        meta: StreamQuestion<'_>,
    ) -> io::Result<Option<usize>> {
        let choices = question.choices.iter().enumerate().map(|(index, label)| {
            json!({
                "label": plain(label, 80), "detail": meta.details.get(index).map_or_else(Vec::new, |detail| sentences(detail)),
                "tone": (meta.danger == Some(index)).then_some("danger"),
            })
        }).collect::<Vec<_>>();
        match self.wait("question", Expected::Choice(choices.len()), json!({
            "kind": meta.kind, "title": plain(&question.title, 80), "body": sentences(&question.body),
            "choices": choices, "selected": question.selected, "leave": meta.leave,
        })) {
            Some(Reply::Choice(index)) => Ok(Some(index)),
            Some(Reply::Leave) => Ok(None),
            _ => Err(io::Error::other("the setup stream closed before receiving an answer")),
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
                    && state.out.is_some()
                    && state.pending.as_ref().is_some_and(|p| p.reply.is_none())
            })
            .expect("setup stream lock poisoned");
        state.pending.take().and_then(|pending| pending.reply)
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
            if state.ended {
                break;
            }
            let invalid = match parsed {
                Some(Command::Stop {}) if stop_allowed => {
                    state.start(None);
                    state.event("stopping", json!({}));
                    state.stopping = true;
                    let defer_exit = state.recovering;
                    if !defer_exit {
                        state.end(130);
                    }
                    // Keep the lock until the interrupt exits so setup cannot
                    // write after end or spawn a child just after the signal.
                    stop(defer_exit);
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
    fn answer(&mut self, command: Command) -> bool {
        let Some(pending) = self.pending.as_mut().filter(|p| p.reply.is_none()) else {
            return false;
        };
        let reply = match (command, &pending.expected) {
            (Command::Answer { id, choice }, Expected::Choice(count)) if id == pending.id => {
                match choice {
                    Nullable::Value(index) if index < *count => Reply::Choice(index),
                    Nullable::Value(_) => return false,
                    Nullable::Null => Reply::Leave,
                }
            }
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
        self.write(
            "start",
            json!({
                "mode": if self.removing { "remove" } else { "install" },
                "dry_run": self.dry_run, "version": version,
                "log_path": self.log.as_ref().map(SetupLog::path),
            }),
        );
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
        if self.stopping && kind != "error" {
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
        fields["schema"] = json!("ck.setup.event/v1");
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
        self.write("end", json!({"exit_code": exit_code}));
        self.ended = true;
    }

    fn handle(&mut self, event: SetupEvent, display: Option<SetupEvent>) {
        match &event {
            SetupEvent::Notice { line }
            | SetupEvent::SummaryNote { line }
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
            SetupEvent::Started { parts, total_download_bytes, .. } => {
                let parts = parts.into_iter().map(|part| json!({
                    // The app shows `name` as given, so it is the plain name; the
                    // terminal's "Name (id)" label stays in `SetupPart::name`.
                    "component": part.component.label(),
                    "name": super::part_plain_name(part.component),
                    "module_id": super::part_module_id(part.component),
                    "action": part.action,
                    "version": part.version, "from_version": part.from_version,
                    "planned": plain(&part.planned, 500), "download_bytes": part.download_bytes,
                    "limit": part.limit.map(|line| plain(&line, 500)),
                })).collect::<Vec<_>>();
                self.event("plan", json!({"parts": parts, "total_download_bytes": total_download_bytes}));
            }
            SetupEvent::Part { component, state } => self.part(component, state, None, None),
            SetupEvent::DownloadProgress { component, state, done_bytes, total_bytes, .. } => self.part(component, state, done_bytes, total_bytes),
            SetupEvent::Prompt { sentence } => self.event("prompt", json!({"sentence": plain(&sentence, 500)})),
            SetupEvent::PromptEnded => self.event("prompt_end", json!({})),
            SetupEvent::Notice { line } => self.event("notice", json!({"text": plain(&line, 500)})),
            SetupEvent::SummaryNote { line } => self.note("text", &line),
            SetupEvent::StreamNote { kind, line } => self.note(kind, &line),
            SetupEvent::Log { .. } => {},
            SetupEvent::NothingChanged => self.event("nothing_changed", json!({})),
            SetupEvent::Summary { settings_path } => self.event("summary", json!({
                "settings_path": settings_path, "log_path": self.log.as_ref().map(SetupLog::path),
            })),
        }
    }

    fn note(&mut self, kind: &'static str, line: &str) {
        self.event(
            "summary_note",
            json!({"kind": kind, "text": plain(line, 500)}),
        );
    }

    fn part(
        &mut self,
        component: Component,
        state: PartState,
        done_bytes: Option<u64>,
        total_bytes: Option<u64>,
    ) {
        let (state, text) = part_text(&state);
        let mut fields =
            json!({"component": component.label(), "state": state, "text": plain(text, 500)});
        if matches!(state, "working" | "model_download") {
            fields["done_bytes"] = json!(done_bytes);
            fields["total_bytes"] = json!(total_bytes);
        }
        self.event("part", fields);
    }
}

fn part_text(state: &PartState) -> (&'static str, &str) {
    match state {
        PartState::Waiting => ("waiting", "waiting"),
        PartState::Working { phrase } => ("working", phrase),
        PartState::ModelDownload { phrase } => ("model_download", phrase),
        PartState::Done { result } => ("done", result),
        PartState::Skipped { reason } => ("skipped", reason),
        PartState::Limited { reason } => ("limited", reason),
        PartState::Failed { reason } => ("failed", reason),
    }
}

fn sorted(value: Value) -> Value {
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

fn plain(text: &str, max_chars: usize) -> String {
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

fn error(code: &'static str, sentence: &str, retry: bool) -> Value {
    json!({"code": code, "sentence": plain(sentence, 500), "retry": retry})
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
}
