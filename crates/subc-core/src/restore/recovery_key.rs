//! Ask only when the backup or the confirmed run needs the account's key.

use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    terminal,
};
use serde::Deserialize;
use subc_daemon::daemon_config;

use super::{host::Local, program, Refusal};
use crate::{machine::vault, secret::Secret};

const CONNECTION_FILE: &str = "SUBC_CONNECTION_FILE";
const MAX_BYTES: usize = 4096;
/// The vault answers within 60 seconds. Ending its helper in the same moment would
/// lose an answer that is on its way.
const HELPER_LIMIT: Duration = Duration::from_secs(65);
const WORDS: usize = 24;
const QUESTION: &str = "Type the 24 words of your recovery key. They aren't shown while you type.";
const WRONG: &str = "That isn't your account's recovery key. Check the 24 words and try again.";
const STOPPED: &str =
    "Nothing was changed. Run this command again when you have your recovery key.";
const NEEDED: &str = "This needs your recovery key.";
const TERMINAL_NEEDED: &str = "This needs your recovery key. Run ck restore in a terminal.";

pub(super) fn needed(code: &str) -> bool {
    matches!(code, "needs_recovery_key" | "recovery_key_wrong")
}

pub(super) fn needed_refusal(code: &str) -> Refusal {
    Refusal::new(code, NEEDED)
}

