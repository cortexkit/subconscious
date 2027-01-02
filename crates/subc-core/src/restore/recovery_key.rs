//! Ask only when the backup or the confirmed run needs the account's key, or when
//! the vault's part of the backup needs an earlier one.

use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use ck_ui::computer::Rendezvous;
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    terminal,
};
use serde::Deserialize;
use subc_control::restore::{Cause, CauseValue};
use subc_daemon::daemon_config;

use super::{backup::Route, host::Local, program, Refusal};
use crate::{machine::vault, secret::Secret};

mod app;
pub(super) use app::Input;

const CONNECTION_FILE: &str = "SUBC_CONNECTION_FILE";
const MAX_BYTES: usize = 4096;
/// The vault answers within 60 seconds. Ending its helper in the same moment would
/// lose an answer that is on its way.
const HELPER_LIMIT: Duration = Duration::from_secs(65);
const SIGN_IN_LIMIT: Duration = Duration::from_secs(5);
const SIGN_IN_WAITS: &str = "This computer's sign-in still waits for approval. Approve it on a phone or another computer in your account and try again. Without one it gets in by itself after two days, in rare cases up to seven.";
const WORDS: usize = 24;
const QUESTION: &str = "Type the 24 words of your recovery key. They aren't shown while you type.";
const BACKUP_QUESTION: &str =
    "To see its backups, type the 24 words of your recovery key. They aren't shown while you type.";
const WRONG: &str = "That isn't your account's recovery key. Check the 24 words and try again.";
const STOPPED: &str =
    "Nothing was changed. Run this command again when you have your recovery key.";
const NEEDED: &str = "This needs your recovery key.";
const TERMINAL_NEEDED: &str = "This needs your recovery key. Run ck restore in a terminal.";
const EARLIER: &str = "recovery_key_earlier";
const EARLIER_QUESTION: &str = "Type the 24 words of that key, or press Enter to go on without them. They aren't shown while you type.";
const EARLIER_UNREADABLE: &str = "That isn't a recovery key. Check the 24 words and try again.";
/// The vault can't compare the words with anything when the backup names no key.
const EARLIER_DIDNT_OPEN: &str =
    "Those words didn't open them. Keep them, and look for another recovery key.";
const EARLIER_SKIP: &str =
    "Go on without the sign-ins and keys? You sign in again afterwards. [y/N] ";
const EARLIER_STOPPED: &str =
    "The restore stays stopped. Continue it when you have that key, or to go on without it.";
const EARLIER_AGAIN: &str =
    "The vault couldn't take your answer now. CortexKit tries that part again and then asks once more.";
const TRIES: u8 = 3;

pub(super) fn needed(code: &str) -> bool {
    matches!(code, "needs_recovery_key" | "recovery_key_wrong")
}

pub(super) fn needed_refusal(code: &str) -> Refusal {
    Refusal::new(code, NEEDED)
}

/// The key that a stopped run waits for.
pub(super) enum Key {
    Account(Refusal),
    Earlier { reason: Refusal, id: Option<String> },
}

impl Key {
    /// The key that `cause` asks for. `causes` are all those of the run.
    pub(super) fn earlier(cause: &Cause, causes: Vec<Cause>) -> Option<Self> {
        let mut reason = Refusal::new(EARLIER, "");
        reason.message = earlier_needed(cause)?.into();
        reason.causes = causes;
        Some(Self::Earlier {
            reason,
            id: earlier_id(cause).map(str::to_owned),
        })
    }
}

/// The key's public ID. A backup doesn't always say it.
fn earlier_id(cause: &Cause) -> Option<&str> {
    match cause.values.get("needs_key_id") {
        Some(CauseValue::Thing { id, .. }) if is_key_id(id) => Some(id),
        _ => None,
    }
}

fn is_key_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn opens_with(id: Option<&str>) -> String {
    let id = id.map_or_else(String::new, |id| format!(" (ID {id})"));
    format!("The sign-ins and keys in this backup open with an earlier recovery key{id}.")
}

