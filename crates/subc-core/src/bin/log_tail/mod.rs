//! Reading module logs for `ck module logs`: each source is streamed line by
//! line and only the newest requested lines are kept, so a short tail of a
//! long history costs one pass over the files, not a copy and a sort of
//! every line in them.

use std::{collections::HashMap, path::PathBuf};

pub(super) use subc_daemon::log_reader::compare_log_entries;
use subc_daemon::log_reader::{rotation_generation, stream_log_source, NewestEntries};

use super::{
    app_log_options, collect_log_text, discover_log_sources_in, CkError, LogDirs, LogEntry,
    LogFilterCounts, LogSource, ModuleLogsOptions,
};

mod follow;
use follow::LogCursor;
pub(super) use follow::{follow_module_logs, LogFollower};

#[cfg(test)]
mod tests;

#[cfg(test)]
struct CountedEntries(NewestEntries);

#[cfg(test)]
impl subc_daemon::log_reader::LogSink for CountedEntries {
    fn wants(&self, timestamp: Option<std::time::SystemTime>, lane: &str, order: usize) -> bool {
        self.0.wants(timestamp, lane, order)
    }

    fn push(&mut self, entry: LogEntry) {
        tests::ENTRIES_BUILT.with(|built| built.set(built.get() + 1));
        self.0.push(entry);
    }
}

pub(crate) struct BoundedLogTail {
    pub(crate) entries: Vec<LogEntry>,
    pub(crate) truncated: bool,
}

/// Reads the newest 20 entries from the ends of a module's active log files.
/// `Ok(None)` means no log source exists; `Ok(Some(...))` with no entries
/// means a successful empty read. The second value is the run-folder warning,
/// returned on both success and error rather than printed.
pub(crate) fn read_bounded_tail(
    module_id: &str,
) -> (Result<Option<BoundedLogTail>, CkError>, Option<String>) {
    let (dirs, warning) = LogDirs::for_module(module_id);
    (read_bounded_tail_in(module_id, &dirs), warning)
}

fn read_bounded_tail_in(
    module_id: &str,
    dirs: &LogDirs,
) -> Result<Option<BoundedLogTail>, CkError> {
    const MAX_LINES: usize = 20;
    let sources = discover_log_sources_in(dirs, module_id, false)?;
    if sources.is_empty() {
        return Ok(None);
    }

    let options = app_log_options(MAX_LINES);
    let mut counts = LogFilterCounts::default();
    let mut newest = NewestEntries::new(MAX_LINES);
    let mut order = 0;
    let mut truncated = false;
    for source in &sources {
        let (text, cut) = follow::read_bounded_log_slice(&source.path, None, MAX_LINES)?;
        truncated |= cut;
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
    Ok(Some(BoundedLogTail {
        entries: newest.into_sorted(),
        truncated,
    }))
}

/// The newest `options.lines` lines across `sources`, in print order, with
/// the filter counts over every line read. Gives exactly the lines that
/// collecting every line, sorting them all and keeping the last
/// `options.lines` gives.
#[cfg(test)]
pub(super) fn newest_log_entries(
    module_id: &str,
    sources: &[LogSource],
    options: &ModuleLogsOptions,
) -> Result<(Vec<LogEntry>, LogFilterCounts), CkError> {
    let (entries, counts, _) = newest_log_entries_and_cursors(module_id, sources, options)?;
    Ok((entries, counts))
}

/// The newest lines, as [`newest_log_entries`] gives them, and a follower
/// that continues each active file from exactly where that read stopped,
/// for `ck module logs -f`.
pub(super) fn tail_and_follower(
    module_id: &str,
    dirs: LogDirs,
    sources: &[LogSource],
    options: &ModuleLogsOptions,
) -> Result<(Vec<LogEntry>, LogFilterCounts, LogFollower), CkError> {
    let (entries, counts, cursors) = newest_log_entries_and_cursors(module_id, sources, options)?;
    #[cfg(test)]
    if let Some(hook) = tests::AFTER_TAIL.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    let follower = LogFollower::from_cursors(module_id, dirs, cursors);
    Ok((entries, counts, follower))
}

type LogCursors = HashMap<PathBuf, LogCursor>;

fn newest_log_entries_and_cursors(
    module_id: &str,
    sources: &[LogSource],
    options: &ModuleLogsOptions,
) -> Result<(Vec<LogEntry>, LogFilterCounts, LogCursors), CkError> {
    let mut counts = LogFilterCounts::default();
    let newest = NewestEntries::new(options.lines);
    #[cfg(not(test))]
    let mut newest = newest;
    #[cfg(test)]
    let mut newest = CountedEntries(newest);
    let mut source_order = 0;
    let mut cursors = HashMap::new();
    for source in sources {
        let cursor = stream_log_source(
            module_id,
            source,
            options,
            &mut counts,
            &mut newest,
            &mut source_order,
        )
        .map_err(|error| CkError::Message(format!("{}: {error}", source.path.display())))?;
        // Only active files are followed; rotated ones no longer grow.
        if rotation_generation(&source.path) == 0 {
            cursors.insert(source.path.clone(), cursor);
        }
    }
    #[cfg(test)]
    let newest = newest.0;
    Ok((newest.into_sorted(), counts, cursors))
}
