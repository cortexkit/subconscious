//! Whether the CortexKit service will still come up after a start, and what it
//! said itself when it didn't.

use super::{
    presentation::{plain, technical_detail},
    runtime::{CommandRunner, RuntimePaths, RuntimePlatform},
};
use cortexkit_log::ParsedLevel;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Begins the line that [`explain`] puts in front of a technical error.
/// [`sentence`] finds the service's own words by it.
const COULD_NOT_START: &str = "The CortexKit service couldn't start: ";
const LINE_CHARS: usize = 300;
const LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Whether the service manager has stopped trying to start the service.
///
/// Only systemd says this for certain: `failed` comes after its last automatic
/// restart, and `activating` with `auto-restart` before the next one. launchd
/// and Task Scheduler show the same idle job between two of their restarts, so
/// for them this is never true.
pub(crate) fn gave_up<R: CommandRunner + ?Sized>(
    platform: RuntimePlatform,
    runner: &mut R,
) -> bool {
    if platform != RuntimePlatform::Linux {
        return false;
    }
    let args = [
        "--user".into(),
        "show".into(),
        platform.identifier().into(),
        "--property=ActiveState,SubState,Result,NRestarts".into(),
    ];
    runner.run("systemctl", &args).is_ok_and(|result| {
        result.success
            && result
                .stdout
                .lines()
                .any(|line| line.trim() == "ActiveState=failed")
    })
}

/// Put what the service said about its failed start in front of `error`. `since`
/// is a moment just before the start. Without a line from that start, `error`
/// stays as it is.
pub(crate) fn explain<R: CommandRunner + ?Sized>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    since: SystemTime,
    error: String,
) -> String {
    match service_words(platform, paths, runner, since) {
        Some(words) => format!("{COULD_NOT_START}{words}\n{error}"),
        None => error,
    }
}

/// The sentence for a person in an error from [`explain`]. `retry` is what to do
/// once the cause is gone, such as "run ck setup again".
pub(crate) fn sentence(error: &str, retry: &str) -> Option<String> {
    let (_, words) = error.split_once(COULD_NOT_START)?;
    let words = words.lines().next()?;
    Some(match busy_port(words) {
        Some(port) => format!(
            "Another program uses port {port}, so the CortexKit service couldn't start. End that program or restart this computer, then {retry}."
        ),
        None => format!("{COULD_NOT_START}{words}"),
    })
}

/// The port in the service's own error for a port that another program holds.
fn busy_port(words: &str) -> Option<u16> {
    let (port, rest) = words.strip_prefix("port ")?.split_once(' ')?;
    rest.starts_with("in use on ").then(|| port.parse().ok())?
}

/// The service's last words about the start after `since`, safe to show.
fn service_words<R: CommandRunner + ?Sized>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    since: SystemTime,
) -> Option<String> {
    let words = logged(paths, since).or_else(|| {
        (platform == RuntimePlatform::Linux)
            .then(|| journaled(platform, paths, runner, since))
            .flatten()
    })?;
    // The log is already cleared of credentials, the journal isn't.
    let words = cortexkit_doctor::redact_secrets(&words).into_owned();
    let words = plain(&technical_detail(&words), LINE_CHARS);
    (!words.is_empty()).then_some(words)
}

/// The last fatal error in the service's log. Its files carry the UTC day in
/// their names, so a start around midnight can be in either of two.
fn logged(paths: &RuntimePaths, since: SystemTime) -> Option<String> {
    let logs = paths.config_store_root.parent()?.join("run").join("logs");
    // The log keeps whole milliseconds.
    let since = since - Duration::from_millis(1);
    [SystemTime::now(), since]
        .map(|day| cortexkit_log::segment_name("subc", day))
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .rev()
        .find_map(|name| {
            tail(&logs.join(name))?.lines().rev().find_map(|line| {
                let line = cortexkit_log::parse_line(line).ok()?;
                (line.level == ParsedLevel::Error && line.timestamp >= since)
                    .then(|| fatal_error(line.body))?
            })
        })
}

fn tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(LOG_TAIL_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The reason in a log line that the service writes right before it ends. Any
/// other error, such as one about a module, doesn't say why the start failed.
fn fatal_error(body: &str) -> Option<String> {
    const NO_STORE_PARENT: &str = "--config-store-root requires a readable parent";
    [
        "subc-core failed error=",
        "ck-subc: refusing to start error=",
        "daemon panicked payload=",
    ]
    .iter()
    .find_map(|fatal| body.strip_prefix(fatal))
    .map(field_value)
    .or_else(|| (body == NO_STORE_PARENT).then(|| body.to_owned()))
}

/// The first field value of a log line. The log quotes and escapes a value with
/// a space in it.
fn field_value(text: &str) -> String {
    let Some(quoted) = text.strip_prefix('"') else {
        return text.split(' ').next().unwrap_or_default().to_owned();
    };
    let mut value = String::new();
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        match character {
            '"' => break,
            '\\' => match characters.next() {
                Some('n' | 'r') => value.push(' '),
                // A control character, which nobody should see.
                Some('u') => {
                    characters.by_ref().take(4).for_each(drop);
                }
                Some(escaped) => value.push(escaped),
                None => break,
            },
            other => value.push(other),
        }
    }
    value
}

/// What the service wrote to its error output, which systemd keeps. That is all
/// there is when the service ended before it could open its log.
fn journaled<R: CommandRunner + ?Sized>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    since: SystemTime,
) -> Option<String> {
    let program = paths.daemon.file_name()?.to_str()?;
    let since = since.duration_since(UNIX_EPOCH).ok()?.as_secs();
    // A damaged journal can keep journalctl busy for long. The identifier leaves
    // out systemd's own lines about the unit.
    let args = [
        "5",
        "journalctl",
        "--user",
        "-u",
        platform.identifier(),
        "-t",
        program,
        &format!("--since=@{since}"),
        "-n",
        "20",
        "-o",
        "cat",
        "--no-pager",
    ]
    .map(str::to_owned);
    let result = runner.run("timeout", &args).ok()?;
    result
        .success
        .then(|| {
            result
                .stdout
                .lines()
                .rev()
                .find_map(|line| error_output(line, &paths.daemon))
        })
        .flatten()
}

/// The error in a line of the service's error output, without the program name
/// in front of it.
fn error_output(line: &str, daemon: &Path) -> Option<String> {
    let line = line.trim();
    // The service writes these two and goes on.
    if line.ends_with("; using defaults") || line.contains("could not secure the run directory") {
        return None;
    }
    // The system's loader names the program by its path.
    let loader = format!("{}: ", daemon.display());
    let words = ["subc-core: ", "ck-subc: ", loader.as_str()]
        .iter()
        .find_map(|name| line.strip_prefix(name))?;
    Some(
        words
            .strip_prefix("refusing to start: ")
            .unwrap_or(words)
            .to_owned(),
    )
}

/// Whether a shown sentence already gives the reason why the service didn't start.
pub(super) fn tells_why(sentence: &str) -> bool {
    sentence.contains(COULD_NOT_START.trim_end())
        || sentence.contains("so the CortexKit service couldn't start.")
}

#[cfg(test)]
#[path = "start_failure_tests.rs"]
mod tests;
