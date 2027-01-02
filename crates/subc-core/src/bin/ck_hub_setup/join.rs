use std::{
    cmp::Reverse,
    collections::BTreeMap,
    io::{self, BufRead, Write},
    path::Path,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use ck_ui::{computer::Rendezvous, setup::Question};
use serde::{Deserialize, Serialize};

use subc_core::setup::{hub_join_later::Later, presentation::SetupSession};
use subc_daemon::hub_join_later::Enrollment;

use super::super::{ck_hub, terminal_safe_string};
use super::add_computer::{self, AddCode, Added, Adding, Outcome};
use super::{callosum, connect, json, CkClient, HubStep, ModuleCalls, Value};

mod continuation;
pub(in super::super) use continuation::run as continue_join;

pub(in super::super) const JOIN_REMINDER: &str =
    "Join your other computers: run `ck setup join` in a terminal.";
/// What setup says when the person put off adding this computer with a code.
const ADD_LATER: &str = "Add this computer to your others: run `ck setup join`.";
/// The computer is in an account that nobody at it has confirmed.
const NOT_CONFIRMED: &str =
    "Run `ck setup join` and press Go on, so that this computer works with your others.";
const SETTING_UP_HUB: &str = "Setting up your main computer. This can take some minutes…";
const DONE: &str = "Joined your other computers.";
const NO_BUS: &str =
    "The message bus is not set up on this computer. Run `ck setup` before connecting it with your other computers.";
const JOINS_LATER: &str =
    "This computer syncs with your other computers by itself once one of them can be reached.";
/// For a window, which shows it alone.
const IS_THE_HUB: &str =
    "This is your main computer. The computers that you add later stay in sync through it.";
const JOIN_IN_TERMINAL: &str = "Run `ck setup join` to finish.";
const CANDIDATES_READ: &str = "callosum.pairing_candidates_read";
const ALONE: &str = "No other computer is in your account yet.";
const ALONE_LATER: &str = "No other computer is in your account yet. Run `ck setup join` again when one is, or to make this one the first.";
/// How many computers the list shows at a time. With the two other choices, the
/// panel then fits a terminal of 24 rows.
const LISTED: usize = 6;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Deserialize)]
struct Candidate {
    fingerprint: String,
    name: String,
    platform: String,
    state: String,
    /// Absent means "not known", for example from an older Connected Devices.
    online: Option<bool>,
    last_seen_ms: Option<u64>,
}

fn body(reply: &Value) -> &Value {
    reply.get("result").unwrap_or(reply)
}

fn is_fingerprint(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn candidates(reply: Value) -> Option<Vec<Candidate>> {
    let rows: Vec<Candidate> = serde_json::from_value(body(&reply)["devices"].clone()).ok()?;
    Some(
        rows.into_iter()
            .filter(|row| is_fingerprint(&row.fingerprint))
            .collect(),
    )
}

trait Join {
    async fn read(&mut self, method: &str) -> Option<Value>;
    async fn hub(&mut self, devices: &Value) -> ck_hub::SetupHub;
    fn bus_is_configured(&self) -> bool;
    /// Whether this computer has no projects or Fonsos of its own.
    async fn has_nothing(&mut self) -> bool;
    fn ask(&mut self, question: Question) -> Option<usize>;
    fn run(&mut self, lead_in: &str, args: &[&str]) -> Option<i32>;
    fn notice(&mut self, line: &str);
    /// Does for this computer what setup does for a person's first one.
    async fn become_first(&mut self) -> Option<HubStep>;
    fn interactive(&self) -> bool {
        true
    }
    /// `main` is the name of the main computer. It is left out while only one of the
    /// computers is known that lead to it.
    async fn follow_unasked(&mut self, to: &str, main: Option<&str>) -> Follow {
        let args = ["hub", "join", to, ck_hub::AFTER_PAIRING];
        if self.run(&connecting_to(main), &args) == Some(0) {
            Follow::Joined
        } else {
            Follow::Failed(JOIN_IN_TERMINAL.into())
        }
    }
    fn retry_later(&mut self, _enrollment: &Enrollment, _not_before: Option<u64>) -> bool {
        false
    }
    fn clear_retry(&mut self) {}
    /// Why nobody can confirm a pairing on this computer, if that is so.
    fn cannot_confirm(&mut self) -> Option<String>;
}

struct Session<'a> {
    ui: &'a SetupSession,
    program: &'a Path,
    subc: Option<&'a Path>,
    calls: Option<CkClient>,
    hub_failed: bool,
    later: Option<Later>,
}

