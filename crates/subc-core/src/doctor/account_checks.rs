//! Whether the CortexKit account is scheduled for deletion, read from the
//! installed `ck-account` program.
//!
//! Only a running deletion (`state` = `"pending"` with a millisecond time)
//! produces a finding. Every other outcome — program missing, nobody signed in,
//! no network, a refusal, unreadable JSON, or a slow answer — is quiet.

use std::{
    env,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local};
use serde_json::{json, Value};

use crate::setup;

use super::report::{Finding, Layer, Severity};

pub(super) const FINDING_ID: &str = "account.deletion_pending";
pub(super) const CANCEL_COMMAND: &str = "ck account delete --cancel";

/// The other local checks have a 5-second budget; a hanging `ck-account` gets
/// at most 4 seconds and runs beside them so it never adds to the pass's time.
pub(super) const BUDGET: Duration = Duration::from_secs(4);
/// The part of it in which a hanging program is ended.
pub(super) const ENDING: Duration = Duration::from_millis(500);

/// A status document is small. Anything past this is drained but discarded, so
/// neither memory nor a full stdout pipe can stall the child or this pass.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Reads `ck-account status --json` from CortexKit's own program folder, never
/// from PATH. Returns the `execute_after_ms` of a pending deletion, if any.
pub(super) fn pending_deletion(deadline: Instant) -> Option<u64> {
    let path = installed_program()?;
    let stdout = run_status_command(&path, deadline)?;
    deletion_from_status(&stdout)
}

/// A computer that another device added to the account with a code, and that nobody
/// has pressed Continue on.
#[derive(Debug, PartialEq, Eq)]
pub struct AddedNotUsed {
    /// What the person calls the device that added it.
    pub by: Option<String>,
}

/// Asks the same program whether this computer waits for that press. `None` also
/// where it can't be known: an older program doesn't say it.
pub fn added_not_used(deadline: Instant) -> Option<AddedNotUsed> {
    let stdout = run_status_command(&installed_program()?, deadline)?;
    added_from_status(&stdout)
}

fn added_from_status(bytes: &[u8]) -> Option<AddedNotUsed> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let added = root.get("added_not_used")?.as_object()?;
    let by = added.get("by").and_then(Value::as_str).map(|name| {
        let plain: String = name.chars().filter(|c| !c.is_control()).collect();
        plain.trim().to_owned()
    });
    Some(AddedNotUsed {
        by: by.filter(|name| !name.is_empty()),
    })
}

fn installed_program() -> Option<PathBuf> {
    // `setup::components` names Account's one binary ("ck-account"); its place
    // is `<data home>/bin`, where setup and `ck` itself find managed programs.
    let target = match setup::PlatformObservation::current() {
        setup::PlatformObservation::Supported(target) => target,
        setup::PlatformObservation::Unsupported(_) => setup::AlphaTarget::LinuxX64,
    };
    let name = setup::component_binaries_for_target(setup::Component::Account, target).first()?;
    let path = setup::data_directory()
        .ok()?
        .join("bin")
        .join(format!("{name}{}", env::consts::EXE_SUFFIX));
    if path.is_absolute() {
        Some(path)
    } else {
        // An absolute path never triggers a PATH search in the OS loader.
        env::current_dir().ok().map(|dir| dir.join(path))
    }
}

