//! Start a run as a process of its own. It belongs to nobody: the app may close,
//! and the service that started the app restarts during the run.

use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::json;
use subc_daemon::update_runs::{self as records, Seen};

use super::{at, create_private, envelope, error, file_modes, line, Begin, UpdateRun};

/// How long the worker may take to say which run there is.
const ANSWER_LIMIT: Duration = Duration::from_secs(60);
/// Requests that nobody answered or read, because a process was ended.
const OLD_REQUEST: Duration = Duration::from_secs(60 * 60);
#[cfg(target_os = "linux")]
const SCOPE_LIMIT: Duration = Duration::from_secs(3);

/// The run to follow after a start.
pub struct Started {
    pub run_id: String,
    /// It went on already. This is the line that says so, before the first line
    /// of that run.
    pub running: Option<Vec<u8>>,
}

fn request_file(root: &Path, token: &str) -> PathBuf {
    records::folder(root).join(format!(".start-{token}"))
}

/// Start `ck` with `args` and the token of this request at their end as a
/// process of its own, and wait until it says which run there is.
pub fn start_worker(root: &Path, ck: &Path, args: &[OsString]) -> Result<Started, String> {
    file_modes::create_private_directory(&records::folder(root))?;
    forget_old_requests(root);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    let token = format!("{:x}-{nanos:x}", std::process::id());
    let request = request_file(root, &token);
    create_private(&request).map_err(|error| at(&request, error))?;
    let mut args = args.to_vec();
    args.push(token.into());
    let answer = subc_os::spawn_detached(ck, &args)
        .map_err(|error| format!("could not start the update: {error}"))
        .and_then(|pid| wait_for_answer(&request, pid));
    // A worker that is still waiting for its turn now finds no request, and
    // ends without a run.
    let _ = fs::remove_file(&request);
    let answer = answer?;
    if let Some(cause) = answer["failed"].as_str() {
        return Err(cause.to_owned());
    }
    let run_id = answer["run_id"]
        .as_str()
        .filter(|id| records::is_run_id(id))
        .ok_or("the update gave no usable answer")?
        .to_owned();
    let running = answer["running"].is_object().then(|| {
        let text = |key: &str| answer["running"][key].as_str().map(str::to_owned);
        running_line(
            &run_id,
            text("phase"),
            text("component"),
            answer["running"]["can_stop"] == true,
        )
    });
    Ok(Started { run_id, running })
}

/// What a second start prints before the lines of the run that goes on.
pub(super) fn running_line(
    run_id: &str,
    phase: Option<String>,
    component: Option<String>,
    can_stop: bool,
) -> Vec<u8> {
    let mut fields = error(
        "upgrade_running",
        "An update is already running. This is how far it is.",
        false,
        None,
    );
    fields["causes"] = serde_json::Value::Array(vec![crate::causes::new(
        crate::causes::setup::OTHER_INSTALLER_RUNNING,
    )
    .with_started("no")
    .to_json_value()]);
    fields["run_id"] = json!(run_id);
    fields["phase"] = json!(phase);
    fields["component"] = json!(component);
    fields["can_stop"] = json!(can_stop);
    envelope(&mut fields, "error", 0);
    line(fields)
}

fn wait_for_answer(request: &Path, pid: u32) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + ANSWER_LIMIT;
    loop {
        let ended = subc_os::process_identity::liveness(pid, None)
            == subc_os::process_identity::Liveness::Dead;
        // On Windows the file can't be opened while its answer is moved there.
        let answer = fs::read(request).unwrap_or_default();
        if !answer.is_empty() {
            return serde_json::from_slice(&answer).map_err(|error| at(request, error));
        }
        if ended || Instant::now() >= deadline {
            return Err("the update ended before it had started".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The worker's side: begin a run and tell the process that asked for it.
/// `None` means that there is nothing to do here.
pub fn answer_starter(root: &Path, token: &str) -> Option<UpdateRun> {
    #[cfg(target_os = "linux")]
    {
        // The service puts the app into a scope of its own and ends what is in
        // there with it.
        let unit = format!("cortexkit-update-{}.scope", std::process::id());
        if let Err(error) = subc_os::user_scope::enter(&unit, SCOPE_LIMIT) {
            tracing::debug!(%error, "could not enter an own scope");
        }
    }
    let request = request_file(root, token);
    // Whoever asked may have given up while this process waited for its turn.
    let wanted = || request.exists();
    let (run, answer) = match UpdateRun::begin_if(root, true, None, wanted) {
        Ok(Some(Begin::Started(run))) => {
            let answer = json!({"run_id": run.id()});
            (Some(run), answer)
        }
        Ok(Some(Begin::Running(seen))) => {
            let Seen {
                run,
                phase,
                component,
                ..
            } = *seen;
            let answer = json!({"run_id": run.run_id,
                "running": {"phase": phase, "component": component, "can_stop": run.can_stop}});
            (None, answer)
        }
        Ok(None) => return None,
        Err(error) => (None, json!({ "failed": error })),
    };
    for attempt in 0..50 {
        match file_modes::write_atomic(&request, answer.to_string().as_bytes(), 0o600, 0o600) {
            Ok(()) => break,
            // On Windows somebody may be reading the file that this replaces.
            Err(_) if attempt < 49 => thread::sleep(Duration::from_millis(20)),
            Err(error) => tracing::debug!(%error, "could not answer the start of an update"),
        }
    }
    run
}

fn forget_old_requests(root: &Path) {
    for entry in fs::read_dir(records::folder(root)).into_iter().flatten() {
        let Ok(entry) = entry else { continue };
        let old = entry
            .metadata()
            .and_then(|info| info.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > OLD_REQUEST));
        if old && entry.file_name().to_string_lossy().starts_with(".start-") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Started {
    /// Print what comes before the lines of the run itself.
    pub fn introduce(&self, out: &mut impl Write) {
        if let Some(line) = &self.running {
            let _ = out.write_all(line).and_then(|()| out.flush());
        }
    }
}
