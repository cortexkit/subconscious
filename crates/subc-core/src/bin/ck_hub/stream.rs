//! `ck hub join --stream`: the guided join as JSON lines, for the Alfonso app.
//! Its envelope, questions and input lines are those of the setup stream. The
//! wire contract is `ck.hub.join.event/v1` in `docs/ck-json.md`.

use std::{
    ffi::{OsStr, OsString},
    io::{self, IsTerminal},
    path::PathBuf,
};

use ck_ui::setup::Question;
use cortexkit_causes::Started;
use subc_core::causes::{self, hub};
use subc_core::setup::presentation::{plain, SetupStream, StreamQuestion};

use super::super::ck_terminal_confirm;
use super::{
    before,
    join::{self, Front, IdChange, Name, Report, Step, Stop},
    json,
    refusal::{self, Refusal},
    status, CkClient, CkError, ModuleCalls, Value,
};

const SCHEMA: &str = "ck.hub.join.event/v1";
const STREAM: &str = "--stream";
const RESUME: &str = "--resume";
const YES_IF_EMPTY: &str = "--yes-if-empty";
/// How many names one question lists.
const NAMES: usize = 20;
/// The longest text of an event, as in the setup stream.
const TEXT: usize = 500;

/// Nothing was started: the arguments are wrong, or the command was called as
/// `ckni`, the name under which `ck` never asks anything.
const REFUSED: i32 = 2;
const FAILED: i32 = 1;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Request {
    /// `None` goes on with a join that is there already.
    pub(super) computer: Option<String>,
    /// Don't ask when nothing of this computer changes.
    pub(super) yes_if_empty: bool,
}

/// Route before help and the ordinary parser, so that bad arguments get JSON
/// lines as well.
pub(in super::super) async fn invocation(argv: &[OsString], ckni: bool) -> Option<i32> {
    let mut args = argv.get(1..)?.to_vec();
    // It may stand anywhere, as for every other command.
    let subc = args
        .iter()
        .position(|arg| arg == "--subc")
        .filter(|at| at + 1 < args.len())
        .map(|at| PathBuf::from(args.drain(at..at + 2).nth(1).expect("the path of --subc")));
    let verb = args
        .iter()
        .position(|arg| !arg.to_string_lossy().starts_with('-'))?;
    let [hub, join, tail @ ..] = &args[verb..] else {
        return None;
    };
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    if hub != "hub" || join != "join" || !has(STREAM) || has("--help") || has("-h") {
        return None;
    }
    // A flag before the command, such as --json, doesn't go with a stream.
    let request = (verb == 0).then(|| parse(tail)).flatten();
    let named = request
        .as_ref()
        .and_then(|request| request.computer.clone());
    let stream = SetupStream::for_command(io::stdout(), SCHEMA, start(named.as_deref()));
    let refuse = |refusal| {
        failed(&stream, &refusal, false, Started::NO);
        Some(stream.finish(REFUSED))
    };
    if ckni {
        return refuse(refusal::ckni());
    }
    let Some(request) = request else {
        return refuse(refusal::bad_args());
    };
    // `ck callosum pair` starts this in its own terminal, and polkit asks only in
    // the terminal of the process that sent the request. If stdin is the terminal,
    // the reader below would take what the person types for the password.
    if !io::stdin().is_terminal() {
        ck_terminal_confirm::prepare_for_request();
    }
    listen(&stream);
    let connected = match super::discover_connection_file(subc.as_deref()) {
        Ok(file) => CkClient::connect(file).await,
        Err(error) => Err(error),
    };
    let code = match connected {
        Ok(mut calls) => run(&mut calls, &request, &stream).await,
        Err(error) => {
            failed(
                &stream,
                &match error {
                    CkError::NotSetUp { .. } => refusal::not_installed(),
                    _ => refusal::service_not_running(),
                },
                request.computer.is_none(),
                if request.computer.is_none() {
                    Started::UNKNOWN
                } else {
                    Started::NO
                },
            );
            FAILED
        }
    };
    ck_terminal_confirm::finish();
    Some(stream.finish(code))
}

/// Read answers and `stop` from stdin, and take Ctrl-C for `stop`. Either ends
/// this process. A join that was confirmed goes on without it.
fn listen(stream: &SetupStream) {
    let reader = stream.clone();
    std::thread::spawn(move || {
        reader.read_commands(io::stdin().lock(), true, |_| {
            ck_terminal_confirm::finish();
            std::process::exit(130)
        });
    });
    let interrupted = stream.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupted.interrupt(|| {
                ck_terminal_confirm::finish();
                std::process::exit(130)
            });
        }
    });
}

