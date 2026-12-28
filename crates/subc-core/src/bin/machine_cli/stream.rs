//! `ck machine replaces-old --json --stream` and `use-again`: the same steps for an
//! app, one JSON object per line. See `ck.machine.event/v1` in `docs/ck-json.md`.

use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    sync::mpsc,
};

use ck_ui::setup::PasswordForm;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use subc_control::machine::MachineStatusReply;
use subc_core::{
    causes::{self, machine as words},
    machine::vault::Way,
    stack::StackResult,
};
use tokio::task::block_in_place;

use super::{
    decide::{
        closed_because, decide, taken_back_cause, Again, Choice, CopiedVault, Key, Outcome, Person,
        Reply, Secret, Seen, Service, Step, TAKEN_BACK,
    },
    problem::Problem,
    running::{InstalledVault, Running},
    status_json, view, Action,
};

const SCHEMA: &str = "ck.machine.event/v1";
/// An answer with the 24 words of a recovery key is far smaller.
const LONGEST_LINE: u64 = 64 * 1024;

/// Route before help and the ordinary parser, so that bad arguments get JSON
/// lines as well.
pub(crate) async fn invocation(argv: &[OsString], ckni: bool) -> Option<i32> {
    let args = argv.get(1..)?;
    let verb = args
        .iter()
        .position(|arg| !arg.to_string_lossy().starts_with('-'))?;
    let asks_for_help = |arg: &OsString| arg == "--help" || arg == "-h";
    if args[verb] != "machine"
        || !args.iter().any(|arg| arg == "--stream")
        || args.iter().any(asks_for_help)
    {
        return None;
    }
    let mut app = App::new(io::stdout(), input(io::stdin()));
    let refuse = |app: &mut App<_>, problem: Problem| {
        app.start(None);
        Some(app.end(Outcome::Refused(problem)))
    };
    let request = parse(args);
    app.choice = request.as_ref().map(|(choice, _)| *choice);
    if ckni {
        return refuse(
            &mut app,
            Problem::new(
                words::NEEDS_PERSON,
                "The CortexKit program for scripts can't ask anything.",
            ),
        );
    }
    let Some((choice, seen)) = request else {
        return refuse(
            &mut app,
            Problem::new(
                words::BAD_ARGS,
                "This CortexKit doesn't know these arguments of the machine stream.",
            ),
        );
    };
    let mut service = match Running::reach(None::<&Path>).await {
        Ok(service) => service,
        Err(problem) => return refuse(&mut app, problem),
    };
    Some(run(&mut app, choice, &seen, &mut service, &mut InstalledVault).await)
}

/// `--json` and `--stream` can stand anywhere; the rest is the ordinary command.
fn parse(args: &[OsString]) -> Option<(Choice, Seen)> {
    let mut rest = Vec::new();
    let mut flags = [("--json", 0), ("--stream", 0)];
    for arg in args {
        match flags.iter_mut().find(|(flag, _)| arg == flag) {
            Some((_, count)) => *count += 1,
            None => rest.push(arg.clone()),
        }
    }
    if flags != [("--json", 1), ("--stream", 1)] || rest.first()? != "machine" {
        return None;
    }
    match super::parse(&rest[1..]) {
        Ok(super::Command::Machine(Action::Decide { choice, seen })) => Some((choice, seen)),
        _ => None,
    }
}

pub(super) async fn run<W: Write>(
    app: &mut App<W>,
    choice: Choice,
    seen: &Seen,
    service: &mut impl Service,
    vault: &mut impl CopiedVault,
) -> i32 {
    app.choice = Some(choice);
    let outcome = decide(seen, service, vault, app).await;
    app.end(outcome)
}

/// The app's lines. The reader ends with standard input.
pub(super) fn input(input: impl Read + Send + 'static) -> mpsc::Receiver<Line> {
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = BufReader::new(input);
        loop {
            let mut line = Line(Vec::new());
            match (&mut input)
                .take(LONGEST_LINE)
                .read_until(b'\n', &mut line.0)
            {
                Ok(read) if read > 0 && sender.send(line).is_ok() => {}
                _ => break,
            }
        }
    });
    lines
}

/// It can hold a recovery key or a password, so it's cleared after use.
pub(super) struct Line(Vec<u8>);

impl Drop for Line {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Answer {
        id: u64,
        /// `null` when the person has none of the keys.
        #[serde(deserialize_with = "Option::deserialize")]
        way: Option<String>,
        #[serde(default)]
        secret: String,
    },
}

pub(super) struct App<W> {
    out: Option<W>,
    lines: mpsc::Receiver<Line>,
    seq: u64,
    questions: u64,
    choice: Option<Choice>,
    /// The modules that weren't up at the last look.
    waiting: Option<Vec<String>>,
}

impl<W: Write> App<W> {
    pub(super) fn new(out: W, lines: mpsc::Receiver<Line>) -> Self {
        Self {
            out: Some(out),
            lines,
            seq: 0,
            questions: 0,
            choice: None,
            waiting: None,
        }
    }