/// What a person reads where nobody can type the key.
pub(super) fn earlier_needed(cause: &Cause) -> Option<String> {
    (cause.code == EARLIER).then(|| {
        format!(
            "{} Run ck restore --continue in a terminal to type it, or to go on without it.",
            opens_with(earlier_id(cause))
        )
    })
}

fn belongs_to_another(id: Option<&str>) -> String {
    let wanted = id.map_or_else(
        || "the earlier one".to_owned(),
        |id| format!("the key with the ID {id}"),
    );
    format!("These words belong to another recovery key. Keep them, and look for {wanted}.")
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
        "needs_sign_in" => {
            "Sign in first with ck account login. With a phone or another computer in your account you can go on at once: approve this computer there. Without one it gets in by itself after two days, in rare cases up to seven."
        }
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
struct Answer<'a> {
    result: ResultWord,
    code: Option<Code>,
    // Borrow even an invalid ID, so a helper that echoes the words here does not
    // copy them out of the wiped reply buffer.
    #[serde(borrow)]
    needs_key_id: Option<&'a serde_json::value::RawValue>,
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

#[cfg(all(test, unix))]
fn submit(
    program: &Path,
    args: &[OsString],
    env: &[(String, String)],
    words: Option<Secret>,
    limit: Duration,
) -> Reply {
    exchange(program, args, env, words, limit).0
}

fn exchange(
    program: &Path,
    args: &[OsString],
    env: &[(String, String)],
    words: Option<Secret>,
    limit: Duration,
) -> (Reply, Option<String>) {
    let Some((output, exit)) = program::output(program, args, env, limit, words, MAX_BYTES) else {
        return (UNAVAILABLE, None);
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
        return (UNAVAILABLE, None);
    }
    let Ok(answer) = serde_json::from_slice::<Answer>(line) else {
        return (UNAVAILABLE, None);
    };
    let reply = match (exit, answer.result, answer.code) {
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
        (1, ResultWord::Refused, Some(Code::RecoveryUnavailable)) => UNAVAILABLE,
        _ => return (UNAVAILABLE, None),
    };
    let key_id = answer
        .needs_key_id
        .and_then(|id| id.get().strip_prefix('"')?.strip_suffix('"'))
        .filter(|id| is_key_id(id))
        .map(str::to_owned);
    (reply, key_id)
}

/// Why the account's backup can't be opened yet, whatever somebody types. `None` also
/// stands for no answer: then the vault says it, after the words.
async fn no_sign_in(host: &impl Route) -> Option<Refusal> {
    let read = host.call(
        "callosum",
        serde_json::json!({"method": "callosum.devices_read", "params": {}}),
    );
    let devices = tokio::time::timeout(SIGN_IN_LIMIT, read).await.ok()?.ok()?;
    match Rendezvous::from_devices(&devices) {
        Rendezvous::NotEnrolled => Some(refusal("needs_sign_in")),
        Rendezvous::WaitingForApproval => Some(Refusal::new("needs_sign_in", SIGN_IN_WAITS)),
        Rendezvous::Connected | Rendezvous::Unreachable => None,
    }
}

struct Vault {
    program: PathBuf,
    env: Vec<(String, String)>,
}

impl Vault {
    /// The words of the account's key, or, with a run, those of an earlier key for that
    /// run. Without words, the run goes on without what an earlier key would open.
    async fn tell(&self, run: Option<&str>, words: Option<Secret>) -> Reply {
        self.tell_with_id(run, words).await.0
    }

    async fn tell_with_id(
        &self,
        run: Option<&str>,
        words: Option<Secret>,
    ) -> (Reply, Option<String>) {
        let way = if words.is_some() { "--stdin" } else { "--skip" };
        let mut args = vec![OsString::from("restore-key"), way.into()];
        if let Some(run) = run {
            args.extend(["--run".into(), run.into()]);
        }
        let (program, env) = (self.program.clone(), self.env.clone());
        tokio::task::spawn_blocking(move || exchange(&program, &args, &env, words, HELPER_LIMIT))
            .await
            .unwrap_or((UNAVAILABLE, None))
    }
}

async fn vault_for(host: &Local) -> Option<Vault> {
    let description = host.client.server_describe().await.ok()?;
    let config = daemon_config::load(&description.config_path?).ok()??;
    let entry = config
        .modules
        .into_iter()
        .find(|module| module.module_id == "claustrum")?;
    Some(Vault {
        program: vault::program_path(&host.root),
        env: for_service(entry.env, &host.connection)?,
    })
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
    /// What a person reads who stops the question.
    stopped: &'static str,
}

impl Active {
    fn refusal(self) -> Refusal {
        advice(self.reason, self.stopped)
    }
}

/// What became of the question for an earlier key.
enum Earlier {
    Words,
    Skipped,
    /// The vault remembers only until it restarts that its step needs the key.
    Forgotten,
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
        let active = self.cancelled()?;
        // A signal drops the follower too, so it can't print the stopped run itself.
        if let Some(ending) = &active.ending {
            crate::cli_output::print(format_args!("{ending}"));
        }
        Some(active.refusal())
    }

    fn stopped(&self) -> Refusal {
        self.cancelled()
            .expect("active recovery question")
            .refusal()
    }

    pub(super) async fn supply(
        &self,
        host: &Local,
        reason: Refusal,
        backup_intro: Option<&str>,
    ) -> Result<(), Refusal> {
        self.supply_with_ending(host, reason, None, backup_intro)
            .await
    }

    async fn supply_with_ending(
        &self,
        host: &Local,
        reason: Refusal,
        ending: Option<String>,
        backup_intro: Option<&str>,
    ) -> Result<(), Refusal> {
        // Without a sign-in the vault can't take the words, so nobody types them for nothing.
        if let Some(refusal) = no_sign_in(host).await {
            return Err(refusal);
        }
        if !self.terminal {
            return Err(advice(reason, TERMINAL_NEEDED));
        }
        *self.active.lock().expect("recovery question") = Some(Active {
            reason,
            ending,
            stopped: STOPPED,
        });
        let result = self.ask(host, backup_intro).await;
        self.cancelled();
        result
    }

    async fn supply_earlier(
        &self,
        host: &Local,
        run: &str,
        reason: Refusal,
        id: Option<&str>,
        ending: Option<String>,
    ) -> Result<Earlier, Refusal> {
        if !self.terminal {
            return Err(reason);
        }
        *self.active.lock().expect("recovery question") = Some(Active {
            reason,
            ending,
            stopped: EARLIER_STOPPED,
        });
        let result = self.ask_earlier(host, run, id).await;
        self.cancelled();
        result
    }

    async fn ask(&self, host: &Local, backup_intro: Option<&str>) -> Result<(), Refusal> {
        let vault = vault_for(host).await.ok_or_else(unavailable)?;
        for attempt in 0..TRIES {
            let question = account_question(backup_intro.filter(|_| attempt == 0));
            let typed = read_words(&question).await.map_err(|_| unavailable())?;
            let Typed::Words(words) = typed else {
                return Err(self.stopped());
            };
            match vault.tell(None, Some(words)).await {
                Reply::Accepted => return Ok(()),
                Reply::Wrong => eprintln!("{WRONG}"),
                Reply::Refused(code) => return Err(refusal(code)),
            }
        }
        Err(Refusal::new("recovery_key_wrong", STOPPED))
    }

    async fn ask_earlier(
        &self,
        host: &Local,
        run: &str,
        id: Option<&str>,
    ) -> Result<Earlier, Refusal> {
        let vault = vault_for(host).await.ok_or_else(unavailable)?;
        let mut tries = 0;
        while tries < TRIES {
            let question = [&*opens_with(id), EARLIER_QUESTION];
            let words = match read_words(&question).await.map_err(|_| unavailable())? {
                Typed::Words(words) => Some(words),
                Typed::Nothing => match goes_on_without().await.map_err(|_| unavailable())? {
                    Some(true) => None,
                    Some(false) => continue,
                    None => return Err(self.stopped()),
                },
                Typed::Stopped => return Err(self.stopped()),
            };
            let accepted = match &words {
                Some(_) => Earlier::Words,
                None => Earlier::Skipped,
            };
            match vault.tell(Some(run), words).await {
                Reply::Accepted => return Ok(accepted),
                UNAVAILABLE => return Ok(Earlier::Forgotten),
                Reply::Wrong => eprintln!("{EARLIER_UNREADABLE}"),
                Reply::Refused("recovery_other_key") => eprintln!("{}", belongs_to_another(id)),
                Reply::Refused(code) => return Err(refusal(code)),
            }
            tries += 1;
        }
        Err(Refusal::new(EARLIER, EARLIER_STOPPED))
    }
}

