//! Following a module's active log files, for `ck module logs -f` and the
//! app's log view.
//!
//! Each file has a cursor: the bytes of it already read, its number, creation
//! time and first bytes (which tell a rotation from an append), and any trailing
//! partial line held back until its newline arrives. `ck module logs -f`
//! takes its cursors from the very reads that produced the initial tail, so a
//! line appended between that tail and the first poll is not lost, and each
//! poll advances by the bytes it actually read, so a line appended while a
//! poll is reading is printed once.

use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

use super::{
    app_log_options, capture_stamp_time, collect_log_text, compare_log_entries,
    discover_log_sources_in, rotation_generation, LogDirs, LogEntry, LogError, LogFilterCounts,
    LogSink, LogSource, ModuleLogsOptions, SourceLines,
};

/// How many leading bytes of a file are compared to notice a rotation.
const PREFIX_BYTES: u64 = 64;

/// Follows a module's active log files: each poll reads what was appended
/// since the last, plus each file's first few bytes to notice a rotation,
/// and when a file was rotated (it shrank, is another file, or its first bytes
/// changed) drains the rotated file's unseen tail, and any files between the
/// two, before starting the new one from its beginning.
pub struct LogFollower {
    pub module_id: String,
    dirs: LogDirs,
    cursors: HashMap<PathBuf, LogCursor>,
    module_output_only: bool,
}

/// Where following one file has got to.
#[derive(Clone, Debug)]
pub struct LogCursor {
    /// Bytes of the file already read.
    pub(super) offset: u64,
    mark: FileMark,
    /// The file's first bytes when the cursor was taken.
    prefix: Vec<u8>,
    /// Bytes read after the file's last newline, printed once the line ends.
    pending: Vec<u8>,
}

impl LogCursor {
    /// A cursor after the first `offset` bytes of `file`, as read through
    /// this same handle.
    pub fn after(file: &mut fs::File, offset: u64) -> io::Result<LogCursor> {
        let mark = FileMark::of(file, &file.metadata()?)?;
        Ok(LogCursor {
            prefix: read_prefix(file, offset.min(PREFIX_BYTES))?,
            ..LogCursor::new(mark, offset)
        })
    }

    fn new(mark: FileMark, offset: u64) -> LogCursor {
        LogCursor {
            offset,
            mark,
            prefix: Vec::new(),
            pending: Vec::new(),
        }
    }

    pub(super) fn into_mark(self) -> FileMark {
        self.mark
    }
}

/// What tells a log file from the others of its lane after a rotation has given
/// it another name. A page's cursor carries this to clients, which may pass it
/// on, so nothing in it comes from the file's content, not even a checksum: the
/// first line of a log is short enough to be guessed from one.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct FileMark {
    /// The file system's own number for the file.
    file: u64,
    /// A file system can give the number of a deleted file to a new one. `None` on
    /// Windows: a file that takes the name of one that was just renamed gets that
    /// file's creation time there, as every rotated log does, and NTFS counts the
    /// uses of a number in the number itself.
    created: Option<SystemTime>,
}

impl FileMark {
    fn of(file: &fs::File, metadata: &fs::Metadata) -> io::Result<FileMark> {
        #[cfg(unix)]
        let number = {
            let _ = file;
            std::os::unix::fs::MetadataExt::ino(metadata)
        };
        #[cfg(windows)]
        let number = subc_os::retained_file_index(file)?.file_index;
        let created = metadata.created().ok().filter(|_| cfg!(not(windows)));
        #[cfg(test)]
        let created = created.filter(|_| !NO_CREATION_TIMES.with(std::cell::Cell::get));
        Ok(FileMark {
            file: number,
            created,
        })
    }

    /// The file that has this name now, and its length.
    pub(super) fn at(path: &Path) -> io::Result<(FileMark, u64)> {
        let file = fs::File::open(path)?;
        let metadata = file.metadata()?;
        Ok((FileMark::of(&file, &metadata)?, metadata.len()))
    }
}

/// One active file as a poll finds it.
struct Polled<'a> {
    module_id: &'a str,
    source: LogSource,
    /// The one opened handle answers every question about the file for this
    /// poll, so a rename between them cannot mix two files.
    file: fs::File,
    length: u64,
    cursor: &'a mut LogCursor,
    /// If the file was rotated since the last poll: what to read before it.
    rotated: Vec<Unread>,
}

