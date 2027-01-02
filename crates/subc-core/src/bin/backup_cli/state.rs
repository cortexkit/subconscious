//! What the module's overview means, and how `ck backup` tells it.

use serde_json::{json, Value};

use super::{
    super::CkError,
    words::{as_sentence, moment, now_ms, reason, size},
};

/// One answer of `backup.overview`, or one item of its watch.
pub(super) struct Overview(pub(super) Value);

/// Where this computer stands. Every state but `On` and `Paused` has no backup running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// Backup can be turned on.
    Off,
    /// The module doesn't know yet whether it can.
    Checking,
    /// The account has no cloud backup yet.
    NotInvited,
    NeedsAccount,
    NeedsRecoveryKey,
    NeedsCredit,
    /// The account has backups, and this computer can join them.
    Join,
    /// Another computer backs up as this one. The join gives this one its own place.
    Copied,
    /// The backup keys are lost, and no other computer has them.
    RecoveryKeyOnly,
    WaitingForPerson,
    SettingUp,
    Failed,
    /// The cloud still removes the old backup.
    CleaningUp,
    On,
    Paused,
    Unknown,
}

impl Standing {
    /// The word for it in `--json`.
    fn word(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Paused => "paused",
            Self::WaitingForPerson => "waiting_for_person",
            Self::SettingUp => "setting_up",
            Self::Unknown => "unknown",
            _ => "off",
        }
    }
}

/// What a person reads: the lines, and the one command that comes next.
pub(super) struct Told {
    pub(super) lines: Vec<String>,
    pub(super) next: Option<(&'static str, &'static str)>,
}

impl Told {
    pub(super) fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        if let Some((purpose, command)) = self.next {
            text.push_str(&format!("\n{purpose}, run: {command}"));
        }
        text
    }

    /// For a command that can't do its work in this state.
    pub(super) fn into_error(self) -> CkError {
        CkError::Message(self.text())
    }
}

pub(super) const TURN_ON: (&str, &str) = ("To turn it on", "ck backup on");
const GO_ON: (&str, &str) = ("To go on", "ck backup on");
const AGAIN: (&str, &str) = ("To try again", "ck backup on");
const OFF: &str = "Backup is off on this computer.";

impl Overview {
    pub(super) fn new(reply: Value) -> Self {
        Self(reply)
    }

    /// The part of an overview that a request to turn backup on answers with.
    pub(super) fn of_setup(reply: &Value) -> Self {
        Self(json!({"setup": reply["setup"]}))
    }

    pub(super) fn setup(&self) -> &Value {
        &self.0["setup"]
    }

    pub(super) fn standing(&self) -> Standing {
        let setup = self.setup();
        let state = setup["state"].as_str().unwrap_or_else(|| {
            // A module from before the setup states says only whether there are backups.
            match self.0["state"].as_str() {
                Some("off") => "off",
                Some(_) => "on",
                None => "",
            }
        });
        match state {
            "off" if setup["checking"] == true => Standing::Checking,
            "off" | "failed"
                if setup["invitation"] == "not_invited" || setup["reason"] == "not_invited" =>
            {
                Standing::NotInvited
            }
            "off" => Standing::Off,
            // The module keeps the end of the last try, so after that time the person may
            // try again although this still stands there.
            "failed"
                if setup["reason"] == "old_backup_cleanup"
                    && setup["cleanupUntilMs"]
                        .as_u64()
                        .is_none_or(|until| until > now_ms()) =>
            {
                Standing::CleaningUp
            }
            "failed" => Standing::Failed,
            "needs_account" => Standing::NeedsAccount,
            "needs_recovery_key" => Standing::NeedsRecoveryKey,
            "needs_credit" => Standing::NeedsCredit,
            "keys_lost" if setup["alone"] == true => Standing::RecoveryKeyOnly,
            "needs_approval" | "removed" | "keys_lost" => Standing::Join,
            "copied" => Standing::Copied,
            "waiting_for_person" => Standing::WaitingForPerson,
            "setting_up" => Standing::SettingUp,
            "on" if self.0["state"] == "paused" || self.0["paused"].is_object() => Standing::Paused,
            "on" => Standing::On,
            _ => Standing::Unknown,
        }
    }

    pub(super) fn sentence(&self) -> Option<String> {
        let sentence = self.0["sentence"].as_str()?;
        (!sentence.trim().is_empty()).then(|| as_sentence(sentence))
    }

    fn time(&self, member: &str) -> Option<String> {
        self.0[member].as_u64().and_then(moment)
    }

