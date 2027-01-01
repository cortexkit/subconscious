//! The shell command relays the stream; the talk, not Pi, owns the fix process.
use std::{
    env,
    ffi::OsString,
    fs::{self, File, TryLockError},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_core::doctor::rescue::{
    TalkFiles, TALK_EVENTS_ENV, TALK_EVENTS_FILE, TALK_TOKEN_ENV, TALK_WINDOW_ENV,
};

use super::{invocation, stream::Events};

#[cfg(test)]
mod tests;

const WORKER: &str = "CK_DOCTOR_TALK_WORKER";
const REQUEST_LOCK: &str = "request.lock";
const RUN_LOCK: &str = "fix.lock";
const REQUEST: &str = "request.json";
const RELAY: &str = "fix.stdout";
const DONE: &str = "fix.exit";
const CLOSED: &str = "closed";
const WITHDRAW: &str = "withdraw";
const REQUEST_LIMIT: u64 = 16 * 1024;
const EVENT_LIMIT: usize = 1024 * 1024;
pub(super) const POLL: Duration = Duration::from_millis(25);
pub(super) const FORM: &str =
    "Inside a doctor talk, use ck doctor --fix --json --stream --only <key>@<digest>";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    token: String,
    argv: Vec<String>,
}

impl Request {
    fn allowed(&self, token: &str, executable: &Path) -> bool {
        self.token == token && allowed(&self.argv, executable)
    }

    fn command(&self) -> String {
        let program = &self.argv[0];
        #[cfg(windows)]
        let program = &program.replace('\\', "/");
        // The rescue prompt single-quotes the absolute executable; a bare ck
        // needs no quoting. Shell syntax beyond this spelling never matches.
        let program = if Path::new(program).is_absolute() {
            format!("'{}'", program.replace('\'', "'\\''"))
        } else {
            program.to_owned()
        };
        format!("{program} {}", self.argv[1..].join(" "))
    }
}

fn allowed(argv: &[String], executable: &Path) -> bool {
    let [program, doctor, fix, json, stream, only, selection] = argv else {
        return false;
    };
    (matches!(program.as_str(), "ck" | "ck.exe") || Path::new(program) == executable)
        && doctor == "doctor"
        && fix == "--fix"
        && json == "--json"
        && stream == "--stream"
        && only == "--only"
        && !selection.contains(',')
        && invocation::only(selection).is_ok()
}

pub(super) fn exact_form(argv: &[OsString]) -> bool {
    utf8_argv(argv).is_some_and(|argv| env::current_exe().is_ok_and(|path| allowed(&argv, &path)))
}

fn utf8_argv(argv: &[OsString]) -> Option<Vec<String>> {
    argv.iter()
        .map(|arg| arg.to_str().map(str::to_owned))
        .collect()
}