fn run_status_command(path: &Path, deadline: Instant) -> Option<Vec<u8>> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut child = Command::new(path)
        .args(["status", "--json"])
        // As in `ck`'s hand-over to an external command: on a terminal without
        // a desktop prompt, "Verify it's you" reads the password through a
        // terminal-confirm helper started by the process being confirmed.
        // `ck doctor` starts none for `ck-account`, so an inherited variable
        // pointing at another process's helper must not be passed on.
        // Every other environment variable stays inherited, as `ck` passes it.
        .env_remove(subc_client_rs::terminal_confirm::AGENT_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(mut stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return None;
    };

    // Drain stdout on a helper thread so a large answer cannot fill the pipe
    // while we poll for exit. Stop only at EOF, keeping the bounded prefix.
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut chunk = [0u8; 8192];
        let ok = loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break true,
                Ok(n) => {
                    if kept.len() < MAX_OUTPUT_BYTES {
                        let count = (MAX_OUTPUT_BYTES - kept.len()).min(n);
                        kept.extend_from_slice(&chunk[..count]);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break false,
            }
        };
        let _ = done_tx.send((ok, kept));
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                let pause = Duration::from_millis(10)
                    .min(deadline.saturating_duration_since(Instant::now()));
                thread::sleep(pause);
            }
            Ok(None) | Err(_) => {
                kill_and_reap(&mut child);
                return None;
            }
        }
    };
    // `try_wait` already reaped the child. Bound the wait for stdout EOF too,
    // in case a grandchild inherited the pipe's write end and never closes it.
    let (read_ok, bytes) = done_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?;
    (status.success() && read_ok).then_some(bytes)
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn deletion_from_status(bytes: &[u8]) -> Option<u64> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let deletion = root.get("deletion")?;
    if deletion.is_null() {
        return None;
    }
    let object = deletion.as_object()?;
    if object.get("state")?.as_str()? != "pending" {
        return None;
    }
    object.get("execute_after_ms")?.as_u64()
}

pub(super) fn finding(execute_after_ms: u64) -> Option<Finding> {
    let when = local_day_time(execute_after_ms)?;
    Some(Finding::new(
        FINDING_ID,
        Layer::Service,
        Severity::Warning,
        format!(
            "Your CortexKit account will be deleted, not before {when}. To keep it: `{CANCEL_COMMAND}`"
        ),
        json!({
            "execute_after_ms": execute_after_ms,
            "when": when,
            "command": CANCEL_COMMAND,
        }),
    ))
}

