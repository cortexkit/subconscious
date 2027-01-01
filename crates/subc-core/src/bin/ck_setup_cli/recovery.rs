use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ck_ui::setup::Question;
use serde::Deserialize;
use serde_json::{json, Value};
use subc_core::setup::{
    callosum,
    left_over::{LeftOver, RecoveryKey, MAKE_RECOVERY_KEY},
    presentation,
    vault_password::{has_password, WITHOUT_RECOVERY_KEY},
    ModuleControl, SetupComputer,
};

use presentation::{SetupEvent, SetupSession};

use super::super::vault_lock;

mod from_other_computer;

const LATER: &str = "No recovery key is kept on this computer. Run \"ck auth recovery-key create\" in a terminal to make one.";
const IMPORT_LATER: &str = "Run \"ck auth recovery-key import --expect-id <id>\" in a terminal to bring the key to this computer. Get the ID by running \"ck auth status\" on your other computer.";
const WAITING: &str = "Checking whether your other computer keeps a recovery key.";
const VAULT_STARTS: &str = "Waiting until the Credential Vault is ready.";
/// The same words without the app, where Alfonso isn't.
const UNHEARD_IN_A_TERMINAL: &str = "Your other computer hasn't said yet whether it keeps a recovery key. Look again later with \"ck auth status\".";
const UNHEARD: &str = "Your other computer hasn't said yet whether it keeps a recovery key. Look again later: in Alfonso under Sign-ins & keys, or with \"ck auth status\".";
const PENDING: &str =
    "The vault has an unfinished recovery key change; run \"ck auth status\" to see it.";
const CONFLICT: &str =
    "Your computers keep different recovery keys; run \"ck auth status\" on each to see which.";
const NEEDS_TERMINAL: &str = "Run the recovery key command in a terminal.";
const ACKNOWLEDGE: &str = "Press Enter when you've written them down.";
const CHOOSE_PASSWORD: &str = "Choose a password with at least 12 characters for this file and type it twice. Without the password, nobody can open the file.";
const FILE_LATER_IN_A_TERMINAL: &str =
    "No recovery key was made. Make one later with \"ck auth recovery-key create --to <file>\".";
const FILE_LATER: &str = "No recovery key was made. Make one later in Alfonso under Sign-ins & keys, or with \"ck auth recovery-key create --to <file>\".";
/// `ck auth` ends with this code when the two passwords differ or are too short.
const PASSWORD_REFUSED: i32 = 25;
const PASSWORD_TRIES: usize = 3;
/// The codes with which it refuses the file or the password, before it makes a key.
const FILE_REFUSED: std::ops::RangeInclusive<i32> = 22..=PASSWORD_REFUSED;
const FILE_NAME: &str = "CortexKit recovery key.ckrecovery";
const CLEAR_WORDS: &str = "\x1b[3J\x1b[2J\x1b[H";

#[derive(Debug, Deserialize)]
struct Status {
    recovery_key_id: KeyId,
    recovery_change_pending: bool,
    fleet_recovery_key_id: KeyId,
    fleet_recovery_key_conflict: bool,
    /// Every paired computer has said whether it keeps a recovery key, so no
    /// ID means that none does. An older vault leaves this out.
    #[serde(default)]
    fleet_recovery_key_known: bool,
    #[serde(default)]
    recovery_transfer_supported: bool,
}

// Unlike an Option field, this requires the member to be present even when null.
#[derive(Debug, Deserialize)]
struct KeyId(#[serde(deserialize_with = "decode_id")] Option<String>);

fn decode_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let id = Option::<String>::deserialize(input)?;
    if id
        .as_ref()
        .is_some_and(|id| id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(serde::de::Error::custom(
            "expected a 32-digit hexadecimal key id",
        ));
    }
    Ok(id)
}

#[derive(Debug, PartialEq, Eq)]
enum Decision<'a> {
    Kept,
    Pending {
        kept: bool,
    },
    Conflict,
    Create,
    Import(&'a str),
    CreateLater,
    ImportLater,
    /// Another computer may keep a key and hasn't said so yet.
    Unheard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Membership {
    First,
    Fleet,
    Unknown,
}

fn membership(devices: Option<&Value>, existing_vault: bool) -> Membership {
    if let Some(reply) = devices {
        let body = reply.get("result").unwrap_or(reply);
        let hub = callosum::hub(reply);
        let other_computer = callosum::has_other_computer(reply);
        if hub == Ok(callosum::Hub::Other)
            || other_computer == Ok(true)
            || body.get("unpaired_hub").is_some_and(|hub| !hub.is_null())
        {
            return Membership::Fleet;
        }
        if hub.is_ok() && other_computer == Ok(false) {
            return Membership::First;
        }
    }
    if existing_vault {
        Membership::Unknown
    } else {
        Membership::First
    }
}

/// `answer` is what the person said on the "Your computers" page of this run.
/// It counts where this computer can't tell, for example while Connected
/// Devices isn't installed yet.
fn with_answer(membership: Membership, answer: Option<SetupComputer>) -> Membership {
    match (membership, answer) {
        (Membership::Unknown, Some(SetupComputer::First)) => Membership::First,
        (Membership::Unknown, Some(SetupComputer::Additional)) => Membership::Fleet,
        (known, _) => known,
    }
}

/// What the person said about their computers in an earlier run, as far as it is kept:
/// only that this one joins others.
fn answer_of_an_earlier_run() -> Option<SetupComputer> {
    subc_core::setup::joins_other_computers().then_some(SetupComputer::Additional)
}

fn status_membership(status: Option<&Status>, membership: Membership) -> Membership {
    if status.is_some_and(|status| {
        status.fleet_recovery_key_id.0.is_some() || status.fleet_recovery_key_conflict
    }) {
        Membership::Fleet
    } else {
        membership
    }
}

fn awaiting_fleet_key(status: &Status) -> bool {
    status.recovery_key_id.0.is_none()
        && !status.recovery_change_pending
        && status.fleet_recovery_key_id.0.is_none()
        && !status.fleet_recovery_key_conflict
        && !status.fleet_recovery_key_known
}

fn decide(status: Option<&Status>, may_ask: bool, membership: Membership) -> Decision<'_> {
    let membership = status_membership(status, membership);
    let later = match membership {
        Membership::Fleet => Decision::ImportLater,
        // Most people have one computer, and there the way to another one's key leads
        // nowhere.
        Membership::First | Membership::Unknown => Decision::CreateLater,
    };
    let Some(status) = status else {
        return later;
    };
    let kept = status.recovery_key_id.0.is_some();
    if status.recovery_change_pending {
        return Decision::Pending { kept };
    }
    if kept {
        return Decision::Kept;
    }
    if status.fleet_recovery_key_conflict {
        return Decision::Conflict;
    }
    match status.fleet_recovery_key_id.0.as_deref() {
        Some(id) if may_ask => Decision::Import(id),
        Some(_) => Decision::ImportLater,
        // Nobody has a key: this computer is like a first one.
        None if membership == Membership::First || status.fleet_recovery_key_known => {
            if may_ask {
                Decision::Create
            } else {
                Decision::CreateLater
            }
        }
        // The commands for another computer's key would lead nowhere if there is none.
        None if membership == Membership::Fleet => Decision::Unheard,
        // Nobody is asked here, because a second key would be worse than none.
        None => Decision::CreateLater,
    }
}