impl Join for Session<'_> {
    async fn read(&mut self, method: &str) -> Option<Value> {
        if self.calls.is_none() {
            self.calls = connect(self.subc).await.ok();
        }
        self.calls
            .as_mut()?
            .call(callosum::MODULE, method, json!({}))
            .await
            .ok()
    }

    async fn hub(&mut self, devices: &Value) -> ck_hub::SetupHub {
        match self.calls.as_mut() {
            Some(calls) => ck_hub::setup_hub(calls, devices).await,
            None => ck_hub::SetupHub::default(),
        }
    }

    fn bus_is_configured(&self) -> bool {
        bus_is_configured()
    }

    async fn has_nothing(&mut self) -> bool {
        match self.calls.as_mut() {
            Some(calls) => ck_hub::has_nothing(calls).await,
            None => false,
        }
    }

    fn ask(&mut self, question: Question) -> Option<usize> {
        if let Some(screen) = self.ui.screen() {
            screen.ask(question)
        } else {
            ask_plain(&question, &mut io::stdin().lock(), &mut io::stdout().lock())
                .ok()
                .flatten()
        }
    }

    fn run(&mut self, lead_in: &str, args: &[&str]) -> Option<i32> {
        let full_screen = self.ui.screen().is_some();
        let run = self.ui.with_terminal(|| {
            {
                let mut out = io::stdout().lock();
                writeln!(out, "{lead_in}")?;
                out.flush()?;
            }
            let code = run_command(self.program, self.subc, args)?;
            // The command has just said why it failed, and the full screen would
            // cover that at once.
            if full_screen && code != Some(0) {
                write_continue_prompt(&mut io::stdout().lock())?;
                io::stdin().lock().read_line(&mut String::new())?;
            }
            Ok(code)
        });
        match run.and_then(|status: io::Result<Option<i32>>| status) {
            Ok(code) => code,
            Err(error) => {
                super::presentation::log(format!("Join command could not run: {error}"));
                None
            }
        }
    }

    fn notice(&mut self, line: &str) {
        self.ui.important(line);
    }

    async fn become_first(&mut self) -> Option<HubStep> {
        let ui = self.ui;
        let starting = || ui.important(SETTING_UP_HUB);
        let step = super::run_alone(self.subc, self.bus_is_configured(), starting, true).await;
        self.hub_failed = matches!(step, Some(HubStep::Failed { .. }));
        step
    }

    fn cannot_confirm(&mut self) -> Option<String> {
        subc_core::setup::operator_prompt::missing().map(|missing| missing.prompt.message)
    }

    fn retry_later(&mut self, enrollment: &Enrollment, not_before: Option<u64>) -> bool {
        save_retry(self.later.as_ref(), enrollment, not_before)
    }

    fn clear_retry(&mut self) {
        clear_retry(self.later.as_ref());
    }
}

fn bus_is_configured() -> bool {
    let path = subc_daemon::daemon_config::default_config_path();
    subc_core::setup::bus::has_config_entries(&path).unwrap_or_else(|error| {
        super::presentation::log(error);
        false
    })
}

fn save_retry(later: Option<&Later>, enrollment: &Enrollment, not_before: Option<u64>) -> bool {
    later.is_some_and(|later| {
        later
            .set(enrollment, now_ms(), not_before)
            .unwrap_or_else(|_| {
                super::presentation::log("Could not save the message hub retry file.");
                false
            })
    })
}

