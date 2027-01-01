use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use subc_control::{UpgradeCheckReason, UpgradeCheckReport};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::{self, Instant};
use tracing::{debug, warn};

pub(super) const CHECK_DEADLINE: Duration = Duration::from_secs(120);
/// The next run goes on with what one that was stopped has left.
const CLEAN_UP_DEADLINE: Duration = Duration::from_secs(120);
const FINISH_DEADLINE: Duration = Duration::from_secs(60);
const HUB_JOIN_DEADLINE: Duration = Duration::from_secs(8 * 60);
// ck can emit 1 MiB of Markdown notes in addition to the upgrade report itself.
pub(super) const STDOUT_CAP: u64 = 2 * 1024 * 1024;

/// Where this install's `ck` can be, the current place first. The installer and
/// setup put it in `cmd` beside `bin`; older installs have it in `bin`. A daemon
/// outside an install's `bin` uses its own directory. This doesn't consult the
/// filesystem.
pub(crate) fn ck_places(daemon: &Path) -> Vec<PathBuf> {
    let bundle_executable = Path::new("Subconscious.app/Contents/MacOS/ck-subc");
    let install = if daemon.ends_with(bundle_executable) {
        daemon.ancestors().nth(5)
    } else {
        daemon
            .parent()
            .filter(|directory| directory.ends_with("bin"))
            .and_then(Path::parent)
    };
    let directories = match install {
        Some(install) => vec![install.join("cmd"), install.join("bin")],
        None => daemon.parent().map(Path::to_owned).into_iter().collect(),
    };
    let name = if cfg!(windows) { "ck.exe" } else { "ck" };
    directories
        .into_iter()
        .map(|directory| directory.join(name))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CheckFailure {
    Missing,
    Timeout,
    Unreadable,
}

impl CheckFailure {
    pub(super) fn reason(self) -> UpgradeCheckReason {
        let (code, message) = match self {
            Self::Missing => ("ck_missing", "The installed ck executable is missing."),
            Self::Timeout => ("check_timeout", "The update check exceeded its deadline."),
            Self::Unreadable => (
                "check_unreadable",
                "ck did not return a readable update report.",
            ),
        };
        UpgradeCheckReason {
            code: code.into(),
            message: message.into(),
            extra: Default::default(),
        }
    }
}

enum CaptureError {
    OverCap,
    Deadline,
    Io(io::Error),
}

/// `None` means shutdown; in every case any child has been waited on.
pub(super) async fn run_check(
    ck: Option<&Path>,
    connection_file: &Path,
    stopped: &mut oneshot::Receiver<()>,
) -> Option<Result<UpgradeCheckReport, CheckFailure>> {
    let mut args = vec![OsString::from("--subc"), connection_file.into()];
    args.extend(["--json", "upgrade", "--check", "--report"].map(OsString::from));
    let answer = run_ck(ck, &args, CHECK_DEADLINE, stopped).await?;
    Some(answer.and_then(|(bytes, status)| {
        if !status.success() {
            return Err(CheckFailure::Unreadable);
        }
        serde_json::from_slice(&bytes).map_err(|_| CheckFailure::Unreadable)
    }))
}

/// Let `ck` delete the old programs of updates that have run well for a day. It
/// tries again at the next check, so a failure is no more than a note in the log.
/// `None` means shutdown.
///
/// It gets no `--subc`: `ck` cleans up its own installation, and looks for the
/// service that belongs to it.
pub(super) async fn run_clean_up(
    ck: Option<&Path>,
    stopped: &mut oneshot::Receiver<()>,
) -> Option<()> {
    let args = ["upgrade", "--clean-up"].map(OsString::from);
    match run_ck(ck, &args, CLEAN_UP_DEADLINE, stopped).await? {
        Ok((_, status)) if status.success() => {}
        // An older `ck` doesn't know the argument.
        failed => debug!(?failed, "the old programs of updates weren't cleaned up"),
    }
    Some(())
}

/// A separate command lets older installations keep checking for updates.
pub(super) async fn run_finish(
    ck: Option<&Path>,
    stopped: &mut oneshot::Receiver<()>,
) -> Option<bool> {
    let args = ["upgrade", "--finish"].map(OsString::from);
    match run_ck(ck, &args, FINISH_DEADLINE, stopped).await? {
        Ok((bytes, status)) => {
            let answer = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
            let text = |field| answer.as_ref().and_then(|value| value.get(field)?.as_str());
            if status.success() {
                if let Some(warning) = text("warning") {
                    debug!(%warning, "finished the pending update work without the previous Chrome extension");
                }
                return Some(true);
            }
            debug!(?status, error = ?text("error"), "could not finish the pending update work");
        }
        Err(error) => debug!(?error, "could not finish the pending update work"),
    }
    Some(false)
}

pub(super) async fn run_hub_join(
    ck: Option<&Path>,
    stopped: &mut oneshot::Receiver<()>,
) -> Option<()> {
    let args = ["setup", "join", "--continue", "--retry", "--json"].map(OsString::from);
    match run_ck(ck, &args, HUB_JOIN_DEADLINE, stopped).await? {
        Ok((_, status)) => debug!(code = ?status.code(), "retried the message hub join"),
        Err(outcome) => debug!(?outcome, "could not retry the message hub join"),
    }
    Some(())
}

/// Run the installed `ck` and read what it prints, for at most `limit`.
/// `None` means shutdown; in every case any child has been waited on.
pub(crate) async fn run_ck(
    ck: Option<&Path>,
    args: &[OsString],
    limit: Duration,
    stopped: &mut oneshot::Receiver<()>,
) -> Option<Result<(Vec<u8>, ExitStatus), CheckFailure>> {
    // Command would search PATH for a bare name. Require an absolute path
    // even for injected paths, not just paths derived from current_exe().
    let Some(ck) = ck.filter(|path| path.is_absolute()) else {
        return Some(Err(CheckFailure::Unreadable));
    };
    let mut command = Command::new(ck);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let deadline = Instant::now() + limit;
    #[cfg(not(windows))]
    command.stdout(Stdio::piped());
    #[cfg(windows)]
    let stdout = {
        let pipe = tokio::select! {
            result = time::timeout_at(deadline, windows_stdout()) => result,
            _ = &mut *stopped => return None,
        };
        if Instant::now() >= deadline {
            return Some(Err(CheckFailure::Timeout));
        }
        match pipe {
            Ok(Ok((reader, writer))) => {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.stdout(writer).creation_flags(CREATE_NO_WINDOW);
                reader
            }
            Ok(Err(error)) => {
                warn!(%error, "could not open a stdout pipe for ck");
                return Some(Err(CheckFailure::Unreadable));
            }
            Err(_) => return Some(Err(CheckFailure::Timeout)),
        }
    };
    let mut child = match subc_os::child_spawn::tokio_spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            let failure = if Instant::now() >= deadline {
                CheckFailure::Timeout
            } else if error.kind() == io::ErrorKind::NotFound
                && ck
                    .metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                // A missing interpreter can also give NotFound when ck exists.
                CheckFailure::Missing
            } else {
                warn!(path = %ck.display(), %error, "could not start ck");
                CheckFailure::Unreadable
            };
            return Some(Err(failure));
        }
    };
    drop(command); // The Windows command retains the original stdout writer.
    let captured = {
        #[cfg(not(windows))]
        let child_stdout = child.stdout.take();
        #[cfg(windows)]
        let child_stdout = Some(stdout);
        let read = async move {
            let stdout = child_stdout
                .ok_or_else(|| CaptureError::Io(io::Error::other("stdout of ck was not piped")))?;
            let mut bytes = Vec::new();
            stdout
                .take(STDOUT_CAP + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(CaptureError::Io)?;
            if bytes.len() as u64 > STDOUT_CAP {
                return Err(CaptureError::OverCap);
            }
            Ok(bytes)
        };
        let wait = async { child.wait().await.map_err(CaptureError::Io) };
        let both = async { tokio::try_join!(biased; read, wait) };
        tokio::select! {
            biased;
            result = both => Some(result),
            _ = time::sleep_until(deadline) => Some(Err(CaptureError::Deadline)),
            _ = stopped => None,
        }
    };
    // `Some(Ok(_))` means ck was already waited on; signalling it again would
    // only fail (and log) on a child that has been reaped.
    let reaped = matches!(captured, Some(Ok(_)));
    let outcome = match captured {
        Some(Err(CaptureError::OverCap)) => Some(Err(CheckFailure::Unreadable)),
        Some(Err(CaptureError::Deadline)) => Some(Err(CheckFailure::Timeout)),
        Some(_) if Instant::now() >= deadline => Some(Err(CheckFailure::Timeout)),
        Some(Ok(answer)) => return Some(Ok(answer)),
        Some(Err(CaptureError::Io(error))) => {
            warn!(%error, "could not collect the output of ck");
            Some(Err(CheckFailure::Unreadable))
        }
        None => None,
    };
    if reaped {
        return outcome;
    }
    // A descendant might still own stdout even if ck has already exited.
    // The read future above is gone; only ck is ours to kill and reap.
    if let Err(error) = child.start_kill() {
        warn!(%error, "could not kill ck");
    }
    if let Err(error) = child.wait().await {
        warn!(%error, "could not reap ck");
    }
    outcome
}

#[cfg(windows)]
pub(super) async fn windows_stdout() -> io::Result<(
    tokio::net::windows::named_pipe::NamedPipeServer,
    std::fs::File,
)> {
    // Tokio's ordinary Windows child stdout performs blocking reads on a
    // worker. A descendant holding the writer open could strand that worker
    // past the deadline. The asynchronous named-pipe reader can be dropped on time.
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|error| io::Error::other(error.to_string()))?;
    let name = format!(
        r"\\.\pipe\subc-update-check-{:032x}",
        u128::from_be_bytes(nonce)
    );
    let reader = subc_os::named_pipe::create_end(std::ffi::OsStr::new(&name), true)?;
    let writer = std::fs::OpenOptions::new().write(true).open(name)?;
    reader.connect().await?;
    Ok((reader, writer))
}
