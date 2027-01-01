//! Module and capture log discovery, parsing and merging shared with the CLI.

use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cortexkit_log::{
    parse_line as parse_log_line, segment_day, Config as FleetLogConfig, ParsedLevel,
};

use crate::stderr_tail::split_capture_stamp;

mod follow;
pub(crate) mod supervisor;
mod times;
pub use follow::{read_bounded_log_slice_observed, LogCursor, LogFollower};

#[derive(Debug)]
pub struct LogError(pub String);

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for LogError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleLogsOptions {
    pub lines: usize,
    pub follow: bool,
    pub since: Option<Duration>,
    pub tag: Option<String>,
    pub level: Option<ParsedLevel>,
    pub lane: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LogSource {
    pub lane: String,
    pub path: PathBuf,
    pub daemon: bool,
    /// The daemon's capture of the module's stdout/stderr, whose lines begin
    /// with the daemon's capture stamp (or, if written before the daemon
    /// stamped them, with nothing the daemon put there).
    pub capture: bool,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub lane: String,
    pub line: String,
    pub timestamp: Option<SystemTime>,
    pub time_inherited: bool,
    pub level: Option<ParsedLevel>,
    pub tag: Option<String>,
    pub source_order: usize,
    /// Whether the line is from [`LogSource::capture`].
    capture: bool,
    text_start: usize,
    offset: u64,
}

#[derive(Default)]
pub struct LogFilterCounts {
    pub total: usize,
    pub below_level: usize,
    pub wrong_tag: usize,
    pub wrong_lane: usize,
    pub before_since: usize,
    pub daemon_hidden: usize,
    pub unparsed: usize,
}

/// Where a module's log files are: its own logs directory, and the daemon's
/// run-directory logs (its capture of the module's output and its own
/// lines), when that directory can be resolved.
#[derive(Clone, Debug)]
pub struct LogDirs {
    pub module_logs: PathBuf,
    pub run_logs: Option<PathBuf>,
}

impl LogDirs {
    pub(crate) fn for_service(run_dir: &Path) -> Self {
        Self {
            module_logs: run_dir.to_owned(),
            run_logs: Some(run_dir.join("logs")),
        }
    }

    pub(crate) fn with_capture(module_id: &str, run_logs: Option<PathBuf>) -> Self {
        Self {
            module_logs: FleetLogConfig::for_module(module_id).logs_dir,
            run_logs,
        }
    }

    /// The directories for `module_id` on this machine, and why the daemon's
    /// run directory is left out when it can't be resolved.
    pub fn for_module(module_id: &str) -> (LogDirs, Option<String>) {
        let module_logs = FleetLogConfig::for_module(module_id).logs_dir;
        // The daemon's capture lane lives in the run directory. When that
        // cannot be resolved (a relative data home), the module's own logs
        // are still read rather than capture files relative to the working
        // directory.
        match crate::daemon_config::daemon_run_dir() {
            Ok(run_dir) => (
                LogDirs {
                    module_logs,
                    run_logs: Some(run_dir.join("logs")),
                },
                None,
            ),
            Err(error) => (
                LogDirs {
                    module_logs,
                    run_logs: None,
                },
                Some(format!("skipping daemon capture logs: {error}")),
            ),
        }
    }
}

pub(crate) const SERVICE_LOG_ID: &str = "subc";

pub fn discover_log_sources_in(
    dirs: &LogDirs,
    module_id: &str,
    include_rotated: bool,
) -> Result<Vec<LogSource>, LogError> {
    let mut sources = Vec::new();
    collect_sources_in_dir(
        &dirs.module_logs,
        module_id,
        include_rotated,
        false,
        &mut sources,
    )?;
    if let Some(run_logs) = &dirs.run_logs {
        collect_sources_in_dir(run_logs, module_id, include_rotated, true, &mut sources)?;
    }
    sources.sort_by(|left, right| {
        left.lane
            .cmp(&right.lane)
            .then_with(|| rotation_generation(&right.path).cmp(&rotation_generation(&left.path)))
    });
    Ok(sources)
}

fn collect_sources_in_dir(
    directory: &Path,
    module_id: &str,
    include_rotated: bool,
    daemon_directory: bool,
    output: &mut Vec<LogSource>,
) -> Result<(), LogError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(LogError(format!("{}: {error}", directory.display()))),
    };
    for entry in entries {
        let entry = entry.map_err(|error| LogError(error.to_string()))?;
        let path = entry.path();
        if !entry
            .file_type()
            .map_err(|error| LogError(error.to_string()))?
            .is_file()
        {
            continue;
        }
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let generation = rotation_generation(&path);
        if !include_rotated && generation != 0 {
            continue;
        }
        let base = name_before_rotation(name, generation);
        // Under fleet-logging r2 a module's log is `<id>.<YYYY-MM-DD>.log` and
        // every lane (module process, each harness plugin) writes the same
        // segment, distinguished by the `harness=` bound field on the line, so
        // a segment is lane "mod" regardless of who wrote it. The daemon's own
        // log is `subc.<date>.log` in the run directory. The r1 shapes
        // (`<id>.log`, `<id>.<harness>.log`, `subc.log`) stay readable so a
        // host mid-migration does not lose its history from this verb.
        let mut capture = false;
        let (lane, daemon) =
            if daemon_directory && (base == "subc.log" || segment_day("subc", base).is_some()) {
                // A module's log includes only service lines about that module.
                ("daemon".to_string(), module_id != SERVICE_LOG_ID)
            } else if module_id == SERVICE_LOG_ID {
                // The service manager redirects stderr beside the connection file.
                if daemon_directory || base != "subc.log" {
                    continue;
                }
                capture = true;
                ("stderr".to_string(), false)
            } else if daemon_directory && base == format!("{module_id}.stderr.log") {
                capture = true;
                ("stderr".to_string(), false)
            } else if !daemon_directory
                && (base == format!("{module_id}.log") || segment_day(module_id, base).is_some())
            {
                ("mod".to_string(), false)
            } else if !daemon_directory {
                let prefix = format!("{module_id}.");
                let Some(harness) = base
                    .strip_prefix(&prefix)
                    .and_then(|value| value.strip_suffix(".log"))
                else {
                    continue;
                };
                if harness.is_empty() {
                    continue;
                }
                (harness.to_string(), false)
            } else {
                continue;
            };
        output.push(LogSource {
            lane,
            path,
            daemon,
            capture,
        });
    }
    Ok(())
}