fn clear_retry(later: Option<&Later>) {
    if later.is_some_and(|later| later.clear().is_err()) {
        super::presentation::log("Could not remove the message hub retry file.");
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_continue_prompt(output: &mut impl Write) -> io::Result<()> {
    // The foreground command can leave the cursor partway across a row. Do not
    // rely on the terminal to turn a line feed into a carriage return.
    write!(output, "\r\nPress Enter to go on.\r\n")?;
    output.flush()
}

fn run_command(program: &Path, subc: Option<&Path>, args: &[&str]) -> io::Result<Option<i32>> {
    let mut command = Command::new(program);
    if let Some(path) = subc {
        // External commands discover their own daemon; they don't receive ck's global options.
        command.env("SUBC_CONNECTION_FILE", path);
    }
    command
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map(|status| status.code())
}

fn ask_plain(
    question: &Question,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<Option<usize>> {
    for line in &question.body {
        writeln!(output, "{line}")?;
    }
    for (index, choice) in question.choices.iter().enumerate() {
        writeln!(output, "  {}. {choice}", index + 1)?;
    }
    loop {
        write!(output, "Choose an answer [{}]: ", question.selected + 1)?;
        output.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(Some(question.selected));
        }
        if let Ok(index) = answer.parse::<usize>() {
            if (1..=question.choices.len()).contains(&index) {
                return Ok(Some(index - 1));
            }
        }
        writeln!(output, "Enter one of the numbers above.")?;
    }
}

fn sign_in_question() -> Question {
    Question::new(
        "Sign in to join",
        &["Sign in to your CortexKit account now to join your other computers?"],
        &["Sign in now", "Skip for now"],
    )
}

/// What the list says about a computer besides its name, so that a person can
/// tell one that will answer from an old entry.
fn seen(row: &Candidate, now_ms: u64) -> String {
    match (row.online, row.last_seen_ms) {
        (Some(true), _) => ", connected now".into(),
        (Some(false), Some(at)) => match now_ms.saturating_sub(at) / DAY_MS {
            0 => ", last seen today".into(),
            1 => ", last seen yesterday".into(),
            days => format!(", last seen {days} days ago"),
        },
        (Some(false), None) => ", not connected".into(),
        (None, _) => String::new(),
    }
}

fn choose_computer_question(computers: &[String], more: bool, paired_one: bool) -> Question {
    let mut question = Question::new(
        "Pair with a computer",
        &[if paired_one {
            "Do you want to pair with another computer?"
        } else {
            "Which of your computers do you want to pair with? Choose one that you can use now."
        }],
        &[],
    );
    question.choices = computers.to_vec();
    if more {
        question.choices.push("Show more computers".into());
    }
    question
        .choices
        .push(if paired_one { "No, go on" } else { "None now" }.into());
    if paired_one {
        question.selected = question.choices.len() - 1;
    }
    question
}

/// A name that stands for one computer only: one that repeats gets the start of the
/// computer's fingerprint.
fn told_apart(name: &str, fingerprint: &str, repeated: bool) -> String {
    match fingerprint.get(..8) {
        Some(start) if repeated => format!("{name} · {start}"),
        _ => name.to_owned(),
    }
}

fn pair_question(
    name: &str,
    platform: &str,
    fingerprint: Option<&String>,
    own_name: &str,
    other: &str,
) -> Question {
    let which = fingerprint.map_or_else(String::new, |fingerprint| {
        format!(" Another computer has the same name; this one's fingerprint is {fingerprint}.")
    });
    let there = told_apart(
        name,
        fingerprint.map_or("", String::as_str),
        fingerprint.is_some(),
    );
    Question::new(
        "Pair with a computer",
        &[
            &format!("Pair with {name} ({platform}) now?{which}"),
            &format!("On {there}, open the Alfonso app's Computers screen or run `ck callosum pair --computer {own_name}`, then confirm the same 6-digit code on both computers."),
        ],
        &["Pair now", other],
    )
}

/// What the other computer calls this one in a command. `repeated` tells
/// whether another computer of the account has the same name.
fn own_pair_target(row: &Value, repeated: impl Fn(&str) -> bool) -> Option<String> {
    if let Some(name) = row["account_name"].as_str().filter(|name| {
        !repeated(name)
            && !name.trim().is_empty()
            && !name.starts_with('-')
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
    }) {
        return Some(if name.contains(' ') {
            format!("\"{name}\"")
        } else {
            name.to_owned()
        });
    }
    // The fingerprint is also accepted and stays safe to copy into a shell
    // when an account name is missing, repeats or contains shell syntax.
    row["fingerprint"]
        .as_str()
        .filter(|value| is_fingerprint(value))
        .map(str::to_owned)
}

fn connecting_to(main: Option<&str>) -> String {
    match main {
        Some(name) => format!("Connecting to your main computer, {name}…"),
        None => "Connecting to your main computer…".into(),
    }
}

fn hub_question(name: &str) -> Question {
    Question::new(
        "Keep your computers in sync",
        &[&format!("Use {name} as the main computer of this one?")],
        &["Use it", "Skip"],
    )
}

fn choose_hub_question(paired: &BTreeMap<String, String>) -> Question {
    let mut question = Question::new(
        "Choose your main computer",
        &["Which of your computers is the main computer?"],
        &[],
    );
    question.choices = paired
        .values()
        .cloned()
        .chain(std::iter::once("Skip".into()))
        .collect();
    question
}

fn login_feedback(code: Option<i32>) -> &'static str {
    match code {
        Some(0) => "Signed in. This computer was approved.",
        Some(3) => "The approval request ended. Run `ck setup join` to start a new one.",
        Some(4) => "Connected Devices isn't available right now. Run `ck setup join` to try again.",
        _ => "Joining isn't finished. Run `ck setup join` to finish it.",
    }
}

/// `pairing` names the computers whose pairing failed. It's `None` when this
/// computer isn't paired with any and nobody tried. `hub` says which message hub
/// this computer is on.
fn summary(sign_in: bool, pairing: Option<&[String]>, empty: bool, hub: Option<&str>) -> String {
    let mut left = Vec::new();
    if sign_in {
        left.push("sign in".to_owned());
    }
    match pairing {
        None => left.push("pair with your other computers".to_owned()),
        Some(names) => left.extend(names.iter().map(|name| format!("pair with {name}"))),
    }
    let on_hub = match hub {
        Some(hub) => hub.to_owned(),
        None => {
            left.push("choose the main computer".to_owned());
            String::new()
        }
    };
    if left.is_empty() {
        return format!("{DONE} {on_hub}");
    }
    let pairing_note = if empty {
        " There's nothing to pair yet."
    } else {
        ""
    };
    let open = format!(
        "Join your other computers: {}.{pairing_note} Run `ck setup join` to finish.",
        left.join(" / ")
    );
    format!("{on_hub} {open}").trim_start().to_owned()
}

fn on_hub_of(name: &str) -> String {
    format!("This computer is in sync with {name}.")
}

fn alone_without_hub(devices: &Value, candidates: &Value) -> bool {
    let own = &body(devices)["self"]["fingerprint"];
    let candidates = body(candidates);
    Rendezvous::from_devices(devices) == Rendezvous::Connected
        && callosum::hub(devices) == Ok(callosum::Hub::Missing)
        && body(devices)["unpaired_hub"].is_null()
        && own.as_str().is_some_and(is_fingerprint)
        && body(devices)["devices"].as_array().is_some_and(|peers| {
            peers.iter().all(|peer| {
                peer["fingerprint"] == *own
                    || peer["trust"] == "tombstoned"
                    || peer["device_class"] == "phone"
            })
        })
        && candidates["registry"] == "synced"
        && candidates["devices"].as_array().is_some_and(Vec::is_empty)
}

async fn join(flow: &mut impl Join) -> String {
    join_from(flow, false).await
}

/// With `signed_in`, the person has just signed in and was approved.
async fn join_from(flow: &mut impl Join, signed_in: bool) -> String {
    if !flow.interactive() {
        return JOIN_REMINDER.into();
    }
    let mut devices = flow.read(callosum::DEVICES_READ).await;
    if !signed_in
        && !devices
            .as_ref()
            .is_some_and(|reply| Rendezvous::from_devices(reply) == Rendezvous::Connected)
    {
        if flow.ask(sign_in_question()) != Some(0) {
            return summary(true, None, false, None);
        }
        let login = ["account", "login", "--pair"];
        let lead_in = "Opening CortexKit account sign-in…";
        let mut code = flow.run(lead_in, &login);
        if code == Some(4) {
            flow.run(
                "Starting Connected Devices…",
                &["module", "start", "callosum"],
            );
            code = flow.run(lead_in, &login);
        }
        flow.notice(login_feedback(code));
        if code != Some(0) {
            return summary(true, None, false, None);
        }
        devices = flow.read(callosum::DEVICES_READ).await;
    }

    let list = flow.read(CANDIDATES_READ).await;
    if devices
        .as_ref()
        .zip(list.as_ref())
        .is_some_and(|(devices, list)| alone_without_hub(devices, list))
    {
        let question = Question::new(
            "Your first computer",
            &[ALONE],
            &["This is my first computer", "Later"],
        );
        return if flow.ask(question) == Some(0) {
            let first = make_first(flow).await;
            match first.hub {
                Hub::ThisComputer { sentence } => sentence,
                _ => first.terminal.unwrap_or_else(|| JOIN_IN_TERMINAL.into()),
            }
        } else {
            ALONE_LATER.into()
        };
    }
    let rows = list.and_then(candidates);
    let own = devices.as_ref().map(|reply| &body(reply)["self"]);
    let own_name = own.and_then(|own| {
        own_pair_target(own, |name| {
            let mut others = rows.iter().flatten();
            others.any(|row| row.name == name && own["fingerprint"] != row.fingerprint.as_str())
        })
    });
    let own_account_name = own.and_then(|own| own["account_name"].as_str().map(str::to_owned));
    let mut paired = BTreeMap::new();
    let mut open = Vec::new();
    for row in rows.iter().flatten() {
        match row.state.as_str() {
            "paired" => {
                paired.insert(row.fingerprint.clone(), terminal_safe_string(&row.name));
            }
            "available" => open.push(row),
            _ => {}
        }
    }
    let available = !open.is_empty();
    // A computer that was set up again stays in the account under its old entry,
    // so a name alone can stand for several.
    let repeated = |row: &Candidate| {
        own_account_name.as_ref() == Some(&row.name)
            || rows
                .iter()
                .flatten()
                .filter(|other| other.name == row.name)
                .count()
                > 1
    };
    let mut left = Vec::new();
    let mut paired_now = false;
    let unconfirmed = if available {
        flow.cannot_confirm()
    } else {
        None
    };
    if let Some(reason) = &unconfirmed {
        flow.notice(&format!("You can't pair this computer yet. {reason}"));
    }
    if let (Some(own_name), None) = (&own_name, &unconfirmed) {
        (left, paired_now) = pair(flow, open, repeated, own_name, &mut paired).await;
    }
    if paired_now || devices.is_none() {
        devices = flow.read(callosum::DEVICES_READ).await.or(devices);
    }
    let on_hub = settle_hub(
        flow,
        &devices,
        rows.as_deref(),
        own_account_name.as_deref(),
        &mut paired,
        paired_now.then_some(JustPaired::OneByOne),
    )
    .await;
    if matches!(on_hub.hub, Hub::Shared { .. } | Hub::ThisComputer { .. }) {
        flow.clear_retry();
    } else if let Some(line) = on_hub.terminal {
        return line;
    }
    let nobody_tried = available && left.is_empty() && paired.is_empty();
    summary(
        false,
        rows.as_ref()
            .filter(|_| !nobody_tried)
            .map(|_| left.as_slice()),
        rows.is_some() && !available && paired.is_empty(),
        on_hub.terminal.as_deref(),
    )
}

/// How this run paired the computer, if it did.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JustPaired {
    /// The person chose each computer.
    OneByOne,
    /// One yes on another device was for all of them.
    AllAtOnce,
}

