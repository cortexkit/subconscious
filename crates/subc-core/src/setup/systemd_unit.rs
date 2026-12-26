//! Where `ck setup` writes the daemon's systemd user unit, and the check that
//! the user manager loads it from there.
//!
//! The user manager searches `$XDG_CONFIG_HOME/systemd/user` when that
//! variable is set to an absolute path and `$HOME/.config/systemd/user`
//! otherwise; a unit written anywhere else is never found by name. What counts
//! is the variable of the user manager, which can differ from the shell's.

use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

use subc_transport::ServiceHomes;

use super::{inventory::Inventory, runtime::CommandRunner};

pub(super) const UNIT_NAME: &str = "cortexkit-subc.service";

/// The user unit directory the systemd user manager searches for this
/// session's configuration.
pub(super) fn unit_directory(user_home: &Path, xdg_config_home: Option<&OsStr>) -> PathBuf {
    match xdg_config_home.map(Path::new) {
        Some(config_home) if config_home.is_absolute() => config_home.join("systemd").join("user"),
        _ => user_home.join(".config").join("systemd").join("user"),
    }
}

/// The unit path for this process's environment, or the one where the user
/// manager looks when it doesn't have the variable that this process has.
pub(super) fn session_unit_path<R: CommandRunner + ?Sized>(
    user_home: &Path,
    runner: &mut R,
) -> PathBuf {
    let config_home = std::env::var_os("XDG_CONFIG_HOME");
    unit_path(user_home, config_home.as_deref(), runner)
}

fn unit_path<R: CommandRunner + ?Sized>(
    user_home: &Path,
    config_home: Option<&OsStr>,
    runner: &mut R,
) -> PathBuf {
    let here = unit_directory(user_home, config_home).join(UNIT_NAME);
    let usual = unit_directory(user_home, None).join(UNIT_NAME);
    if here == usual {
        return here;
    }
    if let Some(of_manager) = manager_config_home(user_home, runner) {
        return unit_directory(user_home, of_manager.as_deref()).join(UNIT_NAME);
    }
    // The unit that setup wrote for a shell with this folder says so. And a unit
    // in the usual place, with none here, is the one that is installed: the
    // shell names another folder than it did then.
    let is_usual = fs::read_to_string(&usual).is_ok_and(|unit| {
        !here.is_file()
            || ServiceHomes::in_definition(&unit).config.as_deref() == config_home.map(Path::new)
    });
    if is_usual {
        usual
    } else {
        here
    }
}

/// The user manager's own `XDG_CONFIG_HOME`, or `None` when no manager of the
/// account with this home folder answers.
fn manager_config_home<R: CommandRunner + ?Sized>(
    user_home: &Path,
    runner: &mut R,
) -> Option<Option<OsString>> {
    let args = ["--user", "show-environment"].map(str::to_owned);
    let result = runner
        .run("systemctl", &args)
        .ok()
        .filter(|result| result.success)?;
    let value = |name: &str| {
        result
            .stdout
            .lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(key, value)| (key == name).then_some(value))
    };
    if Path::new(value("HOME")?) != user_home {
        return None;
    }
    match value("XDG_CONFIG_HOME") {
        // systemctl quotes unusual characters for a shell.
        Some(quoted) if quoted.starts_with("$'") => None,
        value => Some(value.map(OsString::from)),
    }
}

/// The file the user manager says it loads the unit from: `Ok(None)` when it
/// names none (the unit is not in its search path). A `systemctl show` that
/// fails is an error: what the name means is then unknown.
pub(super) fn loaded_fragment<R: CommandRunner + ?Sized>(
    runner: &mut R,
) -> Result<Option<PathBuf>, String> {
    let args = [
        "--user".to_string(),
        "show".to_string(),
        "-p".to_string(),
        "FragmentPath".to_string(),
        UNIT_NAME.to_string(),
    ];
    let result = runner.run("systemctl", &args)?;
    if !result.success {
        return Err(format!(
            "refusal: could not ask the systemd user manager which file it loads {UNIT_NAME} from (systemctl said: {}); ck does not act on the unit by name without knowing",
            result.explanation()
        ));
    }
    Ok(result
        .stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("FragmentPath="))
        .map(str::trim)
        .filter(|fragment| !fragment.is_empty())
        .map(PathBuf::from))
}