    /// An app that has gone hears nothing more. What was begun goes on without it.
    fn emit(&mut self, kind: &str, fields: Value) {
        let Some(out) = &mut self.out else { return };
        self.seq += 1;
        let mut line: Map<String, Value> = match fields {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        line.insert("schema".into(), SCHEMA.into());
        line.insert("seq".into(), self.seq.into());
        line.insert("type".into(), kind.into());
        let written = writeln!(out, "{}", Value::Object(line)).and_then(|()| out.flush());
        if written.is_err() {
            self.out = None;
        }
    }

    fn start(&mut self, status: Option<&MachineStatusReply>) {
        let status = status.and_then(|status| status_json(status).ok());
        let listed = |name: &str| {
            status
                .as_ref()
                .map_or(json!([]), |status| status[name].clone())
        };
        let (choices, can) = (listed("choices"), json!(view::CAN));
        let shown = status.clone().map(|mut status| {
            if let Some(status) = status.as_object_mut() {
                status.remove("choices");
                status.remove("can");
            }
            status
        });
        self.emit(
            "start",
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "choice": self.choice.map(Choice::word),
                "status": shown,
                "choices": choices,
                "can": can,
            }),
        );
    }

    fn error(&mut self, problem: &Problem) {
        self.emit("error", problem.fields());
    }

    fn end(&mut self, outcome: Outcome) -> i32 {
        let (word, exit, mut fields) = match outcome {
            Outcome::Counts { modules } => {
                let exit = modules.exit.into();
                (
                    "counts",
                    exit,
                    json!({"text": view::COUNTS, "modules": modules}),
                )
            }
            Outcome::SignIn { modules } => (
                "sign_in",
                0,
                json!({"text": view::READY_FOR_SIGN_IN, "modules": modules, "sign_in": view::SIGN_IN}),
            ),
            Outcome::Refused(problem) => {
                self.error(&problem);
                ("refused", 2, json!({}))
            }
            Outcome::TakenBack { reason } => (
                "taken_back",
                1,
                json!({
                    "text": format!("{} {TAKEN_BACK}", closed_because(&reason)),
                    "causes": causes::wire(&causes::one(taken_back_cause())),
                }),
            ),
            Outcome::Waits(problem) => {
                self.error(&problem);
                ("waits", 1, json!({}))
            }
            Outcome::Interrupted { .. } => ("waits", 1, json!({})),
        };
        fields["outcome"] = json!(word);
        fields["exit_code"] = json!(exit);
        self.emit("ended", fields);
        exit
    }

    fn answer(&mut self, ways: &[Way]) -> Reply {
        loop {
            // An app that has gone can't have seen the question.
            if self.out.is_none() {
                return Reply::Gone;
            }
            let lines = &self.lines;
            let Ok(line) = block_in_place(|| lines.recv()) else {
                return Reply::Gone;
            };
            let answer = match serde_json::from_slice(&line.0) {
                Ok(Command::Answer { id, way, secret }) if id == self.questions => {
                    let secret = Secret::new(secret);
                    match way.as_deref().map(Way::from_word) {
                        None => Some(Reply::Neither),
                        Some(Some(way)) if ways.contains(&way) => key(way, secret).map(Reply::Use),
                        Some(_) => None,
                    }
                }
                _ => None,
            };
            if let Some(answer) = answer {
                return answer;
            }
            // Never repeats the line, which can hold the secret.
            self.emit(
                "error",
                json!({
                    "code": "bad_command",
                    "sentence": "That line doesn't answer the open question.",
                }),
            );
        }
    }
}

fn key(way: Way, secret: Secret) -> Option<Key> {
    Some(match way {
        Way::RecoveryKey => Key::Words(secret),
        Way::Password => {
            let mut form = PasswordForm::unlock_vault();
            form.paste(std::str::from_utf8(secret.as_bytes()).ok()?);
            Key::Password(form.into_password())
        }
    })
}

impl<W: Write> Person for App<W> {
    fn begins(&mut self, status: Option<&MachineStatusReply>) {
        self.start(status);
    }

    fn step(&mut self, step: Step) {
        let (phase, text) = match step {
            Step::Verifying => ("verifying", "CortexKit asks whether it's you."),
            Step::CheckingVault if cfg!(target_os = "macos") => (
                "checking_vault",
                "macOS may ask for your login keychain now. That is how the saved keys show that they open on this computer.",
            ),
            Step::CheckingVault => (
                "checking_vault",
                "CortexKit checks whether your saved keys open on this computer.",
            ),
            Step::OpeningVault => ("opening_vault", "CortexKit opens your saved keys."),
            Step::Finishing => ("finishing", "This computer takes its place."),
            Step::StartingModules { .. } => ("starting_modules", "CortexKit's parts start."),
        };
        self.emit("phase", json!({"phase": phase, "text": text}));
    }

    fn ask_for_a_key(&mut self, reason: &str, ways: &[Way], again: Option<Again>) -> Reply {
        self.questions += 1;
        let again = again.map(|again| match again {
            Again::Wrong(Way::RecoveryKey) => (
                "wrong_recovery_key",
                "That's not this vault's recovery key. Check the 24 words and try again.",
            ),
            Again::Wrong(Way::Password) => ("wrong_password", "That's not the password."),
            Again::StillClosed => ("still_closed", "The saved keys still don't open."),
        });
        let ways_named: Vec<_> = ways.iter().map(|way| way.word()).collect();
        self.emit(
            "question",
            json!({
                "id": self.questions,
                "kind": "open_vault",
                "reason": reason,
                "ways": ways_named,
                "again": again.map(|(code, _)| code),
                "text": again.map_or(closed_because(reason), |(_, text)| text),
            }),
        );
        self.answer(ways)
    }

    fn waits_for(&mut self, modules: &StackResult) {
        let mut waiting: Vec<_> = modules
            .unhealthy
            .iter()
            .chain(&modules.not_health_checked)
            .cloned()
            .collect();
        waiting.sort();
        if self.waiting.as_ref() == Some(&waiting) {
            return;
        }
        self.emit("progress", json!({"waiting_for": waiting}));
        self.waiting = Some(waiting);
    }
}