/// The connected computers' fingerprints.
fn connected(devices: &Value) -> impl Iterator<Item = String> + '_ {
    body(devices)["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["tunnel"] == "established")
        .filter_map(|row| row["fingerprint"].as_str().map(str::to_owned))
}

#[derive(Serialize)]
struct Choice {
    to: String,
    name: String,
}

enum Follow {
    Joined,
    Question,
    Failed(String),
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Hub {
    ThisComputer {
        sentence: String,
    },
    Shared {
        sentence: String,
    },
    Later {
        sentence: String,
    },
    Question {
        sentence: String,
        choices: Vec<Choice>,
    },
    Failed {
        sentence: String,
    },
}

struct Settlement {
    hub: Hub,
    terminal: Option<String>,
}

impl Settlement {
    fn shared(sentence: String) -> Self {
        Self {
            terminal: Some(sentence.clone()),
            hub: Hub::Shared { sentence },
        }
    }

    fn failed(sentence: impl Into<String>) -> Self {
        Self {
            terminal: None,
            hub: Hub::Failed {
                sentence: sentence.into(),
            },
        }
    }

    fn question(choices: Vec<Choice>) -> Self {
        Self {
            terminal: None,
            hub: Hub::Question {
                sentence: "Your other computers have a main computer. Look at what changes here before this computer uses it, too.".into(),
                choices,
            },
        }
    }
}

/// Marks those names that this computer or another one of the account has, too.
fn tell_apart(
    paired: &mut BTreeMap<String, String>,
    own_account_name: Option<&str>,
    rows: Option<&[Candidate]>,
) {
    let names: Vec<String> = paired.values().cloned().collect();
    for (fingerprint, name) in paired.iter_mut() {
        let same = |other: &str| terminal_safe_string(other) == *name;
        let repeated = own_account_name.is_some_and(same)
            || names.iter().filter(|other| *other == name).count() > 1
            || rows
                .iter()
                .copied()
                .flatten()
                .any(|row| row.fingerprint != *fingerprint && same(&row.name));
        *name = told_apart(name, fingerprint, repeated);
    }
}

/// Puts this computer on the hub of the paired ones, which become those that
/// Connected Devices names, too. The terminal and window present the same decision.
async fn settle_hub(
    flow: &mut impl Join,
    devices: &Option<Value>,
    rows: Option<&[Candidate]>,
    own_account_name: Option<&str>,
    paired: &mut BTreeMap<String, String>,
    just_paired: Option<JustPaired>,
) -> Settlement {
    let bus_is_configured = flow.bus_is_configured();
    let hub = match (devices, bus_is_configured) {
        (Some(devices), true) => flow.hub(devices).await,
        _ => ck_hub::SetupHub::default(),
    };
    paired.extend(hub.paired);
    tell_apart(paired, own_account_name, rows);
    let known = hub
        .target
        .as_ref()
        .map(|target| (target.fingerprint.as_str(), target.via.as_str()));
    if hub.joined {
        let name = known.and_then(|(id, _)| paired.get(id));
        Settlement::shared(ck_hub::already_uses_hub(
            name.map_or("another computer", String::as_str),
        ))
    } else if bus_is_configured {
        // The pairing was the person's yes. Where nothing of this computer changes, a
        // question about the hub would only ask for the same once more.
        let unasked = just_paired.is_some() && flow.has_nothing().await;
        if let Some(name) = hub.first_needed.as_ref().and_then(|id| paired.get(id)) {
            let scheduled = unasked
                && devices
                    .as_ref()
                    .and_then(enrollment)
                    .is_some_and(|enrollment| flow.retry_later(&enrollment, None));
            let first = ck_hub::first_computer_sentence(name);
            let terminal = if scheduled {
                format!("{first} Run `ck setup join` there, and this computer follows by itself.")
            } else {
                first.clone()
            };
            let hub = if scheduled {
                Hub::Later {
                    sentence: format!(
                        "{first} Finish its setup, and this computer follows by itself."
                    ),
                }
            } else {
                Hub::Failed { sentence: first }
            };
            return Settlement {
                hub,
                terminal: Some(terminal),
            };
        }
        // The others came all at once, and none has said yet which hub they use. Any
        // one that is connected leads to it, so there is nothing to ask.
        let guess = match (just_paired, devices) {
            (Some(JustPaired::AllAtOnce), Some(devices)) if unasked && known.is_none() => {
                connected(devices).find(|id| paired.contains_key(id))
            }
            _ => None,
        };
        let known = known.or(guess.as_deref().map(|id| (id, id)));
        join_hub(flow, paired, known, unasked, guess.is_some()).await
    } else {
        if !paired.is_empty() {
            flow.notice(NO_BUS);
        }
        Settlement::failed(NO_BUS)
    }
}

/// What is left once the computer was added by a scan: the hub, which needs the
/// others to be connected.
async fn after_adding(flow: &mut impl Join, added: &Added) -> String {
    let line = add_computer::summary(added);
    let settlement = after_accepting(flow, added).await;
    append(line, settlement.terminal)
}

async fn after_accepting(flow: &mut impl Join, added: &Added) -> Settlement {
    if added.works_with.is_empty() && added.waits_until_ms.is_none() {
        // Nobody else can hold the shared records, so this computer does.
        return make_first(flow).await;
    }
    let devices = flow.read(callosum::DEVICES_READ).await;
    finish_acceptance(flow, added, devices).await
}

async fn make_first(flow: &mut impl Join) -> Settlement {
    flow.clear_retry();
    let (hub, terminal) = match flow.become_first().await {
        Some(HubStep::Completed { message }) => (
            Hub::ThisComputer {
                sentence: IS_THE_HUB.into(),
            },
            Some(message.into()),
        ),
        Some(HubStep::Skipped { message }) => (
            Hub::Failed {
                sentence: message.into(),
            },
            Some(message.into()),
        ),
        Some(HubStep::Failed { message }) => (
            Hub::Failed {
                sentence: message.clone(),
            },
            Some(message),
        ),
        None => (
            Hub::Failed {
                sentence: format!("The main computer could not be checked. {JOIN_IN_TERMINAL}"),
            },
            None,
        ),
    };
    Settlement { hub, terminal }
}

fn enrollment(devices: &Value) -> Option<Enrollment> {
    let own = &body(devices)["self"];
    Enrollment::new(
        own["account_joined_ms"].as_u64()?,
        own["account_name"].as_str()?,
    )
}

async fn finish_acceptance(
    flow: &mut impl Join,
    added: &Added,
    devices: Option<Value>,
) -> Settlement {
    if added.waits_until_ms.is_some() || !added.works_with.iter().any(|(_, connected)| *connected) {
        let empty = flow.has_nothing().await;
        let current = devices
            .as_ref()
            .and_then(|devices| callosum::hub(devices).ok());
        let own_hub = current == Some(callosum::Hub::ThisComputer);
        if !flow.interactive() && current == Some(callosum::Hub::Other) {
            if let Some(devices) = devices.as_ref() {
                let ready = flow.hub(devices).await;
                if ready.joined {
                    flow.clear_retry();
                    let mut paired: BTreeMap<_, _> = ready.paired.into_iter().collect();
                    let own_name = body(devices)["self"]["account_name"].as_str();
                    tell_apart(&mut paired, own_name, None);
                    let name = ready
                        .target
                        .and_then(|target| paired.remove(&target.fingerprint));
                    return Settlement::shared(ck_hub::already_uses_hub(
                        name.as_deref().unwrap_or("another computer"),
                    ));
                }
            }
        }
        let enrollment = devices.as_ref().and_then(enrollment);
        let scheduled = if empty && !own_hub {
            enrollment
                .as_ref()
                .is_some_and(|enrollment| flow.retry_later(enrollment, added.waits_until_ms))
        } else {
            flow.clear_retry();
            false
        };
        let terminal = if scheduled {
            Some(JOINS_LATER.into())
        } else if added.works_with.is_empty() {
            None
        } else if added.waits_until_ms.is_some() {
            (flow.bus_is_configured() && (!empty || enrollment.is_none())).then(|| {
                "After that, run `ck setup join` to keep this computer in sync with them.".into()
            })
        } else {
            Some("Then run `ck setup join` to finish.".into())
        };
        let instruction = if scheduled {
            JOINS_LATER
        } else {
            JOIN_IN_TERMINAL
        };
        let sentence = add_computer::waiting_time(added).map_or_else(
            || instruction.into(),
            |time| format!("{time} {instruction}"),
        );
        return Settlement {
            hub: Hub::Later { sentence },
            terminal,
        };
    }
    let settlement = with_hub_decision(flow, devices, Some(JustPaired::AllAtOnce)).await;
    if !matches!(settlement.hub, Hub::Later { .. }) {
        flow.clear_retry();
    }
    settlement
}

async fn with_hub(
    flow: &mut impl Join,
    line: String,
    devices: Option<Value>,
    just_paired: Option<JustPaired>,
) -> String {
    let settlement = with_hub_decision(flow, devices, just_paired).await;
    if matches!(
        settlement.hub,
        Hub::Shared { .. } | Hub::ThisComputer { .. }
    ) {
        flow.clear_retry();
    }
    append(line, settlement.terminal)
}

fn append(line: String, more: Option<String>) -> String {
    match more {
        Some(more) => format!("{line} {more}"),
        None => line,
    }
}

async fn with_hub_decision(
    flow: &mut impl Join,
    devices: Option<Value>,
    just_paired: Option<JustPaired>,
) -> Settlement {
    let own_name = devices
        .as_ref()
        .and_then(|reply| body(reply)["self"]["account_name"].as_str())
        .map(str::to_owned);
    let mut paired = BTreeMap::new();
    let mut settlement = settle_hub(
        flow,
        &devices,
        None,
        own_name.as_deref(),
        &mut paired,
        just_paired,
    )
    .await;
    if settlement.terminal.is_none() && !paired.is_empty() {
        settlement.terminal = Some(format!(
            "It isn't in sync with your other computers yet. {JOIN_IN_TERMINAL}"
        ));
    }
    settlement
}

/// Lets the person pair with computers of the account, one after the other, and
/// adds these to `paired`. Returns the names of those where it failed, and
/// whether one was paired.
async fn pair(
    flow: &mut impl Join,
    mut open: Vec<&Candidate>,
    repeated: impl Fn(&Candidate) -> bool,
    own_name: &str,
    paired: &mut BTreeMap<String, String>,
) -> (Vec<String>, bool) {
    // Only a connected computer can answer. The others stay in the order of
    // their names, unless it's known when they were last there.
    open.sort_by_key(|row| (row.online != Some(true), Reverse(row.last_seen_ms)));
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as u64);
    let only_one = open.len() == 1;
    let mut left: Vec<String> = Vec::new();
    let mut paired_now = false;
    let mut first = 0;
    while !open.is_empty() {
        if first >= open.len() {
            first = 0;
        }
        let page: Vec<&Candidate> = open.iter().skip(first).take(LISTED).copied().collect();
        let index = if only_one {
            0
        } else {
            let more = open.len() > LISTED;
            let lines: Vec<String> = page
                .iter()
                .map(|row| {
                    let platform = terminal_safe_string(ck_ui::computer::platform(&row.platform));
                    let which = if repeated(row) {
                        format!(" · {}", &row.fingerprint[..8])
                    } else {
                        String::new()
                    };
                    format!(
                        "{} ({platform}){}{which}",
                        terminal_safe_string(&row.name),
                        seen(row, now_ms)
                    )
                })
                .collect();
            match flow.ask(choose_computer_question(&lines, more, paired_now)) {
                Some(index) if index < page.len() => index,
                Some(index) if more && index == page.len() => {
                    first += LISTED;
                    continue;
                }
                _ => break,
            }
        };
        let row = page[index];
        let name = terminal_safe_string(&row.name);
        let label = told_apart(&name, &row.fingerprint, repeated(row));
        let agreed = flow.ask(pair_question(
            &name,
            &terminal_safe_string(ck_ui::computer::platform(&row.platform)),
            repeated(row).then_some(&row.fingerprint),
            own_name,
            if only_one {
                "Skip"
            } else {
                "Choose another computer"
            },
        ));
        if agreed == Some(0) {
            let code = flow.run(
                &format!(
                    "Now start it on {label}, too: open Computers in Alfonso there and choose this \
                     computer, or run `ck callosum pair --computer {own_name}`. Then answer on both \
                     computers within two minutes.\nWaiting for {label}…"
                ),
                &["callosum", "pair", "--computer", &row.fingerprint],
            );
            left.retain(|failed| *failed != label);
            match code {
                Some(0) => {
                    paired.insert(row.fingerprint.clone(), name);
                    paired_now = true;
                    let done = row.fingerprint.clone();
                    open.retain(|row| row.fingerprint != done);
                    first = 0;
                }
                Some(2) => {
                    flow.notice(&format!(
                        "Not paired with {label}. Run `ck setup join` to try again."
                    ));
                    left.push(label);
                }
                _ => {
                    flow.notice(&format!(
                        "Pairing with {label} isn't finished. Run `ck setup join` to finish it."
                    ));
                    left.push(label);
                }
            }
        }
        if only_one || agreed.is_none() {
            break;
        }
    }
    (left, paired_now)
}

