use std::{path::Path, process::Stdio, time::Duration};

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

impl CommandLine {
    pub(super) fn usable(&self) -> bool {
        self.0.first().is_some_and(|program| Path::new(program).is_absolute())
            && self.0.iter().all(|arg| !arg.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            }))
    }

    pub(super) fn display(&self) -> String {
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