/// What nobody has read yet of a file that is no longer the active one.
struct Unread {
    path: PathBuf,
    /// `None` when the file is gone. Only the line that was held back is left
    /// of it then.
    file: Option<fs::File>,
    from: u64,
    /// The beginning of the first line, from an earlier poll.
    line: Vec<u8>,
}

/// What is unread of the files before the active one, the oldest first: the end
/// of the file that `before` was in, and every file that was the active one
/// after it. A reader can be slow and miss more than one rotation.
fn unread_before(path: &Path, now: &FileMark, before: LogCursor) -> io::Result<Vec<Unread>> {
    let mut unread = Vec::new();
    let mut newer = now.clone();
    let (mut generation, mut missing) = (0, 0);
    // A rotation renames the oldest file first, so one name can be missing for
    // a moment before the names of older files.
    while missing < 2 {
        generation += 1;
        let mut path = path.as_os_str().to_os_string();
        path.push(format!(".{generation}"));
        let path = PathBuf::from(path);
        let Ok(file) = fs::File::open(&path) else {
            missing += 1;
            continue;
        };
        missing = 0;
        let mark = FileMark::of(&file, &file.metadata()?)?;
        // The log was rotated again just now, which gave the file that was
        // looked at last this name.
        if mark == newer {
            continue;
        }
        let is_old = mark == before.mark;
        newer = mark;
        unread.push(Unread {
            path,
            file: Some(file),
            from: 0,
            line: Vec::new(),
        });
        if is_old {
            if let Some(old) = unread.last_mut() {
                old.from = before.offset;
                old.line = before.pending;
            }
            unread.reverse();
            return Ok(unread);
        }
    }
    // Without the old file, nothing says which of the others are newer than it.
    Ok(vec![Unread {
        path: path.to_path_buf(),
        file: None,
        from: before.offset,
        line: before.pending,
    }])
}

/// The part of a file that a poll reads.
struct Appended<'a> {
    file: &'a fs::File,
    from: u64,
    to: u64,
    /// The beginning of the first line, from an earlier poll.
    line: Vec<u8>,
    /// Nothing more is written to the file, so its last line counts also
    /// without a newline.
    finished: bool,
}

impl Appended<'_> {
    /// Gives `output` the lines one after the other, with the times that
    /// [`collect_log_text`] finds for the same text. Returns the beginning of
    /// a last line that isn't complete.
    fn read_into(
        self,
        mut lines: SourceLines<'_>,
        counts: &mut LogFilterCounts,
        output: &mut impl LogSink,
        source_order: &mut usize,
    ) -> io::Result<Vec<u8>> {
        let Appended {
            file,
            from,
            to,
            mut line,
            finished,
        } = self;
        let held = line.len();
        let mut reader = read_range(file, from, to)?;
        let mut complete = append_line(&mut reader, &mut line)?;
        if complete && lines.source.capture {
            // Unstamped lines at the head inherit the first stamp after them.
            // The daemon stamps what it captures, so it is nearly always the
            // first line that has it.
            lines.first_capture_stamp = capture_stamp_time(&line_text(&line));
            if lines.first_capture_stamp.is_none() {
                let next = from + (line.len() - held) as u64;
                lines.first_capture_stamp =
                    first_stamp(&mut read_range(file, next, to)?, finished)?;
                reader = read_range(file, next, to)?;
            }
        }
        while complete || (finished && !line.is_empty()) {
            lines.push(&line_text(&line), counts, output, source_order);
            line.clear();
            complete = append_line(&mut reader, &mut line)?;
        }
        // The caller keeps this until the next poll, also when it's empty, and a
        // long line before it leaves its whole space.
        if line.capacity() / 4 > line.len() {
            line.shrink_to_fit();
        }
        Ok(line)
    }
}

fn first_stamp(reader: &mut impl BufRead, finished: bool) -> io::Result<Option<SystemTime>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let complete = append_line(reader, &mut line)?;
        if !complete && (!finished || line.is_empty()) {
            return Ok(None);
        }
        if let Some(stamp) = capture_stamp_time(&line_text(&line)) {
            return Ok(Some(stamp));
        }
    }
}

