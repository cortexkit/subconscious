//! Bounded reads of each supervised module's own log files while the daemon
//! answers, for the private `--report` document only. Uses `log_reader` (the
//! reader behind `ck module logs`) for source names, line grammar and ordering,
//! and bounds how much of each file and of each module is read.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use subc_daemon::log_reader::{
    app_log_options, collect_log_text, discover_log_sources_in, rotation_generation, LogDirs,
    LogFilterCounts, NewestEntries,
};
use subc_os::{open_regular_nofollow, OpenRegularError};

use super::{
    host::DoctorHost,
    report::{LogTailRecord, TailEntry, TailSource, TailStatus},
};

/// Newest lines kept for each module.
const MAX_LINES: usize = 20;
/// Bytes kept for each module: 400 for each of its lines on average.
const MAX_TAIL_BYTES: usize = 8_000;
/// End-of-file window read per log file.
const TAIL_WINDOW_BYTES: u64 = MAX_TAIL_BYTES as u64;
/// At most 4 MiB of log file bytes read per module.
const WHOLE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const WORKERS: usize = 8;

pub(super) const OVERRIDE_REASON: &str =
    "Connection override selects a specific daemon; local log files are not read";
const TIMEOUT_REASON: &str = "The log file read did not finish before its deadline";

/// Collects one `log_file` record per module on dedicated local worker threads,
/// never on the module RPC workers, and never waits past `deadline`.
pub(super) struct LogFileReads {
    receiver: mpsc::Receiver<(Instant, usize, LogTailRecord)>,
    deadline: Instant,
    modules: Vec<String>,
    missing_reason: &'static str,
}

impl LogFileReads {
    pub(super) fn start(
        host: Arc<dyn DoctorHost>,
        modules: Vec<String>,
        deadline: Instant,
        budget: Duration,
        enabled: bool,
    ) -> Self {
        Self::start_with(
            modules,
            deadline,
            budget,
            enabled,
            move |module, job_deadline| host.module_log_tail(module, job_deadline),
        )
    }

    fn start_with(
        modules: Vec<String>,
        deadline: Instant,
        budget: Duration,
        enabled: bool,
        read: impl Fn(&str, Instant) -> LogTailRecord + Send + Sync + 'static,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        if enabled && !modules.is_empty() {
            let modules_shared = Arc::new(modules.clone());
            let next = Arc::new(AtomicUsize::new(0));
            let read = Arc::new(read);
            for _ in 0..WORKERS.min(modules.len()) {
                let (sender, modules, next, read) = (
                    sender.clone(),
                    modules_shared.clone(),
                    next.clone(),
                    read.clone(),
                );
                thread::spawn(move || {
                    while Instant::now() < deadline {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(module) = modules.get(index) else {
                            break;
                        };
                        let start = Instant::now();
                        if start >= deadline {
                            break;
                        }
                        let job_deadline = deadline.min(start + budget);
                        let mut record = read(module, job_deadline);
                        record.module = module.clone();
                        record.source = TailSource::LogFile;
                        if sender.send((Instant::now(), index, record)).is_err() {
                            break;
                        }
                    }
                });
            }
        }
        drop(sender);
        Self {
            receiver,
            deadline,
            modules,
            missing_reason: if enabled {
                TIMEOUT_REASON
            } else {
                OVERRIDE_REASON
            },
        }
    }

    pub(super) fn collect(self) -> Vec<LogTailRecord> {
        let mut slots: Vec<Option<LogTailRecord>> = (0..self.modules.len()).map(|_| None).collect();
        let mut remaining = self.modules.len();
        while remaining > 0 {
            let wait = self.deadline.saturating_duration_since(Instant::now());
            let Ok((finished, index, record)) = self.receiver.recv_timeout(wait) else {
                break;
            };
            if finished > self.deadline {
                break;
            }
            if let Some(slot) = slots.get_mut(index).filter(|slot| slot.is_none()) {
                *slot = Some(record);
                remaining -= 1;
            }
        }
        self.modules
            .into_iter()
            .zip(slots)
            .map(|(module, slot)| {
                slot.unwrap_or_else(|| LogTailRecord {
                    reason: Some(self.missing_reason.into()),
                    ..LogTailRecord::empty(&module, TailSource::LogFile, TailStatus::NotRead)
                })
            })
            .collect()
    }
}