fn open(events_path: &Path) -> io::Result<TalkFiles> {
    if events_path
        .file_name()
        .is_some_and(|name| name == TALK_EVENTS_FILE)
    {
        if let Some(path) = events_path.parent() {
            return TalkFiles::open(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid talk events path",
    ))
}

fn remove(files: &TalkFiles, name: &str) -> io::Result<()> {
    match fs::remove_file(files.path().join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn marked(files: &TalkFiles, name: &str) -> io::Result<bool> {
    match files.file(name, false) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn mark(files: &TalkFiles, name: &str) -> io::Result<()> {
    match files.create(name) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn publish(files: &TalkFiles, stage: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
    remove(files, stage)?;
    files.create(stage)?.write_all(bytes)?;
    fs::rename(files.path().join(stage), files.path().join(name))
}

fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "another nested fix is already running",
    )
}

fn try_lock(file: &File) -> io::Result<()> {
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => busy(),
        TryLockError::Error(error) => error,
    })
}

pub(super) struct Relay {
    files: TalkFiles,
    _lock: File,
    input: File,
}

impl Relay {
    pub(super) fn prepare(path: &Path, argv: &[OsString]) -> io::Result<Self> {
        let files = open(path)?;
        let request = Request {
            token: env::var(TALK_TOKEN_ENV).unwrap_or_default(),
            argv: utf8_argv(argv).ok_or_else(|| io::Error::other("invalid doctor arguments"))?,
        };
        Self::submit(files, &request)
    }

    fn submit(files: TalkFiles, request: &Request) -> io::Result<Self> {
        let lock = files.file(REQUEST_LOCK, true)?;
        try_lock(&lock)?;
        if marked(&files, CLOSED)? {
            return Err(io::Error::other("the doctor talk has closed"));
        }
        if marked(&files, REQUEST)? {
            return Err(busy());
        }
        let bytes = serde_json::to_vec(request)?;
        if bytes.len() as u64 > REQUEST_LIMIT {
            return Err(io::Error::other("doctor arguments are too long"));
        }
        remove(&files, DONE)?;
        files.file(RELAY, true)?.set_len(0)?;
        let input = files.file(RELAY, false)?;
        publish(&files, "request.tmp", REQUEST, &bytes)?;
        Ok(Self {
            files,
            _lock: lock,
            input,
        })
    }

    pub(super) fn stream(mut self, mut out: impl Write) -> io::Result<i32> {
        loop {
            // Sample completion first, then copy, so the final flush cannot race
            // the last bytes written by the worker.
            let done = match self.files.file(DONE, false) {
                Ok(mut status) => {
                    let mut code = [0; 1];
                    status.read_exact(&mut code)?;
                    Some(i32::from(code[0]))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            io::copy(&mut self.input, &mut out)?;
            out.flush()?;
            if let Some(code) = done {
                return Ok(code);
            }
            if !self.files.path().try_exists()? {
                return Err(io::Error::other("the doctor talk has ended"));
            }
            thread::sleep(POLL);
        }
    }
}

pub(super) struct Broker {
    files: TalkFiles,
    token: String,
    owner: Option<u64>,
    exe: PathBuf,
    accepting: bool,
    active: Option<Active>,
    #[cfg(test)]
    worker_fixture: bool,
}

struct Active {
    child: Child,
    tail: Tail,
    argv: String,
}

impl Broker {
    // The agent sample generator uses the existing nested worker and its fixture presence prompt.
    #[cfg(test)]
    pub(super) fn sample_worker(&mut self) {
        self.worker_fixture = true;
    }

    pub(super) fn new(files: TalkFiles, owner: Option<u64>) -> io::Result<Self> {
        for name in [TALK_EVENTS_FILE, REQUEST_LOCK, RUN_LOCK, RELAY] {
            files.create(name)?;
        }
        let mut token = [0; 32];
        getrandom::fill(&mut token).map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self {
            files,
            token: token.iter().map(|byte| format!("{byte:02x}")).collect(),
            owner,
            exe: env::current_exe()?,
            accepting: false,
            active: None,
            #[cfg(test)]
            worker_fixture: false,
        })
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn resume(&mut self) {
        self.accepting = true;
    }

    pub(super) fn suspend(&mut self) {
        self.accepting = false;
    }

    pub(super) fn pause(&mut self) -> io::Result<()> {
        self.accepting = false;
        mark(&self.files, WITHDRAW)
    }

    pub(super) fn close(&mut self) -> io::Result<()> {
        let closed = mark(&self.files, CLOSED);
        closed.and(self.pause())
    }

    pub(super) fn running(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn poll<W: Write>(
        &mut self,
        events: &mut Events<W>,
        command_id: impl Fn(&str) -> Option<String>,
        redact: impl Fn(&str) -> String,
    ) -> io::Result<()> {
        if let Some(active) = &mut self.active {
            let status = active.child.try_wait()?;
            active
                .tail
                .forward(events, &active.argv, command_id, redact)?;
            if let Some(status) = status {
                self.active = None;
                self.complete(status.code().unwrap_or(1))?;
            }
            return Ok(());
        }
        let input = match self.files.file(REQUEST, false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        input.take(REQUEST_LIMIT + 1).read_to_end(&mut bytes)?;
        let request = (bytes.len() as u64 <= REQUEST_LIMIT)
            .then(|| serde_json::from_slice::<Request>(&bytes).ok())
            .flatten();
        if let Some(request) =
            request.filter(|r| self.accepting && r.allowed(&self.token, &self.exe))
        {
            match self.spawn(request) {
                Ok(active) => self.active = Some(active),
                Err(_) => self.refuse("The nested doctor fix could not be started.")?,
            }
        } else {
            self.refuse("The nested doctor fix request was refused.")?;
        }
        Ok(())
    }

    fn spawn(&self, request: Request) -> io::Result<Active> {
        remove(&self.files, WITHDRAW)?;
        self.files.file(TALK_EVENTS_FILE, true)?.set_len(0)?;
        let tail = Tail::new(self.files.file(TALK_EVENTS_FILE, false)?);
        let argv = request.command();
        let mut command = Command::new(&self.exe);
        self.worker_args(&mut command, &request);
        command
            .env_remove(TALK_EVENTS_ENV)
            .env_remove(TALK_TOKEN_ENV)
            .env_remove(TALK_WINDOW_ENV)
            .env(WORKER, &argv)
            .current_dir(self.files.path())
            .stdin(Stdio::null())
            .stdout(self.files.file(RELAY, true)?)
            .stderr(Stdio::null());
        #[cfg(test)]
        if self.worker_fixture {
            command.stdout(Stdio::null());
        }
        if let Some(owner) = self.owner {
            command.env(TALK_WINDOW_ENV, owner.to_string());
        }
        // Spawn from the talk, not from Pi or its shell, so killing Pi's
        // process tree does not reach the fix worker.
        isolate(&mut command);
        Ok(Active {
            child: command.spawn()?,
            tail,
            argv,
        })
    }

    fn worker_args(&self, command: &mut Command, request: &Request) {
        #[cfg(test)]
        if self.worker_fixture {
            command.args(["--exact", &tests::fixture_name("worker_subprocess")]);
            return;
        }
        command.args(&request.argv[1..]);
    }

    fn refuse(&self, sentence: &str) -> io::Result<()> {
        Events::new(self.files.file(RELAY, true)?).refuse(
            Some(invocation::Mode::Fix),
            "nested_fix",
            sentence,
        )?;
        self.complete(2)
    }

    fn complete(&self, code: i32) -> io::Result<()> {
        publish(
            &self.files,
            "exit.tmp",
            DONE,
            &[u8::try_from(code).unwrap_or(1)],
        )?;
        remove(&self.files, REQUEST)
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.close();
        // Even if stream output fails, keep the directory alive until the
        // worker has finished; it may already be applying an approved fix.
        if let Some(active) = &mut self.active {
            let _ = active.child.wait();
        }
    }
}

fn isolate(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

/// Files and lock held by the worker through its final frame.
pub(super) struct Worker {
    _lock: File,
    files: TalkFiles,
    event_file: File,
    argv: String,
}

impl Worker {
    pub(super) fn open() -> io::Result<Option<Self>> {
        let Ok(argv) = env::var(WORKER) else {
            return Ok(None);
        };
        let files = TalkFiles::open(&env::current_dir()?)?;
        let lock = files.file(RUN_LOCK, true)?;
        try_lock(&lock)?;
        let event_file = files.file(TALK_EVENTS_FILE, true)?;
        Ok(Some(Self {
            _lock: lock,
            files,
            event_file,
            argv,
        }))
    }

    pub(super) fn withdraw_path(&self) -> PathBuf {
        self.files.path().join(WITHDRAW)
    }

    pub(super) fn mirror(&mut self, kind: &str, event: &impl Serialize) -> io::Result<()> {
        if forwarded(kind) {
            let mut bytes = serde_json::to_vec(&Envelope {
                argv: &self.argv,
                event,
            })?;
            bytes.push(b'\n');
            self.event_file.write_all(&bytes)?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope<A, E> {
    argv: A,
    event: E,
}

fn forwarded(kind: &str) -> bool {
    matches!(
        kind,
        "plan"
            | "confirm_wait"
            | "confirm_result"
            | "fix_started"
            | "fix_progress"
            | "fix_result"
            | "fix_skipped"
            | "group_start"
            | "finding"
            | "summary"
            | "group_end"
    )
}

struct Tail {
    input: BufReader<File>,
    pending: Vec<u8>,
    oversized: bool,
}

impl Tail {
    fn new(file: File) -> Self {
        Self {
            input: BufReader::new(file),
            pending: Vec::new(),
            oversized: false,
        }
    }

    fn forward<W: Write>(
        &mut self,
        out: &mut Events<W>,
        argv: &str,
        command_id: impl Fn(&str) -> Option<String>,
        redact: impl Fn(&str) -> String,
    ) -> io::Result<()> {
        loop {
            let bytes = self.input.fill_buf()?;
            if bytes.is_empty() {
                return Ok(());
            }
            let lf = bytes.iter().position(|&byte| byte == b'\n');
            let rounded = lf.map_or(bytes.len(), |n| n + 1);
            if !self.oversized && self.pending.len() + rounded <= EVENT_LIMIT {
                self.pending.extend_from_slice(&bytes[..rounded]);
            } else {
                self.oversized = true;
            }
            self.input.consume(rounded);
            if lf.is_some() {
                if !self.oversized {
                    if let Some((kind, fields)) =
                        display_line(&self.pending, argv, &command_id, &redact)
                    {
                        out.emit(&kind, fields)?;
                    }
                }
                self.oversized = false;
                self.pending.clear();
            }
        }
    }
}

fn display_line(
    bytes: &[u8],
    argv: &str,
    command_id: impl Fn(&str) -> Option<String>,
    redact: impl Fn(&str) -> String,
) -> Option<(String, Value)> {
    let Envelope {
        argv: tag,
        mut event,
    } = serde_json::from_slice::<Envelope<String, Value>>(bytes).ok()?;
    if tag != argv || event["schema"] != "ck.doctor.event/v1" || event["seq"].as_u64()? == 0 {
        return None;
    }
    let fields = event.as_object_mut()?;
    let kind = fields.remove("type")?.as_str()?.to_owned();
    if !valid_fields(&kind, fields) {
        return None;
    }
    fields.remove("schema");
    fields.remove("seq");
    redact_values(&mut event, &redact);
    event["command_id"] = serde_json::to_value(command_id(argv)).ok()?;
    Some((kind, event))
}

fn valid_fields(kind: &str, fields: &serde_json::Map<String, Value>) -> bool {
    let string = |key: &str| fields.get(key).and_then(Value::as_str);
    match kind {
        "plan" => fields
            .get("fixes")
            .and_then(Value::as_array)
            .is_some_and(|fixes| {
                fixes.iter().all(|fix| {
                    fix["key"].is_string()
                        && fix["owner"].is_string()
                        && fix["class"].is_string()
                        && fix["steps"]
                            .as_array()
                            .is_some_and(|steps| steps.iter().all(Value::is_string))
                        && fix["needs_stop"].is_boolean()
                })
            }),
        "confirm_wait" => string("prompt").is_some(),
        "confirm_result" => matches!(
            string("outcome"),
            Some("approved" | "declined" | "cancelled" | "unavailable")
        ),
        "fix_started" => string("key").is_some(),
        "fix_progress" => {
            string("key").is_some()
                && string("sentence").is_some()
                && match (fields.get("done"), fields.get("of")) {
                    (None, None) => true,
                    (Some(done), Some(of)) => done
                        .as_u64()
                        .zip(of.as_u64())
                        .is_some_and(|(done, of)| of > 0 && done <= of),
                    _ => false,
                }
        }
        "fix_result" => {
            string("key").is_some() && string("outcome").is_some() && string("sentence").is_some()
        }
        "fix_skipped" => {
            string("key").is_some() && string("reason").is_some() && string("sentence").is_some()
        }
        "group_start" | "finding" | "summary" | "group_end" => {
            string("phase") == Some("after")
                && string("group").is_some()
                && match kind {
                    "finding" => fields.get("finding").is_some_and(valid_finding),
                    "summary" => string("sentence").is_some(),
                    "group_end" => string("outcome").is_some(),
                    _ => true,
                }
        }
        _ => false,
    }
}

fn valid_finding(finding: &Value) -> bool {
    ["key", "id", "owner", "section", "severity", "sentence"]
        .into_iter()
        .all(|key| finding[key].is_string())
        && finding["explains_from"].is_boolean()
        && finding["next"].as_array().is_some_and(|next| {
            next.iter()
                .all(|item| item["label"].is_string() && item["command"].is_string())
        })
        && finding.get("fix").is_some_and(|fix| {
            fix.is_null()
                || (fix["class"].is_string()
                    && fix["needs_stop"].is_boolean()
                    && fix["steps"]
                        .as_array()
                        .is_some_and(|steps| steps.iter().all(Value::is_string))
                    && fix["digest"].is_string())
        })
}

fn redact_values(value: &mut Value, redact: &impl Fn(&str) -> String) {
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| redact_values(value, redact)),
        Value::Object(fields) => {
            *fields = std::mem::take(fields)
                .into_iter()
                .map(|(key, mut value)| {
                    redact_values(&mut value, redact);
                    (redact(&key), value)
                })
                .collect();
        }
        _ => (),
    }
}