fn read_range(
    mut file: &fs::File,
    from: u64,
    to: u64,
) -> io::Result<BufReader<io::Take<&fs::File>>> {
    file.seek(SeekFrom::Start(from))?;
    Ok(BufReader::new(file.take(to.saturating_sub(from))))
}

#[cfg(test)]
thread_local! {
    /// Bytes that this thread looked through for a newline.
    pub(super) static SEARCHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The longest text that this thread held to find the lines in it.
    pub(super) static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Whether this thread sees its files as on a file system that doesn't keep
    /// when a file was made.
    static NO_CREATION_TIMES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn count_search(searched: usize, held: usize) {
    SEARCHED.with(|total| total.set(total.get() + searched));
    HELD.with(|most| most.set(most.get().max(held)));
}

/// Adds the bytes up to the next newline to `line`, which has none yet. Says
/// whether it found one.
fn append_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    let _read = reader.read_until(b'\n', line)?;
    #[cfg(test)]
    count_search(_read, line.len());
    Ok(line.ends_with(b"\n"))
}

/// A line without its terminator, as `str::lines` splits.
fn line_text(line: &[u8]) -> Cow<'_, str> {
    let text = line
        .strip_suffix(b"\n")
        .map_or(line, |line| line.strip_suffix(b"\r").unwrap_or(line));
    String::from_utf8_lossy(text)
}

impl LogFollower {
    /// Starts following at the current end of each active (unrotated) file
    /// among `initial_sources`, for the app, which then reads its tail up to
    /// those ends.
    pub fn start(
        module_id: &str,
        dirs: LogDirs,
        initial_sources: &[LogSource],
    ) -> Result<LogFollower, LogError> {
        let mut cursors = HashMap::new();
        for source in initial_sources
            .iter()
            .filter(|source| rotation_generation(&source.path) == 0)
        {
            let Ok(mut file) = fs::File::open(&source.path) else {
                continue;
            };
            let cursor = file
                .metadata()
                .and_then(|metadata| LogCursor::after(&mut file, metadata.len()))
                .map_err(|error| read_error(&source.path, error))?;
            cursors.insert(source.path.clone(), cursor);
        }
        Ok(LogFollower::from_cursors(module_id, dirs, cursors))
    }

    /// Follows from exactly where earlier reads of the active files stopped.
    /// A file without a cursor is read from its start when it appears.
    pub fn from_cursors(
        module_id: &str,
        dirs: LogDirs,
        cursors: HashMap<PathBuf, LogCursor>,
    ) -> LogFollower {
        LogFollower {
            module_id: module_id.to_string(),
            dirs,
            cursors,
            module_output_only: false,
        }
    }

    pub(super) fn module_output_only(mut self) -> Self {
        self.module_output_only = true;
        self
    }

    /// The complete lines appended to each active file since the last poll,
    /// with the file they came from. A trailing partial line is held until
    /// its newline arrives.
    pub fn poll(&mut self) -> Result<Vec<(LogSource, String)>, LogError> {
        self.poll_observed(|_, _| {})
    }

