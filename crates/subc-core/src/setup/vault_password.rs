//! The vault's password, on the way from the person to `ck auth`.
//!
//! On Linux the vault's own key is locked with a password when neither the
//! desktop's keyring nor the system can keep it. The vault chooses that; setup
//! only asks, and hands the answer over through a pipe. The password is never
//! an argument, an environment variable or a line in a log.

use std::{
    io::{self, Write},
    process::{Command, ExitStatus, Stdio},
    sync::Arc,
};

use ck_ui::setup::{Password, PasswordForm};

/// `ck auth bootstrap` found nothing but a password to lock the vault's key with.
pub const NEEDS_PASSWORD: i32 = 50;
/// The password for a new vault has fewer than 12 characters.
pub const TOO_SHORT: i32 = 51;
/// `ck auth unlock` was given the wrong password.
pub const WRONG_PASSWORD: i32 = 52;

/// The failure of the vault's step when a new vault needs a password and nobody
/// chose one.
pub(super) const NEW_VAULT_NEEDS_PASSWORD: &str = "the new vault needs a password";
/// The failure of the vault's step when a vault from an earlier installation
/// stayed locked.
pub(super) const KEPT_VAULT_LOCKED: &str =
    "the vault from the earlier installation is still locked";

pub(super) const PASSWORD_ARG: &str = "--password-stdin";

/// Asks the person at this run's terminal. `None` when the question can't be
/// answered any more, for example after Ctrl-C.
pub type PasswordPrompt = Arc<dyn Fn(PasswordForm) -> Option<Password> + Send + Sync>;

/// What `ck auth bootstrap` would do, from its `--check --json`.
#[derive(Debug, serde::Deserialize)]
pub(super) struct BootstrapCheck {
    key_source: String,
    pub(super) existing: bool,
}

impl BootstrapCheck {
    /// `None` when the answer can't be used, for example from an older vault.
    pub(super) fn read(output: &str) -> Option<Self> {
        serde_json::from_str(output).ok()
    }

    pub(super) fn is_password(&self) -> bool {
        self.key_source == "password"
    }
}

/// Runs `command` with the password as the one line of its standard input.
/// Nothing the command prints is kept, because a program that repeats its input
/// by mistake must not bring the password into the setup log.
pub fn run_with_password(command: &mut Command, password: &Password) -> io::Result<ExitStatus> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().expect("the input is a pipe");
    let written = input
        .write_all(password.as_bytes())
        .and_then(|()| input.write_all(b"\n"));
    drop(input);
    let status = child.wait()?;
    // A program that refuses early may leave the pipe unread. Its exit code
    // says more than the broken pipe.
    if status.success() {
        written?;
    }
    Ok(status)
}

/// Whether the module needs what the vault keeps, so that it can't work before a
/// locked vault is opened.
pub fn waits_for_vault(module: &str) -> bool {
    use super::{apply::vault::component_grants, components::component_needs, model::Component};

    // The message bus signs with the vault's keys. Setup installs it with the
    // CortexKit service, so no `Component` stands for it.
    module == "ckbus"
        || Component::ALL.into_iter().any(|component| {
            component.module_id() == Some(module)
                && (component == Component::Claustrum
                    || component_needs(component).contains(&Component::Claustrum)
                    || !component_grants(component).is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_that_read_the_vault_wait_for_it() {
        for module in ["claustrum", "broca", "thalamus-harness", "engram", "ckbus"] {
            assert!(waits_for_vault(module), "{module}");
        }
        for module in ["insula", "cingulate", "nats-server", "example"] {
            assert!(!waits_for_vault(module), "{module}");
        }
    }
}