    pub(super) fn told(&self) -> Told {
        let setup = self.setup();
        let why = reason(setup);
        let off = || self.sentence().unwrap_or_else(|| OFF.into());
        // The reason comes before what to do about it.
        let with_reason = |rest: &[&str]| -> Vec<String> {
            std::iter::once(off())
                .chain(why.clone())
                .chain(rest.iter().map(|line| (*line).to_owned()))
                .collect()
        };
        let (lines, next) = match self.standing() {
            Standing::Off => (with_reason(&[]), Some(TURN_ON)),
            Standing::Checking => (
                vec![
                    off(),
                    "CortexKit is still finding out whether it can be turned on here. Look again in a minute.".into(),
                ],
                None,
            ),
            Standing::NotInvited => (
                vec![off(), "Your account has no cloud backup yet.".into()],
                None,
            ),
            Standing::NeedsAccount => (
                with_reason(&["This computer has to be signed in to your CortexKit account first."]),
                Some(("To sign in", "ck account login")),
            ),
            Standing::NeedsRecoveryKey => (
                with_reason(&[
                    "You need a recovery key first. Write its 24 words down: without them, nobody can open your backups if you lose all your computers.",
                ]),
                Some(("To make one", "ck auth recovery-key create")),
            ),
            Standing::NeedsCredit => (
                with_reason(&["Your CortexKit account needs credit before backup can be turned on."]),
                None,
            ),
            Standing::Join => (with_reason(&[&self.others()]), Some(("To join them", "ck backup on"))),
            Standing::Copied => (
                with_reason(&[
                    "This computer can get a backup of its own. The other one keeps what it has.",
                ]),
                Some(("To do that", "ck backup on")),
            ),
            Standing::RecoveryKeyOnly => (
                with_reason(&[
                    "This can't be done in the terminal yet. Open Alfonso on this computer or on a device that is connected with it, go to Backup & Restore, and choose \"Use these backups\". You need the 24 words of your recovery key.",
                ]),
                None,
            ),
            Standing::WaitingForPerson => (
                vec![
                    "Backup isn't on yet. It waits for somebody to say yes.".into(),
                    self.where_to_say_yes(),
                ],
                None,
            ),
            Standing::SettingUp => (
                std::iter::once("Backup is being turned on.".to_owned())
                    .chain(why)
                    .collect(),
                None,
            ),
            Standing::CleaningUp => (with_reason(&[]), None),
            Standing::Failed if setup["reason"] == "update_required" => {
                (with_reason(&[]), Some(("To update it", "ck upgrade")))
            }
            Standing::Failed => {
                let unexplained = why.is_none().then_some("Backup couldn't be turned on.");
                (with_reason(unexplained.as_slice()), Some(AGAIN))
            }
            Standing::On | Standing::Paused => {
                let mut lines = self.headline();
                lines.extend(self.facts());
                let paused = self.standing() == Standing::Paused;
                (lines, paused.then_some(GO_ON))
            }
            Standing::Unknown => (
                vec![self.sentence().unwrap_or_else(|| {
                    "Backup is in a state that this ck doesn't know. Run ck upgrade.".into()
                })],
                None,
            ),
        };
        Told { lines, next }
    }

    fn headline(&self) -> Vec<String> {
        let sentence = self.sentence();
        match self.0["state"].as_str() {
            Some("paused") | Some("out_of_credit") if sentence.is_some() => {
                sentence.into_iter().collect()
            }
            Some("out_of_credit") => {
                vec!["Backup has stopped, because your account has no credit.".into()]
            }
            _ if self.standing() == Standing::Paused => std::iter::once("Backup is paused.".into())
                .chain(sentence)
                .collect(),
            Some("failing") => match sentence {
                Some(sentence) => vec!["Backup is on, but there is a problem:".into(), sentence],
                None => vec!["Backup is on, but there is a problem.".into()],
            },
            _ => std::iter::once("Backup is on.".into())
                .chain(sentence)
                .collect(),
        }
    }