pub(super) fn account_question(backup_intro: Option<&str>) -> Vec<&str> {
    match backup_intro {
        Some(intro) => vec![intro, BACKUP_QUESTION],
        None => vec![QUESTION],
    }
}

/// What this command has asked for so far while it follows one run.
pub(super) struct Questions<'a> {
    prompt: &'a Prompt,
    supplied: u8,
    earlier: u8,
    /// Whether the last answer about an earlier key was words that the vault took.
    earlier_words: bool,
    /// Whether the run went on only to let the vault know the question again.
    refreshed: bool,
}

impl<'a> Questions<'a> {
    pub(super) fn new(prompt: &'a Prompt) -> Self {
        Self {
            prompt,
            supplied: 0,
            earlier: 0,
            earlier_words: false,
            refreshed: false,
        }
    }

    pub(super) fn may_ask(&self, key: &Key) -> bool {
        self.prompt.is_terminal()
            && match key {
                // A vault that forgets an accepted key gets one more try in this command.
                Key::Account(_) => self.supplied < 2,
                Key::Earlier { .. } => self.earlier < TRIES,
            }
    }

    /// Ask for the key. After `Ok` the run has to go on.
    pub(super) async fn ask(
        &mut self,
        host: &Local,
        run: &str,
        key: Key,
        ending: Option<String>,
    ) -> Result<(), Refusal> {
        let (reason, id) = match key {
            Key::Account(reason) => {
                self.prompt
                    .supply_with_ending(host, reason, ending, None)
                    .await?;
                self.supplied += 1;
                return Ok(());
            }
            Key::Earlier { reason, id } => (reason, id),
        };
        if self.earlier_words && id.is_none() {
            eprintln!("{EARLIER_DIDNT_OPEN}");
        }
        let id = id.as_deref();
        let answer = self
            .prompt
            .supply_earlier(host, run, reason, id, ending)
            .await?;
        self.earlier_words = matches!(answer, Earlier::Words);
        if matches!(answer, Earlier::Forgotten) {
            if self.refreshed {
                return Err(unavailable());
            }
            self.refreshed = true;
            eprintln!("{EARLIER_AGAIN}");
        } else {
            self.refreshed = false;
            self.earlier += 1;
        }
        Ok(())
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

fn paste(words: &mut Secret, text: &str) -> bool {
    for (index, line) in text.split(['\r', '\n']).enumerate() {
        if (index != 0 && !words.push_str(" ")) || !words.push_str(line) {
            return false;
        }
    }
    true
}

fn finish_line(mut words: Secret) -> Secret {
    // The vault accepts a recovery key with or without a final newline.
    let _ = words.push_str("\n");
    words
}

async fn next_event() -> io::Result<Event> {
    while !event::poll(Duration::ZERO)? {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    event::read()
}

/// Whether the person goes on without the sign-ins and keys. `None` if they stop.
async fn goes_on_without() -> io::Result<Option<bool>> {
    // Enough for "yes" and one letter that makes it something else. Recovery words that
    // are typed or pasted here by mistake must not end up on the screen.
    const MOST: usize = 4;
    let _hidden = Hidden::enter()?;
    let mut out = io::stderr();
    write!(out, "{EARLIER_SKIP}")?;
    out.flush()?;
    let mut answer = String::new();
    loop {
        if let Event::Key(key) = next_event().await? {
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                _ if key.kind == KeyEventKind::Release => (),
                KeyCode::Char('c' | 'd' | 'z') if control => {
                    hidden_line("")?;
                    return Ok(None);
                }
                KeyCode::Enter => break,
                KeyCode::Char('j') if control => break,
                KeyCode::Backspace => {
                    if answer.pop().is_some() {
                        write!(out, "\u{8} \u{8}")?;
                    }
                }
                KeyCode::Char(ch) if ch.is_ascii_graphic() && !control && answer.len() < MOST => {
                    answer.push(ch);
                    write!(out, "{ch}")?;
                }
                _ => (),
            }
            out.flush()?;
        }
        tokio::task::yield_now().await;
    }
    hidden_line("")?;
    Ok(Some(matches!(&*answer.to_ascii_lowercase(), "y" | "yes")))
}

enum Typed {
    Words(Secret),
    /// Enter on an empty line.
    Nothing,
    Stopped,
}

async fn read_words(question: &[&str]) -> io::Result<Typed> {
    let _hidden = Hidden::enter()?;
    for line in question {
        hidden_line(line)?;
    }
    // Leave room for the line ending without moving the secret to a new buffer.
    let mut words = Secret::with_capacity(MAX_BYTES);
    let mut continued_at = 0;
    let mut over_limit = false;
    loop {
        let fits = match next_event().await? {
            Event::Paste(text) => paste(&mut words, Secret::new(text).as_str()),
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('c' | 'd' | 'z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(Typed::Stopped)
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
                        return Ok(Typed::Nothing);
                    }
                    if count > WORDS
                        && words.as_str()[continued_at..].split_whitespace().count() == WORDS
                    {
                        // A complete line can replace a short one instead of continuing it.
                        words.keep_from(continued_at);
                        count = WORDS;
                    }
                    if count == WORDS {
                        return Ok(Typed::Words(finish_line(words)));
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
        submit(program, &[], &env, Some(Secret::new(WORDS.into())), LIMIT)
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

    #[tokio::test]
    async fn recorded_earlier_key_answers_are_understood() {
        #[derive(Deserialize)]
        struct Case {
            case: String,
            exit: i32,
            stdout: String,
        }
        const ID: &str = "aec4dddd678f50f442f2948f835c09d8";
        let cases: Vec<Case> = serde_json::from_str(include_str!(
            "../../tests/fixtures/restore-key-earlier-v1/cases.json"
        ))
        .unwrap();
        assert_eq!(cases.len(), 6);
        let root = tempfile::tempdir().unwrap();
        let program = helper(
            root.path(),
            "/bin/cat >/dev/null; printf '%s' \"$REPLY\"; exit \"$EXIT\"",
        );
        for case in cases {
            let reply = match case.case.as_str() {
                "accepted_second_key" | "skip" => Some(Reply::Accepted),
                "wrong_second_key" => Some(Reply::Refused("recovery_other_key")),
                _ => None,
            };
            if let Some(reply) = reply {
                assert_eq!(
                    says(&program, &case.stdout, case.exit),
                    reply,
                    "{}",
                    case.case
                );
                continue;
            }
            let mut args = vec![root.path().into(), "--run".into(), "rr_1".into()];
            if case.exit != 0 {
                args.push("--check".into());
            }
            args.push("--json".into());
            let env = vec![
                ("REPLY".into(), case.stdout.clone()),
                ("EXIT".into(), case.exit.to_string()),
            ];
            let stop = std::future::pending();
            let answer = program::invoke_until(program.clone(), args, env, stop)
                .await
                .unwrap();
            let id = match case.case.as_str() {
                "nothing_after_skip" => {
                    assert_eq!(answer.todo.len(), 1);
                    assert_eq!(answer.todo[0].code, "restore_earlier_recovery_key");
                    continue;
                }
                "earlier_with_id" => Some(ID),
                "earlier_without_id" => None,
                other => panic!("unknown case {other}"),
            };
            let rows: Vec<Cause> = serde_json::from_value(answer.extra["causes"].clone()).unwrap();
            assert!(!needed(&rows[0].code), "it isn't the account's key");
            assert_eq!(opens_with(id), answer.sentence);
            let Some(Key::Earlier { reason, id: asked }) = Key::earlier(&rows[0], rows.clone())
            else {
                panic!("{} asks for the earlier key", case.case);
            };
            assert_eq!(asked.as_deref(), id);
            assert_eq!(reason.causes, rows);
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
                &[],
                Some(Secret::new(WORDS.into())),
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