const FLEET_TRIES: usize = 6;
const FLEET_PAUSE: Duration = Duration::from_secs(5);

fn retry_fleet_status(mut status: Status, mut read: impl FnMut(bool) -> Option<Status>) -> Status {
    for attempt in 1..FLEET_TRIES {
        if !awaiting_fleet_key(&status) {
            break;
        }
        if let Some(next) = read(attempt == 1) {
            status = next;
        }
    }
    status
}

const VAULT_PAUSE: Duration = Duration::from_secs(2);

/// Whether the vault can take a recovery key now. While the other parts of a new
/// installation start, the vault says for some seconds that it works with a
/// problem, so this waits for "ok". When the problem stays, the question comes
/// anyway: such a vault works, and `ck auth recovery-key` says itself what it
/// can't do. `wait` says whether there is time for another look.
fn vault_takes_a_key(
    mut health: impl FnMut() -> Result<Option<String>, String>,
    mut wait: impl FnMut() -> bool,
) -> Result<bool, String> {
    let mut last = health()?;
    while last.as_deref() != Some("ok") && wait() {
        last = health()?;
    }
    Ok(works(last.as_deref()))
}

/// Whether a vault with this health does its work. A vault can say "degraded"
/// for good, for example because one login needs signing in again.
fn works(health: Option<&str>) -> bool {
    matches!(health, Some("ok" | "degraded"))
}

/// A closed vault can say "degraded", too. Its lock reason takes precedence.
fn open_vault_health(report: &Value) -> Result<Option<String>, String> {
    match vault_lock::state_in(report) {
        Some(vault_lock::Vault::PasswordNeeded) => {
            Err(subc_core::setup::left_over::VAULT_LOCKED.into())
        }
        Some(vault_lock::Vault::Closed(summary)) => Err(summary),
        _ => Ok(report["status"].as_str().map(str::to_owned)),
    }
}

