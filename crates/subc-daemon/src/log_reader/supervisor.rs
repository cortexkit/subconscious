use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    time::SystemTime,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use subc_control::{
    SupervisorLogLevel, SupervisorLogLine, SupervisorLogOptions, SupervisorLogPage,
    SupervisorLogSource,
};
use subc_protocol::MAX_DELIVERED_FRAME_LEN;

use super::{
    app_log_options, discover_log_sources_in,
    follow::FileMark,
    name_before_rotation, rotation_generation, stream_log_source,
    times::{self, FileState, FileTimes, LineTime},
    LogDirs, LogEntry, LogError, LogFilterCounts, LogFollower, LogSink, LogSource,
};

const MAX_LINE_BYTES: usize = 4 * 1024;
const MAX_CURSOR_BYTES: usize = 4096;
/// Goes up when a cursor's content changes.
const CURSOR_VERSION: &str = "2";
// Leave space for the frame header, both reply envelopes and an opaque cursor.
const PAGE_BODY_BYTES: usize = MAX_DELIVERED_FRAME_LEN - 8192;
/// How often a page is read while the log is rotated each time.
const MOST_READS: usize = 3;

/// Why there is no page.
#[derive(Debug)]
pub(crate) enum PageError {
    Invalid(&'static str),
    /// It's no longer certain where the page before ended, so the reader has to
    /// start at the newest lines again.
    StaleCursor,
    Failed(LogError),
}

impl From<LogError> for PageError {
    fn from(error: LogError) -> Self {
        Self::Failed(error)
    }
}

#[derive(Clone)]
pub(crate) struct LogQuery {
    levels: Option<Vec<SupervisorLogLevel>>,
    text: Option<String>,
    limit: usize,
    before: Option<Cursor>,
    service_incarnation: Option<String>,
}

impl LogQuery {
    pub(crate) fn new(
        module_id: &str,
        options: SupervisorLogOptions,
        before: Option<&str>,
    ) -> Result<Self, PageError> {
        let limit = options.limit.unwrap_or(200) as usize;
        if !(1..=1000).contains(&limit) {
            return Err(PageError::Invalid("limit must be between 1 and 1000"));
        }
        if options
            .text
            .as_ref()
            .is_some_and(|text| text.chars().count() > 200)
        {
            return Err(PageError::Invalid("text must be at most 200 characters"));
        }
        let before = before
            .map(|token| Cursor::decode(token, module_id))
            .transpose()?;
        Ok(Self {
            levels: options.levels,
            text: options.text.map(|text| text.to_lowercase()),
            limit,
            before,
            service_incarnation: None,
        })
    }

    pub(crate) fn for_service(mut self, incarnation: &str) -> Result<Self, PageError> {
        // A new service can keep, truncate or replace the old service's files.
        // Do not guess whether their old byte offsets still name the same lines.
        if self
            .before
            .as_ref()
            .is_some_and(|cursor| cursor.service_incarnation.as_deref() != Some(incarnation))
        {
            return Err(PageError::StaleCursor);
        }
        self.service_incarnation = Some(incarnation.to_owned());
        Ok(self)
    }

    fn line(&self, mut entry: LogEntry) -> Option<SupervisorLogLine> {
        let level = entry.level.map(|level| match level {
            cortexkit_log::ParsedLevel::Error => SupervisorLogLevel::Error,
            cortexkit_log::ParsedLevel::Warn => SupervisorLogLevel::Warn,
            cortexkit_log::ParsedLevel::Info => SupervisorLogLevel::Info,
            cortexkit_log::ParsedLevel::Debug => SupervisorLogLevel::Debug,
            cortexkit_log::ParsedLevel::Trace => SupervisorLogLevel::Trace,
        });
        if self
            .levels
            .as_ref()
            .is_some_and(|levels| level.is_none_or(|level| !levels.contains(&level)))
        {
            return None;
        }
        entry.line.drain(..entry.text_start);
        if self
            .text
            .as_ref()
            .is_some_and(|text| !entry.line.to_lowercase().contains(text))
        {
            return None;
        }
        let cut = entry.line.len() > MAX_LINE_BYTES;
        if cut {
            entry
                .line
                .truncate(entry.line.floor_char_boundary(MAX_LINE_BYTES));
            entry.line.shrink_to_fit();
        }
        Some(SupervisorLogLine {
            at_ms: (!entry.time_inherited)
                .then_some(entry.timestamp)
                .flatten()
                .map(crate::stderr_tail::unix_ms),
            level,
            source: if entry.capture {
                SupervisorLogSource::Stderr
            } else {
                SupervisorLogSource::Log
            },
            text: entry.line,
            cut,
        })
    }
}

// Mirror the CLI's dated/undated and lane ordering. File and byte position
// break ties without renumbering later entries when a file gets an append.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Position {
    undated: bool,
    timestamp: Option<SystemTime>,
    lane: String,
    generation: Reverse<u32>,
    file: String,
    offset: u64,
}