    /// Notify the caller before an appended range is read.
    pub fn poll_observed(
        &mut self,
        mut before_read: impl FnMut(&Path, u64),
    ) -> Result<Vec<(LogSource, String)>, LogError> {
        let mut out = Vec::new();
        self.poll_files(|polled| {
            let Polled {
                source,
                mut file,
                length,
                cursor,
                rotated,
                ..
            } = polled;
            for unread in rotated {
                let mut tail = unread.line;
                if let Some(mut file) = unread.file {
                    read_from(&mut file, unread.from, &mut tail)
                        .map_err(|error| read_error(&unread.path, error))?;
                }
                if !tail.is_empty() {
                    out.push((source.clone(), String::from_utf8_lossy(&tail).into_owned()));
                }
            }
            if length == cursor.offset {
                return Ok(());
            }
            before_read(&source.path, cursor.offset);
            // Read to the end as it is now, which may be past `length`, and
            // advance by what was read.
            let mut bytes = std::mem::take(&mut cursor.pending);
            // What was held back has no newline.
            let held = bytes.len();
            let read = read_from(&mut file, cursor.offset, &mut bytes)
                .map_err(|error| read_error(&source.path, error))?;
            cursor.offset += read;
            #[cfg(test)]
            count_search(bytes.len() - held, bytes.len());
            match bytes[held..].iter().rposition(|byte| *byte == b'\n') {
                Some(last_newline) => {
                    cursor.pending = bytes.split_off(held + last_newline + 1);
                    out.push((source, String::from_utf8_lossy(&bytes).into_owned()));
                }
                None => cursor.pending = bytes,
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Gives `output` the lines that [`Self::poll`] returns, one at a time, so
    /// that only what `output` keeps of a large batch is held in memory.
    /// Each file is read up to the length it has when the poll gets to it.
    pub fn poll_lines(
        &mut self,
        options: &ModuleLogsOptions,
        output: &mut impl LogSink,
    ) -> Result<(), LogError> {
        let mut counts = LogFilterCounts::default();
        let mut order = 0;
        self.poll_files(|polled| {
            let Polled {
                module_id,
                source,
                file,
                length,
                cursor,
                rotated,
            } = polled;
            let mut read = |path: &Path, appended: Appended<'_>| {
                let lines = SourceLines::new(module_id, &source, options, None);
                appended
                    .read_into(lines, &mut counts, output, &mut order)
                    .map_err(|error| read_error(path, error))
            };
            for unread in rotated {
                let (old, to) = match &unread.file {
                    Some(old) => {
                        let metadata = old
                            .metadata()
                            .map_err(|error| read_error(&unread.path, error))?;
                        (old, metadata.len())
                    }
                    None => (&file, unread.from),
                };
                read(
                    &unread.path,
                    Appended {
                        file: old,
                        from: unread.from,
                        to,
                        line: unread.line,
                        finished: true,
                    },
                )?;
            }
            if length != cursor.offset {
                cursor.pending = read(
                    &source.path,
                    Appended {
                        file: &file,
                        from: cursor.offset,
                        to: length,
                        line: std::mem::take(&mut cursor.pending),
                        finished: false,
                    },
                )?;
                cursor.offset = length;
            }
            Ok(())
        })
    }

    /// Opens each active file and finds out whether it was rotated since the
    /// last poll. A rotation may move bytes appended after that poll into `.1`,
    /// and the next one into `.2`, so `read` drains the rotated files' unseen
    /// text first, partial last lines included since nothing more is written
    /// there.
    fn poll_files(
        &mut self,
        mut read: impl FnMut(Polled<'_>) -> Result<(), LogError>,
    ) -> Result<(), LogError> {
        for source in discover_log_sources_in(&self.dirs, &self.module_id, false)? {
            if self.module_output_only && source.daemon {
                continue;
            }
            let failed = |error| read_error(&source.path, error);
            let mut file = match fs::File::open(&source.path) {
                Ok(file) => file,
                // Rotated away since it was listed: the next poll sees the
                // replacement.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(failed(error)),
            };
            let metadata = file.metadata().map_err(failed)?;
            let length = metadata.len();
            let mark = FileMark::of(&file, &metadata).map_err(failed)?;
            let cursor = self
                .cursors
                .entry(source.path.clone())
                .or_insert_with(|| LogCursor::new(mark.clone(), 0));
            let current_prefix =
                read_prefix(&mut file, cursor.prefix.len() as u64).map_err(failed)?;
            let rotated =
                if length < cursor.offset || mark != cursor.mark || current_prefix != cursor.prefix
                {
                    let before = std::mem::replace(cursor, LogCursor::new(mark.clone(), 0));
                    unread_before(&source.path, &mark, before).map_err(failed)?
                } else {
                    Vec::new()
                };
            if cursor.prefix.is_empty() && length != 0 {
                cursor.prefix = read_prefix(&mut file, length.min(PREFIX_BYTES)).map_err(failed)?;
            }
            read(Polled {
                module_id: &self.module_id,
                source,
                file,
                length,
                cursor,
                rotated,
            })?;
        }
        Ok(())
    }

    /// The newest lines of the active files up to where following starts,
    /// at most `max` of them, merged and ordered as `ck module logs` orders
    /// them. Reads only the end of each file (about `max` lines' worth),
    /// never the whole set.
    pub fn tail(&self, max: usize) -> Result<Vec<LogEntry>, LogError> {
        let options = app_log_options(max);
        let mut counts = LogFilterCounts::default();
        let mut entries = Vec::new();
        let mut order = 0;
        for source in discover_log_sources_in(&self.dirs, &self.module_id, false)? {
            let Some(cursor) = self.cursors.get(&source.path) else {
                continue;
            };
            let (text, _) = read_bounded_log_slice(&source.path, Some(cursor.offset), max)?;
            collect_log_text(
                &self.module_id,
                &source,
                &text,
                &options,
                &mut counts,
                &mut entries,
                &mut order,
            );
        }
        entries.sort_by(compare_log_entries);
        let from = entries.len().saturating_sub(max);
        Ok(entries.split_off(from))
    }
}

fn read_error(path: &Path, error: io::Error) -> LogError {
    LogError(format!("{}: {error}", path.display()))
}

/// Reads a tail window up to `end`, or up to the opened file's current length.
/// The flag tells the caller whether the window cut off any of the file.
pub fn read_bounded_log_slice(
    path: &Path,
    end: Option<u64>,
    max: usize,
) -> Result<(String, bool), LogError> {
    read_bounded_log_slice_observed(path, end, max).map(|(text, cut, _)| (text, cut))
}

/// The tail and the number of bytes read before dropping a partial line.
pub fn read_bounded_log_slice_observed(
    path: &Path,
    end: Option<u64>,
    max: usize,
) -> Result<(String, bool, usize), LogError> {
    const BYTES_PER_LINE: u64 = 400;
    let mut file = fs::File::open(path).map_err(|error| read_error(path, error))?;
    let end = match end {
        Some(end) => end,
        None => file
            .metadata()
            .map_err(|error| read_error(path, error))?
            .len(),
    };
    let start = end.saturating_sub(BYTES_PER_LINE.saturating_mul(max as u64));
    let (mut text, bytes) =
        read_log_slice(&mut file, start, end).map_err(|error| read_error(path, error))?;
    // A read that starts mid-file drops its first, partial line.
    if start > 0 {
        let next_line = text.find('\n').map_or(text.len(), |index| index + 1);
        text.drain(..next_line);
    }
    Ok((text, start > 0, bytes))
}

/// The bytes of a file from `start` up to `end`, as text.
fn read_log_slice(file: &mut fs::File, start: u64, end: u64) -> io::Result<(String, usize)> {
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(end.saturating_sub(start))
        .read_to_end(&mut bytes)?;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), bytes.len()))
}

/// Up to `length` bytes from the start of `file`. A file shorter than that
/// gives what it has: a replacement written since the last poll can be
/// shorter than the prefix kept for the file it replaced, and its differing
/// prefix is how the rotation is noticed.
fn read_prefix(file: &mut fs::File, length: u64) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut prefix = Vec::with_capacity(length as usize);
    file.take(length).read_to_end(&mut prefix)?;
    Ok(prefix)
}