pub fn rotation_generation(path: &Path) -> u32 {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.rsplit_once('.'))
        .and_then(|(_, suffix)| suffix.parse().ok())
        .unwrap_or(0)
}

/// The name of a log file of this generation while it was the active one.
fn name_before_rotation(name: &str, generation: u32) -> &str {
    if generation == 0 {
        name
    } else {
        name.rsplit_once('.').map_or(name, |(base, _)| base)
    }
}

/// Reads one source's text into `output`, line by line, as
/// [`SourceLines`] filters and dates it.
pub fn collect_log_text(
    module_id: &str,
    source: &LogSource,
    contents: &str,
    options: &ModuleLogsOptions,
    counts: &mut LogFilterCounts,
    output: &mut impl LogSink,
    source_order: &mut usize,
) {
    let first_capture_stamp = if source.capture {
        contents.lines().find_map(capture_stamp_time)
    } else {
        None
    };
    let mut lines = SourceLines::new(module_id, source, options, first_capture_stamp);
    for line in contents.lines() {
        lines.push(line, counts, output, source_order);
    }
}

/// What merging and filtering need from one log line, read from either grammar.
///
/// r1 and r2 lines sit side by side on disk for the whole adoption window: a
/// module that adopted r2 keeps its pre-adoption `<id>.log` files, and the
/// daemon's own history spans both. A reader that knows only r2 leaves every r1
/// line undated, and undated lines sort after all dated ones, so the tail of
/// the merged view shows the oldest history instead of the newest lines.
pub struct LineFacts<'a> {
    pub timestamp: SystemTime,
    pub level: ParsedLevel,
    /// The r2 logger component (`example.perf` -> `perf`) or the r1 `tag=` value:
    /// the same intent under each grammar, so `--tag perf` matches both.
    pub component: Option<&'a str>,
    pub body: &'a str,
}

fn capture_stamp_time(line: &str) -> Option<SystemTime> {
    split_capture_stamp(line.trim_start_matches('\0'))
        .map(|(at_ms, _)| UNIX_EPOCH + Duration::from_millis(at_ms))
}

/// A line's own leading timestamp, read without requiring the rest of the
/// fleet grammar: the strict reader rejects a stamped line for its level
/// padding, logger spelling, or bracket placement, and none of those changes
/// when the line was written. Only a leading UTC stamp counts, using the same
/// shapes the r1 stamp reader accepts; anything else leaves the line undated,
/// exactly as the strict reader left it.
fn leading_stamp(line: &str) -> Option<SystemTime> {
    parse_r1_timestamp(line.split_once(' ')?.0)
}

