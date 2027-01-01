use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{
    driver::recovery_error,
    entries::App,
    journal::Locked,
    pages::{self, Presentation},
    protocol::{self, OwnAppsParts, Refusal, Running, RunningKind},
};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub(super) struct CommandLine(pub(super) Vec<String>);

/// The names under which OpenCode's installers put it on the `PATH`.
const COMMANDS: [&str; 2] = ["opencode2", "opencode"];

/// The program that a shell runs for `name`.
fn on_path(name: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|folder| folder.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .find(|program| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                program
                    .metadata()
                    .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            {
                program.is_file()
            }
        })
}

impl CommandLine {
    pub(super) fn usable(&self) -> bool {
        self.0.first().is_some_and(|program| Path::new(program).is_absolute())
            && self.0.iter().all(|arg| !arg.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            }))
    }

    /// As the person types it: by its name where the shell finds the same program, and
    /// otherwise with its whole path.
    pub(super) fn display(&self) -> String {
        std::env::var_os("PATH")
            .and_then(|path| self.by_name(&path))
            .unwrap_or_else(|| self.in_full())
    }

    fn by_name(&self, path: &OsStr) -> Option<String> {
        let (program, args) = self.0.split_first()?;
        // A word that a shell could read in another way stays in the quoted form.
        let plain = |arg: &String| {
            !arg.is_empty()
                && arg
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        };
        if !args.iter().all(plain) {
            return None;
        }
        let program = std::fs::canonicalize(program).ok()?;
        let name = COMMANDS.into_iter().find(|name| {
            on_path(name, path)
                .and_then(|found| std::fs::canonicalize(found).ok())
                .is_some_and(|found| found == program)
        })?;
        Some(format!("{name} {}", args.join(" ")))
    }

    fn in_full(&self) -> String {
        let args = self
            .0
            .iter()
            .map(|arg| {
                if cfg!(windows) {
                    format!("'{}'", arg.replace('\'', "''"))
                } else {
                    format!("'{}'", arg.replace('\'', "'\\''"))
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        if cfg!(windows) {
            format!("& {args}")
        } else {
            args
        }
    }

    async fn run(&self) -> bool {
        if !self.usable() {
            return false;
        }
        let [program, args @ ..] = self.0.as_slice() else {
            return false;
        };
        // Windows Command runs batch files through cmd.exe, even without an explicit shell.
        #[cfg(windows)]
        if [".bat", ".cmd"].into_iter().any(|ext| {
            program
                .trim_end_matches([' ', '.'])
                .to_ascii_lowercase()
                .ends_with(ext)
        }) {
            return false;
        }
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Only the command we launch can time out, not the OpenCode service itself.
            .kill_on_drop(true);
        tokio::time::timeout(
            Duration::from_secs(30),
            subc_os::child_spawn::tokio_status(&mut command),
        )
        .await
        .is_ok_and(|status| status.is_ok_and(|status| status.success()))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Restart {
    pid: Option<u32>,
    start: CommandLine,
}

impl Restart {
    fn already_running(&self, running: &Running) -> bool {
        running.kind == RunningKind::Service
            && (self.pid.is_some() && self.pid == running.pid
                || running.start.as_ref() == Some(&self.start))
    }
}

pub(super) struct StopAttempt {
    restart: Restart,
    pub(super) stop: CommandLine,
    pub(super) succeeded: bool,
    pub(super) check_until: tokio::time::Instant,
}

impl StopAttempt {
    pub(super) fn same_process(&self, running: &Running) -> bool {
        running.kind == RunningKind::Service
            && match (self.restart.pid, running.pid) {
                (Some(original), Some(current)) => original == current,
                _ => running.stop.as_ref() == Some(&self.stop),
            }
    }

    pub(super) fn forget(self, lock: &mut Locked) -> Result<(), Refusal> {
        lock.update(|journal| journal.restart_services.retain(|row| row != &self.restart))
            .map_err(|()| recovery_error())
    }
}

pub(super) async fn stop(
    lock: &mut Locked,
    running: &Running,
    stop: &CommandLine,
    start: &CommandLine,
) -> Result<StopAttempt, Refusal> {
    let restart = Restart {
        pid: running.pid,
        start: start.clone(),
    };
    // Save the restart before running stop, so a killed ck can't lose it.
    if !lock.current().restart_services.contains(&restart) {
        lock.update(|journal| journal.restart_services.push(restart.clone()))
            .map_err(|()| recovery_error())?;
    }
    let succeeded = stop.run().await;
    Ok(StopAttempt {
        restart,
        stop: stop.clone(),
        succeeded,
        check_until: tokio::time::Instant::now() + Duration::from_secs(30),
    })
}

pub(super) async fn restart(
    lock: &mut Locked,
    parts: &mut impl OwnAppsParts,
    ui: &impl Presentation,
) {
    let restarts = lock.current().restart_services.clone();
    if restarts.is_empty() {
        return;
    }
    let observed = protocol::personal_apps(parts, ui.terminal()).await.ok();
    let running = observed
        .as_ref()
        .and_then(|inventory| {
            super::work::app_rows(inventory, App::OpenCode)
                .ok()?
                .running
                .as_deref()
        })
        .unwrap_or_default();
    let mut started = Vec::new();
    for restart in restarts {
        if running.iter().any(|row| restart.already_running(row))
            || started.contains(&restart.start)
            || restart.start.run().await
        {
            started.push(restart.start.clone());
            if lock
                .update(|journal| journal.restart_services.retain(|row| row != &restart))
                .is_err()
            {
                pages::notice(
                    ui,
                    "CortexKit couldn't save that OpenCode is running again.",
                );
            }
        } else {
            pages::notice(
                ui,
                format!(
                    "CortexKit couldn't start OpenCode again. Run this in a terminal: {}",
                    restart.start.display()
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_argv_fixture() {
        if let Some(path) = std::env::args().find_map(|arg| {
            arg.strip_prefix("service-argv=")
                .map(Path::new)
                .map(Path::to_owned)
        }) {
            std::fs::write(path, "literal argv").unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_shown_by_its_name_only_where_the_shell_finds_the_same_program() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let temp = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let folder = temp.path().join(name);
            std::fs::create_dir(&folder).unwrap();
            folder
        };
        let program_at = |path: PathBuf, mode| {
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let (package, bin, other, damaged) = (
            folder("node_modules"),
            folder("bin"),
            folder("other"),
            folder("damaged"),
        );
        let program = program_at(package.join("opencode.exe"), 0o755);
        symlink(&program, bin.join("opencode2")).unwrap();
        program_at(other.join("opencode2"), 0o755);
        program_at(damaged.join("opencode2"), 0o644);
        let command = |args: &[&str]| {
            CommandLine(
                std::iter::once(program.to_str().unwrap())
                    .chain(args.iter().copied())
                    .map(str::to_owned)
                    .collect(),
            )
        };
        let shown = |command: &CommandLine, folders: &[&PathBuf]| {
            command.by_name(&std::env::join_paths(folders).unwrap())
        };
        let stop = command(&["service", "stop"]);
        let short = Some("opencode2 service stop".to_owned());
        assert_eq!(shown(&stop, &[&bin]), short);
        assert_eq!(shown(&stop, &[&damaged, &bin, &other]), short);
        assert_eq!(
            shown(&stop, &[&other, &bin]),
            None,
            "the shell runs another one"
        );
        assert_eq!(shown(&stop, &[&package]), None, "no such name there");
        assert_eq!(shown(&command(&["service", "$HOME"]), &[&bin]), None);
        assert_eq!(
            stop.in_full(),
            format!("'{}' 'service' 'stop'", program.display())
        );
    }

    #[tokio::test]
    async fn service_program_receives_literal_argv() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("a literal 'argument'; $HOME");
        let program = std::env::current_exe().unwrap();
        let command = CommandLine(vec![
            program.to_str().unwrap().into(),
            "--exact".into(),
            "setup::own_apps::service::tests::service_argv_fixture".into(),
            "--".into(),
            format!("service-argv={}", marker.display()),
        ]);
        assert!(command.run().await);
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "literal argv");
    }
}