impl Position {
    fn time(&self) -> LineTime {
        (self.undated, self.timestamp)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Cursor {
    module_id: String,
    position: Position,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_incarnation: Option<String>,
    /// Of the file of the position.
    mark: FileMark,
}

impl Cursor {
    fn decode(token: &str, module_id: &str) -> Result<Self, PageError> {
        const INVALID: PageError = PageError::Invalid("invalid before cursor");
        let (version, token) = token.split_once('.').ok_or(INVALID)?;
        if version != CURSOR_VERSION {
            // Another version of the service gave it to a reader that is
            // still open.
            return Err(match version.parse::<u32>() {
                Ok(_) => PageError::StaleCursor,
                Err(_) => INVALID,
            });
        }
        if token.len() > MAX_CURSOR_BYTES {
            return Err(INVALID);
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| INVALID)?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        if cursor.module_id != module_id {
            return Err(INVALID);
        }
        Ok(cursor)
    }

    fn encode(
        module_id: &str,
        position: Position,
        mark: FileMark,
        incarnation: Option<&str>,
    ) -> String {
        let cursor = Self {
            module_id: module_id.to_owned(),
            position,
            service_incarnation: incarnation.map(str::to_owned),
            mark,
        };
        format!(
            "{CURSOR_VERSION}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("serialize log cursor"))
        )
    }

    /// The position among the files as they are named now. A rotation since the
    /// last page renamed the file of the position, and with its old name the
    /// lines that were already returned would count as older.
    fn position_in(&self, files: &[LogFile]) -> Result<Position, PageError> {
        let mut position = self.position.clone();
        let Reverse(generation) = position.generation;
        let name = name_before_rotation(&position.file, generation);
        let mut files = files.iter().filter(|LogFile { source, mark, .. }| {
            let now = rotation_generation(&source.path);
            // A rotation changes nothing in a file's name but this number, and
            // only upwards. Any other file isn't the one, also where the file
            // system gave it the number of a deleted file.
            mark.as_ref() == Some(&self.mark)
                && source.lane == position.lane
                && now >= generation
                && name_before_rotation(&file_name(source), now) == name
        });
        let file = files.next();
        if files.next().is_some() {
            return Err(PageError::StaleCursor);
        }
        match file {
            // A log file only ever grows. Somebody cut this one short, and
            // nothing says anymore which of its lines were already returned.
            Some(file) if file.length <= position.offset => {
                return Err(PageError::StaleCursor);
            }
            Some(LogFile { source, .. }) => {
                position.generation = Reverse(rotation_generation(&source.path));
                position.file = file_name(source);
            }
            // The oldest files are deleted first, so whatever is left in this
            // lane with the same time is newer.
            None => {
                position.generation = Reverse(u32::MAX);
                position.file.clear();
                position.offset = 0;
            }
        }
        Ok(position)
    }
}

/// A file of the module's own output, and which one it was when the files were
/// listed: a rotation gives its name to another one.
struct LogFile {
    source: LogSource,
    /// `None` when it couldn't be opened.
    mark: Option<FileMark>,
    length: u64,
}

fn list_files(module_id: &str, dirs: &LogDirs) -> Result<Vec<LogFile>, LogError> {
    let sources = discover_log_sources_in(dirs, module_id, true)?;
    #[cfg(test)]
    meanwhile("listed");
    let mut files: Vec<_> = sources
        .into_iter()
        .filter(|source| !source.daemon)
        .map(|source| {
            let (mark, length) = FileMark::at(&source.path).ok().unzip();
            LogFile {
                source,
                mark,
                length: length.unwrap_or(0),
            }
        })
        .collect();
    files.sort_by(|left, right| left.source.path.cmp(&right.source.path));
    Ok(files)
}

fn same_files(left: &[LogFile], right: &[LogFile]) -> bool {
    left.iter()
        .map(|file| (&file.source.path, &file.mark))
        .eq(right.iter().map(|file| (&file.source.path, &file.mark)))
}

fn file_name(source: &LogSource) -> String {
    source
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

struct Kept {
    /// Which of the files the line is from.
    source: usize,
    position: Position,
    line: SupervisorLogLine,
}

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        self.position == other.position
    }
}

impl Eq for Kept {}

impl PartialOrd for Kept {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Kept {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.position.cmp(&other.position)
    }
}

struct PageSink<'a> {
    query: &'a LogQuery,
    before: Option<&'a Position>,
    index: usize,
    source: &'a LogSource,
    newest: &'a mut BinaryHeap<Reverse<Kept>>,
    /// Of all lines of the source, also of those the query leaves out.
    times: &'a mut Option<FileTimes>,
}