/// Whether the vault works again after its restart. It says for some seconds that
/// it has a problem while it starts. A problem that stays, for example a login
/// that has to be renewed, doesn't keep Setup from going on: the vault works. A
/// vault that stays closed ends the wait with its own reason.
fn works_again(
    mut health: impl FnMut() -> Result<Option<String>, String>,
    elapsed: impl Fn() -> Duration,
    mut pause: impl FnMut(),
) -> Result<bool, String> {
    loop {
        let now = health();
        let stays = elapsed() >= PROBLEM_STAYS;
        match now.as_ref().map(Option::as_deref) {
            Ok(Some("ok")) => return Ok(true),
            Ok(Some("degraded")) if stays => return Ok(true),
            Err(_) if stays => return now.map(|_| false),
            _ if elapsed() >= HEALTH_TIMEOUT => return Ok(false),
            _ => pause(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Summary {
    Created,
    /// The new key is in a file that a password protects.
    Saved,
    Imported,
    Kept,
    NotNow,
    NotSetUp,
    Pending {
        kept: bool,
    },
    WaitingForApproval(DateTime<Utc>),
    Conflict,
}

impl Summary {
    fn line(self) -> &'static str {
        match self {
            Self::Created => "Recovery key: created",
            Self::Saved => "Recovery key: saved in a protected file",
            Self::Imported => "Recovery key: imported",
            Self::Kept => "Recovery key: kept already",
            Self::NotNow => "Recovery key: not now",
            Self::NotSetUp | Self::Conflict => "Recovery key: not set up",
            Self::Pending { kept: true } => "Recovery key: kept already",
            Self::Pending { kept: false } => "Recovery key: not set up",
            Self::WaitingForApproval(_) => "Recovery key: waiting for your yes",
        }
    }

    /// Whether this computer ends up with a recovery key.
    fn has_key(self) -> bool {
        match self {
            Self::Created | Self::Saved | Self::Imported | Self::Kept => true,
            Self::Pending { kept } => kept,
            Self::NotNow | Self::NotSetUp | Self::WaitingForApproval(_) | Self::Conflict => false,
        }
    }

    fn stream_note(self) -> SetupEvent {
        let (kind, line) = match self {
            Self::Created | Self::Saved | Self::Imported | Self::Kept => {
                ("text", self.line().into())
            }
            Self::NotNow | Self::NotSetUp | Self::WaitingForApproval(_) => (
                "recovery_key",
                format!("Recovery key: not set up yet. {MAKE_RECOVERY_KEY}"),
            ),
            Self::Pending { .. } => (
                "recovery_key",
                LeftOver::RecoveryKey(RecoveryKey::ChangePending).text(),
            ),
            Self::Conflict => (
                "recovery_key",
                LeftOver::RecoveryKey(RecoveryKey::Conflict).text(),
            ),
        };
        SetupEvent::StreamNote {
            kind,
            line,
            lines: Vec::new(),
        }
    }
}

/// The last page's line where a password locks the vault and nothing else opens
/// it: for the terminal and for the stream.
fn with_warning(summary: Summary) -> (SetupEvent, SetupEvent) {
    let mut stream = summary.stream_note();
    if let SetupEvent::StreamNote { line, .. } = &mut stream {
        line.push(' ');
        line.push_str(WITHOUT_RECOVERY_KEY);
    }
    let line = format!("{}. {WITHOUT_RECOVERY_KEY}", summary.line());
    (SetupEvent::SummaryNote { line }, stream)
}

fn vault_intro(own_apps_only: bool) -> Question {
    if own_apps_only {
        return Question::paragraphs(
            "Your Credential Vault",
            &[
                "CortexKit keeps keys in one encrypted vault on this computer, for example the key of a search service.",
                "OpenCode and Pi keep their own sign-ins, as before.",
                "If you use Alfonso one day, your AI subscriptions and website logins go here, too.",
            ],
            &["Continue"],
        );
    }
    Question::paragraphs(
        "Your Credential Vault",
        &[
            "CortexKit keeps your AI subscriptions, API keys, website logins and other secrets in one encrypted vault on this computer. It works like a password manager, built for Fonsos.",
            "Your Fonsos use these secrets without ever seeing them. The vault gives each Fonso only what you allowed, signs in and refreshes logins for it, and signs or unlocks with keys that never leave the vault. You approve new access from your phone or this computer, and the vault keeps a tamper-evident log of every change and approval.",
        ],
        &["Continue"],
    )
}

/// `passkeys` is true on macOS, where the app can keep the key as a passkey file.
/// `password` is true where a password locks the vault. Nothing but this key helps
/// somebody who forgets it, so the page says that right above the choices.
fn recovery_question(passkeys: bool, password: bool, own_apps_only: bool) -> Question {
    let later = if own_apps_only {
        "Not now? Skip this step and make your recovery key later with ck auth recovery-key create."
    } else {
        "Not now? Skip this step and make your recovery key later, in the Alfonso app (Sign-ins & keys) or with ck auth recovery-key create."
    };
    let later = if passkeys {
        format!("{later} The app can also keep it as a passkey file that opens with Face ID or Touch ID, which you can save in iCloud Drive.")
    } else {
        later.to_owned()
    };
    let mut text = vec![
        if password {
            "The vault is locked with a key kept on this computer. If that key is lost or you forget your password, your recovery key is the only way to open your vault again."
        } else {
            "The vault is locked with a key kept on this computer. If that key is lost, your recovery key is the only way to open your vault again."
        },
        "Your recovery key is 24 words that you write on paper, or a file with a password that you choose. Keep it somewhere safe. Anyone who has the words, or the file and its password, can open your vault, and nobody, CortexKit included, can show them again or reset them for you.",
        &later,
    ];
    if password {
        text.push(WITHOUT_RECOVERY_KEY);
    }
    Question::paragraphs(
        "Your recovery key",
        &text,
        &[
            "Show my recovery key",
            "Save a protected file",
            "Skip for now",
        ],
    )
}

/// `failed` says why the key couldn't be fetched. It stands in the question itself: the
/// full screen covers what the vault's own command printed.
fn import_question(transfer: bool, failed: Option<&str>) -> Question {
    let manual = [
        "Type the 24 words",
        "Use the password-protected file",
        "Not now",
    ];
    let mut choices = Vec::new();
    if transfer {
        choices.push(match failed {
            None => "Get it from your other computer",
            Some(_) => "Try again to get it from your other computer",
        });
    }
    choices.extend(manual);
    Question::new(
        "Recovery key",
        &[failed
            .unwrap_or("Your other computer keeps a recovery key. Bring it to this computer now?")],
        &choices,
    )
}

/// How the person keeps a new recovery key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewKey {
    Words,
    File,
}

fn offer_create<T, E>(
    password: bool,
    own_apps_only: bool,
    mut ask: impl FnMut(Question) -> Result<Option<usize>, E>,
    create: impl FnOnce(NewKey) -> Result<T, E>,
) -> Result<Option<T>, E> {
    if ask(vault_intro(own_apps_only))? != Some(0) {
        return Ok(None);
    }
    match ask(recovery_question(
        cfg!(target_os = "macos") && !own_apps_only,
        password,
        own_apps_only,
    ))? {
        Some(0) => create(NewKey::Words).map(Some),
        Some(1) => create(NewKey::File).map(Some),
        _ => Ok(None),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action<'a> {
    Create,
    /// Make a key and save it in this new file. The vault asks for the password.
    CreateFile(&'a Path),
    Import(&'a str, Option<PathBuf>),
}

#[derive(Debug, PartialEq, Eq)]
enum Exit {
    Success,
    Refused(i32),
    Interrupted,
}

trait Runner {
    fn set_running(&mut self, running: bool) -> Result<(), String>;
    /// Whether the person could be asked something before the vault starts, so
    /// that the question would land between the recovery words.
    fn start_may_ask(&mut self) -> bool;
    fn wait_healthy(&mut self) -> Result<(), String>;
    fn clear_words(&mut self) -> io::Result<()>;
    fn command(&mut self, args: &[&OsStr]) -> io::Result<Exit>;
    fn acknowledge(&mut self) -> io::Result<Exit>;
    fn interrupted(&mut self) -> bool;
    fn notice(&mut self, line: &str);
    /// Whether the person can be sent to Alfonso.
    fn alfonso(&self) -> bool;
}

struct Restart<'a, R: Runner> {
    runner: &'a mut R,
    /// How the start ended, once there was one.
    started: Option<Result<(), String>>,
    finished: bool,
}

impl<R: Runner> Restart<'_, R> {
    /// Start the vault, but only once. Says nothing on the terminal.
    fn start(&mut self) {
        if self.started.is_none() {
            let started = self.runner.set_running(true).map_err(|error| {
                format!("Could not start the Credential Vault again: {error}. Run \"ck module start claustrum\" to try again.")
            });
            self.started = Some(started);
        }
    }

    /// Start the vault unless that was done already, and wait until it works.
    fn finish(&mut self) -> Result<(), String> {
        self.finished = true;
        self.start();
        self.started.take().unwrap_or(Ok(()))?;
        self.runner.wait_healthy()
    }
}

impl<R: Runner> Drop for Restart<'_, R> {
    fn drop(&mut self) {
        if !self.finished {
            if let Err(error) = self.finish() {
                self.runner.notice(&error);
            }
        }
    }
}

struct Attempt {
    summary: Summary,
    interrupted: bool,
    restart_error: Option<String>,
}

fn execute(runner: &mut impl Runner, action: Action<'_>) -> Attempt {
    // A lost stop reply does not tell us whether the vault is still running.
    let mut restart = Restart {
        runner,
        started: None,
        finished: false,
    };
    let (summary, interrupted) = match restart.runner.set_running(false) {
        Ok(()) if restart.runner.interrupted() => (Summary::NotSetUp, true),
        Ok(()) => run_action(&mut restart, action),
        Err(error) => {
            restart
                .runner
                .notice(&format!("Could not stop the Credential Vault: {error}"));
            (Summary::NotSetUp, false)
        }
    };
    let restart_error = restart.finish().err();
    Attempt {
        summary,
        interrupted: interrupted || restart.runner.interrupted(),
        restart_error,
    }
}

fn run_action<R: Runner>(restart: &mut Restart<'_, R>, action: Action<'_>) -> (Summary, bool) {
    let runner = &mut *restart.runner;
    let key_cmd = OsStr::new("recovery-key");
    match action {
        Action::Create => {
            match report(runner, |r| {
                // The vault prints the words itself. Start on an empty screen,
                // so they never sit under earlier shell history.
                r.clear_words()?;
                r.command(&[key_cmd, OsStr::new("create")])
            }) {
                Exit::Success => {}
                Exit::Refused(11) => return (Summary::Kept, false),
                Exit::Interrupted => return (Summary::NotSetUp, true),
                Exit::Refused(_) => return (Summary::NotSetUp, false),
            }
            // The words are on the screen, and the vault isn't needed stopped any
            // more. A person can close the window now, which ends this program at
            // once. A start that failed is told after the words are gone.
            if !runner.start_may_ask() {
                restart.start();
            }
            (
                Summary::Created,
                report(restart.runner, Runner::acknowledge) == Exit::Interrupted,
            )
        }
        Action::CreateFile(path) => {
            let args = [
                key_cmd,
                OsStr::new("create"),
                OsStr::new("--to"),
                path.as_os_str(),
            ];
            runner.notice(CHOOSE_PASSWORD);
            let mut tries = 1;
            loop {
                let exit = report(runner, |r| r.command(&args));
                match exit {
                    // Asking again here is quicker than stopping the vault once more.
                    Exit::Refused(PASSWORD_REFUSED) if tries < PASSWORD_TRIES => tries += 1,
                    Exit::Success => return (Summary::Saved, false),
                    Exit::Refused(11) => return (Summary::Kept, false),
                    Exit::Interrupted => return (Summary::NotSetUp, true),
                    // After another failure the key may be there, and the vault says so.
                    Exit::Refused(code) => {
                        if FILE_REFUSED.contains(&code) {
                            runner.notice(if runner.alfonso() {
                                FILE_LATER
                            } else {
                                FILE_LATER_IN_A_TERMINAL
                            });
                        }
                        return (Summary::NotSetUp, false);
                    }
                }
            }
        }
        Action::Import(id, file) => {
            let mut args = vec![
                key_cmd,
                OsStr::new("import"),
                OsStr::new("--expect-id"),
                OsStr::new(id),
            ];
            if let Some(path) = &file {
                args.extend([OsStr::new("--recovery-file"), path.as_os_str()]);
            }
            match report(runner, |r| r.command(&args)) {
                Exit::Success => (Summary::Imported, false),
                Exit::Interrupted => (Summary::NotSetUp, true),
                Exit::Refused(_) => (Summary::NotSetUp, false),
            }
        }
    }
}

fn report<R: Runner>(runner: &mut R, run: impl FnOnce(&mut R) -> io::Result<Exit>) -> Exit {
    match run(runner) {
        Ok(exit) => {
            if let Exit::Refused(code) = exit {
                if let Some(line) = refusal_message(code) {
                    runner.notice(line);
                }
            }
            exit
        }
        Err(error) => {
            runner.notice(&format!("Could not finish the recovery key step: {error}"));
            Exit::Refused(1)
        }
    }
}

fn refusal_message(code: i32) -> Option<&'static str> {
    match code {
        10 => Some(NEEDS_TERMINAL),
        11 => Some("This computer already keeps a recovery key."),
        22 => Some("There is a file with this name already. It wasn't changed."),
        23 => Some("The file can't be in the vault's own folder."),
        24 => Some("The file can't be saved in this place."),
        PASSWORD_REFUSED => Some("The two passwords weren't the same, or they had fewer than 12 characters."),
        15 => Some("That recovery key does not match the key your other computer keeps. Nothing was imported."),
        26 => Some(PENDING),
        _ => None,
    }
}

const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
const PROBLEM_STAYS: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(super) struct Offer<'a> {
    session: &'a SetupSession,
    program: &'a Path,
    connection: Option<&'a Path>,
    control: Option<ModuleControl>,
    may_ask: bool,
    own_apps_only: bool,
    /// Alfonso is on this computer, or this run installs it.
    alfonso: bool,
    pub(super) interrupted: bool,
}