/// The time and facts of one line of the daemon's capture file.
///
/// The daemon stamps each capture line with the moment it read it, so a
/// stamped line's time is that stamp whatever the module wrote after it. When
/// the module's own bytes are a fleet log line, its level and component still
/// drive `--level` and `--tag`. A line written before the daemon stamped
/// capture lines is read exactly as it was then: dated only if the module's
/// bytes carry a time of their own, and otherwise returned without a time for
/// `collect_log_text` to inherit from neighboring capture stamps when available.
fn capture_line_facts(
    line: &str,
) -> (
    Option<SystemTime>,
    Option<LineFacts<'_>>,
    Option<SystemTime>,
) {
    let Some((at_ms, module_bytes)) = split_capture_stamp(line) else {
        let parsed = line_facts(line);
        return (parsed.as_ref().map(|parsed| parsed.timestamp), parsed, None);
    };
    let at = UNIX_EPOCH + Duration::from_millis(at_ms);
    // The whole line is tried second: an old unstamped fleet line starts with
    // a stamp of the same shape, and so does a new line whose module bytes
    // are a log line without its own time. Either way the leading stamp is
    // the time.
    let parsed = line_facts(module_bytes)
        .or_else(|| line_facts(line))
        .map(|parsed| LineFacts {
            timestamp: at,
            ..parsed
        });
    (Some(at), parsed, Some(at))
}

pub fn line_facts(line: &str) -> Option<LineFacts<'_>> {
    if let Ok(parsed) = parse_log_line(line) {
        return Some(LineFacts {
            timestamp: parsed.timestamp,
            level: parsed.level,
            component: logger_component(parsed.logger),
            body: parsed.body,
        });
    }
    parse_r1_line(line)
}

/// The r1 grammar: `<UTC timestamp> <LEVEL> <module> [tag=<tag>] <message and fields>`.
///
/// The module token is what separates the grammars: r2 ends its logger name with
/// a colon (`example.perf:`), r1 does not (`example`). A token ending in a colon
/// is refused here, so an r2 line the r2 parser rejected is never re-read as r1.
pub fn parse_r1_line(line: &str) -> Option<LineFacts<'_>> {
    let (stamp, rest) = line.split_once(' ')?;
    let timestamp = parse_r1_timestamp(stamp)?;
    let (level, rest) = rest.trim_start().split_once(' ')?;
    let level = match level {
        "TRACE" => ParsedLevel::Trace,
        "DEBUG" => ParsedLevel::Debug,
        "INFO" => ParsedLevel::Info,
        "WARN" => ParsedLevel::Warn,
        "ERROR" => ParsedLevel::Error,
        _ => return None,
    };
    let rest = rest.trim_start();
    let (module, rest) = rest.split_once(' ').unwrap_or((rest, ""));
    if module.is_empty() || module.ends_with(':') {
        return None;
    }
    let (component, body) = match rest.strip_prefix("tag=") {
        Some(tagged) => {
            let (tag, body) = tagged.split_once(' ').unwrap_or((tagged, ""));
            (Some(tag).filter(|tag| !tag.is_empty()), body)
        }
        None => (None, rest),
    };
    Some(LineFacts {
        timestamp,
        level,
        component,
        body,
    })
}

/// `2026-09-18T19:00:01.008Z`: UTC only, as r1 always wrote it, with optional
/// fractional seconds kept so lines inside one second still merge in order.
fn parse_r1_timestamp(stamp: &str) -> Option<SystemTime> {
    if !stamp.ends_with('Z') {
        return None;
    }
    let stamp = stamp.strip_suffix('Z')?;
    if !stamp.is_ascii() || stamp.len() < 19 {
        return None;
    }
    let bytes = stamp.as_bytes();
    if [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')]
        .into_iter()
        .any(|(index, separator)| bytes[index] != separator)
    {
        return None;
    }
    let year: u64 = stamp[0..4].parse().ok()?;
    let month: u64 = stamp[5..7].parse().ok()?;
    let day: u64 = stamp[8..10].parse().ok()?;
    let hour: u64 = stamp[11..13].parse().ok()?;
    let minute: u64 = stamp[14..16].parse().ok()?;
    let second: u64 = stamp[17..19].parse().ok()?;
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let seconds = crate::stderr_tail::days_from_civil(year, month, day) * 86_400
        + hour * 3600
        + minute * 60
        + second;
    let fraction = match &stamp[19..] {
        "" => "",
        tail => tail.strip_prefix('.')?,
    };
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let nanos = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0u32, |total, digit| total * 10 + u32::from(digit - b'0'));
    UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
}