impl LogSink for PageSink<'_> {
    fn push(&mut self, entry: LogEntry) {
        let position = Position {
            undated: entry.timestamp.is_none(),
            timestamp: entry.timestamp,
            lane: entry.lane.clone(),
            generation: Reverse(rotation_generation(&self.source.path)),
            file: file_name(self.source),
            offset: entry.offset,
        };
        FileTimes::include(self.times, position.time());
        if self.before.is_some_and(|before| position >= *before) {
            return;
        }
        let Some(line) = self.query.line(entry) else {
            return;
        };
        // Keep one extra match to distinguish an exactly full last page.
        let kept = Reverse(Kept {
            source: self.index,
            position,
            line,
        });
        if self.newest.len() <= self.query.limit {
            self.newest.push(kept);
        } else if let Some(mut oldest) = self.newest.peek_mut() {
            if kept < *oldest {
                *oldest = kept;
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Log files that a page on this thread read.
    static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// What the test on this thread does while a page is read.
    static MEANWHILE: Meanwhile = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
type Meanwhile = std::cell::RefCell<Option<Box<dyn FnMut(&str)>>>;

/// `step` is `listed` or the name of the file that is opened next for its lines.
#[cfg(test)]
fn meanwhile(step: &str) {
    MEANWHILE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(step);
        }
    });
}

pub(crate) fn read(
    module_id: &str,
    dirs: LogDirs,
    query: &LogQuery,
    follow: bool,
) -> Result<(SupervisorLogPage, LogFollower), PageError> {
    let mut files = list_files(module_id, &dirs)?;
    let mut reads = 0;
    loop {
        let page = read_files(module_id, dirs.clone(), &files, query, follow)?;
        reads += 1;
        // The files are opened one after the other by their names. After a
        // rotation in between, one could be read under two names, or under none.
        let now = list_files(module_id, &dirs)?;
        if same_files(&files, &now) {
            return Ok(page);
        }
        if reads == MOST_READS {
            // The newest lines are there all the same, but older ones have to
            // follow exactly on the page before.
            return match query.before {
                Some(_) => Err(PageError::StaleCursor),
                None => Ok(page),
            };
        }
        files = now;
    }
}

