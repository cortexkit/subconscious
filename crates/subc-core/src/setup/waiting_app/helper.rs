//! The process that waits for the app to close and then places the version. It
//! belongs to nobody: the app may quit, and everything it started may end.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::{
    super::{desktop::Place, file_modes},
    find, place, running, Failure, Outcome,
};

/// How long the helper waits for the app and for the install lock together.
const LIMIT: Duration = Duration::from_secs(120);
const RETRY: Duration = Duration::from_millis(250);
/// How long the helper may take to show that it runs.
const START_LIMIT: Duration = Duration::from_secs(20);
#[cfg(target_os = "linux")]
const SCOPE_LIMIT: Duration = Duration::from_secs(3);

fn ready_file(root: &Path, token: &str) -> PathBuf {
    root.join("setup").join(format!(".app-helper-{token}"))
}

/// Start `ck` with `args` and the helper's token at their end as a process of
/// its own, and wait until it runs. The answer is `started`, or `nothing` if
/// no version waits.
pub fn start_helper(ck: &Path, args: &[OsString]) -> Outcome {
    let root = match super::super::data_directory() {
        Ok(root) => root,
        Err(error) => return Outcome::Failed(String::new(), Failure::PlaceFailed, error),
    };
    let Some(waiting) = find(&root) else {
        return place::place_now();
    };
    let version = waiting.record.version;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    let token = format!("{:x}-{nanos:x}", std::process::id());
    let ready = ready_file(&root, &token);
    let started = (|| {
        let mut args = args.to_vec();
        args.push(token.as_str().into());
        let pid = subc_os::spawn_detached(ck, &args)
            .map_err(|error| format!("could not start the helper: {error}"))?;
        let deadline = Instant::now() + START_LIMIT;
        while !ready.exists() {
            let ended = subc_os::process_identity::liveness(pid, None)
                == subc_os::process_identity::Liveness::Dead;
            if (ended && !ready.exists()) || Instant::now() >= deadline {
                return Err("the helper ended before it was ready".to_owned());
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&ready);
    match started {
        Ok(()) => Outcome::Started(version),
        Err(error) => Outcome::Failed(version, Failure::PlaceFailed, error),
    }
}

/// The helper itself: show that it runs, then place the version as soon as the
/// app is closed and the install lock is free, for at most two minutes.
pub fn wait_and_place(token: &str) -> Outcome {
    #[cfg(target_os = "linux")]
    {
        // The service puts the app into a scope of its own, and ends what is in
        // there with it.
        let unit = format!("cortexkit-app-update-{}.scope", std::process::id());
        if let Err(error) = subc_os::user_scope::enter(&unit, SCOPE_LIMIT) {
            super::super::presentation::log(format!("could not enter an own scope: {error}"));
        }
    }
    if let Ok(root) = super::super::data_directory() {
        let ready = ready_file(&root, token);
        if ready.parent().is_some_and(Path::is_dir) {
            let _ = file_modes::write_atomic(&ready, b"", 0o600, 0o600);
        }
    }
    wait_within(limit())
}

fn limit() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(limit) = std::env::var("CK_TEST_APP_PLACE_LIMIT_MS")
        .ok()
        .and_then(|limit| limit.parse().ok())
    {
        return Duration::from_millis(limit);
    }
    LIMIT
}

fn wait_within(limit: Duration) -> Outcome {
    let deadline = Instant::now() + limit;
    loop {
        let last = Instant::now() >= deadline;
        // Look before taking the install lock, so that the waiting blocks
        // nobody.
        let blocked = !last
            && crate::setup::data_directory()
                .and_then(|root| Place::installed_at(&root.join("installer-manifest.json")))
                .is_ok_and(|place| running::in_the_way(&place).is_some());
        if !blocked {
            let outcome = place::place_now();
            if last || !matches!(outcome, Outcome::Waiting(..)) {
                return outcome;
            }
        }
        thread::sleep(RETRY.min(deadline.saturating_duration_since(Instant::now())));
    }
}
