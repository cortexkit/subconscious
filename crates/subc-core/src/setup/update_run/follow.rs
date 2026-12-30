//! Print a run's file from its first line to its last, while it grows.

use std::{
    borrow::Cow,
    io::{self, Read as _, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use subc_daemon::update_runs::{self as records, INTERRUPTED};

use super::{envelope, error, line, now_ms};
use crate::setup::MacosTooOld;

const LOOK_EVERY: Duration = Duration::from_millis(100);
const GONE_LIMIT: Duration = Duration::from_secs(120);

/// Print the run `id` to `out`, unchanged, and return its exit code. `None`
/// means that there is no such run. A run that ended without a last line gets
/// one here: `interrupted`, which its file doesn't have.
pub fn follow(root: &Path, id: &str, out: &mut impl Write) -> Result<Option<i32>, String> {
    let Some(mut file) = records::open(root, id)? else {
        return Ok(None);
    };
    let read = |error: io::Error| format!("could not read the run: {error}");
    let mut pending = Vec::new();
    let mut seq = 0;
    loop {
        // Look before reading: what a finished writer wrote is all there then.
        let alive = subc_os::is_readable_lock_held(&file).map_err(read)?;
        file.read_to_end(&mut pending).map_err(read)?;
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let complete: Vec<u8> = pending.drain(..=end).collect();
            if show(out, &complete).is_err() {
                // Nobody reads any more. The run doesn't depend on that.
                return Ok(Some(0));
            }
            let line: Value = serde_json::from_slice(&complete).unwrap_or_default();
            seq = line["seq"].as_u64().unwrap_or(seq);
            if line["type"] == "end" {
                let code = line["exit_code"]
                    .as_i64()
                    .and_then(|code| code.try_into().ok());
                return Ok(Some(code.unwrap_or(1)));
            }
        }
        if !alive {
            if seq == 0 {
                return Ok(None);
            }
            let mut last = error(INTERRUPTED.0, INTERRUPTED.1, true, None);
            last["causes"] = Value::Array(vec![records::interrupted_cause().to_json_value()]);
            envelope(&mut last, "error", seq + 1);
            let mut end = json!({"exit_code": 1, "at_ms": now_ms(), "upgrade": null});
            envelope(&mut end, "end", seq + 2);
            let _ = show(out, &line(last)).and_then(|()| show(out, &line(end)));
            return Ok(Some(1));
        }
        thread::sleep(LOOK_EVERY);
    }
}

/// Wait until the process of the run `id` has ended. After its last line it still
/// deletes old backups. It holds a lock meanwhile, and a command that changes the
/// installation would be refused because of that.
pub fn wait_until_gone(root: &Path, id: &str) -> Result<(), String> {
    let deadline = Instant::now() + GONE_LIMIT;
    let Some(file) = records::open(root, id)? else {
        return Ok(());
    };
    while subc_os::is_readable_lock_held(&file).map_err(|error| error.to_string())? {
        if Instant::now() >= deadline {
            return Err("the update has said its last line but doesn't end".into());
        }
        thread::sleep(LOOK_EVERY);
    }
    Ok(())
}

fn show(out: &mut impl Write, line: &[u8]) -> io::Result<()> {
    out.write_all(line)?;
    out.flush()
}

/// Why a streamed command has no run to show.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    BadArgs,
    /// `ckni` can't ask the person anything.
    Ckni,
    NotInstalled,
    MacosTooOld(MacosTooOld),
    RunNotFound,
    TooLate,
    AlreadyEnded,
    NotStarted,
}

impl Refusal {
    pub(super) fn words(&self) -> (&'static str, Cow<'static, str>) {
        let (code, sentence) = match self {
            Self::BadArgs => (
                "bad_args",
                "Those arguments aren't supported by the update stream.",
            ),
            Self::Ckni => ("ckni", "Updates need the interactive CortexKit executable."),
            Self::NotInstalled => (
                "not_installed",
                "CortexKit isn't set up on this computer yet.",
            ),
            Self::RunNotFound => ("run_not_found", "This update isn't known any more."),
            Self::TooLate => (
                "too_late",
                "This update can't be stopped safely. Let it finish.",
            ),
            Self::AlreadyEnded => ("already_ended", "This update has already ended."),
            Self::NotStarted => ("not_started", "The update couldn't be started. Try again."),
            Self::MacosTooOld(old) => return (MacosTooOld::CODE, old.for_update().into()),
        };
        (code, sentence.into())
    }

    pub(super) fn cause(&self) -> Option<cortexkit_causes::Cause> {
        use crate::causes::{self, setup as words};
        Some(match self {
            Self::BadArgs | Self::Ckni => return None,
            Self::MacosTooOld(old) => old.cause(),
            Self::NotInstalled => causes::new(words::NOT_INSTALLED).with_started("no"),
            Self::RunNotFound => causes::new(words::UPDATE_RUN_NOT_FOUND),
            Self::TooLate => causes::new(words::UPDATE_STOP_TOO_LATE),
            Self::AlreadyEnded => causes::new(words::UPDATE_ALREADY_ENDED),
            Self::NotStarted => causes::new(words::UPDATE_DID_NOT_START),
        })
    }
}

/// Print the whole stream of a command that has no run to show, and return its
/// exit code.
pub fn refuse(
    out: &mut impl Write,
    plan_digest: Option<&str>,
    refusal: Refusal,
    detail: Option<&str>,
) -> i32 {
    let mut start = json!({
        "mode": "upgrade", "dry_run": false, "run_id": null, "at_ms": now_ms(),
        "plan_digest": plan_digest, "version": null, "log_path": null,
    });
    envelope(&mut start, "start", 1);
    let (code, sentence) = refusal.words();
    let mut refused = error(code, &sentence, refusal == Refusal::NotStarted, detail);
    if let Some(cause) = refusal.cause() {
        refused["causes"] = Value::Array(vec![cause.to_json_value()]);
    }
    envelope(&mut refused, "error", 2);
    let mut end = json!({"exit_code": 2, "at_ms": now_ms(), "upgrade": null});
    envelope(&mut end, "end", 3);
    for fields in [start, refused, end] {
        let _ = show(out, &line(fields));
    }
    2
}
