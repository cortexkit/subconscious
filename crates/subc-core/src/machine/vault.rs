//! Whether the vault of a copied CortexKit opens on this computer.
//!
//! While the computer is held, the vault doesn't run, and it must not be started
//! for this: it renews sign-ins as soon as it is open. Its program answers by
//! itself, without changing anything.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use subc_daemon::daemon_config::{self, StorageConfig};

use crate::{restore::program, setup};

/// macOS may ask for the login keychain first, so this waits for a person.
const PERSON: Duration = Duration::from_secs(600);
const MODULE: &str = "claustrum";
/// The vault's program ends with this code when it doesn't know a command.
const UNKNOWN_COMMAND: i32 = 2;

/// What the person can still have when the vault doesn't open by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    RecoveryKey,
    Password,
}

impl Way {
    pub fn word(self) -> &'static str {
        match self {
            Self::RecoveryKey => "recovery_key",
            Self::Password => "password",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        [Self::RecoveryKey, Self::Password]
            .into_iter()
            .find(|way| way.word() == word)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    Opens,
    /// This CortexKit has no vault, so there is nothing to open.
    NoVault,
    /// `ways` are in the order in which to offer them.
    Closed {
        reason: String,
        ways: Vec<Way>,
    },
    /// The installed vault is older than this question.
    TooOld,
    /// It couldn't tell. Nobody may decide anything from this.
    Unsure,
}

#[derive(Deserialize)]
struct Answer {
    opens: bool,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    ways: Vec<String>,
}

/// Ask the installed vault. Call it only after the person has chosen that this
/// computer counts, because the system may ask them for something.
pub fn check() -> Check {
    match setup::data_directory() {
        Ok(data) => check_in(&data, &daemon_config::default_config_path(), PERSON),
        Err(_) => Check::Unsure,
    }
}

pub(crate) fn program_path(data: &Path) -> PathBuf {
    data.join("bin")
        .join(format!("ck-claustrum{}", std::env::consts::EXE_SUFFIX))
}

fn check_in(data: &Path, settings: &Path, limit: Duration) -> Check {
    let program = program_path(data);
    // The approved settings can't be read on a copied computer, so this takes the
    // file. An operator can have named the vault's key file there.
    let Ok(config) = daemon_config::load(settings) else {
        return Check::Unsure;
    };
    let mut stores = vec![data.join(MODULE).join("store.db")];
    let mut entry = None;
    if let Some(config) = config {
        if let Some(StorageConfig::Sqlite { data_home }) = config.storage {
            stores.push(data_home.join("cortexkit").join(MODULE).join("store.db"));
        }
        entry = config
            .modules
            .into_iter()
            .find(|row| row.module_id == MODULE);
    }
    let there = |path: &PathBuf| match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    let (Ok(runs), Ok(stored)) = (
        there(&program),
        stores.iter().try_fold(false, |found, path| {
            Ok::<_, io::Error>(found | there(path)?)
        }),
    ) else {
        return Check::Unsure;
    };
    match (runs, stored) {
        (false, false) if entry.is_none() => return Check::NoVault,
        (true, true) => {}
        _ => return Check::Unsure,
    }
    let settings = entry.map(|row| row.env).unwrap_or_default();
    let args = ["copied", "--check", "--json"].map(Into::into);
    let max = cortexkit_restore::answer::MAX_LINE_BYTES;
    match program::output(&program, &args, &settings, limit, None, max) {
        Some((said, 0)) => read(said.as_bytes()),
        Some((said, UNKNOWN_COMMAND)) if said.as_bytes().is_empty() => Check::TooOld,
        _ => Check::Unsure,
    }
}

fn read(said: &[u8]) -> Check {
    match serde_json::from_slice::<Answer>(said) {
        Ok(Answer { opens: true, .. }) => Check::Opens,
        Ok(Answer { reason, ways, .. }) => {
            let mut known = Vec::new();
            for way in ways.iter().filter_map(|way| Way::from_word(way)) {
                if !known.contains(&way) {
                    known.push(way);
                }
            }
            Check::Closed {
                reason,
                ways: known,
            }
        }
        Err(_) => Check::Unsure,
    }
}

#[cfg(test)]
mod answers {
    use super::*;

