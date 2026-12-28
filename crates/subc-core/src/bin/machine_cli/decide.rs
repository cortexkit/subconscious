//! The order in which "this computer counts" becomes true.
//!
//! The old computer is told to stop as soon as the service has finished the
//! decision. So the saved keys have to open here first: otherwise the person ends
//! with a computer that counts and can't read its keys, while the good one sleeps.

use subc_control::machine::{MachineState, MachineStatusReply, MachineStep};
pub(super) use subc_core::secret::Secret;
use subc_core::{
    causes::{self, machine as words},
    machine::vault::{Check, Way},
    stack::StackResult,
};

use super::{problem::Problem, view::go_on};

/// The two commands that go through the same steps. The service knows which of
/// its questions fits, and `Seen` guards against a page that is out of date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    ReplacesOld,
    UseAgain,
}

impl Choice {
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::ReplacesOld => "replaces_old",
            Self::UseAgain => "use_again",
        }
    }
}

/// What the person saw when they chose, if an app says so.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(super) state: Option<String>,
    pub(super) replaced_at: Option<u64>,
}

impl Seen {
    fn is_still_so(&self, status: &MachineStatusReply) -> bool {
        self.state
            .as_deref()
            .is_none_or(|state| state == state_word(&status.state))
            && self
                .replaced_at
                .is_none_or(|at| status.replaced.is_some_and(|replaced| replaced.at_ms == at))
    }
}

