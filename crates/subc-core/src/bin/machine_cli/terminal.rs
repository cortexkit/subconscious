//! `ck machine` for a person at a terminal.

use std::io::{self, IsTerminal as _};

use ck_ui::setup::{PasswordAnswer, PasswordForm, Question, PASSWORD_WRONG};
use subc_control::machine::MachineStatusReply;
use subc_core::{machine::vault::Way, setup::presentation, stack::StackResult};
use tokio::task::block_in_place;

use super::{
    super::{ck_setup_cli::recovery::read_import_path, ck_terminal_confirm},
    decide::{
        closed_because, Again, Key, Person, Reply, Step, STORE_UNAVAILABLE, UNLOCK_THE_STORE,
    },
};

pub(super) struct Terminal {
    /// Whether a person can answer here.
    pub(super) asks: bool,
}

const KEYCHAIN: &str = "macOS may ask for your login keychain now. That is how the saved keys show that they open on this computer.";

#[derive(Clone, Copy)]
enum Pick {
    Words,
    File,
    Password,
    Neither,
}

impl Person for Terminal {
    fn begins(&mut self, _: Option<&MachineStatusReply>) {}

    fn step(&mut self, step: Step) {
        match step {
            Step::CheckingVault => {
                // The service has asked by now, and the terminal is free again.
                ck_terminal_confirm::finish();
                if cfg!(target_os = "macos") {
                    println!("{KEYCHAIN}");
                }
            }
            Step::StartingModules { sign_in: false } => println!("CortexKit starts here now."),
            Step::Verifying
            | Step::OpeningVault
            | Step::Finishing
            | Step::StartingModules { sign_in: true } => {}
        }
    }

    fn ask_for_a_key(&mut self, reason: &str, ways: &[Way], again: Option<Again>) -> Reply {
        if !self.asks {
            return Reply::Nobody;
        }
        let said = match again {
            Some(Again::Wrong(Way::Password)) => PASSWORD_WRONG,
            Some(Again::Wrong(Way::RecoveryKey)) => "That's not this vault's recovery key.",
            Some(Again::StillClosed) => "The saved keys still don't open.",
            None => closed_because(reason),
        };
        let unlock = (reason == STORE_UNAVAILABLE).then_some(UNLOCK_THE_STORE);
        block_in_place(|| ask(said, unlock, ways)).unwrap_or(Reply::Gone)
    }

    fn waits_for(&mut self, _: &StackResult) {}
}

/// `unlock` is what the person can do instead of giving a key.
fn ask(said: &str, unlock: Option<&str>, ways: &[Way]) -> io::Result<Reply> {
    let mut picks = Vec::new();
    for way in ways {
        match way {
            Way::RecoveryKey => picks.extend([
                (Pick::Words, "Type the 24 words of my recovery key"),
                (Pick::File, "Use the protected file of my recovery key"),
            ]),
            Way::Password => picks.push((Pick::Password, "Enter the vault's password")),
        }
    }
    let nothing = match ways {
        _ if unlock.is_some() => "I unlock it first",
        [Way::Password] => "I don't have it",
        [Way::RecoveryKey] => "I don't have my recovery key",
        _ => "I have neither",
    };
    picks.push((Pick::Neither, nothing));
    let labels: Vec<_> = picks.iter().map(|(_, label)| *label).collect();
    let paragraphs: Vec<_> = [said].into_iter().chain(unlock).collect();
    let question = Question::paragraphs("Your saved keys", &paragraphs, &labels);
    let columns = terminal_size::terminal_size().map_or(80, |(width, _)| width.0);
    let picked = presentation::ask_paragraph_question(
        &question,
        columns,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
    )?;
    let pick = picked.map_or(Pick::Neither, |index| picks[index].0);
    Ok(match pick {
        Pick::Neither => Reply::Neither,
        Pick::Words => Reply::Use(Key::AskedByTheVault(None)),
        Pick::File => match read_import_path(&mut io::stdin().lock(), &mut io::stdout().lock())? {
            Some(file) => Reply::Use(Key::AskedByTheVault(Some(file))),
            None => return ask(said, unlock, ways),
        },
        Pick::Password => {
            let form = PasswordForm::unlock_vault();
            match presentation::ask_password(form, &mut io::stderr().lock())? {
                PasswordAnswer::Entered(password) => Reply::Use(Key::Password(password)),
                PasswordAnswer::Interrupted => Reply::Gone,
            }
        }
    })
}

pub(super) fn has_a_person(ckni: bool) -> bool {
    !ckni && io::stdin().is_terminal() && io::stdout().is_terminal()
}