/// The logger name with its module root removed: `example.perf` -> `Some("perf")`,
/// `example` -> `None`. This is what the JSON `tag` field carries under r2 so a
/// reader that keyed on r1's `tag=perf` sees the same value for the same intent.
fn logger_component(logger: &str) -> Option<&str> {
    logger.split_once('.').map(|(_, component)| component)
}

fn component_matches(component: Option<&str>, requested: &str) -> bool {
    match component {
        Some(component) => {
            component == requested
                || component
                    .strip_prefix(requested)
                    .is_some_and(|rest| rest.starts_with('.'))
        }
        None => false,
    }
}

fn body_has_module_id(body: &str, module_id: &str) -> bool {
    let needle = format!("module_id={module_id}");
    body.split_ascii_whitespace().any(|field| field == needle)
}

fn lane_matches(requested: &str, actual: &str) -> bool {
    (requested == "module" && actual == "mod") || requested == actual
}

fn log_level_rank(level: ParsedLevel) -> u8 {
    match level {
        ParsedLevel::Trace => 0,
        ParsedLevel::Debug => 1,
        ParsedLevel::Info => 2,
        ParsedLevel::Warn => 3,
        ParsedLevel::Error => 4,
    }
}

/// The options the app's log view reads with: every lane, level and tag.
pub fn app_log_options(max: usize) -> ModuleLogsOptions {
    ModuleLogsOptions {
        lines: max,
        follow: true,
        since: None,
        tag: None,
        level: None,
        lane: None,
    }
}

/// The order `ck module logs` prints lines in. Undated lines (including
/// captures from files with no daemon stamps) sort AFTER every dated line:
/// `Option`'s natural order puts `None` first, which would render a module's
/// crash stderr above older daemon lines. Within the undated tail, source
/// order holds. Capture lines from stamped files inherit an anchor time
/// before reaching this comparison. `source_order` is unique per entry, so
/// no two entries compare equal.
pub fn compare_log_entries(left: &LogEntry, right: &LogEntry) -> Ordering {
    order_key(left.timestamp, &left.lane, left.source_order).cmp(&order_key(
        right.timestamp,
        &right.lane,
        right.source_order,
    ))
}

fn order_key(
    timestamp: Option<SystemTime>,
    lane: &str,
    source_order: usize,
) -> (bool, Option<SystemTime>, &str, usize) {
    (timestamp.is_none(), timestamp, lane, source_order)
}

/// Where accepted log lines go: every line, or only the newest few.
pub trait LogSink {
    /// Whether an entry with this ordering key would be kept. Lets the reader
    /// skip building an entry the sink would drop at once.
    fn wants(&self, _timestamp: Option<SystemTime>, _lane: &str, _source_order: usize) -> bool {
        true
    }

    fn push(&mut self, entry: LogEntry);
}

impl LogSink for Vec<LogEntry> {
    fn push(&mut self, entry: LogEntry) {
        Vec::push(self, entry);
    }
}

/// The newest `limit` entries seen so far under [`compare_log_entries`].
pub struct NewestEntries {
    limit: usize,
    heap: BinaryHeap<OldestFirst>,
}

/// Reverses the print order so the heap's top is the oldest kept entry,
/// the one a newer entry replaces.
struct OldestFirst(LogEntry);

impl Ord for OldestFirst {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_log_entries(&other.0, &self.0)
    }
}

impl PartialOrd for OldestFirst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for OldestFirst {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for OldestFirst {}

impl NewestEntries {
    pub fn new(limit: usize) -> NewestEntries {
        NewestEntries {
            limit,
            heap: BinaryHeap::new(),
        }
    }

    /// The kept entries in print order.
    pub fn into_sorted(self) -> Vec<LogEntry> {
        let mut entries = self
            .heap
            .into_vec()
            .into_iter()
            .map(|kept| kept.0)
            .collect::<Vec<_>>();
        entries.sort_by(compare_log_entries);
        entries
    }
}

impl LogSink for NewestEntries {
    fn wants(&self, timestamp: Option<SystemTime>, lane: &str, source_order: usize) -> bool {
        if self.heap.len() < self.limit {
            return true;
        }
        self.heap.peek().is_some_and(|oldest| {
            order_key(timestamp, lane, source_order)
                > order_key(oldest.0.timestamp, &oldest.0.lane, oldest.0.source_order)
        })
    }