impl<'a> Offer<'a> {
    pub(super) fn new(
        session: &'a SetupSession,
        program: &'a Path,
        connection: Option<&'a Path>,
        control: Option<ModuleControl>,
        may_ask: bool,
        own_apps_only: bool,
        alfonso: bool,
    ) -> Self {
        Self {
            session,
            program,
            connection,
            control,
            may_ask,
            own_apps_only,
            alfonso,
            interrupted: false,
        }
    }

    pub(super) fn note_only(&self, installed: bool) {
        if !installed || !self.note_if_closed() {
            self.summarize(self.status_note(installed));
        }
    }

    fn status_note(&self, installed: bool) -> Summary {
        let status = installed.then(|| self.status()).flatten();
        let membership = with_answer(
            self.current_membership(status.as_ref(), installed),
            answer_of_an_earlier_run(),
        );
        self.report_decision(decide(status.as_ref(), false, membership), membership)
    }

    pub(super) fn at_vault_boundary(
        &mut self,
        existing: bool,
        answer: Option<SetupComputer>,
    ) -> Result<bool, String> {
        let joining = answer == Some(SetupComputer::Additional);
        if !existing && joining {
            return Ok(false);
        }
        if self.note_if_closed() {
            return Ok(true);
        }
        let status = self.status();
        let known = self.current_membership(status.as_ref(), existing);
        if joining && known != Membership::Fleet {
            return Ok(false);
        }
        let membership = with_answer(known, answer.or_else(answer_of_an_earlier_run));
        self.run_with_status(status, membership, true)?;
        Ok(true)
    }

    pub(super) fn after_join(&mut self) -> Result<(), String> {
        if self.note_if_closed() {
            return Ok(());
        }
        let status = self.status();
        // The stream leaves sign-in and pairing to the app. Do not wait for
        // a key ID to appear as a result of a join that setup did not run.
        self.run_with_status(status, Membership::Fleet, self.session.stream().is_none())
    }

