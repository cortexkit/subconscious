//! Following a module's active log files, for `ck module logs -f` and the
//! app's log view.
//!
//! Each file has a cursor: the bytes of it already read, its creation time
//! and first bytes (which tell a rotation from an append), and any trailing
//! partial line held back until its newline arrives. `ck module logs -f`
//! takes its cursors from the very reads that produced the initial tail, so a
//! line appended between that tail and the first poll is not lost, and each
//! poll advances by the bytes it actually read, so a line appended while a
//! poll is reading is printed once.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

use subc_core::cli_output::{is_closed, stdout_result};
use subc_daemon::log_reader::{app_log_options, NewestEntries};
use tokio::time;

use super::super::{
    collect_log_text, print_log_entries, CkError, JsonOutput, LogDirs, LogEntry, LogFilterCounts,
    LogSource, ModuleLogsOptions,
};

/// `ck module logs -f` after the initial tail: prints the complete lines each
/// poll reads, four times a second, until interrupted.
pub(crate) async fn follow_module_logs(
    module_id: &str,
    options: &ModuleLogsOptions,
    mut follower: LogFollower,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    loop {
        time::sleep(std::time::Duration::from_millis(250)).await;
        for (source, text) in follower.poll()? {
            print_follow_text(module_id, options, &source, &text, json_output)?;
        }
        use std::io::Write as _;
        stdout_result(io::stdout().flush()).map_err(|error| CkError::Message(error.to_string()))?;
        if is_closed() {
            return Ok(());
        }
    }
}

fn print_follow_text(
    module_id: &str,
    options: &ModuleLogsOptions,
    source: &LogSource,
    text: &str,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let mut entries = Vec::new();
    let mut counts = LogFilterCounts::default();
    let mut order = 0;
    collect_log_text(
        module_id,
        source,
        text,
        options,
        &mut counts,
        &mut entries,
        &mut order,
    );
    print_log_entries(&entries, json_output)
}

pub(super) use subc_daemon::log_reader::LogCursor;

pub(crate) struct LogFollower {
    inner: subc_daemon::log_reader::LogFollower,
    #[cfg(test)]
    pub(crate) whole_reads: usize,
    #[cfg(test)]
    pub(crate) before_read: Option<BeforeRead>,
}

#[cfg(test)]
type BeforeRead = Box<dyn FnMut(&Path) + Send>;

impl LogFollower {
    pub(crate) fn start(
        module_id: &str,
        dirs: LogDirs,
        sources: &[LogSource],
    ) -> Result<Self, CkError> {
        Ok(Self::wrap(subc_daemon::log_reader::LogFollower::start(
            module_id, dirs, sources,
        )?))
    }

    pub(crate) fn from_cursors(
        module_id: &str,
        dirs: LogDirs,
        cursors: HashMap<PathBuf, LogCursor>,
    ) -> Self {
        Self::wrap(subc_daemon::log_reader::LogFollower::from_cursors(
            module_id, dirs, cursors,
        ))
    }

    fn wrap(inner: subc_daemon::log_reader::LogFollower) -> Self {
        Self {
            inner,
            #[cfg(test)]
            whole_reads: 0,
            #[cfg(test)]
            before_read: None,
        }
    }

    pub(crate) fn poll(&mut self) -> Result<Vec<(LogSource, String)>, CkError> {
        #[cfg(not(test))]
        let lines = self.inner.poll()?;
        #[cfg(test)]
        let lines = self.inner.poll_observed(|path, offset| {
            self.whole_reads += usize::from(offset == 0);
            if let Some(hook) = &mut self.before_read {
                hook(path);
            }
        })?;
        Ok(lines)
    }

    /// The newest `max` of the lines appended since the last poll, across all
    /// files and in print order.
    pub(crate) fn poll_newest(&mut self, max: usize) -> Result<Vec<LogEntry>, CkError> {
        let newest = NewestEntries::new(max);
        #[cfg(not(test))]
        let mut newest = newest;
        #[cfg(test)]
        let mut newest = super::CountedEntries(newest);
        self.inner.poll_lines(&app_log_options(max), &mut newest)?;
        #[cfg(test)]
        let newest = newest.0;
        Ok(newest.into_sorted())
    }

    pub(crate) fn tail(&self, max: usize) -> Result<Vec<LogEntry>, CkError> {
        Ok(self.inner.tail(max)?)
    }
}

pub(super) fn read_bounded_log_slice(
    path: &Path,
    end: Option<u64>,
    max: usize,
) -> Result<(String, bool), CkError> {
    let (text, cut, _bytes) =
        subc_daemon::log_reader::read_bounded_log_slice_observed(path, end, max)?;
    #[cfg(test)]
    super::tests::SLICE_BYTES_READ.with(|total| total.set(total.get() + _bytes));
    Ok((text, cut))
}
