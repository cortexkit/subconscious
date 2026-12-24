//! Hands a confinement profile to the launcher and waits for its verdict.

use std::{
    ffi::OsString,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    process::{Child, Command},
};

use super::{Confinement, Refusal};
use crate::adapter::ProcessTree;

/// Longer than every reason code, so an overlong answer is cut and unknown.
const REPORT_LIMIT: usize = 64;

impl Confinement {
    /// Start `program` through `launcher` under `profile`. `configure` sets the
    /// environment, working folder and standard streams, as for any child.
    ///
    /// Returns only after the launcher confirmed that the sandbox was applied
    /// and the program started. On an error everything it started is gone.
    pub(crate) async fn start(
        self: &Arc<Self>,
        launcher: &Path,
        program: &str,
        args: &[String],
        profile: Vec<u8>,
        budget: Duration,
        configure: impl FnOnce(&mut Command),
    ) -> Result<(Child, ProcessTree), Refusal> {
        let budget = budget.min(self.host.launch_report_budget);
        let mut started = None;
        let verdict = tokio::time::timeout(budget, async {
            let spawned = {
                let _launching = self.launching.lock().await;
                spawn(launcher, program, args, configure)
            };
            let (child, profile_input, failure_output) =
                spawned.map_err(|_| Refusal::SandboxFailed("launcher_unusable"))?;
            let tree = ProcessTree::led_by(&child);
            started = Some((child, tree));
            report(profile_input, failure_output, &profile).await
        })
        .await
        .unwrap_or(Err(Refusal::SandboxFailed("launcher_timed_out")));
        match (verdict, started) {
            (Ok(()), Some(started)) => Ok(started),
            (verdict, started) => {
                if let Some((mut child, tree)) = started {
                    tree.terminate();
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
                Err(verdict
                    .err()
                    .unwrap_or(Refusal::SandboxFailed("launcher_unusable")))
            }
        }
    }
}

/// Spawn the launcher with the read end of a profile pipe and the write end of
/// a failure pipe. Returns this process's ends.
///
/// Both pipes are made, passed on and closed here while the child-creation lock
/// is held. Every other child of the adapter takes that lock, so none can
/// inherit an end while it is inheritable. A leaked failure pipe would keep the
/// verdict open, and a leaked profile pipe would show the profile to a server.
fn spawn(
    launcher: &Path,
    program: &str,
    args: &[String],
    configure: impl FnOnce(&mut Command),
) -> std::io::Result<(Child, OwnedFd, OwnedFd)> {
    let _creation = subc_os::child_spawn::creation_lock();
    let (profile_child, profile_parent) = std::io::pipe()?;
    let (failure_parent, failure_child) = std::io::pipe()?;
    let mut command = Command::new(launcher);
    command
        .arg("--profile-fd")
        .arg(profile_child.as_raw_fd().to_string())
        .arg("--failure-fd")
        .arg(failure_child.as_raw_fd().to_string())
        .arg("--")
        .arg(OsString::from(program))
        .args(args)
        // The launcher keeps this group, so stopping the group reaches the
        // server behind every process the launcher puts in between.
        .process_group(0);
    configure(&mut command);
    let inheritable = rustix::io::FdFlags::empty();
    rustix::io::fcntl_setfd(&profile_child, inheritable)?;
    rustix::io::fcntl_setfd(&failure_child, inheritable)?;
    let child = command.spawn();
    // Close the inheritable ends before the lock is released.
    drop((profile_child, failure_child));
    Ok((child?, profile_parent.into(), failure_parent.into()))
}

/// Send the profile and wait for the failure pipe to close or name a reason.
async fn report(
    profile_input: OwnedFd,
    failure_output: OwnedFd,
    profile: &[u8],
) -> Result<(), Refusal> {
    let unusable = |_| Refusal::SandboxFailed("launcher_unusable");
    let mut input = pipe::Sender::from_owned_fd(profile_input).map_err(unusable)?;
    let mut output = pipe::Receiver::from_owned_fd(failure_output).map_err(unusable)?;
    let mut sent = false;
    let answer = {
        let send = async {
            // A launcher that refuses early closes its end; its reason counts.
            let written = input.write_all(profile).await;
            drop(input);
            written.is_ok()
        };
        let receive = async {
            let mut answer = Vec::new();
            let mut chunk = [0; REPORT_LIMIT];
            loop {
                match output.read(&mut chunk).await {
                    Ok(0) => return Ok(answer),
                    Ok(count) => answer.extend_from_slice(&chunk[..count]),
                    Err(error) => return Err(unusable(error)),
                }
                if answer.ends_with(b"\n") || answer.len() >= REPORT_LIMIT {
                    return Ok(answer);
                }
            }
        };
        tokio::pin!(send, receive);
        loop {
            tokio::select! {
                biased;
                written = &mut send, if !sent => {
                    sent = written;
                    if !written {
                        break receive.await?;
                    }
                }
                answer = &mut receive => break answer?,
            }
        }
    };
    if !answer.is_empty() {
        return Err(refusal_for(&answer));
    }
    // The pipe also closes empty when the launcher dies. It can't have started
    // the program confined if it never took the whole profile.
    if sent {
        Ok(())
    } else {
        Err(Refusal::SandboxFailed("launcher_gave_no_reason"))
    }
}

/// Only codes known here are repeated, so the launcher's output can never
/// reach a reply or a log.
fn refusal_for(answer: &[u8]) -> Refusal {
    let code = answer.strip_suffix(b"\n").unwrap_or_default();
    let is = |known: &str| code == known.as_bytes();
    for known in [
        "bubblewrap_missing",
        "bubblewrap_too_old",
        "user_namespaces_blocked",
        "landlock_unavailable",
        "network_off_unenforceable",
    ] {
        if is(known) {
            return Refusal::AccessUnavailable(known);
        }
    }
    for known in [
        "profile_invalid",
        "profile_version_mismatch",
        "rule_rejected",
        "deny_check_failed",
    ] {
        if is(known) {
            return Refusal::SandboxFailed(known);
        }
    }
    if is("target_exec_failed") {
        return Refusal::ProgramFailed;
    }
    Refusal::SandboxFailed("unknown_reason")
}