    #[test]
    fn only_a_clear_yes_opens_and_unknown_words_are_passed_over() {
        assert_eq!(read(br#"{"opens":true}"#), Check::Opens);
        assert_eq!(
            read(br#"{"opens":false,"reason":"new_reason","ways":["password","card","recovery_key","password"]}"#),
            Check::Closed {
                reason: "new_reason".into(),
                ways: vec![Way::Password, Way::RecoveryKey]
            }
        );
        assert_eq!(
            read(br#"{"opens":false,"reason":"key_missing","ways":[]}"#),
            Check::Closed {
                reason: "key_missing".into(),
                ways: Vec::new()
            }
        );
        for unusable in [
            &b""[..],
            b"yes",
            b"{}",
            br#"{"opens":"true"}"#,
            br#"{"opens":null}"#,
            b"{\"opens\":true}\n{\"opens\":true}",
        ] {
            assert_eq!(read(unusable), Check::Unsure);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;

    const SOON: Duration = Duration::from_secs(20);

    struct Vault(cortexkit_test_support::ScratchDir);

    impl Vault {
        fn new() -> Self {
            Self(cortexkit_test_support::ScratchDir::new("copied-vault"))
        }

        fn program(&self, script: &str) -> &Self {
            let program = self.0.join("bin/ck-claustrum");
            fs::create_dir_all(program.parent().unwrap()).unwrap();
            crate::setup::test_exec::write_executable(
                &program,
                format!("#!/bin/sh\n{script}\n").as_bytes(),
            );
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            self
        }

        fn store(&self) -> &Self {
            fs::create_dir_all(self.0.join("claustrum")).unwrap();
            fs::write(self.0.join("claustrum/store.db"), "store").unwrap();
            self
        }

        fn settings(&self, modules: serde_json::Value) -> &Self {
            let text = json!({"version": 1, "modules": modules}).to_string();
            fs::write(self.0.join("subc.jsonc"), text).unwrap();
            self
        }

        fn check(&self, limit: Duration) -> Check {
            check_in(self.0.path(), &self.0.join("subc.jsonc"), limit)
        }
    }

    #[test]
    fn a_computer_without_a_vault_has_nothing_to_open() {
        assert_eq!(Vault::new().check(SOON), Check::NoVault);
        // Only one of the two is missing, so something is wrong.
        let opens = r#"echo '{"opens":true}'"#;
        assert_eq!(Vault::new().program(opens).check(SOON), Check::Unsure);
        assert_eq!(Vault::new().store().check(SOON), Check::Unsure);
        let entry = json!({"claustrum": {"program": "/bin/false", "enabled": true}});
        assert_eq!(Vault::new().settings(entry).check(SOON), Check::Unsure);
        assert_eq!(
            Vault::new().program(opens).store().check(SOON),
            Check::Opens
        );
    }

    #[test]
    fn a_program_that_fails_hangs_or_is_too_old_decides_nothing() {
        let check = |script: &str, limit| Vault::new().program(script).store().check(limit);
        assert_eq!(
            check("echo '{\"opens\":true}'; exit 1", SOON),
            Check::Unsure
        );
        assert_eq!(
            check("echo '{\"opens\":true}'; exit 2", SOON),
            Check::Unsure
        );
        assert_eq!(
            check("echo 'unexpected argument' >&2; exit 2", SOON),
            Check::TooOld
        );
        assert_eq!(
            check(
                "echo '{\"opens\":true}'; sleep 30",
                Duration::from_millis(200)
            ),
            Check::Unsure
        );
    }

    /// The entry in the settings file can name the operator's own key file. It
    /// must not move the folders in which the vault's program looks.
    #[test]
    fn the_check_gets_the_vaults_own_settings_but_keeps_the_folders_of_ck() {
        let vault = Vault::new();
        let seen = vault.0.join("seen");
        vault
            .program(&format!(
                "[ \"$*\" = 'copied --check --json' ] || exit 9\nenv > '{}'\necho '{{\"opens\":true}}'",
                seen.display()
            ))
            .store()
            .settings(json!({"claustrum": {
                "program": "/bin/false",
                "enabled": true,
                "env": {
                    "CLAUSTRUM_KEY_FILE": "/srv/operator/key",
                    "HOME": "/nowhere",
                    "XDG_DATA_HOME": "/nowhere",
                    "LD_PRELOAD": "/nowhere/other.so",
                    "DYLD_INSERT_LIBRARIES": "/nowhere/other.dylib",
                }
            }}));
        assert_eq!(vault.check(SOON), Check::Opens);
        let seen = fs::read_to_string(seen).unwrap();
        assert!(
            seen.contains("CLAUSTRUM_KEY_FILE=/srv/operator/key\n"),
            "{seen}"
        );
        assert!(!seen.contains("/nowhere"), "{seen}");
        // Nothing else of this process gets through.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(!seen.contains("CARGO_MANIFEST_DIR"), "{seen}");
    }

    #[test]
    fn a_settings_file_that_cant_be_read_decides_nothing() {
        let vault = Vault::new();
        vault.program("echo '{\"opens\":true}'").store();
        fs::write(vault.0.join("subc.jsonc"), "{").unwrap();
        assert_eq!(vault.check(SOON), Check::Unsure);
    }
}