fn read_files(
    module_id: &str,
    dirs: LogDirs,
    files: &[LogFile],
    query: &LogQuery,
    follow: bool,
) -> Result<(SupervisorLogPage, LogFollower), PageError> {
    let mut options = app_log_options(query.limit);
    options.follow = follow;
    let mut counts = LogFilterCounts::default();
    let mut newest = BinaryHeap::<Reverse<Kept>>::new();
    let mut source_order = 0;
    let mut cursors = HashMap::new();
    let mut marks = HashMap::new();
    let before = query
        .before
        .as_ref()
        .map(|cursor| cursor.position_in(files))
        .transpose()?;
    let mut files: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(index, LogFile { source, .. })| {
            let state = FileState::settled(&source.path);
            let times = state
                .as_ref()
                .and_then(|state| times::known(&source.path, state));
            (index, source, state, times)
        })
        .collect();
    // The files with the newest lines fill the page, and then the older ones
    // needn't be read.
    files.sort_by_key(|(.., times)| Reverse(times.map_or((true, None), |times| times.newest)));
    for (index, source, state, known) in files {
        // The follower has to know where the active files end.
        let followed = follow && rotation_generation(&source.path) == 0;
        let too_new = |times: FileTimes| {
            before
                .as_ref()
                .is_some_and(|before| times.oldest > before.time())
        };
        let too_old = |times: FileTimes| {
            newest.len() > query.limit
                && newest
                    .peek()
                    .is_some_and(|oldest| times.newest < oldest.0.position.time())
        };
        if !followed && known.is_some_and(|times| too_new(times) || too_old(times)) {
            continue;
        }
        #[cfg(test)]
        {
            SCANS.with(|scans| scans.set(scans.get() + 1));
            meanwhile(&file_name(source));
        }
        let mut times = None;
        let result = stream_log_source(
            module_id,
            source,
            &options,
            &mut counts,
            &mut PageSink {
                query,
                before: before.as_ref(),
                index,
                source,
                newest: &mut newest,
                times: &mut times,
            },
            &mut source_order,
        );
        match result {
            Ok(cursor) => {
                if let (Some(state), Some(times)) = (state, times) {
                    // A last line that is left to the follower isn't in these
                    // times, and a page without following shows it.
                    if cursor.offset == state.length {
                        times::remember(&source.path, state, times);
                    }
                }
                if followed {
                    cursors.insert(source.path.clone(), cursor.clone());
                }
                marks.insert(index, cursor.into_mark());
            }
            // A rollover can remove a listed file before it is opened.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(LogError(format!("{}: {error}", source.path.display())).into())
            }
        }
    }
    let page = page(module_id, newest, query, marks);
    let follower = LogFollower::from_cursors(module_id, dirs, cursors).module_output_only();
    Ok((page, follower))
}

fn page(
    module_id: &str,
    rows: BinaryHeap<Reverse<Kept>>,
    query: &LogQuery,
    mut marks: HashMap<usize, FileMark>,
) -> SupervisorLogPage {
    let mut lines = Vec::new();
    let mut oldest = None;
    let mut has_older = false;
    let mut bytes = 0;
    for Reverse(kept) in rows.into_sorted_vec() {
        let encoded = serde_json::to_vec(&kept.line)
            .expect("serialize log line")
            .len();
        if lines.len() == query.limit || bytes + encoded + 1 > PAGE_BODY_BYTES {
            has_older = true;
            break;
        }
        bytes += encoded + 1;
        oldest = Some((kept.position, kept.source));
        lines.push(kept.line);
    }
    lines.reverse();
    SupervisorLogPage {
        lines,
        before: oldest.filter(|_| has_older).and_then(|(position, source)| {
            Some(Cursor::encode(
                module_id,
                position,
                marks.remove(&source)?,
                query.service_incarnation.as_deref(),
            ))
        }),
    }
}

/// The lines that match a query, with what orders them as
/// [`compare_log_entries`](super::compare_log_entries) does.
struct Matches<'a> {
    query: &'a LogQuery,
    found: Vec<((LineTime, String, usize), SupervisorLogLine)>,
}

impl LogSink for Matches<'_> {
    fn push(&mut self, mut entry: LogEntry) {
        let time = (entry.timestamp.is_none(), entry.timestamp);
        let order = (time, std::mem::take(&mut entry.lane), entry.source_order);
        if let Some(line) = self.query.line(entry) {
            self.found.push((order, line));
        }
    }
}

pub(crate) fn poll(
    follower: &mut LogFollower,
    query: &LogQuery,
) -> Result<Vec<SupervisorLogLine>, LogError> {
    let mut matches = Matches {
        query,
        found: Vec::new(),
    };
    follower.poll_lines(&app_log_options(query.limit), &mut matches)?;
    let mut found = matches.found;
    found.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(found.into_iter().map(|(_, line)| line).collect())
}

#[cfg(test)]
mod supervisor_reads_tests {
    use super::*;
    use crate::log_reader::{
        collect_log_text, compare_log_entries,
        follow::{HELD, SEARCHED},
    };
    use std::{fs, io::Write as _, path::Path};
    use subc_control::{ClientControlResponse, SupervisorLogPush};