    /// When the backups were made and how much room they take.
    pub(super) fn facts(&self) -> Vec<String> {
        let mut facts = Vec::new();
        if let Some(progress) = self.progress() {
            facts.push(format!("A backup is being made now. {progress}"));
        }
        facts.push(match self.time("lastBackupAt") {
            Some(at) => format!("Last backup: {at}"),
            None => "No backup has been made yet.".into(),
        });
        if let Some(at) = self.time("nextBackupAt") {
            facts.push(format!("Next backup: {at}"));
        }
        let (used, limit) = (self.0["usedBytes"].as_u64(), self.0["limitBytes"].as_u64());
        match (used, limit) {
            (Some(used), Some(limit)) => {
                let share = match used.saturating_mul(100).checked_div(limit) {
                    Some(0) if used > 0 => " (less than 1%)".into(),
                    Some(percent) => format!(" ({percent}%)"),
                    None => String::new(),
                };
                facts.push(format!("Used: {} of {}{share}", size(used), size(limit)));
            }
            (None, Some(limit)) => facts.push(format!("Limit: {}", size(limit))),
            (Some(used), None) => facts.push(format!("Used: {}", size(used))),
            (None, None) => {}
        }
        facts
    }

    /// How far the running backup is, or `None` when none runs.
    pub(super) fn progress(&self) -> Option<String> {
        let progress = self.0["progress"].as_object()?;
        let number = |name: &str| progress.get(name).and_then(Value::as_u64);
        let phase = progress.get("phase").and_then(Value::as_str);
        Some(match phase {
            Some("reading") => match (number("entriesDone"), number("entriesTotal")) {
                (Some(done), Some(all)) => format!("Reading your data: {done} of {all}"),
                _ => "Reading your data".into(),
            },
            Some("uploading") => match (number("bytesUploaded"), number("bytesToUpload")) {
                (Some(done), Some(all)) if all > 0 => {
                    let percent = done.min(all).saturating_mul(100) / all;
                    let left = match number("etaSeconds") {
                        Some(seconds) if seconds > 90 => {
                            format!(", about {} minutes left", seconds.div_ceil(60))
                        }
                        Some(_) => ", about a minute left".into(),
                        None => String::new(),
                    };
                    format!(
                        "Uploading: {} of {} ({percent}%{left})",
                        size(done),
                        size(all)
                    )
                }
                _ => "Uploading".into(),
            },
            Some("finishing") => "Finishing".into(),
            _ => "Working".into(),
        })
    }

    /// For output that can't redraw a line: changes when it's worth a line of its own.
    pub(super) fn progress_step(&self) -> Option<(String, u64)> {
        let progress = self.0["progress"].as_object()?;
        let number = |name: &str| progress.get(name).and_then(Value::as_u64);
        let quarter = match (number("bytesUploaded"), number("bytesToUpload")) {
            (Some(done), Some(all)) if all > 0 => done.saturating_mul(4) / all,
            _ => 0,
        };
        let phase = progress.get("phase").and_then(Value::as_str);
        Some((phase.unwrap_or_default().to_owned(), quarter))
    }

    /// Whose backups the account has.
    pub(super) fn others(&self) -> String {
        let first = &self.setup()["firstComputer"];
        let from = match first["name"].as_str() {
            Some(name) => subc_core::terminal_text::one_line(name),
            None => "another computer".into(),
        };
        let since = first["sinceMs"]
            .as_u64()
            .and_then(moment)
            .map_or_else(String::new, |at| format!(", since {at}"));
        format!("Your account already has backups from {from}{since}. This computer can join them.")
    }

    /// Where the yes is given, with the time until which it counts.
    pub(super) fn where_to_say_yes(&self) -> String {
        let setup = self.setup();
        let elsewhere = setup["waitingFor"].is_object();
        let place = match setup["waitingFor"]["name"].as_str() {
            Some(name) => format!(
                "Say yes in Alfonso on {}, or on your phone.",
                subc_core::terminal_text::one_line(name)
            ),
            None if elsewhere => {
                "Say yes in Alfonso on your other computer, or on your phone.".into()
            }
            None => {
                "This computer asks whether it's you. Answer the question there, or on your phone."
                    .into()
            }
        };
        match setup["confirmByMs"].as_u64().and_then(moment) {
            Some(until) => format!("{place} The question stays open until {until}."),
            None => place,
        }
    }

    /// The object of `ck backup --json`. The schema is added where it's printed.
    pub(super) fn json(&self) -> Value {
        let standing = self.standing();
        let told = self.told();
        json!({
            "state": standing.word(),
            "setup": self.setup()["state"],
            "text": told.lines,
            "next": told.next.map(|(_, command)| command),
            "last_backup_at_ms": self.0["lastBackupAt"],
            "next_backup_at_ms": self.0["nextBackupAt"],
            "used_bytes": self.0["usedBytes"],
            "limit_bytes": self.0["limitBytes"],
            "overview": self.0,
        })
    }
}
