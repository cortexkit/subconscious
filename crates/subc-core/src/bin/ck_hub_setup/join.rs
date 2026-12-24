use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    path::Path,
    process::{Command, Stdio},
};

use ck_ui::{computer::Rendezvous, setup::Question};
use serde::Deserialize;

use subc_core::setup::presentation::SetupSession;

use super::super::{ck_hub, terminal_safe_string};
use super::{callosum, connect, json, CkClient, ModuleCalls, Value};

pub(in super::super) const JOIN_REMINDER: &str =
    "Join your other computers: run `ck setup join` in a terminal.";
const DONE: &str = "Joined your other computers.";
const CANDIDATES_READ: &str = "callosum.pairing_candidates_read";

#[derive(Deserialize)]
struct Candidate {
    fingerprint: String,
    name: String,
    platform: String,
    state: String,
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
    fn ask(&mut self, question: Question) -> Option<usize>;
    fn run(&mut self, lead_in: &str, args: &[&str]) -> Option<i32>;
    fn notice(&mut self, line: &str);
}

struct Session<'a> {
    ui: &'a SetupSession,
    program: &'a Path,
    subc: Option<&'a Path>,
    calls: Option<CkClient>,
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
        let run = self.ui.with_terminal(|| {
            {
                let mut out = io::stdout().lock();
                writeln!(out, "{lead_in}")?;
                out.flush()?;
            }
            run_command(self.program, self.subc, args)
        });
        match run.and_then(|status| status) {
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

fn pair_question(
    name: &str,
    platform: &str,
    fingerprint: Option<&String>,
    own_name: &str,
) -> Question {
    let which = fingerprint.map_or_else(String::new, |fingerprint| {
        format!(" Another computer has the same name; this one's fingerprint is {fingerprint}.")
    });
    Question::new(
        "Pair with a computer",
        &[
            &format!("Pair with {name} ({platform}) now?{which}"),
            &format!("On {name}, open the Alfonso app's Computers screen or run `ck callosum pair --computer {own_name}`, then confirm the same 6-digit code on both computers."),
        ],
        &["Pair now", "Skip"],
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

fn hub_question(name: &str) -> Question {
    Question::new(
        "Join the message hub",
        &[&format!("Use {name}'s message hub for this computer?")],
        &["Join the hub", "Skip"],
    )
}

fn choose_hub_question(paired: &BTreeMap<String, String>) -> Question {
    let mut question = Question::new(
        "Choose the hub computer",
        &["Which paired computer holds your message hub?"],
        &[],
    );
    question.choices = paired
        .iter()
        .map(|(fingerprint, name)| {
            if paired.values().filter(|other| *other == name).count() > 1 {
                format!("{name} ({fingerprint})")
            } else {
                name.clone()
            }
        })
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

fn summary(sign_in: bool, pairing: Option<&[String]>, empty: bool, hub: bool) -> String {
    let mut left = Vec::new();
    if sign_in {
        left.push("sign in".to_owned());
    }
    match pairing {
        None => left.push("pair with your other computers".to_owned()),
        Some(names) => left.extend(names.iter().map(|name| format!("pair with {name}"))),
    }
    if hub {
        left.push("join the hub".to_owned());
    }
    if left.is_empty() {
        return DONE.to_owned();
    }
    let pairing_note = if empty {
        " There's nothing to pair yet."
    } else {
        ""
    };
    format!(
        "Join your other computers: {}.{pairing_note} Run `ck setup join` to finish.",
        left.join(" / ")
    )
}

async fn join(flow: &mut impl Join) -> String {
    let mut devices = flow.read(callosum::DEVICES_READ).await;
    if !devices
        .as_ref()
        .is_some_and(|reply| Rendezvous::from_devices(reply) == Rendezvous::Connected)
    {
        if flow.ask(sign_in_question()) != Some(0) {
            return summary(true, None, false, true);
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
            return summary(true, None, false, true);
        }
        devices = flow.read(callosum::DEVICES_READ).await;
    }

    let rows = flow.read(CANDIDATES_READ).await.and_then(candidates);
    let own = devices.as_ref().map(|reply| &body(reply)["self"]);
    let own_name = own.and_then(|own| {
        own_pair_target(own, |name| {
            let mut others = rows.iter().flatten();
            others.any(|row| row.name == name && own["fingerprint"] != row.fingerprint.as_str())
        })
    });
    let own_account_name = own.and_then(|own| own["account_name"].as_str());
    let mut paired = BTreeMap::new();
    let mut left = Vec::new();
    let mut paired_now = false;
    let mut available = false;
    for row in rows.iter().flatten() {
        let name = terminal_safe_string(&row.name);
        // A computer that was set up again stays in the account under its old
        // entry, so a name alone can stand for several.
        let repeated = own_account_name == Some(row.name.as_str())
            || rows
                .iter()
                .flatten()
                .filter(|other| other.name == row.name)
                .count()
                > 1;
        let label = if repeated {
            format!("{name} ({})", row.fingerprint)
        } else {
            name.clone()
        };
        match row.state.as_str() {
            "paired" => {
                paired.insert(row.fingerprint.clone(), name);
            }
            "available" => {
                available = true;
                let platform = terminal_safe_string(ck_ui::computer::platform(&row.platform));
                if let Some(own_name) = &own_name {
                    if flow.ask(pair_question(
                        &name,
                        &platform,
                        repeated.then_some(&row.fingerprint),
                        own_name,
                    )) == Some(0)
                    {
                        let code = flow.run(
                            &format!("Starting pairing with {label}…"),
                            &["callosum", "pair", "--computer", &row.fingerprint],
                        );
                        match code {
                            Some(0) => {
                                paired.insert(row.fingerprint.clone(), name);
                                paired_now = true;
                                continue;
                            }
                            Some(2) => flow.notice(&format!("Not paired with {label}. Run `ck setup join` to try again.")),
                            _ => flow.notice(&format!("Pairing with {label} isn't finished. Run `ck setup join` to finish it.")),
                        }
                    }
                }
                left.push(label);
            }
            _ => {}
        }
    }
    if paired_now || devices.is_none() {
        devices = flow.read(callosum::DEVICES_READ).await.or(devices);
    }
    let hub = match &devices {
        Some(devices) => flow.hub(devices).await,
        None => ck_hub::SetupHub::default(),
    };
    paired.extend(hub.paired);
    let known = hub
        .target
        .as_ref()
        .map(|target| (target.fingerprint.as_str(), target.via.as_str()));
    let joined = hub.joined || join_hub(flow, &paired, known);
    summary(
        false,
        rows.as_ref().map(|_| left.as_slice()),
        rows.is_some() && !available && paired.is_empty(),
        !joined,
    )
}

fn join_hub(
    flow: &mut impl Join,
    paired: &BTreeMap<String, String>,
    known: Option<(&str, &str)>,
) -> bool {
    let target = match known {
        Some((id, via)) => paired.get(id).map(|name| (via, name)),
        None if paired.len() <= 1 => paired
            .first_key_value()
            .map(|(id, name)| (id.as_str(), name)),
        None => flow
            .ask(choose_hub_question(paired))
            .and_then(|index| paired.iter().nth(index))
            .map(|(id, name)| (id.as_str(), name)),
    };
    let Some((id, name)) = target else {
        return false;
    };
    flow.ask(hub_question(name)) == Some(0)
        && flow.run(
            &format!("Joining {name}'s message hub…"),
            &["hub", "join", id],
        ) == Some(0)
}

pub(in super::super) async fn join_other_computers(
    session: &SetupSession,
    program: &Path,
    subc: Option<&Path>,
) -> String {
    session.freeze();
    join(&mut Session {
        ui: session,
        program,
        subc,
        calls: None,
    })
    .await
}

#[cfg(test)]
mod tests;