    fn dirs(root: &Path) -> LogDirs {
        let module_logs = root.join("module-logs");
        let run_logs = root.join("run-logs");
        fs::create_dir_all(&module_logs).unwrap();
        fs::create_dir_all(&run_logs).unwrap();
        LogDirs {
            module_logs,
            run_logs: Some(run_logs),
        }
    }

    #[test]
    fn supervisor_reads_validates_limits_and_filters_the_complete_message() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-filters");
        let dirs = dirs(scratch.path());
        let long = format!("{} ÉTAPE", "ä".repeat(2050));
        fs::write(
            dirs.module_logs.join("example.2026-11-02.log"),
            format!(
                "2026-11-02T00:00:00Z WARN example étape older\n\
             2026-11-02T00:00:01Z INFO example étape noise\n\
             2026-11-02T00:00:02Z ERROR example another message\n\
             2026-11-02T00:00:03Z WARN example {long}\n"
            ),
        )
        .unwrap();
        fs::write(
            dirs.run_logs.as_ref().unwrap().join("example.stderr.log"),
            "étape unlevelled\n",
        )
        .unwrap();
        fs::write(
            dirs.run_logs.as_ref().unwrap().join("subc.log"),
            "2026-11-02T00:00:04Z WARN subc étape module_id=example\n",
        )
        .unwrap();