/// With `unasked`, the pairing that this run made was the agreement.
async fn join_hub(
    flow: &mut impl Join,
    paired: &BTreeMap<String, String>,
    known: Option<(&str, &str)>,
    unasked: bool,
    guessed: bool,
) -> Settlement {
    let choice = |to: &str, name: &str| Choice {
        to: to.into(),
        name: name.into(),
    };
    let targets: Vec<_> = match known {
        Some((id, via)) => paired.get(id).map(|name| (via, name)).into_iter().collect(),
        None => paired
            .iter()
            .map(|(id, name)| (id.as_str(), name))
            .collect(),
    };
    if targets.is_empty() {
        return Settlement::failed(format!(
            "No paired computer named a main computer that can be reached. {JOIN_IN_TERMINAL}"
        ));
    }
    let question = |(to, name): (&str, &String)| choice(to, paired.get(to).unwrap_or(name));
    if !flow.interactive() && (!unasked || targets.len() != 1) {
        return Settlement::question(targets.into_iter().map(question).collect());
    }
    let index = if targets.len() <= 1 {
        Some(0)
    } else {
        flow.ask(choose_hub_question(paired))
    };
    let Some((id, name)) = index.and_then(|index| targets.get(index)).copied() else {
        return Settlement::failed(JOIN_IN_TERMINAL);
    };
    let follow = if unasked {
        flow.follow_unasked(id, (!guessed).then_some(name)).await
    } else if flow.ask(hub_question(name)) == Some(0)
        && flow.run(&connecting_to(Some(name)), &["hub", "join", id]) == Some(0)
    {
        Follow::Joined
    } else {
        Follow::Failed(JOIN_IN_TERMINAL.into())
    };
    match follow {
        Follow::Joined => {
            let stays = unasked
                && flow
                    .read(callosum::DEVICES_READ)
                    .await
                    .is_some_and(|devices| {
                        callosum::hub(&devices) == Ok(callosum::Hub::ThisComputer)
                    });
            if stays {
                // Two new computers settle between themselves which one is the hub.
                let sentence = format!("{name} uses this computer as its main computer.");
                Settlement {
                    terminal: Some(sentence.clone()),
                    hub: Hub::ThisComputer { sentence },
                }
            } else if guessed {
                Settlement::shared("This computer is in sync with your other computers.".into())
            } else {
                Settlement::shared(on_hub_of(name))
            }
        }
        Follow::Question => Settlement::question(vec![question((id, name))]),
        Follow::Failed(sentence) => Settlement::failed(sentence),
    }
}