/// Local day, date and clock time. The date is there because the deletion can be
/// more than a week away.
fn local_day_time(ms: u64) -> Option<String> {
    let time = i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)?;
    Some(
        time.with_timezone(&Local)
            .format("%A, %-d %B, %H:%M")
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_account_deletion_status_accepts_only_pending_with_integer_time() {
        let ms = 1_800_172_800_000_u64;
        let pending = json!({"deletion": {"state": "pending", "execute_after_ms": ms}});
        assert_eq!(
            deletion_from_status(pending.to_string().as_bytes()),
            Some(ms)
        );

        let quiet = [
            r#"{"deletion":null}"#.to_owned(),
            r#"{}"#.to_owned(),
            r#"{"deletion":{"state":"cancelled","execute_after_ms":1800172800000}}"#.to_owned(),
            r#"{"deletion":{"state":"executed","execute_after_ms":1800172800000}}"#.to_owned(),
            r#"{"deletion":{"state":"PENDING","execute_after_ms":1800172800000}}"#.to_owned(),
            r#"{"deletion":{"state":"pending"}}"#.to_owned(),
            r#"{"deletion":{"state":"pending","execute_after_ms":null}}"#.to_owned(),
            r#"{"deletion":{"state":"pending","execute_after_ms":"1800172800000"}}"#.to_owned(),
            r#"{"deletion":{"state":"pending","execute_after_ms":-1}}"#.to_owned(),
            r#"{"deletion":{"state":"pending","execute_after_ms":1800172800000.5}}"#.to_owned(),
            r#"{"deletion":{"state":"pending","execute_after_ms":true}}"#.to_owned(),
            r#"{"deletion":{"state":123,"execute_after_ms":1800172800000}}"#.to_owned(),
            r#"{"deletion":[]}"#.to_owned(),
            r#"{"deletion":"pending"}"#.to_owned(),
            r#"{"deletion":null,"state":"pending","execute_after_ms":1800172800000}"#.to_owned(),
            r#"[{"deletion":{"state":"pending","execute_after_ms":1800172800000}}]"#.to_owned(),
            "null".to_owned(),
            "not json".to_owned(),
            String::new(),
        ];
        for text in quiet {
            assert_eq!(
                deletion_from_status(text.as_bytes()),
                None,
                "unexpected finding for {text:?}"
            );
        }
        assert_eq!(deletion_from_status(&[0xff, 0xfe, 0xfd]), None);
    }

    #[test]
    fn a_computer_that_waits_for_continue_is_read_with_the_name_that_added_it() {
        let read = |status: Value| added_from_status(status.to_string().as_bytes());
        let by = |name: Option<&str>| {
            Some(AddedNotUsed {
                by: name.map(str::to_owned),
            })
        };
        assert_eq!(
            read(json!({"added_not_used": {"by": " Studio\n", "at_ms": 1}})),
            by(Some("Studio"))
        );
        assert_eq!(read(json!({"added_not_used": {"at_ms": 1}})), by(None));
        for quiet in [json!({}), json!({"added_not_used": null}), json!([])] {
            assert_eq!(read(quiet), None);
        }
    }

    #[test]
    fn doctor_account_deletion_finding_is_a_service_warning_with_local_time() {
        let ms = 1_800_172_800_000_u64;
        let row = finding(ms).expect("valid timestamp makes a finding");
        let when = DateTime::from_timestamp_millis(ms as i64)
            .unwrap()
            .with_timezone(&Local)
            .format("%A, %-d %B, %H:%M")
            .to_string();
        assert_eq!(row.id, FINDING_ID);
        assert_eq!(row.layer, Layer::Service);
        assert_eq!(row.severity, Severity::Warning);
        assert_eq!(row.owner, "ck");
        assert!(row.fix.is_none());
        assert_eq!(
            row.summary,
            format!("Your CortexKit account will be deleted, not before {when}. To keep it: `{CANCEL_COMMAND}`")
        );
        assert_eq!(
            row.evidence,
            json!({"execute_after_ms": ms, "when": when, "command": CANCEL_COMMAND})
        );
        assert!(finding(u64::MAX).is_none());
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn process_exists(pid: u32) -> bool {
            rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid as i32).unwrap())
                .is_ok()
        }

        #[test]
        fn doctor_account_deletion_probe_kills_and_reaps_a_hung_program() {
            let scratch = cortexkit_test_support::ScratchDir::new("doctor-account-hung");
            let pid_file = scratch.path().join("pid");
            let program = script(
                scratch.path(),
                "ck-account",
                &format!("echo $$ > '{}'\nexec /bin/sleep 30", pid_file.display()),
            );
            let start = Instant::now();
            let deadline = start + Duration::from_millis(400);
            assert_eq!(run_status_command(&program, deadline), None);
            let elapsed = start.elapsed();
            assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
            let pid: u32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(!process_exists(pid), "child {pid} still exists");
        }

        #[test]
        fn doctor_account_deletion_probe_handles_large_output_and_exit_status() {
            let scratch = cortexkit_test_support::ScratchDir::new("doctor-account-large");
            // 200 KiB written after the JSON line exceeds the OS pipe buffer;
            // without a concurrent reader the child would block before exiting.
            let big = script(
                scratch.path(),
                "ck-account-big",
                r#"awk 'BEGIN { print "{\"deletion\":{\"state\":\"pending\",\"execute_after_ms\":1800172800000}}"; for (i = 0; i < 200000; i++) printf " " }'"#,
            );
            let out = run_status_command(&big, Instant::now() + Duration::from_secs(4))
                .expect("large pending status succeeds");
            assert_eq!(out.len(), MAX_OUTPUT_BYTES, "kept prefix is capped");
            assert_eq!(deletion_from_status(&out), Some(1_800_172_800_000));

            let refuses = script(
                scratch.path(),
                "ck-account-exit1",
                r#"printf '{"deletion":{"state":"pending","execute_after_ms":1800172800000}}'; echo 'refused' >&2; exit 1"#,
            );
            assert_eq!(
                run_status_command(&refuses, Instant::now() + Duration::from_secs(4)),
                None
            );

            let missing = scratch.path().join("not-there");
            assert_eq!(
                run_status_command(&missing, Instant::now() + Duration::from_secs(4)),
                None
            );
        }
    }
}