pub(super) fn parse(tail: &[OsString]) -> Option<Request> {
    let (mut stream, mut resume, mut yes_if_empty, mut computer) = (false, false, false, None);
    for arg in tail {
        match OsStr::to_str(arg)? {
            STREAM if !stream => stream = true,
            RESUME if !resume => resume = true,
            YES_IF_EMPTY if !yes_if_empty => yes_if_empty = true,
            name if computer.is_none() && !name.is_empty() && !name.starts_with('-') => {
                computer = Some(name.to_owned());
            }
            _ => return None,
        }
    }
    (stream && computer.is_some() != resume).then_some(Request {
        computer,
        yes_if_empty,
    })
}

fn start(computer: Option<&str>) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "computer": computer.map(|name| plain(name, TEXT)),
    })
}

/// `changed` is false only when it is certain that this computer still uses the
/// hub it used before.
fn failed(stream: &SetupStream, refusal: &Refusal, changed: bool, started: &str) {
    let sentence = plain(&refusal.sentence, TEXT);
    let mut failed = json!({
        "code": refusal.code, "sentence": sentence,
        "next": plain(&refusal.next, TEXT), "retry": refusal.retry, "changed": changed,
        "causes": refusal.causes(started),
    });
    if let Some(code) = &refusal.refused_with {
        failed["refused_with"] = json!(plain(code, TEXT));
    }
    if let Some((kind, parts)) = &refusal.blocked_parts {
        failed["blocker_details"] = super::split::details::refusal(kind, &sentence, parts);
    }
    stream.send("failed", failed);
}

/// The whole stream but its last line. Returns the exit code for that.
pub(super) async fn run(
    calls: &mut impl ModuleCalls,
    request: &Request,
    stream: &SetupStream,
) -> i32 {
    let mut front = Events {
        stream,
        yes_if_empty: request.yes_if_empty,
        has_nothing: false,
        asked: false,
        changed: false,
        split_started: false,
    };
    // A join that waits or runs has changed the hub already.
    front.hub_changed(request.computer.is_none());
    let roster = match status::read_roster_with_causes(calls).await {
        Ok(roster) => roster,
        Err((_, origin)) => {
            stream.start(None);
            failed(
                stream,
                &refusal::devices_unavailable().with_origin(origin),
                front.changed,
                if request.computer.is_none() {
                    Started::UNKNOWN
                } else {
                    Started::NO
                },
            );
            return FAILED;
        }
    };
    let name = match &request.computer {
        Some(computer) => Some(join::target(&roster, computer).map_or_else(
            |_| computer.clone(),
            |computer| computer.name_for_output().app,
        )),
        None => roster
            .hub_fingerprint()
            .ok()
            .flatten()
            .and_then(|hub| roster.computer_by_fingerprint(hub))
            .filter(|hub| !hub.this_computer)
            .map(|hub| hub.name_for_output().app),
    };
    stream.start_with(start(name.as_deref()));

    if let Some(computer) = &request.computer {
        match super::split::try_named(calls, &roster, computer, &mut front).await {
            Ok(true) => return 0,
            Ok(false) => (),
            Err(error) => return front.outcome(Err(error), false, false),
        }
    }

    let mut snapshot = None;
    let result = match &request.computer {
        Some(computer) => match before::read_with_causes(calls).await {
            Ok(before) => {
                front.has_nothing = before.empty;
                stream.send(
                    "before",
                    json!({"empty": before.empty, "items": before.items}),
                );
                join::follow(calls, roster, computer, &mut front, &mut snapshot).await
            }
            Err(origin) => {
                failed(
                    stream,
                    &refusal::contents_unread().with_origin(origin),
                    false,
                    Started::NO,
                );
                return FAILED;
            }
        },
        None => join::follow_running(calls, &roster, &mut front, &mut snapshot).await,
    };
    front.outcome(result, request.computer.is_none(), snapshot.is_some())
}

pub(super) struct Events<'a> {
    pub(super) stream: &'a SetupStream,
    yes_if_empty: bool,
    /// Nothing on this computer could come along.
    has_nothing: bool,
    /// The person has said that they want to join.
    asked: bool,
    pub(super) changed: bool,
    pub(super) split_started: bool,
}

