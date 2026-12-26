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
    app_log_options, collect_log_text, compare_log_entries, discover_log_sources_in,
    follow::FileMark, rotation_generation, stream_log_source, LogDirs, LogEntry, LogError,
    LogFilterCounts, LogFollower, LogSink, LogSource,
};

const MAX_LINE_BYTES: usize = 4 * 1024;
const MAX_CURSOR_BYTES: usize = 4096;
// Leave space for the frame header, both reply envelopes and an opaque cursor.
const PAGE_BODY_BYTES: usize = MAX_DELIVERED_FRAME_LEN - 8192;

#[derive(Clone)]
pub(crate) struct LogQuery {
    levels: Option<Vec<SupervisorLogLevel>>,
    text: Option<String>,
    limit: usize,
    before: Option<Cursor>,
}

impl LogQuery {
    pub(crate) fn new(
        module_id: &str,
        options: SupervisorLogOptions,
        before: Option<&str>,
    ) -> Result<Self, &'static str> {
        let limit = options.limit.unwrap_or(200) as usize;
        if !(1..=1000).contains(&limit) {
            return Err("limit must be between 1 and 1000");
        }
        if options
            .text
            .as_ref()
            .is_some_and(|text| text.chars().count() > 200)
        {
            return Err("text must be at most 200 characters");
        }
        let before = before
            .map(|token| Cursor::decode(token, module_id).ok_or("invalid before cursor"))
            .transpose()?;
        Ok(Self {
            levels: options.levels,
            text: options.text.map(|text| text.to_lowercase()),
            limit,
            before,
        })
    }

    fn line(&self, mut entry: LogEntry, capture: bool) -> Option<SupervisorLogLine> {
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
            source: if capture {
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

#[derive(Clone, Deserialize, Serialize)]
struct Cursor {
    module_id: String,
    position: Position,
    /// Absent in a cursor from an earlier version.
    #[serde(default)]
    mark: Option<FileMark>,
}

impl Cursor {
    fn decode(token: &str, module_id: &str) -> Option<Self> {
        let token = token.strip_prefix("1.")?;
        if token.len() > MAX_CURSOR_BYTES {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
        let cursor: Self = serde_json::from_slice(&bytes).ok()?;
        (cursor.module_id == module_id).then_some(cursor)
    }

    fn encode(module_id: &str, position: Position, mark: Option<FileMark>) -> String {
        let cursor = Self {
            module_id: module_id.to_owned(),
            position,
            mark,
        };
        format!(
            "1.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("serialize log cursor"))
        )
    }

    /// The position among the files as they are named now. A rotation since the
    /// last page renamed the file of the position, and with its old name the
    /// lines that were already returned would count as older.
    fn position_in(&self, sources: &[LogSource]) -> Position {
        let mut position = self.position.clone();
        let Some(mark) = &self.mark else {
            return position;
        };
        let file = sources
            .iter()
            .filter(|source| !source.daemon && source.lane == position.lane)
            .find(|source| mark.is_of(&source.path));
        match file {
            Some(source) => {
                position.generation = Reverse(rotation_generation(&source.path));
                position.file = file_name(source);
            }
            // The oldest files go first, so whatever is left in this lane with
            // the same time is newer.
            None => {
                position.generation = Reverse(u32::MAX);
                position.file.clear();
                position.offset = 0;
            }
        }
        position
    }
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
    /// Which of the sources the line is from.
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
        if self.before.is_some_and(|before| position >= *before) {
            return;
        }
        let Some(line) = self.query.line(entry, self.source.capture) else {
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

pub(crate) fn read(
    module_id: &str,
    dirs: LogDirs,
    query: &LogQuery,
    follow: bool,
) -> Result<(SupervisorLogPage, LogFollower), LogError> {
    let sources = discover_log_sources_in(&dirs, module_id, true)?;
    let mut options = app_log_options(query.limit);
    options.follow = follow;
    let mut counts = LogFilterCounts::default();
    let mut newest = BinaryHeap::new();
    let mut source_order = 0;
    let mut cursors = HashMap::new();
    let mut marks = HashMap::new();
    let before = query
        .before
        .as_ref()
        .map(|cursor| cursor.position_in(&sources));
    for (index, source) in sources.iter().enumerate() {
        if source.daemon {
            continue;
        }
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
            },
            &mut source_order,
        );
        match result {
            Ok(cursor) => {
                if follow && rotation_generation(&source.path) == 0 {
                    cursors.insert(source.path.clone(), cursor.clone());
                }
                marks.insert(index, cursor.into_mark());
            }
            // A rollover can remove a listed file before it is opened.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(LogError(format!("{}: {error}", source.path.display()))),
        }
    }
    let page = page(module_id, newest, query.limit, marks);
    let follower = LogFollower::from_cursors(module_id, dirs, cursors).module_output_only();
    Ok((page, follower))
}

fn page(
    module_id: &str,
    rows: BinaryHeap<Reverse<Kept>>,
    limit: usize,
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
        if lines.len() == limit || bytes + encoded + 1 > PAGE_BODY_BYTES {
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
        before: oldest
            .filter(|_| has_older)
            .map(|(position, source)| Cursor::encode(module_id, position, marks.remove(&source))),
    }
}

pub(crate) fn poll(
    follower: &mut LogFollower,
    query: &LogQuery,
) -> Result<Vec<SupervisorLogLine>, LogError> {
    let mut found = Vec::new();
    let mut order = 0;
    let options = app_log_options(query.limit);
    let mut counts = LogFilterCounts::default();
    for (source, text) in follower.poll()? {
        let mut entries = Vec::new();
        collect_log_text(
            &follower.module_id,
            &source,
            &text,
            &options,
            &mut counts,
            &mut entries,
            &mut order,
        );
        for entry in entries {
            found.push((entry, source.capture));
        }
    }
    found.sort_by(|(left, _), (right, _)| compare_log_entries(left, right));
    Ok(found
        .into_iter()
        .filter_map(|(entry, capture)| query.line(entry, capture))
        .collect())
}

#[cfg(test)]
mod supervisor_reads_tests {
    use super::*;
    use std::{fs, path::Path};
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