    fn push(&mut self, entry: LogEntry) {
        if self.heap.len() < self.limit {
            self.heap.push(OldestFirst(entry));
        } else if let Some(mut oldest) = self.heap.peek_mut() {
            if compare_log_entries(&entry, &oldest.0) == Ordering::Greater {
                *oldest = OldestFirst(entry);
            }
        }
    }
}

/// Reads `source` line by line into `output`, the way `collect_log_text`
/// reads a whole file's text. Returns a cursor just after the bytes read.
pub fn stream_log_source(
    module_id: &str,
    source: &LogSource,
    options: &ModuleLogsOptions,
    counts: &mut LogFilterCounts,
    output: &mut impl LogSink,
    source_order: &mut usize,
) -> io::Result<LogCursor> {
    let mut reader = BufReader::new(fs::File::open(&source.path)?);
    let mut line = String::new();
    // An unstamped line at the head of a capture file inherits the file's
    // first stamp, so a capture file is scanned for it first.
    let first_capture_stamp = if source.capture {
        let mut first = None;
        while next_line(&mut reader, &mut line)? != 0 {
            if let Some(stamp) = capture_stamp_time(&line) {
                first = Some(stamp);
                break;
            }
        }
        reader.seek(SeekFrom::Start(0))?;
        first
    } else {
        None
    };
    let mut lines = SourceLines::new(module_id, source, options, first_capture_stamp);
    let mut consumed = 0;
    loop {
        let (read, terminated) = next_line_terminated(&mut reader, &mut line)?;
        if read == 0 {
            return LogCursor::after(reader.get_mut(), consumed);
        }
        // When following, a last line still being written to the active file
        // is left to the follower, which prints it whole once its newline
        // arrives instead of splitting it at this read's end. A rotated file
        // is not followed and no longer grows: its last line is printed now.
        if !terminated && options.follow && rotation_generation(&source.path) == 0 {
            return LogCursor::after(reader.get_mut(), consumed);
        }
        lines.push_at(&line, counts, output, source_order, consumed);
        consumed += read as u64;
    }
}

/// Reads the next line into `line` without its terminator, which is `\n` or
/// `\r\n`, as `str::lines` splits. Returns the bytes read, 0 at the end.
fn next_line(reader: &mut impl BufRead, line: &mut String) -> io::Result<usize> {
    next_line_terminated(reader, line).map(|(read, _)| read)
}

/// [`next_line`], also saying whether the line ended with its newline.
fn next_line_terminated(reader: &mut impl BufRead, line: &mut String) -> io::Result<(usize, bool)> {
    line.clear();
    let read = reader.read_line(line)?;
    let terminated = line.ends_with('\n');
    if terminated {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok((read, terminated))
}

/// Filters and dates the lines of one source in file order, counting what
/// each filter removed.
pub struct SourceLines<'a> {
    module_id: &'a str,
    source: &'a LogSource,
    options: &'a ModuleLogsOptions,
    since: Option<SystemTime>,
    first_capture_stamp: Option<SystemTime>,
    preceding_capture_stamp: Option<SystemTime>,
}

impl<'a> SourceLines<'a> {
    /// `first_capture_stamp` is the first capture stamp anywhere in a capture
    /// source, the time an unstamped line at its head inherits.
    pub fn new(
        module_id: &'a str,
        source: &'a LogSource,
        options: &'a ModuleLogsOptions,
        first_capture_stamp: Option<SystemTime>,
    ) -> SourceLines<'a> {
        SourceLines {
            module_id,
            source,
            options,
            since: options
                .since
                .and_then(|duration| SystemTime::now().checked_sub(duration)),
            first_capture_stamp,
            preceding_capture_stamp: None,
        }
    }

    pub fn push(
        &mut self,
        line: &str,
        counts: &mut LogFilterCounts,
        output: &mut impl LogSink,
        source_order: &mut usize,
    ) {
        self.push_at(line, counts, output, source_order, 0);
    }

