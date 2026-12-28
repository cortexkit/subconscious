//! The running service and the installed vault, as `decide` uses them.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use subc_client_rs::{CallError, ConsumerOptions, SubcConsumer};
use subc_control::machine::{MachineDecision, MachineState, MachineStatusReply, MachineStep};
use subc_core::{
    machine::vault::{self, Check, Way},
    setup::vault_password,
    stack::{Stack, StackResult, START_TIMEOUT},
};
use tokio::task::block_in_place;

use super::{
    super::{connection_choice::discover_connection_file_quiet, vault_lock},
    decide::{CopiedVault, Key, KeysOpen, Secret, Service, Tried},
    problem::Problem,
};

pub(super) struct Running {
    subc: Option<PathBuf>,
    connection: PathBuf,
    reader: SubcConsumer,
    /// Only this computer's own endpoint may change something.
    local: Option<SubcConsumer>,
}

impl Running {
    pub(super) async fn reach(subc: Option<&Path>) -> Result<Self, Problem> {
        let found = discover_connection_file_quiet(subc).map_err(|_| Problem::unreachable())?;
        let reader = SubcConsumer::connect(&found.path, ConsumerOptions::default())
            .await
            .map_err(|_| Problem::unreachable())?;
        Ok(Self {
            subc: subc.map(Path::to_owned),
            connection: found.path,
            reader,
            local: None,
        })
    }

    async fn local(&mut self) -> Result<&SubcConsumer, Problem> {
        if self.local.is_none() {
            let client = SubcConsumer::connect_local(&self.connection, ConsumerOptions::default())
                .await
                .map_err(|_| Problem::unreachable())?;
            self.local = Some(client);
        }
        self.local.as_ref().ok_or_else(Problem::unreachable)
    }

    /// Whether a change was made although its answer got lost. It's never sent
    /// again.
    async fn after_all(
        &mut self,
        error: CallError,
        made: impl FnOnce(&MachineStatusReply) -> bool,
    ) -> Result<(), Problem> {
        let answered = matches!(error, CallError::Module(_));
        if !answered && self.status().await.is_ok_and(|status| made(&status)) {
            return Ok(());
        }
        Err(Problem::from_call(&error))
    }
}

fn waits_for_the_vault(status: &MachineStatusReply) -> bool {
    status
        .pending
        .is_some_and(|pending| pending.step == MachineStep::Vault)
}

impl Service for Running {
    async fn status(&mut self) -> Result<MachineStatusReply, Problem> {
        self.reader
            .machine_status()
            .await
            .map_err(|error| Problem::from_call(&error))
    }

    async fn begin(&mut self) -> Result<(), Problem> {
        let begun = self
            .local()
            .await?
            .machine_begin(MachineDecision::ReplacesOld)
            .await;
        match begun {
            Ok(_) => Ok(()),
            Err(error) => self.after_all(error, waits_for_the_vault).await,
        }
    }

    async fn finish(&mut self, _: KeysOpen) -> Result<(), Problem> {
        match self.local().await?.machine_finish().await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.after_all(error, |status| {
                    status.state == MachineState::Ok || status.state.needs_sign_in()
                })
                .await
            }
        }
    }

    async fn drop_decision(&mut self) -> Result<(), Problem> {
        match self.local().await?.machine_drop().await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.after_all(error, |status| {
                    !waits_for_the_vault(status) && !status.state.needs_sign_in()
                })
                .await
            }
        }
    }

    fn wait_for_modules(
        &mut self,
        sign_in: bool,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult {
        block_in_place(|| match Stack::current(self.subc.as_deref()) {
            Ok(stack) if sign_in => stack.wait_for_sign_in_modules(START_TIMEOUT, seen),
            Ok(stack) => stack.wait_for_modules(START_TIMEOUT, seen),
            Err(error) => StackResult::refused(error),
        })
    }
}

/// The vault's programs in this installation.
pub(super) struct InstalledVault;

/// `ck auth recover` ends with this code for words that aren't this vault's key.
const WRONG_WORDS: i32 = 13;
/// What it reads at most, with the end of the line.
const MOST_WORDS: usize = 4096;

impl CopiedVault for InstalledVault {
    fn check(&mut self) -> Check {
        block_in_place(vault::check)
    }

    fn open_with(&mut self, key: Key) -> Tried {
        block_in_place(|| {
            let Some(auth) = vault_lock::vault_program() else {
                return Tried::Failed(match key {
                    Key::Password(_) => Way::Password,
                    _ => Way::RecoveryKey,
                });
            };
            match key {
                Key::Password(password) => unlock(&auth, &password),
                Key::Words(words) => recover_with(&auth, &words),
                Key::AskedByTheVault(file) => recover_here(&auth, file.as_deref()),
            }
        })
    }
}

fn unlock(auth: &Path, password: &ck_ui::setup::Password) -> Tried {
    if password.is_empty() || password.as_bytes().contains(&b'\n') {
        return Tried::Wrong(Way::Password);
    }
    let mut command = Command::new(auth);
    command.args(["unlock", "--password-stdin"]);
    match vault_password::run_with_password(&mut command, password).map(|status| status.code()) {
        Ok(Some(0)) => Tried::Done,
        Ok(Some(vault_password::WRONG_PASSWORD)) => Tried::Wrong(Way::Password),
        _ => Tried::Failed(Way::Password),
    }
}

/// Hands the words over on a pipe. Nothing that the program prints is kept,
/// because one that repeats its input by mistake would show the words.
pub(super) fn recover_with(auth: &Path, words: &Secret) -> Tried {
    let count = words
        .as_bytes()
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty())
        .count();
    if count != 24 || words.as_bytes().len() >= MOST_WORDS {
        return Tried::Wrong(Way::RecoveryKey);
    }
    let run = || {
        let mut child = Command::new(auth)
            .args(["recover", "--words-stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // A program that refuses early leaves the pipe unread. Its exit code says
        // more than the broken pipe.
        if let Some(mut input) = child.stdin.take() {
            let _ = input
                .write_all(words.as_bytes())
                .and_then(|()| input.write_all(b"\n"));
        }
        child.wait()
    };
    match run().map(|status| status.code()) {
        Ok(Some(0)) => Tried::Done,
        Ok(Some(WRONG_WORDS)) => Tried::Wrong(Way::RecoveryKey),
        _ => Tried::Failed(Way::RecoveryKey),
    }
}

/// Gives the terminal to the vault's program, which asks for the key and, where
/// the vault needs one, for a new password.
fn recover_here(auth: &Path, file: Option<&Path>) -> Tried {
    let mut command = Command::new(auth);
    command.arg("recover");
    if let Some(file) = file {
        command.arg("--recovery-file").arg(file);
    }
    match command.status() {
        Ok(status) if status.success() => Tried::Done,
        Ok(status) if interrupted(status) => Tried::Interrupted,
        Ok(status) if status.code() == Some(WRONG_WORDS) => Tried::Wrong(Way::RecoveryKey),
        _ => Tried::Failed(Way::RecoveryKey),
    }
}

use super::super::ck_setup_cli::recovery::child_interrupted as interrupted;