/// Adds this computer to the person's others and returns what setup says about it at
/// its end, and whether nothing went wrong with a hub of its own. `adding` is what
/// setup found out earlier about showing an account code.
pub(in super::super) async fn join_other_computers(
    session: &SetupSession,
    program: &Path,
    subc: Option<&Path>,
    adding: Option<AddCode>,
) -> (String, bool) {
    let _hold = match subc_core::setup::hub_join_later::take_lock() {
        Ok(hold) if hold.is_some() => hold,
        Ok(_) => return (continuation::SETUP_RUNNING.into(), true),
        // Setup didn't install this CortexKit, so nothing of Setup can run into it.
        Err(error) => {
            super::presentation::log(error);
            None
        }
    };
    session.freeze();
    let mut flow = Session {
        ui: session,
        program,
        subc,
        calls: None,
        hub_failed: false,
        later: Later::read(now_ms()).ok(),
    };
    let adding = match adding {
        Some(adding) => adding,
        None => Adding::find(program, subc).await,
    };
    let line = match adding {
        AddCode::InAccount => join_from(&mut flow, true).await,
        AddCode::Code(adding) => after(&mut flow, add_computer::run(session, adding)).await,
        AddCode::Unavailable => after(&mut flow, Outcome::WithoutCode).await,
    };
    (line, !flow.hub_failed)
}

async fn after(flow: &mut impl Join, outcome: Outcome) -> String {
    match outcome {
        Outcome::WithoutCode => join(flow).await,
        Outcome::SignedIn => {
            flow.notice(login_feedback(Some(0)));
            join_from(flow, true).await
        }
        Outcome::Added(added) => after_adding(flow, &added).await,
        Outcome::AlreadyAdded(account_name) => {
            let line = add_computer::already_in(account_name.as_deref());
            let devices = flow.read(callosum::DEVICES_READ).await;
            with_hub(flow, line, devices, None).await
        }
        Outcome::NotConfirmed => NOT_CONFIRMED.to_owned(),
        // The page with the command is gone by then, so it is said once more.
        Outcome::LeavesByCommand(message) => message,
        Outcome::Later => ADD_LATER.to_owned(),
    }
}

#[cfg(test)]
mod tests;