pub(super) fn read(
    data_directory: Result<PathBuf, String>,
    module_id: &str,
    deadline: Instant,
) -> LogTailRecord {
    if Instant::now() >= deadline {
        return LogTailRecord {
            reason: Some(TIMEOUT_REASON.into()),
            ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::NotRead)
        };
    }
    let data_root = match data_directory {
        Ok(root) if root.is_absolute() => root,
        Ok(root) => {
            return LogTailRecord {
                reason: Some(format!(
                    "Data folder {} is not an absolute path",
                    root.display()
                )),
                ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Unreadable)
            }
        }
        Err(error) => {
            return LogTailRecord {
                reason: Some(error),
                ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Unreadable)
            }
        }
    };
    if !is_plain_folder_name(module_id) {
        return LogTailRecord {
            reason: Some("Module id is not a plain folder name".into()),
            ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Unreadable)
        };
    }

    let module_data = data_root.join(module_id);
    let logs_dir = module_data.join("logs");
    // Refuse a symlinked module folder or a symlinked `logs` folder before
    // discovery, then prove both canonical paths sit directly inside each other.
    let canonical_logs = match module_logs_folder(&data_root, &module_data, &logs_dir) {
        Ok(Some(path)) => path,
        Ok(None) => {
            return LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Absent);
        }
        Err(error) => {
            return LogTailRecord {
                reason: Some(error),
                ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Unreadable)
            };
        }
    };

    // `log_reader` picks this module's log files (its own, dated and rotated
    // ones, skipping symlinks and non-files; `run_logs` stays empty) and reads
    // and orders their lines as `ck module logs` does. It cannot stop once 20
    // lines come from newer files: lines are ordered by their own timestamps
    // with undated lines last, not by file name, so an older file can still
    // hold newer-timestamped or undated lines. Read each file's tail window.
    let dirs = LogDirs {
        module_logs: canonical_logs.clone(),
        run_logs: None,
    };
    let mut sources = match discover_log_sources_in(&dirs, module_id, true) {
        Ok(sources) => sources
            .into_iter()
            .filter(|source| !source.daemon)
            .collect::<Vec<_>>(),
        Err(error) => {
            return LogTailRecord {
                reason: Some(error.0),
                ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Unreadable)
            };
        }
    };
    if sources.is_empty() {
        return LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Absent);
    }

    // Spend the per-module read budget on active and newer files first.
    sources.sort_by(|left, right| {
        rotation_generation(&left.path)
            .cmp(&rotation_generation(&right.path))
            .then_with(|| right.path.file_name().cmp(&left.path.file_name()))
    });

    let options = app_log_options(MAX_LINES);
    let mut newest = NewestEntries::new(MAX_LINES);
    let mut counts = LogFilterCounts::default();
    let mut order = 0usize;
    let mut budget_left = WHOLE_FILE_BYTES;
    let mut files_read = 0usize;
    let mut cut = false;
    let mut first_error: Option<String> = None;

    for source in &sources {
        if budget_left == 0 || Instant::now() >= deadline {
            cut = true;
            break;
        }
        if source.path.parent() != Some(canonical_logs.as_path()) {
            if first_error.is_none() {
                first_error = Some("Log file is outside its module logs folder".into());
            }
            continue;
        }
        let mut file = match open_regular_nofollow(&source.path) {
            Ok(file) => file,
            Err(error) => {
                // A file rotated away or removed after listing is not an error.
                let missing = matches!(
                    &error,
                    OpenRegularError::Io(e) if e.kind() == io::ErrorKind::NotFound
                );
                if !missing && first_error.is_none() {
                    first_error = Some(format!("{}: {error}", source.path.display()));
                }
                continue;
            }
        };
        let read = (|| {
            let length = file.metadata()?.len();
            let window = TAIL_WINDOW_BYTES.min(budget_left).min(length);
            let start = length - window;
            let mut bytes = Vec::with_capacity(window as usize);
            file.seek(SeekFrom::Start(start))?;
            file.take(window).read_to_end(&mut bytes)?;
            Ok::<_, io::Error>((bytes, start, window))
        })();
        let (bytes, start, window) = match read {
            Ok(read) => read,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(format!("{}: {error}", source.path.display()));
                }
                continue;
            }
        };
        budget_left -= window;
        files_read += 1;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if start > 0 {
            // Drop the partial first line so a window never reports half a line.
            cut = true;
            let next_line = text.find('\n').map_or(text.len(), |index| index + 1);
            text.drain(..next_line);
        }
        collect_log_text(
            module_id,
            source,
            &text,
            &options,
            &mut counts,
            &mut newest,
            &mut order,
        );
    }

    let mut lines = newest.into_sorted();
    if counts.total > lines.len() {
        cut = true;
    }
    let mut byte_count: usize = lines.iter().map(|line| line.line.len() + 1).sum();
    let mut drop_oldest = 0;
    while drop_oldest < lines.len() && byte_count > MAX_TAIL_BYTES {
        byte_count -= lines[drop_oldest].line.len() + 1;
        drop_oldest += 1;
    }
    if drop_oldest > 0 {
        lines.drain(..drop_oldest);
        cut = true;
    }
    let entries = lines
        .into_iter()
        .map(|entry| TailEntry::Line {
            text: entry.line,
            at_ms: None,
            truncated: false,
        })
        .collect::<Vec<_>>();

    if files_read == 0 {
        return match first_error {
            Some(error) => LogTailRecord {
                reason: Some(error),
                ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Unreadable)
            },
            None => LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Absent),
        };
    }

    LogTailRecord {
        reason: first_error,
        truncated: cut,
        entries,
        ..LogTailRecord::empty(module_id, TailSource::LogFile, TailStatus::Read)
    }
}