pub(super) fn state_word(state: &MachineState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|word| word.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The running service. A change is never sent twice.
pub(super) trait Service {
    async fn status(&mut self) -> Result<MachineStatusReply, Problem>;
    /// The service asks "Verify it's you" itself.
    async fn begin(&mut self) -> Result<(), Problem>;
    async fn finish(&mut self, keys: KeysOpen) -> Result<(), Problem>;
    async fn drop_decision(&mut self) -> Result<(), Problem>;
    /// Waits as `ck stack start` does. `seen` hears after each look which modules
    /// aren't up yet.
    fn wait_for_modules(
        &mut self,
        sign_in: bool,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult;
}

/// The vault of this installation, which doesn't run meanwhile.
pub(super) trait CopiedVault {
    fn check(&mut self) -> Check;
    fn open_with(&mut self, key: Key) -> Tried;
}

/// Proof that the saved keys open here, or that there are none. Only a check of
/// this run makes one, and the decision can't be finished without it.
pub(super) struct KeysOpen(());

/// What the person gives to open the vault.
pub(super) enum Key {
    Words(Secret),
    /// The vault's own program asks for the recovery key, on this terminal.
    AskedByTheVault(Option<std::path::PathBuf>),
    Password(ck_ui::setup::Password),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tried {
    /// Its program says that it worked. Only the next check counts.
    Done,
    /// The key was wrong, so the person may try again.
    Wrong(Way),
    /// The person ended it.
    Interrupted,
    Failed(Way),
}

/// Why the question for a key comes again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Again {
    Wrong(Way),
    /// The key was taken, and the vault doesn't open all the same.
    StillClosed,
}

pub(super) enum Reply {
    Use(Key),
    /// The person has no key, or doesn't want to go on.
    Neither,
    /// Nobody answers any more, as after Ctrl-C. The choice stays as it is.
    Gone,
    /// There is nobody to ask, for example in a script.
    Nobody,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Verifying,
    CheckingVault,
    OpeningVault,
    Finishing,
    StartingModules { sign_in: bool },
}

/// Who hears how it goes and gives the keys.
pub(super) trait Person {
    fn begins(&mut self, status: Option<&MachineStatusReply>);
    fn step(&mut self, step: Step);
    /// `ways` are the ones that this vault has, in the order to offer them.
    fn ask_for_a_key(&mut self, reason: &str, ways: &[Way], again: Option<Again>) -> Reply;
    fn waits_for(&mut self, modules: &StackResult);
}

#[derive(Debug)]
pub(super) enum Outcome {
    /// This computer counts.
    Counts { modules: Box<StackResult> },
    /// Only the vault and Connected Devices may run until sign-in.
    SignIn { modules: Box<StackResult> },
    /// Nothing was changed.
    Refused(Problem),
    /// The person had no key, and the choice was taken back.
    TakenBack { reason: String },
    /// The choice was made and waits for the rest.
    Waits(Problem),
    /// The same, after Ctrl-C or a closed app.
    Interrupted { go_on: &'static str },
}

pub(super) async fn decide(
    seen: &Seen,
    service: &mut impl Service,
    vault: &mut impl CopiedVault,
    person: &mut impl Person,
) -> Outcome {
    let before = match service.status().await {
        Ok(status) => status,
        Err(problem) => {
            person.begins(None);
            return Outcome::Refused(problem);
        }
    };
    person.begins(Some(&before));
    if !seen.is_still_so(&before) {
        return Outcome::Refused(state_changed(&before));
    }
    match before.state {
        MachineState::Copied | MachineState::Replaced => {}
        _ if before.state.needs_sign_in() => return wait(service, person, true),
        // An earlier run was ended after the decision and before the modules ran.
        MachineState::Ok if before.machine.counts_since_ms.is_some() => {
            return wait(service, person, false);
        }
        _ => return Outcome::Refused(not_waiting()),
    }

    if !before
        .pending
        .is_some_and(|pending| pending.step == MachineStep::Vault)
    {
        person.step(Step::Verifying);
    }
    if let Err(problem) = service.begin().await {
        return Outcome::Refused(problem);
    }
    let keys = match open_the_vault(service, vault, person, go_on(&before.state)).await {
        Ok(keys) => keys,
        Err(outcome) => return outcome,
    };
    person.step(Step::Finishing);
    if let Err(problem) = service.finish(keys).await {
        return Outcome::Waits(problem);
    }
    match service.status().await {
        Ok(after) if after.state.needs_sign_in() => wait(service, person, true),
        Ok(after) if after.state == MachineState::Ok => wait(service, person, false),
        Ok(after) => Outcome::Refused(state_changed(&after)),
        Err(problem) => Outcome::Waits(problem),
    }
}

fn wait(service: &mut impl Service, person: &mut impl Person, sign_in: bool) -> Outcome {
    person.step(Step::StartingModules { sign_in });
    let modules =
        Box::new(service.wait_for_modules(sign_in, &mut |modules| person.waits_for(modules)));
    if sign_in {
        Outcome::SignIn { modules }
    } else {
        Outcome::Counts { modules }
    }
}

async fn open_the_vault(
    service: &mut impl Service,
    vault: &mut impl CopiedVault,
    person: &mut impl Person,
    go_on: &'static str,
) -> Result<KeysOpen, Outcome> {
    let mut again = None;
    loop {
        person.step(Step::CheckingVault);
        let (reason, ways) = match vault.check() {
            Check::Opens | Check::NoVault => return Ok(KeysOpen(())),
            Check::TooOld => return Err(Outcome::Waits(vault_too_old())),
            Check::Unsure => return Err(Outcome::Waits(vault_unsure(go_on))),
            Check::Closed { reason, ways } => (reason, ways),
        };
        loop {
            let reply = if ways.is_empty() {
                Reply::Neither
            } else {
                person.ask_for_a_key(&reason, &ways, again.take())
            };
            let key = match reply {
                Reply::Use(key) => key,
                // Unlocking helps without any key, so the choice doesn't need to be made again.
                Reply::Neither | Reply::Nobody if reason == STORE_UNAVAILABLE => {
                    return Err(Outcome::Waits(store_unavailable(go_on)));
                }
                Reply::Neither => {
                    return Err(match service.drop_decision().await {
                        Ok(()) => Outcome::TakenBack { reason },
                        Err(problem) => Outcome::Waits(problem),
                    });
                }
                Reply::Gone => return Err(Outcome::Interrupted { go_on }),
                Reply::Nobody => return Err(Outcome::Waits(needs_person(&reason, go_on))),
            };
            person.step(Step::OpeningVault);
            match vault.open_with(key) {
                Tried::Done => {
                    again = Some(Again::StillClosed);
                    break;
                }
                Tried::Wrong(way) => again = Some(Again::Wrong(way)),
                Tried::Interrupted => return Err(Outcome::Interrupted { go_on }),
                Tried::Failed(way) => return Err(Outcome::Waits(not_opened(way, go_on))),
            }
        }
    }
}

/// The vault's word for a password store of the system that is locked or doesn't answer,
/// such as the login keyring of a Linux computer that signs in by itself.
pub(super) const STORE_UNAVAILABLE: &str = "key_store_unavailable";

/// Why the saved keys stay closed, for a person.
pub(super) fn closed_because(reason: &str) -> &'static str {
    match reason {
        "key_missing" => {
            "The saved keys don't open on this computer, because their own key didn't come along."
        }
        "password_needed" => "The saved keys are locked with the vault's password.",
        STORE_UNAVAILABLE => {
            "The saved keys don't open, because this computer's password store is locked or isn't responding."
        }
        _ => "The saved keys don't open on this computer.",
    }
}

fn state_changed(status: &MachineStatusReply) -> Problem {
    Problem::new(
        words::STATE_CHANGED,
        "This computer's state has changed since you were asked. Nothing was changed.",
    )
    .next("ck machine")
    .status(status)
}

fn not_waiting() -> Problem {
    Problem::new(
        words::NOT_WAITING,
        "This CortexKit isn't waiting for a decision. Nothing was changed.",
    )
    .next("ck machine")
}

fn vault_too_old() -> Problem {
    Problem::new(
        words::VAULT_TOO_OLD,
        "Update CortexKit first: ck upgrade. Your choice stays, and nothing runs here until it is finished.",
    )
    .next("ck upgrade")
}

fn vault_unsure(go_on: &'static str) -> Problem {
    Problem::new(
        words::VAULT_UNSURE,
        "CortexKit couldn't tell whether the saved keys open on this computer. Your choice stays, and nothing runs here until it is finished.",
    )
    .next(go_on)
}

fn store_unavailable(go_on: &'static str) -> Problem {
    Problem::new(
        causes::doctor::VAULT_KEY_STORE_UNAVAILABLE,
        format!(
            "{} {UNLOCK_THE_STORE} Your choice stays, and nothing runs here until it is finished.",
            closed_because(STORE_UNAVAILABLE)
        ),
    )
    .next(go_on)
}

/// What the person can do about [`STORE_UNAVAILABLE`].
pub(super) const UNLOCK_THE_STORE: &str = if cfg!(target_os = "linux") {
    "Unlock the login keyring, or sign out and sign in again with your password. Then run the command again."
} else {
    "Sign out and sign in again. Then run the command again."
};

fn needs_person(reason: &str, go_on: &'static str) -> Problem {
    Problem::new(
        words::NEEDS_PERSON,
        format!(
            "{} Run this in a terminal to open them. Your choice stays until then.",
            closed_because(reason)
        ),
    )
    .next(go_on)
}

fn not_opened(way: Way, go_on: &'static str) -> Problem {
    let what = match way {
        Way::RecoveryKey => "The recovery key couldn't be used from here.",
        Way::Password => "The password couldn't be used from here.",
    };
    Problem::new(
        words::VAULT_NOT_OPENED,
        format!("{what} Your choice stays. Go on in a terminal on this computer."),
    )
    .next(go_on)
}

/// The sentence after a choice was taken back.
pub(super) const TAKEN_BACK: &str =
    "Nothing was changed. Decide again when you have the recovery key, or keep both computers.";

pub(super) fn taken_back_cause() -> cortexkit_causes::Cause {
    causes::new(words::VAULT_CLOSED)
}