/// Appends everything in `file` from `offset` to its current end to
/// `bytes`, and returns how many bytes that was.
fn read_from(file: &mut fs::File, offset: u64, bytes: &mut Vec<u8>) -> io::Result<u64> {
    file.seek(SeekFrom::Start(offset))?;
    Ok(file.read_to_end(bytes)? as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_reader::supervisor::{poll, read, LogQuery};
    use cortexkit_test_support::ScratchDir;
    use std::io::Write as _;
    use subc_control::{SupervisorLogLevel, SupervisorLogOptions};

    fn dirs(root: &ScratchDir) -> LogDirs {
        LogDirs {
            module_logs: root.path().to_owned(),
            run_logs: None,
        }
    }

    fn append(path: &Path, text: &str) {
        let mut options = fs::File::options();
        let mut file = options.create(true).append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn the_zero_bytes_of_a_power_cut_are_in_no_line() {
        let root = ScratchDir::new("log-follow-power-cut");
        let log = root.join("example.log");
        let query = LogQuery::new("example", SupervisorLogOptions::default(), None).unwrap();
        let gap = "\0".repeat(1500);
        append(
            &log,
            &format!("before\ncut of{gap}2026-12-29T15:17:41.781Z INFO  example: up\n"),
        );
        let (page, mut follower) = read("example", dirs(&root), &query, true).unwrap();
        append(&log, &format!("{gap}next\n"));
        let later = poll(&mut follower, &query).unwrap();
        let texts = |lines: Vec<subc_control::SupervisorLogLine>| -> Vec<_> {
            lines.into_iter().map(|line| line.text).collect()
        };
        let mut first = texts(page.lines);
        first.sort();
        assert_eq!(
            first,
            [
                "2026-12-29T15:17:41.781Z INFO  example: up",
                "before",
                "cut of"
            ]
        );
        assert_eq!(texts(later), ["next"]);
    }

    /// Two files of a log can begin with the same lines, and the newer one can
    /// already be as long as the other was at the last poll. The log can also
    /// have been rotated more than once since then.
    #[test]
    fn a_new_file_is_followed_from_its_start_though_it_begins_like_the_old_one() {
        NO_CREATION_TIMES.with(|none| none.set(true));
        let banner = format!("{}\n", "the module starts ".repeat(5));
        let between = format!("{banner}{}", "between ".repeat(9));
        let query = LogQuery::new("example", SupervisorLogOptions::default(), None).unwrap();
        // Shorter, exactly as long, and longer than what was read of the old file.
        for restarted in [
            "up\n",
            "ready 1\npart",
            "ready 1\nand much more than before\n",
        ] {
            // Without number 2, the third file is found in the middle of a rotation.
            for old_is_now in [Some(1), Some(2), Some(3), None] {
                let root = ScratchDir::new("log-follow-same-start");
                let log = root.join("example.log");
                let name = |generation: u32| root.join(format!("example.log.{generation}"));
                append(&log, &format!("{banner}ready 0\npart"));
                let follower = || read("example", dirs(&root), &query, true).unwrap().1;
                let (mut by_line, mut whole) = (follower(), follower());
                assert!(poll(&mut by_line, &query).unwrap().is_empty());
                assert!(whole.poll().unwrap().is_empty());

                append(&log, " of a line\nlast");
                // Moved away, not deleted: its number could go to a new file.
                fs::rename(&log, old_is_now.map_or(root.join("gone"), name)).unwrap();
                if old_is_now != Some(1) {
                    append(&name(1), &between);
                }
                append(&log, &format!("{banner}{restarted}"));

                let complete = restarted.strip_suffix("part").unwrap_or(restarted);
                let active = format!("{banner}{complete}");
                let expected = match old_is_now {
                    Some(1) => vec!["part of a line\nlast", &active],
                    Some(_) => vec!["part of a line\nlast", &between, &active],
                    None => vec!["part", &active],
                };
                let texts = whole.poll().unwrap().into_iter().map(|(_, text)| text);
                assert_eq!(texts.collect::<Vec<_>>(), expected, "{old_is_now:?}");
                let lines = poll(&mut by_line, &query).unwrap();
                let lines: Vec<_> = lines.into_iter().map(|line| line.text).collect();
                let expected: Vec<_> = expected.iter().flat_map(|text| text.lines()).collect();
                assert_eq!(lines, expected, "{old_is_now:?}");
            }
        }
    }

    /// A follower lives as long as somebody looks at the log, so it must not
    /// keep the space of the longest line it ever read.
    #[test]
    fn a_long_line_leaves_no_memory_behind() {
        const LONG: usize = 4 * 1024 * 1024;
        let root = ScratchDir::new("log-follow-long-line");
        let log = root.join("example.log");
        append(&log, "first\n");
        let only_errors = SupervisorLogOptions {
            levels: Some(vec![SupervisorLogLevel::Error]),
            ..Default::default()
        };
        let query = LogQuery::new("example", only_errors, None).unwrap();
        let mut follower = read("example", dirs(&root), &query, true).unwrap().1;
        for rest in ["", "begun"] {
            append(&log, &format!("{}\n{rest}", "x".repeat(LONG)));
            assert!(poll(&mut follower, &query).unwrap().is_empty());
            let pending = &follower.cursors[&log].pending;
            assert_eq!(pending, rest.as_bytes());
            assert!(pending.capacity() < 1024, "{}", pending.capacity());
        }
    }
}