fn same_file(left: &Path, right: &Path) -> bool {
    left == right
        || fs::canonicalize(left)
            .ok()
            .zip(fs::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

/// Refuses unless the user manager names `definition` as the file it loads
/// the unit from. Used after a reload, before anything is done to the unit
/// by name.
pub(crate) fn verify_fragment<R: CommandRunner + ?Sized>(
    definition: &Path,
    runner: &mut R,
) -> Result<(), String> {
    match loaded_fragment(runner)? {
        Some(fragment) if same_file(&fragment, definition) => Ok(()),
        loaded => Err(format!(
            "refusal: setup's {UNIT_NAME} is {}, but the systemd user manager loads it from {}; check XDG_CONFIG_HOME for the user manager (`systemctl --user show-environment`) and run ck setup again from a shell with the same value",
            definition.display(),
            loaded.map_or_else(
                || "no file (the unit was not found in its search path)".to_string(),
                |fragment| fragment.display().to_string()
            )
        )),
    }
}

/// For observation: refuses when the user manager loads the unit from a
/// file other than setup's `definition` or one of `also_setups` (setup's
/// own unit recorded at the other configuration root, which a migration is
/// moving). A manager that loads no file is left to registration, which
/// verifies the fragment after its reload.
pub(crate) fn refuse_foreign_fragment<R: CommandRunner + ?Sized>(
    definition: &Path,
    also_setups: &[PathBuf],
    runner: &mut R,
) -> Result<(), String> {
    let Some(fragment) = loaded_fragment(runner)? else {
        return Ok(());
    };
    if same_file(&fragment, definition) || also_setups.iter().any(|path| same_file(&fragment, path))
    {
        return Ok(());
    }
    Err(format!(
        "refusal: the systemd user manager loads {UNIT_NAME} from {}, not from setup's {}; that unit is not setup's, so ck will not start, restart or remove it. Remove or rename it (or fix XDG_CONFIG_HOME for the user manager) and run ck setup again",
        fragment.display(),
        definition.display()
    ))
}

/// Setup's unit recorded at a path other than `definition`: the other of
/// `$XDG_CONFIG_HOME` and `$HOME/.config`.
pub(super) fn recorded_elsewhere(definition: &Path, inventory: &Inventory) -> Option<PathBuf> {
    inventory
        .paths_for_kind("runtime-definition")
        .into_iter()
        .find(|path| path != definition && path.file_name() == Some(OsStr::new(UNIT_NAME)))
}

/// The contents of a regular file (never through a link), or `None` when
/// nothing is there.
pub(super) fn regular_contents(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read(path)
            .map(Some)
            .map_err(|error| format!("could not read {}: {error}", path.display())),
        Ok(_) => Err(format!(
            "refusal: {} is not a regular file; setup does not move or replace it",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::setup::runtime::CommandResult;
    use cortexkit_test_support::ScratchDir;

    /// The answer to `systemctl --user show-environment`, if there is one.
    struct Manager(Option<String>);

    impl CommandRunner for Manager {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(
                (program, args.join(" ").as_str()),
                ("systemctl", "--user show-environment")
            );
            Ok(CommandResult {
                success: self.0.is_some(),
                stdout: self.0.clone().unwrap_or_default(),
                ..Default::default()
            })
        }
    }

    #[test]
    fn the_unit_lies_where_the_user_manager_looks() {
        let home = ScratchDir::new("unit-place");
        let shell = OsStr::new("/etc/ada");
        let here = Path::new("/etc/ada/systemd/user").join(UNIT_NAME);
        let usual = home.join(".config/systemd/user").join(UNIT_NAME);
        let place =
            |answer: Option<String>| unit_path(home.path(), Some(shell), &mut Manager(answer));
        let own = format!("HOME={}\nLANG=C\n", home.path().display());

        assert_eq!(place(Some(own.clone())), usual);
        assert_eq!(
            place(Some(format!("{own}XDG_CONFIG_HOME=/etc/ada\n"))),
            here
        );
        // Without an answer for this account, the shell's folder counts.
        for unknown in [
            None,
            Some(String::new()),
            Some("HOME=/home/other\n".into()),
            Some(format!("{own}XDG_CONFIG_HOME=$'/a\\tb'\n")),
        ] {
            assert_eq!(place(unknown), here);
        }
        fs::create_dir_all(usual.parent().unwrap()).unwrap();
        fs::write(
            &usual,
            "[Service]\nEnvironment=\"XDG_CONFIG_HOME=/etc/ada\"\n",
        )
        .unwrap();
        assert_eq!(place(None), usual);
        fs::write(&usual, "[Service]\nExecStart=/x/ck-subc\n").unwrap();
        assert_eq!(place(None), usual, "no unit is in the shell's folder");
    }
}