fn advice(refusal: Refusal, message: &'static str) -> Refusal {
    let mut result = Refusal::new(&refusal.code, message);
    result.causes = refusal.into_causes();
    result
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Accepted,
    Wrong,
    Refused(&'static str),
}

const UNAVAILABLE: Reply = Reply::Refused("recovery_unavailable");

fn refusal(code: &str) -> Refusal {
    let message = match code {
        "needs_sign_in" => "Sign in first with ck account login.",
        "vault_locked" => "Unlock the vault first with ck auth unlock.",
        "recovery_not_set_up" => {
            "This account has no recovery key, so its backup can't be opened from here."
        }
        "recovery_other_key" => {
            "This is a valid recovery key, but not the one for this account's backups. Keep it, and look for the other one."
        }
        "recovery_uses_old_code" => {
            "This account's backups still open with your old recovery code, not with the 24 words. They can't be brought back this way."
        }
        "recovery_incomplete" => {
            "The recovery copy of this account lacks a key, so its backup can't be opened from here. Other words don't help."
        }
        "recovery_unreachable" => {
            "CortexKit's account service can't be reached now. Try again later."
        }
        _ => "The vault couldn't check the key now. Try again later.",
    };
    Refusal::new(code, message)
}

fn unavailable() -> Refusal {
    refusal("recovery_unavailable")
}

#[derive(Deserialize)]
struct Answer {
    result: ResultWord,
    code: Option<Code>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ResultWord {
    Accepted,
    Refused,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Code {
    RecoveryKeyWrong,
    NeedsSignIn,
    VaultLocked,
    RecoveryNotSetUp,
    RecoveryOtherKey,
    #[serde(rename = "recovery_uses_old_code")]
    NowOutdated,
    RecoveryIncomplete,
    RecoveryUnreachable,
    RecoveryUnavailable,
}

fn submit(program: &Path, env: &[(String, String)], words: Secret, limit: Duration) -> Reply {
    let args = ["restore-key".into(), "--stdin".into()];
    let Some((output, exit)) = program::output(program, &args, env, limit, Some(words), MAX_BYTES)
    else {
        return UNAVAILABLE;
    };
    let line = output.as_bytes();
    let line = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line);
    if line.iter().any(|byte| matches!(byte, b'\n' | b'\r'))
        || line
            .iter()
            .copied()
            .find(|byte| !matches!(byte, b' ' | b'\t'))
            != Some(b'{')
    {
        return UNAVAILABLE;
    }
    let Ok(answer) = serde_json::from_slice::<Answer>(line) else {
        return UNAVAILABLE;
    };
    match (exit, answer.result, answer.code) {
        (0, ResultWord::Accepted, None) => Reply::Accepted,
        (1, ResultWord::Refused, Some(Code::RecoveryKeyWrong)) => Reply::Wrong,
        (1, ResultWord::Refused, Some(Code::NeedsSignIn)) => Reply::Refused("needs_sign_in"),
        (1, ResultWord::Refused, Some(Code::VaultLocked)) => Reply::Refused("vault_locked"),
        (1, ResultWord::Refused, Some(Code::RecoveryNotSetUp)) => {
            Reply::Refused("recovery_not_set_up")
        }
        // Right words for something else. Asking again as after wrong ones would
        // make the person doubt a key that they must keep.
        (1, ResultWord::Refused, Some(Code::RecoveryOtherKey)) => {
            Reply::Refused("recovery_other_key")
        }
        (1, ResultWord::Refused, Some(Code::NowOutdated)) => {
            Reply::Refused("recovery_uses_old_code")
        }
        (1, ResultWord::Refused, Some(Code::RecoveryIncomplete)) => {
            Reply::Refused("recovery_incomplete")
        }
        (1, ResultWord::Refused, Some(Code::RecoveryUnreachable)) => {
            Reply::Refused("recovery_unreachable")
        }
        _ => UNAVAILABLE,
    }
}

async fn vault_for(host: &Local) -> Option<(PathBuf, Vec<(String, String)>)> {
    let description = host.client.server_describe().await.ok()?;
    let config = daemon_config::load(&description.config_path?).ok()??;
    let entry = config
        .modules
        .into_iter()
        .find(|module| module.module_id == "claustrum")?;
    Some((
        vault::program_path(&host.root),
        for_service(entry.env, &host.connection)?,
    ))
}

/// `env` with the connection file of the service that this command talks to. The
/// vault's helper looks for no service by itself, so that the 24 words can never go
/// to the vault of another one.
pub(super) fn for_service(
    mut env: Vec<(String, String)>,
    connection: &Path,
) -> Option<Vec<(String, String)>> {
    env.retain(|(name, _)| !name.eq_ignore_ascii_case(CONNECTION_FILE));
    env.push((CONNECTION_FILE.into(), connection.to_str()?.into()));
    Some(env)
}

pub(super) struct Prompt {
    terminal: bool,
    active: Mutex<Option<Active>>,
}

struct Active {
    reason: Refusal,
    ending: Option<String>,
}

impl Prompt {
    pub(super) fn new(interactive: bool) -> Self {
        Self {
            terminal: interactive && io::stdin().is_terminal() && io::stderr().is_terminal(),
            active: Mutex::new(None),
        }
    }

    pub(super) fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub(super) fn disable(&mut self) {
        self.terminal = false;
    }

    fn cancelled(&self) -> Option<Active> {
        self.active.lock().expect("recovery question").take()
    }

    pub(super) fn interrupted(&self) -> Option<Refusal> {
        let Active { reason, ending } = self.cancelled()?;
        // A signal drops the follower too, so it can't print the stopped run itself.
        if let Some(ending) = ending {
            crate::cli_output::print(format_args!("{ending}"));
        }
        Some(advice(reason, STOPPED))
    }

    pub(super) async fn supply(&self, host: &Local, reason: Refusal) -> Result<(), Refusal> {
        self.supply_with_ending(host, reason, None).await
    }

    pub(super) async fn supply_with_ending(
        &self,
        host: &Local,
        reason: Refusal,
        ending: Option<String>,
    ) -> Result<(), Refusal> {
        if !self.terminal {
            return Err(advice(reason, TERMINAL_NEEDED));
        }
        *self.active.lock().expect("recovery question") = Some(Active { reason, ending });
        let result = self.ask(host).await;
        self.active.lock().expect("recovery question").take();
        result
    }

    async fn ask(&self, host: &Local) -> Result<(), Refusal> {
        let (program, env) = vault_for(host).await.ok_or_else(unavailable)?;
        for _ in 0..3 {
            let Some(words) = read_words().await.map_err(|_| unavailable())? else {
                let active = self.cancelled().expect("active recovery question");
                return Err(advice(active.reason, STOPPED));
            };
            let call = (program.clone(), env.clone());
            let reply =
                tokio::task::spawn_blocking(move || submit(&call.0, &call.1, words, HELPER_LIMIT))
                    .await
                    .unwrap_or(UNAVAILABLE);
            match reply {
                Reply::Accepted => return Ok(()),
                Reply::Wrong => eprintln!("{WRONG}"),
                Reply::Refused(code) => return Err(refusal(code)),
            }
        }
        Err(Refusal::new("recovery_key_wrong", STOPPED))
    }
}

struct Hidden;

impl Hidden {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        // Consoles without bracketed paste still send key events, including newlines.
        let _ = crossterm::execute!(io::stderr(), EnableBracketedPaste);
        Ok(Self)
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        let _ = crossterm::execute!(io::stderr(), DisableBracketedPaste);
        let _ = terminal::disable_raw_mode();
    }
}

fn hidden_line(line: &str) -> io::Result<()> {
    // Raw terminals need a carriage return as well as a newline.
    write!(io::stderr(), "{line}\r\n")
}

fn paste(words: &mut Secret, text: String) -> bool {
    let text = Secret::new(text);
    for (index, line) in text.as_str().split(['\r', '\n']).enumerate() {
        if (index != 0 && !words.push_str(" ")) || !words.push_str(line) {
            return false;
        }
    }
    true
}

async fn read_words() -> io::Result<Option<Secret>> {
    let _hidden = Hidden::enter()?;
    hidden_line(QUESTION)?;
    // Leave room for the line ending without moving the secret to a new buffer.
    let mut words = Secret::with_capacity(MAX_BYTES);
    let mut continued_at = 0;
    let mut over_limit = false;
    loop {
        if !event::poll(Duration::ZERO)? {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        let fits = match event::read()? {
            Event::Paste(text) => paste(&mut words, text),
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('c' | 'd' | 'z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None)
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    words.truncate(0);
                    continued_at = 0;
                    over_limit = false;
                    true
                }
                KeyCode::Backspace => {
                    words.pop();
                    continued_at = continued_at.min(words.as_bytes().len());
                    true
                }
                KeyCode::Char(ch)
                    if !ch.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    let mut bytes = [0; 4];
                    let fits = words.push_str(ch.encode_utf8(&mut bytes));
                    bytes.fill(0);
                    std::hint::black_box(&bytes);
                    fits
                }
                KeyCode::Tab => words.push_str("\t"),
                // In raw mode crossterm reports a pasted newline as Ctrl-J.
                code if code == KeyCode::Enter
                    || (code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL) =>
                {
                    if over_limit {
                        over_limit = false;
                        words.truncate(0);
                        continued_at = 0;
                        hidden_line("That's too much text. Type the 24 words again.")?;
                        continue;
                    }
                    let mut count = words.as_str().split_whitespace().count();
                    if words.as_bytes().len() == continued_at || count == 0 {
                        return Ok(None);
                    }
                    if count > WORDS
                        && words.as_str()[continued_at..].split_whitespace().count() == WORDS
                    {
                        // A complete line can replace a short one instead of continuing it.
                        words.keep_from(continued_at);
                        count = WORDS;
                    }
                    if count == WORDS {
                        // The vault accepts a recovery key with or without a final newline.
                        let _ = words.push_str("\n");
                        return Ok(Some(words));
                    }
                    let noun = if count == 1 { "word" } else { "words" };
                    hidden_line(&format!("That's {count} {noun}. A recovery key has 24."))?;
                    if count < WORDS {
                        // An older terminal can send a pasted newline just like Enter.
                        let fits = words.push_str(" ");
                        continued_at = words.as_bytes().len();
                        fits
                    } else {
                        words.truncate(0);
                        continued_at = 0;
                        true
                    }
                }
                _ => true,
            },
            _ => true,
        };
        if !fits {
            words.truncate(0);
            continued_at = 0;
            over_limit = true;
        }
        tokio::task::yield_now().await;
    }
}