fn is_plain_folder_name(module_id: &str) -> bool {
    !module_id.is_empty()
        && module_id != "."
        && module_id != ".."
        && !module_id.contains(['/', '\\', ':', '\0'])
}

fn module_logs_folder(
    data_root: &Path,
    module_data: &Path,
    logs_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    for folder in [module_data, logs_dir] {
        match fs::symlink_metadata(folder) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => (),
            Ok(_) => {
                return Err(format!(
                    "{} is not a regular directory (or is a symlink)",
                    folder.display()
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", folder.display())),
        }
    }
    let canonical_root =
        fs::canonicalize(data_root).map_err(|error| format!("{}: {error}", data_root.display()))?;
    let canonical_module = fs::canonicalize(module_data)
        .map_err(|error| format!("{}: {error}", module_data.display()))?;
    let canonical_logs =
        fs::canonicalize(logs_dir).map_err(|error| format!("{}: {error}", logs_dir.display()))?;
    if canonical_module.parent() != Some(canonical_root.as_path())
        || canonical_logs.parent() != Some(canonical_module.as_path())
    {
        return Err(format!(
            "Log folder {} resolves outside its module data folder",
            logs_dir.display()
        ));
    }
    Ok(Some(canonical_logs))
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};

    use cortexkit_test_support::ScratchDir;
    use serde_json::{json, Value};

    use super::*;
    use subc_daemon::log_reader::{compare_log_entries, LogEntry};

    const MODULE: &str = "sample-mod";

    fn data_root(scratch: &ScratchDir) -> PathBuf {
        let root = scratch.path().join("cortexkit");
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_log(root: &Path, module: &str, name: &str, contents: &str) -> PathBuf {
        let logs = root.join(module).join("logs");
        fs::create_dir_all(&logs).unwrap();
        let path = logs.join(name);
        fs::write(&path, contents).unwrap();
        path
    }

    fn r2_line(seconds: u64, logger: &str, body: &str) -> String {
        let hours = (seconds / 3600) % 24;
        let minutes = (seconds / 60) % 60;
        let secs = seconds % 60;
        format!("2026-09-19T{hours:02}:{minutes:02}:{secs:02}.000Z INFO  {logger}: {body}")
    }

    fn texts(record: &LogTailRecord) -> Vec<&str> {
        record
            .entries
            .iter()
            .map(|entry| match entry {
                TailEntry::Line { text, at_ms, .. } => {
                    assert_eq!(*at_ms, None, "log_file entries keep inline timestamps");
                    text.as_str()
                }
                other => panic!("expected line entry, got {other:?}"),
            })
            .collect()
    }

    fn serialized_entries(record: &LogTailRecord) -> Value {
        serde_json::to_value(&record.entries).unwrap()
    }

    fn total_entry_bytes(record: &LogTailRecord) -> usize {
        record
            .entries
            .iter()
            .map(|entry| match entry {
                TailEntry::Line { text, .. } => text.len() + 1,
                _ => 0,
            })
            .sum()
    }

    #[test]
    fn module_log_reads_dated_rotated_and_shared_format_like_module_logs() {
        let scratch = ScratchDir::new("module-log-reader-formats");
        let root = data_root(&scratch);
        let r1_rotated_a = "2026-09-18T23:59:00.000Z INFO sample-mod tag=sync rotated line";
        let r1_rotated_b = "2026-09-18T23:59:01.000Z WARN  sample-mod older warning";
        let r2_dated_a = "2026-09-19T08:00:01.000Z INFO  sample-mod: from dated segment";
        let r2_dated_b = "2026-09-19T08:00:02.000Z ERROR sample-mod.net: shared format error";
        let unparsed = "plain stderr-shaped note without a stamp";
        write_log(
            &root,
            MODULE,
            &format!("{MODULE}.log.1"),
            &format!("{r1_rotated_a}\n{r1_rotated_b}\n"),
        );
        write_log(
            &root,
            MODULE,
            &format!("{MODULE}.2026-09-19.log"),
            &format!("{r2_dated_a}\n{r2_dated_b}\n{unparsed}\n"),
        );
        // Another module's log and a daemon log must never enter this tail.
        write_log(
            &root,
            "other-mod",
            "other-mod.2026-09-19.log",
            &format!("{}\n", r2_line(9, "other-mod", "OTHER_MODULE_MARKER")),
        );

        // Independent oracle: full-file log_reader collection and ordering.
        let dirs = LogDirs {
            module_logs: root.join(MODULE).join("logs"),
            run_logs: None,
        };
        let sources = discover_log_sources_in(&dirs, MODULE, true).unwrap();
        assert_eq!(sources.len(), 2);
        let options = app_log_options(50);
        let mut entries: Vec<LogEntry> = Vec::new();
        let mut counts = LogFilterCounts::default();
        let mut order = 0;
        for source in &sources {
            let contents = fs::read_to_string(&source.path).unwrap();
            collect_log_text(
                MODULE,
                source,
                &contents,
                &options,
                &mut counts,
                &mut entries,
                &mut order,
            );
        }
        entries.sort_by(compare_log_entries);
        let expected: Vec<String> = entries.into_iter().map(|entry| entry.line).collect();
        assert_eq!(expected.len(), 5);
        assert_eq!(
            expected
                .iter()
                .filter(|line| line.as_str() == "plain stderr-shaped note without a stamp")
                .count(),
            1
        );

        let record = read(Ok(root), MODULE, Instant::now() + Duration::from_secs(5));
        assert_eq!(record.source, TailSource::LogFile);
        assert_eq!(record.status, TailStatus::Read);
        assert!(!record.truncated);
        assert_eq!(record.reason, None);
        assert_eq!(record.dropped_lines, None);
        assert_eq!(
            texts(&record),
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(texts(&record).contains(&r2_dated_b));
        assert!(!serde_json::to_string(&record)
            .unwrap()
            .contains("OTHER_MODULE_MARKER"));
    }

    #[test]
    fn module_log_missing_and_empty_sources_have_non_error_statuses() {
        let scratch = ScratchDir::new("module-log-empty-absent");
        let root = data_root(&scratch);
        let deadline = || Instant::now() + Duration::from_secs(5);

        let missing = read(Ok(root.clone()), MODULE, deadline());
        assert_eq!(missing.status, TailStatus::Absent);
        assert!(missing.entries.is_empty());
        assert_eq!(missing.reason, None);

        fs::create_dir_all(root.join(MODULE).join("logs")).unwrap();
        let no_files = read(Ok(root.clone()), MODULE, deadline());
        assert_eq!(no_files.status, TailStatus::Absent);
        assert!(no_files.entries.is_empty());

        write_log(&root, MODULE, &format!("{MODULE}.2026-09-19.log"), "");
        let empty_file = read(Ok(root.clone()), MODULE, deadline());
        assert_eq!(empty_file.status, TailStatus::Read);
        assert!(empty_file.entries.is_empty());
        assert!(!empty_file.truncated);
        assert_eq!(empty_file.reason, None);
    }

    #[test]
    fn module_log_never_follows_symlinks_or_reads_outside_module_folder() {
        let scratch = ScratchDir::new("module-log-symlink-fences");
        let root = data_root(&scratch);
        let outside = scratch.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let secret_file = outside.join(format!("{MODULE}.2026-09-19.log"));
        fs::write(&secret_file, "OUTSIDE_SECRET_LINE\n").unwrap();

        #[cfg(unix)]
        let make_file_link = |target: &Path, link: &Path| std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let make_file_link =
            |target: &Path, link: &Path| std::os::windows::fs::symlink_file(target, link);

        // A symlink beside a real log: the real log is read, the link target is not.
        write_log(
            &root,
            MODULE,
            &format!("{MODULE}.log"),
            &format!("{}\n", r2_line(10, MODULE, "REAL_LOCAL_LINE")),
        );
        let link_path = root
            .join(MODULE)
            .join("logs")
            .join(format!("{MODULE}.2026-09-19.log"));
        make_file_link(&secret_file, &link_path).unwrap();
        let mixed = read(
            Ok(root.clone()),
            MODULE,
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(mixed.status, TailStatus::Read);
        assert!(texts(&mixed)
            .iter()
            .any(|line| line.contains("REAL_LOCAL_LINE")));
        assert!(!serde_json::to_string(&mixed)
            .unwrap()
            .contains("OUTSIDE_SECRET_LINE"));

        // Even after listing, opening a symlink path directly is refused.
        assert!(subc_os::open_regular_nofollow(&link_path).is_err());
        assert!(fs::symlink_metadata(&link_path).unwrap().is_symlink());
        assert_eq!(
            fs::read_to_string(&secret_file).unwrap(),
            "OUTSIDE_SECRET_LINE\n"
        );

        // A module whose only candidate is a symlink has no readable log source.
        let link_only = write_log(&root, "link-only", "placeholder.txt", "not a log name");
        fs::remove_file(&link_only).unwrap();
        make_file_link(
            &secret_file,
            &root.join("link-only/logs/link-only.2026-09-19.log"),
        )
        .unwrap();
        let only_link = read(
            Ok(root.clone()),
            "link-only",
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(
            only_link.status,
            TailStatus::Absent | TailStatus::Unreadable
        ));
        assert!(only_link.entries.is_empty());
        assert!(!serde_json::to_string(&only_link)
            .unwrap()
            .contains("OUTSIDE_SECRET_LINE"));

        // A symlinked `logs` folder is refused rather than followed.
        let dir_secret = outside.join("dirlink-mod.2026-09-19.log");
        fs::write(&dir_secret, "DIR_SECRET_LINE\n").unwrap();
        let link_module = root.join("dirlink-mod");
        fs::create_dir_all(&link_module).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, link_module.join("logs")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&outside, link_module.join("logs")).unwrap();
        let dir_link = read(
            Ok(root.clone()),
            "dirlink-mod",
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(dir_link.status, TailStatus::Unreadable);
        assert!(dir_link.entries.is_empty());
        assert!(!serde_json::to_string(&dir_link)
            .unwrap()
            .contains("DIR_SECRET_LINE"));

        // Traversing module ids never resolve outside the data folder.
        let escape = scratch.path().join("escape");
        fs::create_dir_all(escape.join("logs")).unwrap();
        fs::write(
            escape.join("logs/sample-mod.2026-09-19.log"),
            "ESCAPE_SECRET_LINE\n",
        )
        .unwrap();
        for bad_id in ["../escape", "..", "a/b", "a\\b", "a:b", ""] {
            let record = read(
                Ok(root.clone()),
                bad_id,
                Instant::now() + Duration::from_secs(5),
            );
            assert_eq!(record.status, TailStatus::Unreadable, "id {bad_id:?}");
            assert!(record.entries.is_empty(), "id {bad_id:?}");
            assert!(!serde_json::to_string(&record)
                .unwrap()
                .contains("ESCAPE_SECRET_LINE"));
        }
    }

    #[test]
    fn module_log_enforces_line_byte_and_whole_file_bounds() {
        let scratch = ScratchDir::new("module-log-bounds");
        let root = data_root(&scratch);
        let deadline = || Instant::now() + Duration::from_secs(10);

        // 1. Line count bound: newest 20 lines, oldest dropped first.
        let mut thirty = String::new();
        for n in 0..30u64 {
            thirty.push_str(&r2_line(n, MODULE, &format!("line-{n:02}")));
            thirty.push('\n');
        }
        write_log(&root, MODULE, &format!("{MODULE}.2026-09-19.log"), &thirty);
        let lines = read(Ok(root.clone()), MODULE, deadline());
        assert_eq!(lines.status, TailStatus::Read);
        assert!(lines.truncated);
        assert_eq!(lines.entries.len(), 20);
        assert!(texts(&lines)[0].ends_with("line-10"));
        assert!(texts(&lines).last().unwrap().ends_with("line-29"));
        assert!(!texts(&lines).iter().any(|line| line.ends_with("line-09")));
        assert_eq!(lines.reason, None);

        // 2. Byte bound: 20 long lines exceed 8,000 bytes; oldest dropped first.
        let mut wide = String::new();
        for n in 0..20u64 {
            wide.push_str(&r2_line(
                n,
                MODULE,
                &format!("wide-{n:02}-{}", "x".repeat(1000)),
            ));
            wide.push('\n');
        }
        write_log(&root, MODULE, &format!("{MODULE}.2026-09-19.log"), &wide);
        let bytes = read(Ok(root.clone()), MODULE, deadline());
        assert_eq!(bytes.status, TailStatus::Read);
        assert!(bytes.truncated);
        assert!(!bytes.entries.is_empty());
        assert!(bytes.entries.len() < 20);
        assert!(total_entry_bytes(&bytes) <= 8_000);
        assert!(texts(&bytes).last().unwrap().contains("wide-19-"));
        assert_eq!(bytes.reason, None);

        // 3. Whole-file bound: a file larger than 4 MiB is still an ordinary
        // `read` with `truncated: true`, dropping the oldest lines first and
        // carrying no reason for the window.
        let mut huge = String::new();
        huge.push_str(&r2_line(1, MODULE, "OLDEST_WHOLE_FILE_MARKER"));
        huge.push('\n');
        let mut filler_index = 0u64;
        while huge.len() < (4 * 1024 * 1024) + (64 * 1024) {
            filler_index += 1;
            huge.push_str(&r2_line(
                2 + (filler_index % 80_000),
                MODULE,
                &format!("filler-{filler_index:06}-{}", "f".repeat(48)),
            ));
            huge.push('\n');
        }
        huge.push_str("2026-09-19T23:59:59.000Z INFO  sample-mod: NEWEST_WHOLE_FILE_MARKER\n");
        assert!(huge.len() as u64 > WHOLE_FILE_BYTES);
        write_log(&root, MODULE, &format!("{MODULE}.2026-09-19.log"), &huge);
        let whole = read(Ok(root), MODULE, deadline());
        assert_eq!(whole.status, TailStatus::Read);
        assert_eq!(serialized_status(&whole), json!("read"));
        assert!(whole.truncated);
        assert_eq!(whole.reason, None);
        let json = serialized_entries(&whole).to_string();
        assert!(json.contains("NEWEST_WHOLE_FILE_MARKER"), "{json}");
        assert!(!json.contains("OLDEST_WHOLE_FILE_MARKER"));
        assert!(whole.entries.len() <= 20);
        assert!(total_entry_bytes(&whole) <= 8_000);
    }

    fn serialized_status(record: &LogTailRecord) -> Value {
        serde_json::to_value(record).unwrap()["status"].clone()
    }

    #[cfg(unix)]
    #[test]
    fn module_log_reports_unreadable_file_and_keeps_readable_ones() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = ScratchDir::new("module-log-unreadable");
        let root = data_root(&scratch);
        let partial_bad = write_log(
            &root,
            MODULE,
            &format!("{MODULE}.2026-09-19.log"),
            "UNREADABLE_NEW_LINE\n",
        );
        let readable_line = r2_line(10, MODULE, "READABLE_OLDER_LINE");
        write_log(
            &root,
            MODULE,
            &format!("{MODULE}.2026-09-18.log"),
            &format!("{readable_line}\n"),
        );
        fs::set_permissions(&partial_bad, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            fs::File::open(&partial_bad).is_err(),
            "fixture file must be unreadable"
        );

        let partial = read(
            Ok(root.clone()),
            MODULE,
            Instant::now() + Duration::from_secs(5),
        );
        fs::set_permissions(&partial_bad, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(partial.status, TailStatus::Read);
        assert!(texts(&partial).contains(&readable_line.as_str()));
        assert!(partial.reason.as_deref().is_some_and(
            |reason| reason.contains(partial_bad.file_name().unwrap().to_str().unwrap())
        ));

        let only_bad = write_log(
            &root,
            "only-unread",
            "only-unread.2026-09-19.log",
            "ONLY_UNREAD_SECRET\n",
        );
        fs::set_permissions(&only_bad, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            fs::File::open(&only_bad).is_err(),
            "fixture file must be unreadable"
        );
        let failed = read(
            Ok(root),
            "only-unread",
            Instant::now() + Duration::from_secs(5),
        );
        fs::set_permissions(&only_bad, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(failed.status, TailStatus::Unreadable);
        assert!(failed.entries.is_empty());
        assert!(failed.reason.is_some());
        assert!(!serde_json::to_string(&failed)
            .unwrap()
            .contains("ONLY_UNREAD_SECRET"));
    }

    #[test]
    fn module_log_that_was_read_after_the_deadline_is_left_out() {
        let deadline = Instant::now() + Duration::from_millis(50);
        let (finished, waiting) = mpsc::channel();
        let reads = LogFileReads::start_with(
            vec!["late".into()],
            deadline,
            Duration::from_millis(50),
            true,
            move |module, _| {
                while Instant::now() <= deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                finished.send(()).unwrap();
                LogTailRecord::empty(module, TailSource::LogFile, TailStatus::Read)
            },
        );
        // On a busy computer the deadline can pass before the reader's thread
        // starts. Then it reads nothing, and the answer must be the same.
        let _ = waiting.recv();
        // Give the reader's thread time to hand its answer over before it's collected.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(reads.collect()[0].status, TailStatus::NotRead);
    }

    #[test]
    fn module_log_reads_run_in_parallel_and_slow_reader_stays_within_budget() {
        // Four readers must all be inside the reader at the same time before
        // any of them can finish: serial workers cannot pass this gate.
        let pair = Arc::new((Mutex::new(0usize), Condvar::new()));
        let modules = vec!["m0".into(), "m1".into(), "m2".into(), "m3".into()];
        let reads = LogFileReads::start_with(
            modules,
            Instant::now() + Duration::from_secs(2),
            Duration::from_millis(1500),
            true,
            {
                let pair = pair.clone();
                move |module, _| {
                    let (lock, cv) = &*pair;
                    let mut count = lock.lock().unwrap();
                    *count += 1;
                    cv.notify_all();
                    let started = Instant::now();
                    while *count < 4 && started.elapsed() < Duration::from_millis(2500) {
                        let (guard, _) = cv.wait_timeout(count, Duration::from_millis(50)).unwrap();
                        count = guard;
                    }
                    LogTailRecord {
                        entries: vec![TailEntry::Line {
                            text: format!("{module}-own-line"),
                            at_ms: None,
                            truncated: false,
                        }],
                        ..LogTailRecord::empty(module, TailSource::LogFile, TailStatus::Read)
                    }
                }
            },
        );
        let parallel = reads.collect();
        assert_eq!(parallel.len(), 4);
        for record in &parallel {
            assert_eq!(record.status, TailStatus::Read, "{record:?}");
            assert_eq!(texts(record), [format!("{}-own-line", record.module)]);
        }

        // A slow reader that outlives its per-module budget and overall
        // deadline is left with `NotRead`, never delays collection to its end,
        // and never overwrites the slot with a late answer.
        let started = Instant::now();
        let deadline = started + Duration::from_millis(400);
        let reads = LogFileReads::start_with(
            vec!["slow".into(), "fast-a".into(), "fast-b".into()],
            deadline,
            Duration::from_millis(200),
            true,
            |module, _| {
                if module == "slow" {
                    thread::sleep(Duration::from_millis(3000));
                    return LogTailRecord {
                        entries: vec![TailEntry::Line {
                            text: "LATE_SLOW_LINE".into(),
                            at_ms: None,
                            truncated: false,
                        }],
                        ..LogTailRecord::empty(module, TailSource::LogFile, TailStatus::Read)
                    };
                }
                LogTailRecord {
                    entries: vec![TailEntry::Line {
                        text: format!("{module}-own-line"),
                        at_ms: None,
                        truncated: false,
                    }],
                    ..LogTailRecord::empty(module, TailSource::LogFile, TailStatus::Read)
                }
            },
        );
        let timed = reads.collect();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "collection waited {elapsed:?}, past the slow reader's 3s sleep window"
        );
        assert_eq!(timed.len(), 3);
        assert_eq!(timed[0].module, "slow");
        assert_eq!(timed[0].status, TailStatus::NotRead);
        assert_eq!(timed[0].reason.as_deref(), Some(TIMEOUT_REASON));
        assert!(timed[0].entries.is_empty());
        for record in &timed[1..] {
            assert_eq!(record.status, TailStatus::Read);
            assert_eq!(texts(record), [format!("{}-own-line", record.module)]);
        }

        // Disabled local log reads never invoke the reader and say why.
        let calls = Arc::new(AtomicUsize::new(0));
        let reads = LogFileReads::start_with(
            vec!["a".into(), "b".into()],
            Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
            false,
            {
                let calls = calls.clone();
                move |module, _| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    LogTailRecord::empty(module, TailSource::LogFile, TailStatus::Read)
                }
            },
        );
        let skipped = reads.collect();
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(skipped.len(), 2);
        assert!(skipped.iter().all(|record| {
            record.source == TailSource::LogFile
                && record.status == TailStatus::NotRead
                && record.reason.as_deref() == Some(OVERRIDE_REASON)
        }));
    }
}