impl Events<'_> {
    fn send(&self, kind: &'static str, text: &str) {
        self.stream.send(kind, json!({"text": plain(text, TEXT)}));
    }

    /// The line that says how it ended. Returns the exit code.
    fn outcome(&self, result: Result<(), Stop>, resumed: bool, confirmed: bool) -> i32 {
        match result {
            Ok(()) => return 0,
            Err(Stop::AlreadyJoined(_)) if resumed => {
                self.send("nothing_to_join", "There is no join to go on with.");
            }
            Err(Stop::AlreadyJoined(_)) => self.send(
                "already_joined",
                "Both computers share one main computer already.",
            ),
            Err(Stop::Stays) => self.send("stays", "This computer is the main computer."),
            Err(Stop::Continues) => self.send(
                "continues",
                "This takes longer than usual. The join goes on by itself, also when Alfonso is closed.",
            ),
            Err(Stop::NotNow) => {
                let text = if self.changed {
                    "This computer uses the other main computer already. Its own projects and Fonsos wait until you join."
                } else {
                    "Nothing has changed."
                };
                self.stream
                    .send("not_now", json!({"text": text, "changed": self.changed}));
            }
            Err(Stop::Refused { app, terminal }) => {
                let started = if self.split_started {
                    Started::YES
                } else if !self.changed {
                    Started::NO
                } else if confirmed || (!resumed && app.code != "hub_change_unconfirmed") {
                    Started::YES
                } else {
                    Started::UNKNOWN
                };
                failed(self.stream, &app, self.changed, started);
                if let CkError::RenderedExit { exit_code } = *terminal {
                    if app.code == "split_blocked" { return exit_code; }
                }
                return FAILED;
            }
            // Only a terminal is written to directly.
            Err(Stop::Output(_)) => {
                failed(self.stream, &refusal::join_unconfirmed(), self.changed, Started::UNKNOWN);
                return FAILED;
            }
        }
        0
    }

    fn phase(&self, phase: &str, text: &str) {
        self.stream
            .send("phase", json!({"phase": phase, "text": plain(text, TEXT)}));
    }

    /// A phase in which the system can ask "Verify it's you". The app can say
    /// where that question comes up.
    fn asking_phase(&self, phase: &str, text: &str, who: &str) {
        self.phase(
            phase,
            &format!("{text} {who} asks on this computer: \"Verify it's you\"."),
        );
        self.stream.send(
            "prompt",
            json!({"sentence": "Verify it's you on this computer."}),
        );
    }

    pub(super) fn question(
        &self,
        kind: &'static str,
        title: &str,
        body: &[String],
    ) -> Result<(), Stop> {
        let body: Vec<_> = body.iter().map(String::as_str).collect();
        let question = Question::new(title, &body, &["Join", "Not now"]);
        match self
            .stream
            .ask(question, StreamQuestion::new(kind, "Not now"))
        {
            Some(0) => Ok(()),
            _ => Err(Stop::NotNow),
        }
    }
}

impl Front for Events<'_> {
    fn step(&mut self, step: Step<'_>) -> Result<(), Stop> {
        match step {
            Step::WaitingForHubClaim(name) => self.phase(
                "waiting_for_computer",
                &format!(
                    "Waiting for {} to say which main computer it uses.",
                    name.app
                ),
            ),
            Step::WaitingToBeJoined(name) => self.phase(
                "waiting_to_be_joined",
                &format!("Waiting for {} to join this computer.", name.app),
            ),
            Step::ChoosingHub { name, asks } => {
                let text = format!("Choosing {} as the main computer.", name.app);
                if asks {
                    self.asking_phase("choosing_hub", &text, "Connected Devices");
                } else {
                    self.phase("choosing_hub", &text);
                }
            }
            Step::SteppingBack { name, asks } => {
                let text = format!("{} joined this computer at the same moment, so this one stays the main computer.", name.app);
                if asks {
                    self.asking_phase("stepping_back", &text, "Connected Devices");
                } else {
                    self.phase("stepping_back", &text);
                }
            }
            Step::Connecting(name) | Step::StillConnecting(name) => {
                self.phase("connecting", &format!("Connecting to {}.", name.app));
            }
            Step::ReadingReport => self.phase("reading_report", "Finding out what comes along."),
            Step::Applying(name) => {
                self.asking_phase("joining", &format!("Joining {}.", name.app), "CortexKit");
            }
            Step::Finishing => self.phase(
                "finishing",
                "Bringing this computer together with your other computers.",
            ),
        }
        Ok(())
    }

    fn starts_by_itself(&self) -> bool {
        true
    }

    fn joins_unasked(&self) -> bool {
        self.yes_if_empty && self.has_nothing
    }

    fn hub_changed(&mut self, changed: bool) {
        self.changed = changed;
        // Somebody who stops the program needs to know it as well.
        self.stream.set_stop_fields(json!({"changed": changed}));
    }

    fn ask(&mut self, name: &Name) -> Result<bool, Stop> {
        if self.joins_unasked() {
            return Ok(false);
        }
        let name = &name.app;
        let along = if self.has_nothing {
            "Your computers then share their projects and Fonsos."
        } else {
            "This computer's projects and Fonsos come along."
        };
        self.question(
            "confirm_join",
            &format!("Join {name}?"),
            &[
                format!("{} is then the main computer.", capitalized(name)),
                along.to_owned(),
            ],
        )?;
        self.asked = true;
        Ok(true)
    }

    fn verified(&mut self) {
        self.stream.send("prompt_end", json!({}));
    }

    fn report(&mut self, name: &Name, _: &Report, value: &Value) -> Result<(), Stop> {
        self.stream.send("report", report_event(&name.app, value));
        Ok(())
    }

    fn confirm(&mut self, name: &Name, report: &Value) -> Result<(), Stop> {
        let news = news(report);
        let title = format!("Join {}?", name.app);
        if !news.is_empty() {
            // Only now is it known who stays behind and who becomes one.
            self.question("confirm_report", &title, &news)?;
        } else if !self.asked && !(self.yes_if_empty && is_empty(report)) {
            // Nobody has said yes to anything: the hub was chosen earlier, or this
            // computer has something now that it didn't have at the start.
            let text = "This computer's projects and Fonsos come along.".to_owned();
            self.question("confirm_report", &title, &[text])?;
        }
        self.asked = true;
        Ok(())
    }

    fn arrived(&mut self, name: &Name) -> Result<(), Stop> {
        self.done_line("arrived", name, &[]);
        Ok(())
    }

    fn done(&mut self, name: &Name, changes: &[IdChange]) -> Result<(), Stop> {
        self.done_line("joined", name, changes);
        Ok(())
    }
}