// Restoring the terminal on a signal requires the command to drop its input
// future. SIGKILL and SIGSTOP can't be handled by the process.
#[cfg(unix)]
pub(super) struct Interrupts(Vec<(tokio::signal::unix::Signal, i32)>);

#[cfg(unix)]
impl Interrupts {
    pub(super) fn new() -> io::Result<Self> {
        use rustix::process::Signal;
        use tokio::signal::unix::{signal, SignalKind};
        [
            Signal::INT,
            Signal::TERM,
            Signal::HUP,
            Signal::QUIT,
            Signal::TSTP,
        ]
        .into_iter()
        .map(|kind| {
            signal(SignalKind::from_raw(kind.as_raw()))
                .map(|receiver| (receiver, 128 + kind.as_raw()))
        })
        .collect::<io::Result<_>>()
        .map(Self)
    }

    pub(super) async fn wait(&mut self) -> i32 {
        std::future::poll_fn(|cx| {
            for (receiver, code) in &mut self.0 {
                if receiver.poll_recv(cx).is_ready() {
                    return std::task::Poll::Ready(*code);
                }
            }
            std::task::Poll::Pending
        })
        .await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, time::Instant};

    const WORDS: &str = include_str!("../../tests/fixtures/restore-words.txt");
    const LIMIT: Duration = Duration::from_secs(5);

    fn helper(root: &Path, script: &str) -> PathBuf {
        let program = root.join("vault");
        crate::setup::test_exec::write_executable(
            &program,
            format!("#!/bin/sh\n{script}\n").as_bytes(),
        );
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        program
    }

    fn says(program: &Path, stdout: &str, exit: i32) -> Reply {
        let env = [
            ("REPLY".into(), stdout.into()),
            ("EXIT".into(), exit.to_string()),
        ];
        submit(program, &env, Secret::new(WORDS.into()), LIMIT)
    }