    fn run_with_status(
        &mut self,
        mut status: Option<Status>,
        membership: Membership,
        wait_for_fleet: bool,
    ) -> Result<(), String> {
        if self.may_ask && membership == Membership::Fleet && wait_for_fleet {
            // Only a running vault that has read the hub knows the other computer's key ID.
            status = status.map(|status| {
                retry_fleet_status(status, |first_retry| {
                    if first_retry {
                        self.session.important(WAITING);
                    }
                    std::thread::sleep(FLEET_PAUSE);
                    self.status()
                })
            });
        }
        let summary = match decide(status.as_ref(), self.may_ask, membership) {
            Decision::Create if self.session.stream().is_some() => Some(Summary::NotSetUp),
            Decision::Create => self.ask_if_healthy(None, membership, false)?,
            Decision::Import(id) => self.ask_if_healthy(
                Some(id),
                membership,
                status
                    .as_ref()
                    .is_some_and(|s| s.recovery_transfer_supported),
            )?,
            decision => Some(self.report_decision(decision, membership)),
        };
        if let Some(summary) = summary {
            self.summarize_run(summary);
        }
        Ok(())
    }

    fn report_decision(&self, decision: Decision<'_>, membership: Membership) -> Summary {
        match decision {
            Decision::Kept => Summary::Kept,
            Decision::Pending { kept } => {
                self.important(PENDING);
                if !kept && !self.may_ask {
                    self.important(later_line(membership));
                }
                Summary::Pending { kept }
            }
            Decision::Conflict => {
                self.important(CONFLICT);
                if !self.may_ask {
                    self.important(IMPORT_LATER);
                }
                Summary::Conflict
            }
            Decision::CreateLater | Decision::ImportLater | Decision::Unheard => {
                self.important(how_later(&decision, self.alfonso));
                Summary::NotSetUp
            }
            Decision::Create | Decision::Import(_) => unreachable!("interactive recovery decision"),
        }
    }

    fn important(&self, line: &str) {
        presentation::emit_with_stream(
            SetupEvent::Notice { line: line.into() },
            SetupEvent::Log { line: line.into() },
        );
    }

    /// The last page's line about the recovery key, after a run that could have
    /// made one.
    fn summarize_run(&self, summary: Summary) {
        if summary.has_key() || !self.vault_has_password() {
            self.summarize(summary);
        } else {
            let (terminal, stream) = with_warning(summary);
            presentation::emit_with_stream(terminal, stream);
        }
        if let Summary::WaitingForApproval(expires) = summary {
            presentation::emit(SetupEvent::SummaryNote {
                line: from_other_computer::approval_deadline(expires, self.alfonso),
            });
        }
    }

    /// Whether a password locks the vault. Only Linux has such vaults.
    fn vault_has_password(&self) -> bool {
        cfg!(target_os = "linux")
            && has_password(
                self.read(&["auth", "key", "status", "--json"], STATUS_TIMEOUT)
                    .and_then(|answer| serde_json::from_slice(&answer).ok())
                    .as_ref(),
            )
    }

    fn summarize(&self, summary: Summary) {
        presentation::emit_with_stream(
            SetupEvent::SummaryNote {
                line: summary.line().into(),
            },
            summary.stream_note(),
        );
    }

    fn status(&self) -> Option<Status> {
        serde_json::from_slice(&self.read(&["auth", "status", "--json"], STATUS_TIMEOUT)?).ok()
    }

    fn current_membership(&self, status: Option<&Status>, existing: bool) -> Membership {
        if status_membership(status, Membership::Unknown) == Membership::Fleet {
            return Membership::Fleet;
        }
        if !existing {
            return Membership::First;
        }
        membership(self.devices_report().as_ref(), existing)
    }

    fn devices_report(&self) -> Option<Value> {
        bounded(Duration::from_secs(5), read_devices(self.connection)).flatten()
    }

    fn note_if_closed(&self) -> bool {
        match self.health(STATUS_TIMEOUT) {
            Err(summary) => {
                presentation::emit(SetupEvent::SummaryNote { line: summary });
                true
            }
            Ok(_) => false,
        }
    }

    /// The health of the open vault. `ck health` reports a problem with its exit
    /// code, too.
    fn health(&self, timeout: Duration) -> Result<Option<String>, String> {
        let report = self
            .output(&["--json", "health", "claustrum"], timeout)
            .and_then(|output| serde_json::from_slice(&output.stdout).ok());
        report.as_ref().map_or(Ok(None), open_vault_health)
    }

    fn read(&self, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
        let output = self.output(args, timeout)?;
        output.status.success().then_some(output.stdout)
    }

    fn output(&self, args: &[&str], timeout: Duration) -> Option<std::process::Output> {
        let mut command = tokio::process::Command::from(self.ck());
        command.args(args).stdin(Stdio::null()).kill_on_drop(true);
        bounded(timeout, command.output())?.ok()
    }

    fn ck(&self) -> Command {
        // Use ck's dispatcher so only a program that opted in as `ck auth` can receive terminal input.
        let mut command = Command::new(self.program);
        if let Some(path) = self.connection {
            command.env("SUBC_CONNECTION_FILE", path);
        }
        command
    }

    fn ask_if_healthy(
        &mut self,
        id: Option<&str>,
        membership: Membership,
        transfer: bool,
    ) -> Result<Option<Summary>, String> {
        let mut deadline = None;
        let ready = vault_takes_a_key(
            || self.health(STATUS_TIMEOUT),
            || {
                let deadline = *deadline.get_or_insert_with(|| {
                    self.session.important(VAULT_STARTS);
                    std::time::Instant::now() + HEALTH_TIMEOUT
                });
                std::thread::sleep(VAULT_PAUSE);
                std::time::Instant::now() < deadline
            },
        );
        let ready = match ready {
            Ok(ready) => ready,
            Err(summary) => {
                presentation::emit(SetupEvent::SummaryNote { line: summary });
                return Ok(None);
            }
        };
        if !ready {
            self.session
                .important("The Credential Vault is not healthy yet.");
            self.important(later_line(if id.is_some() {
                Membership::Fleet
            } else {
                Membership::First
            }));
            return Ok(Some(Summary::NotSetUp));
        }
        self.ask_and_run(id, membership, transfer).map(Some)
    }