impl Events<'_> {
    fn done_line(&self, result: &str, name: &Name, changes: &[IdChange]) {
        let text = format!(
            "{} is the main computer now. Your computers share their projects and Fonsos.",
            // The first letter of a sentence, also when the computer has no name.
            capitalized(&name.app)
        );
        self.stream.send(
            "done",
            json!({"result": result, "text": plain(&text, TEXT), "id_changes": changes}),
        );
    }
}

fn capitalized(name: &str) -> String {
    if name == status::UNNAMED {
        "Your other computer".to_owned()
    } else {
        name.to_owned()
    }
}

/// The rows of a member of the report that is a list.
fn rows<'a>(report: &'a Value, member: &str) -> &'a [Value] {
    report[member].as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

/// What the report says that nobody could know before the hub was chosen, one
/// sentence each. A new name alone is no reason to ask.
fn news(report: &Value) -> Vec<String> {
    let staying = rows(report, "staying").iter().filter_map(|fonso| {
        let name = text(&fonso["name"])?;
        Some(match text(&fonso["holder_name"]) {
            Some(computer) => format!("{name} stays behind, because it runs on {computer}."),
            None => format!("{name} stays behind, because it runs on another computer."),
        })
    });
    let merged = rows(report, "agents")
        .iter()
        .filter(|fonso| fonso["merged_into"].is_string())
        .filter_map(|fonso| {
            let name = text(&fonso["name"])?;
            Some(format!(
                "{name} becomes one with a Fonso that your other computers have already."
            ))
        });
    let mut news: Vec<_> = staying.chain(merged).collect();
    if news.len() > NAMES {
        let more = news.len() - NAMES;
        news.truncate(NAMES);
        news.push(format!("The same is true for {more} more."));
    }
    news
}

/// What the app needs to show, read from the report, and the report itself with
/// everything in it that this version of `ck` doesn't know.
fn report_event(main_computer: &str, report: &Value) -> Value {
    let fonsos: Vec<_> = rows(report, "agents")
        .iter()
        .map(|fonso| {
            json!({
                "name": fonso["name"], "renamed_to": fonso["renamed_to"],
                "merged": fonso["merged_into"].is_string(),
                "returning": fonso["returning"] == true,
            })
        })
        .collect();
    let staying: Vec<_> = rows(report, "staying")
        .iter()
        .map(|fonso| {
            let cause = causes::new(hub::FONSO_STAYS_BEHIND);
            let name = text(&fonso["name"]);
            let cause = match text(&fonso["agent_id"]) {
                Some(id) => hub::thing(cause, "fonso", id, name),
                None => hub::with_name(cause, "name", name),
            };
            let name = text(&fonso["holder_name"]);
            let cause = match text(&fonso["holder"]) {
                Some(id) => hub::thing(cause, "computer", id, name),
                None => hub::with_name(cause, "computer_name", name),
            };
            json!({"name": fonso["name"], "runs_on": fonso["holder_name"], "causes": [cause]})
        })
        .collect();
    let projects = rows(report, "projects");
    let changing: Vec<_> = projects
        .iter()
        .filter(|project| project["placement_changed"] == true)
        .map(|project| &project["name"])
        .collect();
    json!({
        "main_computer": plain(main_computer, TEXT), "empty": is_empty(report),
        "fonsos": fonsos, "staying": staying,
        "projects": {"count": projects.len(), "changing_place": changing},
        "report": report,
    })
}

/// Whether nothing of this computer is in the report. The registry itself then
/// joins without waiting for anybody.
pub(super) fn is_empty(report: &Value) -> bool {
    ["agents", "projects", "workspaces", "staying"]
        .iter()
        .all(|member| rows(report, member).is_empty())
}