    #[test]
    fn frozen_recovery_key_cases_use_exit_and_stdout() {
        #[derive(Deserialize)]
        struct Case {
            case: String,
            exit: i32,
            stdout: String,
        }
        let cases: Vec<Case> = serde_json::from_str(include_str!(
            "../../tests/fixtures/restore-key-stdin-v1.1.json"
        ))
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let program = helper(
            root.path(),
            "/bin/cat >/dev/null; printf '%s' \"$REPLY\"; exit \"$EXIT\"",
        );
        let expectations = [
            ("accepted", Reply::Accepted),
            ("wrong_key", Reply::Wrong),
            ("no_account", Reply::Refused("needs_sign_in")),
            ("locked", Reply::Refused("vault_locked")),
            ("not_set_up", Reply::Refused("recovery_not_set_up")),
            ("unreachable", Reply::Refused("recovery_unreachable")),
            ("unavailable", UNAVAILABLE),
            ("other_key", Reply::Refused("recovery_other_key")),
            ("other_key_with_id", Reply::Refused("recovery_other_key")),
            ("uses_old_code", Reply::Refused("recovery_uses_old_code")),
            ("incomplete", Reply::Refused("recovery_incomplete")),
            ("wrong_call", UNAVAILABLE),
        ];
        assert_eq!(cases.len(), expectations.len());
        for (case, (name, expected)) in cases.into_iter().zip(expectations) {
            assert_eq!(case.case, name);
            assert_eq!(says(&program, &case.stdout, case.exit), expected, "{name}");
        }
    }

    #[test]
    fn right_words_for_something_else_are_refused_without_another_try() {
        let root = tempfile::tempdir().unwrap();
        let program = helper(
            root.path(),
            "/bin/cat >/dev/null; printf '%s' \"$REPLY\"; exit \"$EXIT\"",
        );
        let unknown = refusal("anything_else").message;
        for code in [
            "recovery_other_key",
            "recovery_uses_old_code",
            "recovery_incomplete",
        ] {
            let line = format!(r#"{{"result":"refused","code":"{code}","needs_key_id":"k"}}"#);
            assert_eq!(says(&program, &line, 1), Reply::Refused(code));
            assert_ne!(
                refusal(code).message,
                unknown,
                "{code} has its own sentence"
            );
        }
    }

    #[test]
    fn the_helper_gets_the_connection_of_this_service_and_no_other() {
        let env = vec![
            ("CK_VAULT".into(), "a".into()),
            (CONNECTION_FILE.into(), "/other".into()),
        ];
        assert_eq!(
            for_service(env, Path::new("/run/this.json")).unwrap(),
            [
                ("CK_VAULT".to_owned(), "a".to_owned()),
                (CONNECTION_FILE.into(), "/run/this.json".into())
            ]
        );
    }

    #[test]
    fn unexpected_recovery_key_replies_never_say_wrong_key_or_accepted() {
        let root = tempfile::tempdir().unwrap();
        let program = helper(
            root.path(),
            "/bin/cat >/dev/null; printf '%s' \"$REPLY\"; exit \"$EXIT\"",
        );
        let accepted = r#"{"result":"accepted"}"#;
        let wrong = r#"{"result":"refused","code":"recovery_key_wrong"}"#;
        for (output, exit) in [
            (r#"{"result":"refused","code":"unknown"}"#, 1),
            (r#"{"result":"accepted","code":"unknown"}"#, 0),
            (accepted, 1),
            (wrong, 0),
            (wrong, 2),
            ("[\"accepted\"]", 0),
            ("{", 0),
            ("", 0),
            (&format!("{accepted}\n\n"), 0),
            (&format!("{wrong}\n{wrong}\n"), 1),
            (
                &format!("{accepted}{}\n", " ".repeat(4096 - accepted.len())),
                0,
            ),
        ] {
            assert_eq!(
                says(&program, output, exit),
                UNAVAILABLE,
                "exit {exit}, length {}",
                output.len()
            );
        }
        let at_limit = format!("{accepted}{}\n", " ".repeat(4095 - accepted.len()));
        assert_eq!(says(&program, &at_limit, 0), Reply::Accepted);
        assert_eq!(
            says(&program, &format!("{accepted}\r\n"), 0),
            Reply::Accepted
        );
    }

    #[test]
    fn silent_recovery_key_program_is_ended_at_the_deadline() {
        let root = tempfile::tempdir().unwrap();
        let program = helper(root.path(), "/bin/cat >/dev/null; exec /bin/sleep 20");
        let start = Instant::now();
        assert_eq!(
            submit(
                &program,
                &[],
                Secret::new(WORDS.into()),
                Duration::from_millis(100)
            ),
            UNAVAILABLE
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(windows)]
pub(super) struct Interrupts(
    tokio::signal::windows::CtrlC,
    tokio::signal::windows::CtrlBreak,
);

#[cfg(windows)]
impl Interrupts {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self(
            tokio::signal::windows::ctrl_c()?,
            tokio::signal::windows::ctrl_break()?,
        ))
    }

    pub(super) async fn wait(&mut self) -> i32 {
        tokio::select! {
            _ = self.0.recv() => 130,
            _ = self.1.recv() => 130,
        }
    }
}