    fn ask_and_run(
        &mut self,
        id: Option<&str>,
        membership: Membership,
        transfer: bool,
    ) -> Result<Summary, String> {
        if let (Some(stream), Some(id)) = (self.session.stream(), id) {
            return self.import_from_stream(stream, id);
        }
        let session = self.session;
        let Some(id) = id else {
            let summary = offer_create(
                self.vault_has_password(),
                self.own_apps_only,
                |question| Self::ask_on_terminal(session, question),
                |kind| {
                    // The person has read a page meanwhile, and another computer may have
                    // told of its key. A second key would be worse than none.
                    let status = self.status();
                    match decide(status.as_ref(), true, membership) {
                        Decision::Create if kind == NewKey::File => self.save_file(),
                        Decision::Create => self.run_on_terminal(None, false),
                        Decision::Import(_) => {
                            self.important(IMPORT_LATER);
                            Ok(Summary::NotSetUp)
                        }
                        changed => Ok(self.report_decision(changed, membership)),
                    }
                },
            )?;
            return Ok(summary.unwrap_or_else(|| {
                session.important(LATER);
                Summary::NotNow
            }));
        };
        self.ask_import(id, transfer)
    }

    fn run_on_terminal(
        &mut self,
        id: Option<&str>,
        use_import_file: bool,
    ) -> Result<Summary, String> {
        self.run_action_on_terminal(|act| {
            let file = if use_import_file {
                let path = read_import_path(&mut io::stdin().lock(), &mut io::stdout().lock())?;
                let Some(path) = path else { return Ok(()) };
                Some(path)
            } else {
                None
            };
            act(match id {
                Some(id) => Action::Import(id, file),
                None => Action::Create,
            })
        })
    }

    fn save_file(&mut self) -> Result<Summary, String> {
        let mut saved = None;
        let summary = self.run_action_on_terminal(|act| {
            let home = std::env::home_dir();
            let (mut input, mut output) = (io::stdin().lock(), io::stdout().lock());
            let path = read_new_path(home.as_deref(), &mut input, &mut output)?;
            // The vault's program and the page after it use the terminal, too.
            drop((input, output));
            let Some(path) = path else { return Ok(()) };
            act(Action::CreateFile(&path))?;
            saved = Some(path);
            Ok(())
        })?;
        match (summary, saved) {
            (Summary::Saved, Some(path)) => self.session.important(&format!(
                "Your recovery key is in {}. Keep a copy of this file somewhere else, too, for example on a USB stick.",
                path.display()
            )),
            (Summary::NotNow, _) => self.session.important(LATER),
            _ => {}
        }
        Ok(summary)
    }

    /// Gives the terminal to `choose`, which asks what is still open and then
    /// names the action. Without one, the person said not now.
    fn run_action_on_terminal(
        &mut self,
        choose: impl FnOnce(&mut dyn FnMut(Action<'_>) -> io::Result<()>) -> io::Result<()>,
    ) -> Result<Summary, String> {
        let mut attempt = None;
        let terminal = self.session.with_terminal(|| {
            choose(&mut |action| {
                let mut runner = TerminalRunner {
                    offer: self,
                    interrupt: listen_for_interrupt()?,
                    was_interrupted: false,
                };
                attempt = Some(execute(&mut runner, action));
                Ok(())
            })
        });
        let terminal = terminal.and_then(|result| result);
        let Some(attempt) = attempt else {
            return if let Err(error) = terminal {
                self.session.important(&format!(
                    "Could not use the terminal for the recovery key: {error}"
                ));
                Ok(Summary::NotSetUp)
            } else {
                Ok(Summary::NotNow)
            };
        };
        self.interrupted = attempt.interrupted;
        if let Some(error) = attempt.restart_error {
            self.summarize_run(attempt.summary);
            self.session.important(&error);
            return Err(error);
        }
        if attempt.interrupted {
            self.summarize_run(attempt.summary);
            self.session.important(
                "Recovery key setup was interrupted. The Credential Vault is running again.",
            );
            return Err("Recovery key setup was interrupted.".into());
        }
        terminal.map_err(|error| error.to_string())?;
        Ok(attempt.summary)
    }

    fn ask_on_terminal(
        session: &SetupSession,
        question: Question,
    ) -> Result<Option<usize>, String> {
        let paragraph_layout = question.uses_paragraph_layout();
        let size = if paragraph_layout {
            crossterm::terminal::size().ok()
        } else {
            None
        };
        let ask_plain = || {
            let (mut input, mut output) = (io::stdin().lock(), io::stdout().lock());
            if paragraph_layout {
                let columns = size.map_or(80, |(columns, _)| columns);
                presentation::ask_paragraph_question(&question, columns, &mut input, &mut output)
            } else {
                presentation::ask_model_download(&question, &mut input, &mut output)
            }
        };
        let result = match session.screen() {
            Some(screen)
                if !paragraph_layout
                    || size.is_some_and(|(columns, rows)| {
                        ck_ui::screens::setup::paragraph_question_fits(&question, columns, rows)
                    }) =>
            {
                return Ok(screen.ask(question))
            }
            Some(_) => session.with_terminal(ask_plain).and_then(|result| result),
            None => ask_plain(),
        };
        session.account_for_answer_line();
        result.map_err(|error| error.to_string())
    }

    fn import_from_stream(
        &mut self,
        stream: &presentation::SetupStream,
        id: &str,
    ) -> Result<Summary, String> {
        let mut body = "Enter the 24 recovery words from your other computer.";
        loop {
            let Some(words) = stream.recovery_words(body) else {
                self.important(IMPORT_LATER);
                return Ok(Summary::NotNow);
            };
            if words.as_ref().len() > 4096
                || words
                    .as_ref()
                    .split(|b| b.is_ascii_whitespace())
                    .filter(|word| !word.is_empty())
                    .count()
                    != 24
            {
                body = "Enter all 24 recovery words and try again.";
                continue;
            }
            let mut runner = StreamRunner {
                offer: self,
                stream,
                words: Some(words),
                refused: None,
            };
            // From the moment the vault can be stopped, Ctrl+C must leave
            // setup alive long enough to finish the terminal runner's restart.
            let stop = stream.defer_stop_for_recovery();
            let attempt = execute(&mut runner, Action::Import(id, None));
            let refused = runner.refused;
            drop(runner);
            self.interrupted = stop.finish() || attempt.interrupted;
            if let Some(error) = attempt.restart_error {
                if self.interrupted {
                    presentation::log(&error);
                    stream.error_with_causes(
                        "vault_restart_failed",
                        "Could not start the Credential Vault again. See the log, then try again.",
                        true,
                        &subc_core::causes::one(
                            subc_core::causes::new(subc_core::causes::setup::VAULT_DID_NOT_RESTART)
                                .with_started("yes"),
                        ),
                    );
                }
                return Err(error);
            }
            if self.interrupted {
                return Err("Recovery key setup was interrupted.".into());
            }
            match refused {
                Some(26) => return Ok(Summary::Pending { kept: false }),
                Some(10 | 11) | None => return Ok(attempt.summary),
                Some(_) => body = "The recovery words couldn't be imported. Check them and try again, or skip this step.",
            }
        }
    }

    fn set_running(&self, running: bool) -> Result<(), String> {
        self.control
            .as_ref()
            .ok_or("Setup could not reach the CortexKit service.")?
            .set_vault_recovery_running(running)
    }

    fn start_may_ask(&self) -> bool {
        self.control
            .as_ref()
            .is_none_or(ModuleControl::vault_start_may_ask)
    }

    fn wait_healthy(&self) -> Result<(), String> {
        let start = std::time::Instant::now();
        let works = works_again(
            || self.health(STATUS_TIMEOUT),
            || start.elapsed(),
            || std::thread::sleep(POLL_INTERVAL),
        )?;
        if works {
            return Ok(());
        }
        Err("The Credential Vault did not report healthy within 60 seconds. Run \"ck health claustrum\" to check it.".into())
    }
}

async fn read_devices(connection: Option<&Path>) -> Option<Value> {
    use super::super::{discover_connection_file, open_management, CkClient};

    let mut client = CkClient::connect(discover_connection_file(connection).ok()?)
        .await
        .ok()?;
    let route = open_management(&mut client, callosum::MODULE, "setup-recovery")
        .await
        .ok()?;
    let result = client
        .route_request_value(
            route,
            json!({"method": callosum::DEVICES_READ, "params": {}}),
        )
        .await;
    client.route_goodbye(route).await;
    result.ok()
}

/// Why this computer has no finished recovery key, or `None` if it has one or
/// nobody can tell. `program` is the vault's own, and the vault must run and be
/// open: without it, the program looks for the vault's key itself, for which the
/// system could open a window. Dropping the future ends the program.
pub(in super::super) async fn what_is_missing(
    program: &Path,
    connection: &Path,
) -> Option<RecoveryKey> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(["status", "--json"])
        .env("SUBC_CONNECTION_FILE", connection)
        .env_remove(subc_client_rs::terminal_confirm::AGENT_ENV)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = command.output().await.ok()?;
    let status: Status = output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())
        .flatten()?;
    if status.recovery_key_id.0.is_some() && !status.recovery_change_pending {
        return None;
    }
    // It only decides which command the terminal names.
    let devices = tokio::time::timeout(Duration::from_millis(500), read_devices(Some(connection)))
        .await
        .ok()
        .flatten();
    left_over(&status, membership(devices.as_ref(), true))
}