        let options = SupervisorLogOptions {
            levels: Some(vec![SupervisorLogLevel::Warn]),
            text: Some("éTaPe".into()),
            limit: Some(1),
        };
        let newest = LogQuery::new("example", options.clone(), None).unwrap();
        let (page, _) = read("example", dirs.clone(), &newest, false).unwrap();
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.lines[0].text, "ä".repeat(2048));
        assert!(page.lines[0].cut);
        let before = page.before.unwrap();
        let older = LogQuery::new("example", options.clone(), Some(&before)).unwrap();
        let (page, _) = read("example", dirs.clone(), &older, false).unwrap();
        assert_eq!(page.lines[0].text, "étape older");
        assert!(!page.lines[0].cut);
        assert!(page.before.is_none());
        assert!(LogQuery::new("another-module", options, Some(&before)).is_err());

        let raw = LogQuery::new("example", SupervisorLogOptions::default(), None).unwrap();
        let (page, _) = read("example", dirs, &raw, false).unwrap();
        let stderr = page.lines.last().unwrap();
        assert_eq!(stderr.source, SupervisorLogSource::Stderr);
        assert_eq!(stderr.text, "étape unlevelled");
        assert!(stderr.level.is_none());
        assert!(stderr.at_ms.is_none());

        for limit in [0, 1001] {
            let options = SupervisorLogOptions {
                limit: Some(limit),
                ..Default::default()
            };
            assert!(LogQuery::new("example", options, None).is_err());
        }
        for count in [200, 201] {
            let options = SupervisorLogOptions {
                text: Some("é".repeat(count)),
                ..Default::default()
            };
            assert_eq!(
                LogQuery::new("example", options, None).is_ok(),
                count == 200
            );
        }
    }

    #[test]
    fn supervisor_reads_keep_the_page_boundary_across_a_rotation() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-rotation");
        let dirs = dirs(scratch.path());
        let capture = dirs.run_logs.as_ref().unwrap().join("example.stderr.log");
        let rotated = capture.with_extension("log.1");
        let options = SupervisorLogOptions {
            limit: Some(1),
            ..Default::default()
        };
        let next = |before: Option<&str>| {
            let query = LogQuery::new("example", options.clone(), before).unwrap();
            let (page, _) = read("example", dirs.clone(), &query, false).unwrap();
            let texts: Vec<_> = page.lines.into_iter().map(|line| line.text).collect();
            (texts, page.before)
        };
        for [one, two, three, four] in [
            [
                "2026-11-02T00:00:00Z WARN example one",
                "2026-11-02T00:00:01Z WARN example two",
                "2026-11-02T00:00:02Z WARN example three",
                "2026-11-02T00:00:03Z WARN example four",
            ],
            ["one", "two", "three", "four"],
        ] {
            let _ = fs::remove_file(&rotated);
            fs::write(&capture, format!("{one}\n{two}\n{three}\n")).unwrap();
            let (lines, before) = next(None);
            assert_eq!(lines, ["three"]);
            fs::rename(&capture, &rotated).unwrap();
            fs::write(&capture, format!("{four}\n")).unwrap();
            let (lines, before) = next(before.as_deref());
            assert_eq!(lines, ["two"], "the page after the rotation");
            let (lines, end) = next(before.as_deref());
            assert_eq!((lines, end), (vec!["one".to_owned()], None));

            fs::remove_file(&rotated).unwrap();
            assert_eq!(next(before.as_deref()), (vec![], None), "its file is gone");
        }
    }

    /// A rotation while a page is read gives other files the names that the page
    /// goes by. It must neither repeat a line nor leave one out.
    #[test]
    fn supervisor_reads_page_through_a_log_that_is_rotated_meanwhile() {
        let options = SupervisorLogOptions {
            limit: Some(1),
            ..Default::default()
        };
        for (older, rotated_at, at_most) in [
            (false, "listed", 1),
            (false, "example.stderr.log", 1),
            (true, "listed", 1),
            (true, "example.stderr.log.1", 1),
            (true, "example.stderr.log", 1),
            // The log never keeps still for as long as a page takes.
            (true, "listed", usize::MAX),
        ] {
            let case = format!("{older} {rotated_at} {at_most}");
            let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-rolls");
            let dirs = dirs(scratch.path());
            let capture = dirs.run_logs.as_ref().unwrap().join("example.stderr.log");
            if older {
                fs::write(capture.with_extension("log.1"), "zero\n").unwrap();
            }
            fs::write(&capture, "one\ntwo\nthree\n").unwrap();
            let page = |before: Option<&str>| {
                let query = LogQuery::new("example", options.clone(), before).unwrap();
                let (page, _) = read("example", dirs.clone(), &query, false)?;
                let texts: Vec<_> = page.lines.into_iter().map(|line| line.text).collect();
                Ok::<_, PageError>((texts, page.before))
            };
            let (lines, before) = page(None).unwrap();
            assert_eq!(lines, ["three"]);

            let rotations = std::rc::Rc::new(std::cell::Cell::new(0));
            let (count, active) = (rotations.clone(), capture.clone());
            MEANWHILE.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |step| {
                    if step != rotated_at || count.get() >= at_most {
                        return;
                    }
                    let name = |generation: usize| match generation {
                        0 => active.clone(),
                        _ => active.with_extension(format!("log.{generation}")),
                    };
                    for generation in (0..=count.get() + 1).rev() {
                        if name(generation).exists() {
                            fs::rename(name(generation), name(generation + 1)).unwrap();
                        }
                    }
                    fs::write(name(0), "four\n").unwrap();
                    count.set(count.get() + 1);
                }));
            });
            let during = page(before.as_deref());
            MEANWHILE.with(|hook| *hook.borrow_mut() = None);
            assert!(rotations.get() > 0, "{case}");
            if at_most > 1 {
                assert!(matches!(during, Err(PageError::StaleCursor)), "{during:?}");
                continue;
            }
            let (mut shown, mut before) = during.expect(&case);
            while before.is_some() {
                let (lines, next) = page(before.as_deref()).unwrap();
                shown.extend(lines);
                before = next;
            }
            let expected = ["two", "one", "zero"];
            assert_eq!(shown, expected[..2 + usize::from(older)], "{case}");
        }
    }

    /// Without the line at which the page before ended, nothing says which of
    /// the lines without a time were already shown.
    #[test]
    fn supervisor_reads_refuse_a_page_when_its_file_was_cut_short() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-cut");
        let dirs = dirs(scratch.path());
        let log = dirs.module_logs.join("example.log");
        fs::write(&log, "one\ntwo\nthree\n").unwrap();
        let options = SupervisorLogOptions {
            limit: Some(1),
            ..Default::default()
        };
        let newest = LogQuery::new("example", options.clone(), None).unwrap();
        let before = read("example", dirs.clone(), &newest, false)
            .unwrap()
            .0
            .before;
        let file = fs::File::options().write(true).open(&log).unwrap();
        file.set_len("one\ntwo\n".len() as u64).unwrap();
        let older = LogQuery::new("example", options, before.as_deref()).unwrap();
        assert!(matches!(
            read("example", dirs, &older, false),
            Err(PageError::StaleCursor)
        ));
    }

    /// Pages read only the files that can have a line of them, and are the same
    /// pages. The lines of each file are out of order here, and one has lines
    /// without a time.
    #[test]
    fn supervisor_reads_skip_files_without_a_line_of_the_page() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-skips");
        let dirs = dirs(scratch.path());
        let old = SystemTime::now() - std::time::Duration::from_secs(60);
        let write = |day: u32, text: &str| {
            let path = dirs.module_logs.join(format!("example.2026-11-0{day}.log"));
            fs::write(&path, text).unwrap();
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
        };
        let line = |day: u32, second: u32| {
            format!("2026-11-0{day}T00:00:0{second}Z WARN example {day}-{second}\n")
        };
        for day in 1..=3 {
            // The newest file also has a line of the first day.
            let backdated = if day == 3 { line(1, 5) } else { String::new() };
            write(day, &format!("{}{}{backdated}", line(day, 2), line(day, 1)));
        }
        let options = SupervisorLogOptions {
            limit: Some(2),
            ..Default::default()
        };
        let pages = || {
            let (mut before, mut pages, mut scans) = (None::<String>, Vec::new(), Vec::new());
            loop {
                let query = LogQuery::new("example", options.clone(), before.as_deref()).unwrap();
                SCANS.with(|scans| scans.set(0));
                let (page, _) = read("example", dirs.clone(), &query, false).unwrap();
                scans.push(SCANS.with(std::cell::Cell::get));
                pages.push(
                    page.lines
                        .into_iter()
                        .map(|line| line.text)
                        .collect::<Vec<_>>(),
                );
                before = page.before;
                if before.is_none() {
                    return (pages, scans);
                }
            }
        };
        let texts = |lines: Vec<&str>| lines.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let expected = [
            vec!["3-1", "3-2"],
            vec!["2-1", "2-2"],
            vec!["1-2", "1-5"],
            vec!["1-1"],
        ];
        // Nothing is known about the files at the first page. Each page also
        // looks for one line more than it shows.
        assert_eq!(
            pages(),
            (expected.clone().map(texts).to_vec(), vec![3, 2, 3, 1])
        );
        assert_eq!(pages(), (expected.map(texts).to_vec(), vec![2, 2, 3, 1]));

        // A line without a time counts as newer than all others.
        write(2, &format!("undated\n{}", line(2, 1)));
        let changed = [
            vec!["3-2", "undated"],
            vec!["2-1", "3-1"],
            vec!["1-2", "1-5"],
            vec!["1-1"],
        ];
        assert_eq!(pages().0, changed.map(texts));
    }

    fn append(path: &Path, bytes: &[u8]) {
        let mut options = fs::File::options();
        let mut file = options.create(true).append(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    /// A large batch gives the same lines in the same order as its whole text
    /// did, and only one of them is held at a time to find the matches.
    #[test]
    fn supervisor_reads_follow_a_burst_without_holding_all_of_it() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-burst");
        let dirs = dirs(scratch.path());
        let log = dirs.module_logs.join("example.log");
        let capture = dirs.run_logs.as_ref().unwrap().join("example.stderr.log");
        append(&log, b"2026-11-02T00:00:00Z WARN example first\n");
        append(&capture, b"2026-11-02T00:00:00.000Z first\nkept in two ");

        let from_whole_text = |follower: &mut LogFollower, query: &LogQuery| {
            let options = app_log_options(query.limit);
            let mut counts = LogFilterCounts::default();
            let mut entries = Vec::<LogEntry>::new();
            let mut order = 0;
            for (source, text) in follower.poll().unwrap() {
                collect_log_text(
                    "example",
                    &source,
                    &text,
                    &options,
                    &mut counts,
                    &mut entries,
                    &mut order,
                );
            }
            entries.sort_by(compare_log_entries);
            entries
                .into_iter()
                .filter_map(|entry| query.line(entry))
                .collect::<Vec<_>>()
        };
        let filtered = SupervisorLogOptions {
            levels: Some(vec![SupervisorLogLevel::Warn]),
            text: Some("KEPT".into()),
            ..Default::default()
        };
        let mut readers: Vec<_> = [SupervisorLogOptions::default(), filtered]
            .into_iter()
            .map(|options| {
                let query = LogQuery::new("example", options, None).unwrap();
                let follower = || read("example", dirs.clone(), &query, true).unwrap().1;
                let (by_line, whole) = (follower(), follower());
                (query, by_line, whole)
            })
            .collect();
        let mut check = |all: usize, matching: usize| {
            for ((query, by_line, whole), count) in readers.iter_mut().zip([all, matching]) {
                HELD.with(|held| held.set(0));
                let lines = poll(by_line, query).unwrap();
                assert!(HELD.with(std::cell::Cell::get) < 100);
                assert_eq!(lines, from_whole_text(whole, query));
                assert_eq!(lines.len(), count);
            }
        };

        append(&capture, b"parts\nlast of the rotated file");
        fs::rename(&capture, capture.with_extension("log.1")).unwrap();
        append(
            &capture,
            b"no stamp \xff\r\n2026-11-02T00:00:03.000Z stamped\nno stamp\n2026-11-02T00:00:02.000Z ha",
        );
        let burst: String = (0..1000)
            .map(|row| {
                let level = if row % 4 == 0 { "WARN" } else { "INFO" };
                format!(
                    "2026-11-02T00:00:0{}Z {level} example kept {row}\n",
                    row % 7
                )
            })
            .collect();
        append(&log, burst.as_bytes());
        append(&log, b"2026-11-02T00:00:01Z WARN example kept, but unfin");
        check(1005, 250);
        append(&log, b"ished\n");
        append(&capture, b"lf\n");
        check(2, 1);
        check(0, 0);
    }

    /// Each poll looks for the end of an unfinished line only in what is new.
    #[test]
    fn supervisor_reads_search_a_long_line_in_parts_once() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-parts");
        let dirs = dirs(scratch.path());
        let log = dirs.module_logs.join("example.log");
        append(&log, b"first\n");
        let query = LogQuery::new("example", SupervisorLogOptions::default(), None).unwrap();
        let follower = || read("example", dirs.clone(), &query, true).unwrap().1;
        let (mut by_line, mut whole) = (follower(), follower());
        let part = "x".repeat(100);
        SEARCHED.with(|searched| searched.set(0));
        for _ in 0..40 {
            append(&log, part.as_bytes());
            assert!(poll(&mut by_line, &query).unwrap().is_empty());
            assert!(whole.poll().unwrap().is_empty());
        }
        append(&log, b"\n");
        assert_eq!(poll(&mut by_line, &query).unwrap()[0].text, part.repeat(40));
        assert_eq!(whole.poll().unwrap()[0].1, format!("{}\n", part.repeat(40)));
        assert_eq!(SEARCHED.with(std::cell::Cell::get), 2 * 4001);
    }

    #[test]
    fn supervisor_reads_pages_using_encoded_frame_size() {
        let scratch = cortexkit_test_support::ScratchDir::new("supervisor-log-cap");
        let dirs = dirs(scratch.path());
        let text = "\u{1}".repeat(4090);
        let rows: String = (0..1000).map(|row| format!("{row:04} {text}\n")).collect();
        fs::write(dirs.module_logs.join("example.log"), rows).unwrap();
        let options = SupervisorLogOptions {
            limit: Some(1000),
            ..Default::default()
        };
        let query = LogQuery::new("example", options.clone(), None).unwrap();
        let (page, _) = read("example", dirs.clone(), &query, true).unwrap();
        assert!(page.lines.len() < 1000);
        assert!(page.lines.last().unwrap().text.starts_with("0999 "));
        let oldest: usize = page.lines.first().unwrap().text[..4].parse().unwrap();
        let before = page.before.clone().unwrap();
        let page_response = ClientControlResponse::SupervisorLogs {
            module_id: "example".into(),
            page: page.clone(),
        };
        let snapshot = SupervisorLogPush::snapshot("example".into(), page);
        assert!(serde_json::to_vec(&page_response).unwrap().len() + 32 <= MAX_DELIVERED_FRAME_LEN);
        assert!(serde_json::to_vec(&snapshot).unwrap().len() + 32 <= MAX_DELIVERED_FRAME_LEN);
        let query = LogQuery::new("example", options, Some(&before)).unwrap();
        let (page, _) = read("example", dirs, &query, false).unwrap();
        assert!(page
            .lines
            .last()
            .unwrap()
            .text
            .starts_with(&format!("{:04} ", oldest - 1)));
    }
}