    /// After a power cut, a file can hold a run of zero bytes where the last lines before it
    /// were to go: its new length had reached the disk, its new text hadn't. The zeros end the
    /// line before them and belong to no line.
    fn push_at(
        &mut self,
        line: &str,
        counts: &mut LogFilterCounts,
        output: &mut impl LogSink,
        source_order: &mut usize,
        offset: u64,
    ) {
        if !line.contains('\0') {
            return self.push_text(line, counts, output, source_order, offset);
        }
        let mut at = offset;
        for part in line.split('\0') {
            if !part.is_empty() {
                self.push_text(part, counts, output, source_order, at);
            }
            at += part.len() as u64 + 1;
        }
    }

    fn push_text(
        &mut self,
        line: &str,
        counts: &mut LogFilterCounts,
        output: &mut impl LogSink,
        source_order: &mut usize,
        offset: u64,
    ) {
        let source = self.source;
        let options = self.options;
        counts.total += 1;
        let (mut timestamp, parsed, capture_stamp) = if source.capture {
            capture_line_facts(line)
        } else {
            let parsed = line_facts(line);
            (parsed.as_ref().map(|parsed| parsed.timestamp), parsed, None)
        };
        if let Some(stamp) = capture_stamp {
            self.preceding_capture_stamp = Some(stamp);
        }
        let time_inherited = if source.capture && timestamp.is_none() {
            // Capture files are append-only, so file position orders an
            // unstamped line against the capture's stamped lines. The nearest
            // preceding stamp (or first following stamp for a legacy head) is
            // a safe ordering anchor, not a measured time; JSON marks it as
            // inherited so consumers do not mistake the anchor for the line's
            // own timestamp.
            if let Some(stamp) = self.preceding_capture_stamp.or(self.first_capture_stamp) {
                timestamp = Some(stamp);
                true
            } else {
                false
            }
        } else {
            false
        };
        if source.daemon
            && parsed
                .as_ref()
                .is_some_and(|parsed| !body_has_module_id(parsed.body, self.module_id))
        {
            counts.daemon_hidden += 1;
            return;
        }
        if options
            .lane
            .as_ref()
            .is_some_and(|lane| !lane_matches(lane, &source.lane))
        {
            counts.wrong_lane += 1;
            return;
        }
        if let Some(parsed) = &parsed {
            if options
                .level
                .is_some_and(|minimum| log_level_rank(parsed.level) < log_level_rank(minimum))
            {
                counts.below_level += 1;
                return;
            }
            // `--tag` predates the logger hierarchy and is kept as the operator
            // surface: under r2 it names a COMPONENT, i.e. the logger with the
            // module root stripped (`example.perf` -> `perf`), matched as a
            // dotted prefix so `--tag gc` also shows `gc.walk`.
            if options
                .tag
                .as_deref()
                .is_some_and(|tag| !component_matches(parsed.component, tag))
            {
                counts.wrong_tag += 1;
                return;
            }
        }
        // `--since` and the order both use each line's own time. A stamped
        // capture line already carries the daemon's capture time above,
        // whatever the module wrote after it. A stamped line otherwise keeps
        // its own time even when the strict fleet grammar rejects it for
        // something unrelated to the time itself: an unpadded level, a
        // trailing context bracket, or another shape the module's own writer
        // emits. Treated as undated, such lines would sort after all dated
        // ones, and the oldest of them would fill the `-n` tail for as long as
        // their files are kept. Lines with no stamp at all stay undated:
        // capture lines inherit a neighbour's stamp above, and the rest are
        // shown and counted below.
        let timestamp = timestamp.or_else(|| leading_stamp(line));
        if self
            .since
            .is_some_and(|since| timestamp.is_some_and(|time| time < since))
        {
            counts.before_since += 1;
            return;
        }
        if parsed.is_none() {
            counts.unparsed += 1;
        }
        let order = *source_order;
        *source_order += 1;
        if !output.wants(timestamp, &source.lane, order) {
            return;
        }
        let text = parsed.as_ref().map(|facts| facts.body).unwrap_or_else(|| {
            if source.capture {
                split_capture_stamp(line).map_or(line, |(_, text)| text)
            } else {
                line
            }
        });
        output.push(LogEntry {
            lane: source.lane.clone(),
            line: line.to_string(),
            timestamp,
            time_inherited,
            level: parsed.as_ref().map(|parsed| parsed.level),
            tag: parsed.and_then(|parsed| parsed.component.map(str::to_string)),
            source_order: order,
            capture: source.capture,
            text_start: if text.is_empty() {
                line.len()
            } else {
                text.as_ptr().addr() - line.as_ptr().addr()
            },
            offset,
        });
    }
}