fn left_over(status: &Status, membership: Membership) -> Option<RecoveryKey> {
    Some(match decide(Some(status), true, membership) {
        Decision::Kept => return None,
        Decision::Pending { .. } => RecoveryKey::ChangePending,
        Decision::Conflict => RecoveryKey::Conflict,
        Decision::Create => RecoveryKey::Nowhere,
        Decision::Import(id) => RecoveryKey::Elsewhere(id.into()),
        // Nobody can tell here whether another computer keeps one.
        Decision::CreateLater | Decision::ImportLater | Decision::Unheard => RecoveryKey::Unheard,
    })
}

/// What the person does later where this run can't make or fetch a key.
fn how_later(decision: &Decision<'_>, alfonso: bool) -> &'static str {
    match decision {
        Decision::CreateLater => LATER,
        Decision::Unheard if alfonso => UNHEARD,
        Decision::Unheard => UNHEARD_IN_A_TERMINAL,
        _ => IMPORT_LATER,
    }
}

fn later_line(membership: Membership) -> &'static str {
    if membership == Membership::Fleet {
        IMPORT_LATER
    } else {
        LATER
    }
}

fn bounded<T>(timeout: Duration, run: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(async { tokio::time::timeout(timeout, run).await })
    })
    .ok()
}

pub(in super::super) fn read_import_path(
    input: &mut impl io::BufRead,
    output: &mut impl Write,
) -> io::Result<Option<PathBuf>> {
    let home = std::env::home_dir();
    write!(output, "Path to the password-protected recovery file: ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    let answer = answer.trim();
    if answer.is_empty() {
        return Ok(None);
    }
    Ok(Some(match (answer.strip_prefix("~/"), home) {
        (Some(relative), Some(home)) => home.join(relative),
        _ => PathBuf::from(answer),
    }))
}

/// Asks where the new recovery file goes. A file or folder that is there already is
/// never replaced, so the question comes again. `None` when the input ends.
fn read_new_path(
    home: Option<&Path>,
    input: &mut impl io::BufRead,
    output: &mut impl Write,
) -> io::Result<Option<PathBuf>> {
    // A server often has no folder for documents. On a Mac, writing there makes macOS
    // ask for a permission, in the middle of this step, and after a no the file can't
    // be saved.
    let folder = home.map(|home| {
        let documents = home.join("Documents");
        if !cfg!(target_os = "macos") && documents.is_dir() {
            documents
        } else {
            home.to_owned()
        }
    });
    let usual = folder.map(|folder| folder.join(FILE_NAME));
    loop {
        match &usual {
            Some(usual) => write!(output, "Save the protected file as [{}]: ", usual.display())?,
            None => write!(output, "Save the protected file as: ")?,
        }
        output.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        let answer = answer.trim();
        let path = match (answer.strip_prefix("~/"), home) {
            _ if answer.is_empty() => match &usual {
                Some(usual) => usual.clone(),
                None => continue,
            },
            (Some(relative), Some(home)) => home.join(relative),
            // The last page names the file, and there a relative path says nothing.
            _ => std::path::absolute(answer)?,
        };
        if path.symlink_metadata().is_ok() {
            writeln!(
                output,
                "{} is there already. Choose another name.",
                path.display()
            )?;
        } else if !path.parent().is_some_and(Path::is_dir) {
            writeln!(
                output,
                "The folder for {} isn't there. Choose another place.",
                path.display()
            )?;
        } else {
            return Ok(Some(path));
        }
    }
}

#[cfg(unix)]
type Interrupt = tokio::signal::unix::Signal;
#[cfg(windows)]
type Interrupt = tokio::signal::windows::CtrlC;

#[cfg(unix)]
fn listen_for_interrupt() -> io::Result<Interrupt> {
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
}

#[cfg(windows)]
fn listen_for_interrupt() -> io::Result<Interrupt> {
    tokio::signal::windows::ctrl_c()
}

struct TerminalRunner<'a, 'b> {
    offer: &'a Offer<'b>,
    interrupt: Interrupt,
    was_interrupted: bool,
}

struct StreamRunner<'a, 'b> {
    offer: &'a Offer<'b>,
    stream: &'a presentation::SetupStream,
    words: Option<presentation::SecretWords>,
    refused: Option<i32>,
}

impl Runner for StreamRunner<'_, '_> {
    fn set_running(&mut self, running: bool) -> Result<(), String> {
        self.offer.set_running(running)
    }

    fn start_may_ask(&mut self) -> bool {
        self.offer.start_may_ask()
    }

    fn wait_healthy(&mut self) -> Result<(), String> {
        self.offer.wait_healthy()
    }

    fn clear_words(&mut self) -> io::Result<()> {
        unreachable!("recovery words are never created in the stream")
    }

    fn command(&mut self, args: &[&OsStr]) -> io::Result<Exit> {
        let words = self.words.take().expect("one import per recovery answer");
        let Some(status) = import_words(self.stream, self.offer.ck(), args, words.as_ref())? else {
            return Ok(Exit::Interrupted);
        };
        if status.success() {
            Ok(Exit::Success)
        } else if child_interrupted(status) {
            Ok(Exit::Interrupted)
        } else {
            let code = status.code().unwrap_or(1);
            self.refused = Some(code);
            Ok(Exit::Refused(code))
        }
    }

    fn acknowledge(&mut self) -> io::Result<Exit> {
        unreachable!("recovery words are never created in the stream")
    }

    fn interrupted(&mut self) -> bool {
        self.stream.stopping()
    }

    fn alfonso(&self) -> bool {
        self.offer.alfonso
    }

    fn notice(&mut self, line: &str) {
        if [NEEDS_TERMINAL, PENDING, CONFLICT].contains(&line) {
            presentation::log(line);
        } else {
            self.offer.session.important(line);
        }
    }
}

fn import_words(
    stream: &presentation::SetupStream,
    mut ck: Command,
    args: &[&OsStr],
    words: &[u8],
) -> io::Result<Option<std::process::ExitStatus>> {
    // The import reads until EOF. Even if a child accidentally echoes the
    // secret, neither its stdout nor its stderr belongs in setup's log.
    ck.arg("auth")
        .args(args)
        .arg("--words-stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(not(windows))]
    let Some(mut child) = stream.spawn_recovery_child(|| ck.spawn())?
    else {
        return Ok(None);
    };
    #[cfg(windows)]
    let Some(subc_jobobject::ContainedChild { mut child, job }) =
        stream.spawn_recovery_child(|| subc_jobobject::spawn_contained(&mut ck))?
    else {
        return Ok(None);
    };
    let result = child
        .stdin
        .take()
        .expect("piped import input")
        .write_all(words);
    #[cfg(not(windows))]
    let status = child.wait()?;
    #[cfg(windows)]
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        // Without a console, stop the job: ck dispatches the importer as a
        // separate child on Windows, so killing just ck wouldn't stop it.
        if stream.stopping() {
            if job.terminate().is_err() {
                drop(job);
            }
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if status.success() {
        result?;
    }
    Ok(Some(status))
}

impl Runner for TerminalRunner<'_, '_> {
    fn set_running(&mut self, running: bool) -> Result<(), String> {
        self.offer.set_running(running)
    }

    fn start_may_ask(&mut self) -> bool {
        self.offer.start_may_ask()
    }

    fn wait_healthy(&mut self) -> Result<(), String> {
        self.offer.wait_healthy()
    }

    fn clear_words(&mut self) -> io::Result<()> {
        clear_words()
    }

    fn command(&mut self, args: &[&OsStr]) -> io::Result<Exit> {
        if self.interrupted() {
            return Ok(Exit::Interrupted);
        }
        let creates_words = args.get(1) == Some(&OsStr::new("create")) && args.len() == 2;
        let status = self
            .offer
            .ck()
            .arg("auth")
            .args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;
        if status.success() {
            return Ok(Exit::Success);
        }
        let code = status.code().unwrap_or(1);
        if self.interrupted() || child_interrupted(status) {
            if creates_words {
                clear_words()?;
            }
            Ok(Exit::Interrupted)
        } else {
            Ok(Exit::Refused(code))
        }
    }

    fn acknowledge(&mut self) -> io::Result<Exit> {
        let result = wait_for_enter(|| self.interrupted());
        self.was_interrupted |= matches!(result, Ok(Exit::Interrupted));
        let cleared = clear_words();
        result.and_then(|exit| cleared.map(|()| exit))
    }

    fn interrupted(&mut self) -> bool {
        use std::task::{Context, Waker};
        let mut context = Context::from_waker(Waker::noop());
        self.was_interrupted |= self.interrupt.poll_recv(&mut context).is_ready();
        self.was_interrupted
    }

    fn alfonso(&self) -> bool {
        self.offer.alfonso
    }

    fn notice(&mut self, line: &str) {
        let _ = writeln!(io::stdout().lock(), "{line}");
    }
}

pub(in super::super) fn child_interrupted(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(rustix::process::Signal::INT.as_raw()) || status.code() == Some(130)
    }
    #[cfg(windows)]
    {
        status.code() == Some(0xC000_013A_u32 as i32) || status.code() == Some(130)
    }
}

fn wait_for_enter(mut interrupted: impl FnMut() -> bool) -> io::Result<Exit> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal;

    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }

    {
        let mut out = io::stdout().lock();
        writeln!(out, "{ACKNOWLEDGE}")?;
        out.flush()?;
    }
    terminal::enable_raw_mode()?;
    let _raw = Raw;
    // The vault starts before this question. An Enter pressed meanwhile must not
    // take away words that can't be shown again.
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    loop {
        if interrupted() {
            return Ok(Exit::Interrupted);
        }
        if event::poll(POLL_INTERVAL)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if key.code == KeyCode::Enter {
                    return Ok(Exit::Success);
                }
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    return Ok(Exit::Interrupted);
                }
            }
        }
    }
}

fn clear_words() -> io::Result<()> {
    let mut out = io::stdout().lock();
    write!(out, "{CLEAR_WORDS}")?;
    out.flush()
}

#[cfg(test)]
mod tests;
