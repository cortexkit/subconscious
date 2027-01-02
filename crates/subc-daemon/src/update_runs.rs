//! The files in which every `ck upgrade` writes down what it does, one JSON line
//! per event. `ck` writes them. This is the one reader for `ck` and for the
//! service, which only shows the newest run.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use cortexkit_causes::Causes;
use serde_json::Value;
use subc_control::{UpdateProgress, UpdateRun, UpdateRunError, UpdateRunResult, UpdateRunState};

use crate::causes;

const ENDING: &str = ".jsonl";
const STAMP: &str = "%Y%m%dT%H%M%SZ";
/// Internal worker invocation. The daemon supplies its reserved run id.
pub const UNATTENDED_WORKER: &str = "--unattended-update-worker";
/// A run writes a few hundred short lines. More than this is no run file.
const LIMIT: u64 = 16 * 1024 * 1024;

/// The code and the sentence of a run that ended without a last line.
pub const INTERRUPTED: (&str, &str) = (
    "interrupted",
    "The update stopped before it was finished. Start it again to finish it.",
);

/// The service's cause when the updater stopped without reporting an outcome.
pub fn interrupted_cause() -> cortexkit_causes::Cause {
    causes::new(causes::UPDATE_CUT_OFF)
}

/// The reason of a run that a person didn't say yes to.
const NOT_APPROVED: &str = "not_approved";

/// The member of a `plan_stale` error that tells what became of the part at which
/// the update before it was cut off: `finished` or `put_back`.
pub const RECOVERED: &str = "recovered";

/// The folder of the run files in the install at `root`.
pub fn folder(root: &Path) -> PathBuf {
    root.join("updates")
}

/// The file of the run `id`, which must be a [valid](is_run_id) one.
pub fn file(root: &Path, id: &str) -> PathBuf {
    folder(root).join(format!("{id}{ENDING}"))
}

/// Stop decision alongside a run, named by the same validated id.
pub fn stop_file(root: &Path, id: &str) -> PathBuf {
    file(root, id).with_extension("stop")
}

/// Whether `text` has the form `20261222T160000Z-4f9a`. Later runs have greater
/// ids.
pub fn is_run_id(text: &str) -> bool {
    run_time(text).is_some()
}

pub(crate) fn is_visible_id(text: &str) -> bool {
    run_time(text).is_some_and(|time| time <= Utc::now() + TimeDelta::days(1))
}

fn run_time(text: &str) -> Option<DateTime<Utc>> {
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 21
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 => *byte == b'T',
            15 => *byte == b'Z',
            16 => *byte == b'-',
            17.. => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
            _ => byte.is_ascii_digit(),
        });
    let stamp = shaped.then(|| &text[..16])?;
    let time = NaiveDateTime::parse_from_str(stamp, STAMP).ok()?.and_utc();
    (time.timestamp_subsec_nanos() == 0).then_some(time)
}

/// Allocate an id that sorts after the latest run even if the wall clock moved back.
pub fn next_id(newest: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Result<String, String> {
    let newest = newest.and_then(run_time);
    let mut time = now.naive_utc();
    if let Some(newest) = newest {
        time = time.max(newest.naive_utc() + TimeDelta::seconds(1));
    }
    let mut suffix = [0; 2];
    getrandom::getrandom(&mut suffix).map_err(|error| error.to_string())?;
    Ok(format!(
        "{}-{:04x}",
        time.format(STAMP),
        u16::from_be_bytes(suffix)
    ))
}

/// The ids of all run files, oldest first.
pub fn ids(root: &Path) -> io::Result<Vec<String>> {
    Ok(scan_ids(root, Utc::now())?.0)
}

/// Discard journals whose names cannot indicate a run that began on this computer.
pub fn clean_invalid_ids(root: &Path) -> io::Result<()> {
    for path in scan_ids(root, Utc::now())?.1 {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                let _ = fs::remove_file(path.with_extension("stop"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn scan_ids(root: &Path, now: DateTime<Utc>) -> io::Result<(Vec<String>, Vec<PathBuf>)> {
    let entries = match fs::read_dir(folder(root)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error),
    };
    let mut ids = Vec::new();
    let mut invalid = Vec::new();
    let latest = now + TimeDelta::days(1);
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if !name.as_encoded_bytes().ends_with(ENDING.as_bytes()) {
            continue;
        }
        if let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(ENDING))
            .filter(|id| run_time(id).is_some_and(|time| time <= latest))
        {
            ids.push(id.to_owned());
        } else {
            invalid.push(entry.path());
        }
    }
    ids.sort();
    Ok((ids, invalid))
}

/// What a run file says.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub run: UpdateRun,
    /// The newest phase, and the part that the newest line about one names.
    pub phase: Option<String>,
    pub component: Option<String>,
    /// How many parts the plan has, once there is one, and which of them the run
    /// called done.
    pub planned: Option<usize>,
    pub done: BTreeSet<String>,
    /// The backup offered in the stream's end record, if there was one.
    pub undo_id: Option<String>,
    /// Only for the daemon to follow health after the run. Never part of `run`.
    pub(crate) well_before: Option<BTreeSet<String>>,
    active_part: Option<String>,
    done_bytes: Option<u64>,
    total_bytes: Option<u64>,
}

/// Open a run file for reading. `None` means that there is none.
pub fn open(root: &Path, id: &str) -> Result<Option<File>, String> {
    let path = file(root, id);
    match subc_os::open_regular_nofollow(&path) {
        Ok(file) => Ok(Some(file)),
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// When the run `id` began, in Unix milliseconds, as its name says.
fn began_ms(id: &str) -> Option<u64> {
    u64::try_from(run_time(id)?.timestamp_millis()).ok()
}

/// Read the run `id`. `None` means that there is no such run. A run whose writer
/// is gone without a last line was cut off, also when its file has nothing that
/// can be read: after a power loss, what was written last may be missing. When it
/// had its plan and no phase yet, `ck` was closed at a question in a terminal, and
/// nothing was changed.
pub fn read(root: &Path, id: &str) -> Result<Option<Seen>, String> {
    let Some(mut file) = open(root, id)? else {
        return Ok(None);
    };
    let at = |error: io::Error| format!("{}: {error}", self::file(root, id).display());
    let mut bytes = Vec::new();
    (&mut file)
        .take(LIMIT)
        .read_to_end(&mut bytes)
        .map_err(at)?;
    let mut seen = parse(id, &bytes);
    if bytes.is_empty() {
        // Planning may still be fetching the index for the first stream line.
        // Older runs have no stop file and cannot be stopped.
        seen.run.can_stop = fs::read(stop_file(root, id)).is_ok_and(|state| state == b"O");
    }
    if seen.run.state != UpdateRunState::Running
        || subc_os::is_readable_lock_held(&file).map_err(at)?
    {
        return Ok(Some(seen));
    }
    // The writer is gone. It may have finished after the read above.
    file.take(LIMIT).read_to_end(&mut bytes).map_err(at)?;
    seen = parse(id, &bytes);
    if seen.run.state == UpdateRunState::Running {
        seen.run.can_stop = false;
        seen.run.started_at_ms = seen.run.started_at_ms.or_else(|| began_ms(id));
        if seen.planned.is_some() && seen.phase.is_none() && seen.component.is_none() {
            seen.run.state = UpdateRunState::Failed;
            seen.run.result = Some(UpdateRunResult::NothingChanged);
            seen.run.reason = Some(NOT_APPROVED.into());
        } else {
            seen.run.state = UpdateRunState::Interrupted;
            let mut error = UpdateRunError::new(INTERRUPTED.0, INTERRUPTED.1);
            error.extra.insert(
                "causes".into(),
                Value::Array(vec![interrupted_cause().to_json_value()]),
            );
            seen.run.error = Some(error);
        }
    }
    Ok(Some(seen))
}

/// The newest run in the install at `root`, if there is one.
pub fn newest(root: &Path) -> Result<Option<Seen>, String> {
    let ids = ids(root).map_err(|error| format!("{}: {error}", folder(root).display()))?;
    for id in ids.iter().rev() {
        if let Some(seen) = read(root, id)? {
            return Ok(Some(seen));
        }
    }
    Ok(None)
}

/// How far the update to `plan_digest` came before it was cut off: how many of
/// its parts were done, and how many it had. `None` when no file tells.
pub fn progress(root: &Path, plan_digest: &str) -> Option<(usize, usize)> {
    // A later run may have failed to finish that update, and has no plan.
    ids(root).ok()?.iter().rev().find_map(|id| {
        let seen = read(root, id).ok().flatten()?;
        if seen.run.state != UpdateRunState::Interrupted
            || seen.run.plan_digest.as_deref() != Some(plan_digest)
        {
            return None;
        }
        Some((seen.done.len(), seen.planned?))
    })
}

/// What the update to `plan_digest` said at its end, if it ended by itself and not
/// all of it was done. `None` when it was cut off or when no file tells.
pub fn end_sentence(root: &Path, plan_digest: &str) -> Option<String> {
    let newest = ids(root).ok()?.iter().rev().find_map(|id| {
        let run = read(root, id).ok().flatten()?.run;
        if run.plan_digest.as_deref() != Some(plan_digest) {
            return None;
        }
        // A run that was refused before it did anything says nothing about the
        // update, so an earlier one counts.
        match run.error {
            _ if run.state == UpdateRunState::Interrupted => Some(None),
            Some(error) if matches!(error.code.as_str(), "partly_updated" | "update_failed") => {
                Some(Some(error.sentence))
            }
            _ => None,
        }
    });
    newest.flatten()
}

/// The newest run as the check report carries it.
pub fn newest_value(root: &Path) -> Result<Option<Value>, String> {
    newest(root)?
        .map(|seen| sorted(&seen.run).map_err(|error| error.to_string()))
        .transpose()
}

/// The service's update answer includes live progress without changing the
/// result of the standalone upgrade check.
pub(crate) fn newest_status_value(root: &Path) -> Result<Option<Value>, String> {
    newest(root)?
        .map(|seen| sorted(&seen.into_status()).map_err(|error| error.to_string()))
        .transpose()
}

impl Seen {
    pub(crate) fn into_status(self) -> UpdateRun {
        let mut run = self.run;
        if let (UpdateRunState::Running, Some(phase), Some(of)) =
            (&run.state, self.phase, self.planned)
        {
            run.set_progress(UpdateProgress {
                phase,
                part: self.active_part,
                done: self.done.len(),
                of,
                done_bytes: self.done_bytes,
                total_bytes: self.total_bytes,
            });
        }
        run
    }
}

/// Sorted, so the bytes are the same whether or not another crate in the build
/// turns on serde_json's `preserve_order`.
pub fn sorted(run: &UpdateRun) -> Result<Value, Box<dyn std::error::Error>> {
    let sorted = subc_config::canonical_json(&serde_json::to_value(run)?)?;
    Ok(serde_json::from_slice(&sorted)?)
}

/// What the complete lines in `bytes` say. Without a last line the run counts
/// as running here.
fn parse(id: &str, bytes: &[u8]) -> Seen {
    let mut seen = Seen {
        run: UpdateRun::running(id),
        phase: None,
        component: None,
        planned: None,
        done: BTreeSet::new(),
        undo_id: None,
        well_before: None,
        active_part: None,
        done_bytes: None,
        total_bytes: None,
    };
    let text = |line: &Value, key: &str| line[key].as_str().map(str::to_owned);
    let mut error = None;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        // The writer may be in the middle of its newest line.
        if line.last() != Some(&b'\n') {
            break;
        }
        let Ok(line) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let run = &mut seen.run;
        if let Some(can_stop) = line["can_stop"].as_bool() {
            run.can_stop = can_stop;
        }
        match line["type"].as_str() {
            Some("start") => {
                for member in ["by", "issued_at_ms"] {
                    if let Some(text) = line[member].as_str() {
                        run.extra.insert(member.into(), Value::from(text));
                    }
                }
                run.plan_digest = text(&line, "plan_digest");
                run.started_at_ms = line["at_ms"].as_u64();
            }
            Some("phase") => {
                seen.phase = text(&line, "phase");
                seen.active_part = text(&line, "component");
                seen.done_bytes = line["done_bytes"].as_u64();
                seen.total_bytes = line["total_bytes"].as_u64();
            }
            Some("plan") => seen.planned = line["parts"].as_array().map(Vec::len),
            Some("part") => {
                seen.component = text(&line, "component");
                seen.active_part.clone_from(&seen.component);
                seen.done_bytes = line["done_bytes"].as_u64();
                seen.total_bytes = line["total_bytes"].as_u64();
                if line["state"] == "done" {
                    seen.done.extend(seen.component.clone());
                }
            }
            Some("nothing_changed") => run.reason = text(&line, "reason"),
            Some("error") => {
                error = text(&line, "code")
                    .zip(text(&line, "sentence"))
                    .map(|(code, sentence)| {
                        let mut error = UpdateRunError::new(code, sentence);
                        if let Some(recovered) = line.get(RECOVERED) {
                            error.extra.insert(RECOVERED.into(), recovered.clone());
                        }
                        if let Some(causes) = Causes::from_object(&line) {
                            let entries = causes
                                .into_vec()
                                .into_iter()
                                .map(|mut cause| {
                                    cause.module.get_or_insert_with(|| "ck".into());
                                    cause.to_json_value()
                                })
                                .collect();
                            error.extra.insert("causes".into(), Value::Array(entries));
                        }
                        error
                    });
            }
            Some("end") => {
                run.can_stop = false;
                run.finished_at_ms = line["at_ms"].as_u64();
                seen.undo_id = text(&line["upgrade"]["undo"], "update_id");
                run.result = serde_json::from_value(line["upgrade"]["result"].clone()).ok();
                run.worse = line["upgrade"]
                    .get("worse")
                    .and_then(|worse| serde_json::from_value(worse.clone()).ok());
                if run.worse.is_some() {
                    seen.well_before = line["upgrade"]
                        .get("well_before")
                        .and_then(|ids| serde_json::from_value(ids.clone()).ok());
                }
                // A service-started refusal can be both a failed attempt and
                // proof that it never changed the installation.
                let refused = run.extra.contains_key("by")
                    && error.is_some()
                    && line["exit_code"].as_i64().is_some_and(|code| code != 0);
                run.state = match run.result {
                    Some(UpdateRunResult::Updated) => UpdateRunState::Succeeded,
                    Some(UpdateRunResult::NothingChanged)
                        if !refused && run.reason.as_deref() != Some(NOT_APPROVED) =>
                    {
                        UpdateRunState::Succeeded
                    }
                    _ => UpdateRunState::Failed,
                };
                if run.result == Some(UpdateRunResult::Stopped) {
                    run.reason = Some("stopped".into());
                    if let Some(sentence) = text(&line, "sentence") {
                        run.extra.insert("sentence".into(), Value::String(sentence));
                    }
                } else if run.state == UpdateRunState::Failed {
                    run.error = error;
                }
                break;
            }
            _ => {}
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use serde_json::json;
    use std::io::Write as _;

    const ID: &str = "20261222T160000Z-4f9a";

    #[test]
    fn update_runs_ignore_and_clean_impossible_dates_and_distant_future() {
        let scratch = cortexkit_test_support::ScratchDir::new("bad-run-names");
        let root = scratch.path();
        fs::create_dir(folder(root)).unwrap();
        let id = next_id(None, Utc::now()).unwrap();
        let future = next_id(None, Utc::now() + TimeDelta::days(2)).unwrap();
        let impossible = "99991355T250000Z-0000";
        for id in [&id, &future, impossible] {
            fs::write(file(root, id), b"").unwrap();
        }
        assert_eq!(newest(root).unwrap().unwrap().run.run_id, id);
        clean_invalid_ids(root).unwrap();
        assert!(file(root, &id).exists());
        assert!(!file(root, &future).exists());
        assert!(!file(root, impossible).exists());
    }

    fn lines(lines: &[Value]) -> Vec<u8> {
        lines
            .iter()
            .flat_map(|line| format!("{line}\n").into_bytes())
            .collect()
    }

    fn write(root: &Path, id: &str, content: &[Value]) -> File {
        fs::create_dir_all(folder(root)).unwrap();
        let mut file = File::create(file(root, id)).unwrap();
        file.write_all(&lines(content)).unwrap();
        file
    }

    fn start() -> Value {
        json!({"type": "start", "plan_digest": "ab", "at_ms": 5})
    }

    fn end(result: &str) -> Value {
        json!({"type": "end", "exit_code": 0, "at_ms": 9, "upgrade": {"result": result}})
    }

    #[test]
    fn update_run_exposes_progress_only_for_the_current_running_phase() {
        let mut recorded = vec![start(), json!({"type":"plan","parts":[{}, {}, {}]})];
        assert!(parse(ID, &lines(&recorded))
            .into_status()
            .progress()
            .is_none());
        recorded.extend([
            json!({"type":"phase","phase":"download"}),
            json!({"type":"part","component":"first","state":"done"}),
            json!({"type":"part","component":"first","state":"done"}),
            json!({"type":"part","component":"next","state":"working","done_bytes":27,"total_bytes":64}),
        ]);
        let progress = parse(ID, &lines(&recorded))
            .into_status()
            .progress()
            .unwrap();
        assert_eq!(
            serde_json::to_value(progress).unwrap(),
            json!({
                "phase":"download", "part":"next", "done":1, "of":3, "done_bytes":27, "total_bytes":64
            })
        );
        recorded.push(json!({"type":"phase","phase":"backup","component":"first","done_bytes":13}));
        let progress = parse(ID, &lines(&recorded))
            .into_status()
            .progress()
            .unwrap();
        assert_eq!(
            serde_json::to_value(progress).unwrap(),
            json!({
                "phase":"backup", "part":"first", "done":1, "of":3, "done_bytes":13
            })
        );
        recorded.push(json!({"type":"phase","phase":"install"}));
        let progress = parse(ID, &lines(&recorded))
            .into_status()
            .progress()
            .unwrap();
        assert_eq!(
            serde_json::to_value(progress).unwrap(),
            json!({"phase":"install", "done":1, "of":3})
        );
        recorded.push(end("updated"));
        assert!(parse(ID, &lines(&recorded))
            .into_status()
            .progress()
            .is_none());
    }

    #[test]
    fn run_ids_have_one_form() {
        assert!(is_run_id(ID));
        for wrong in [
            "",
            "20261222T160000Z-4f9",
            "20261222T160000Z-4F9A",
            "20261222T160000Z-4f9ab",
            "../261222T160000Z-4f9a",
            "20261222T160000Z/4f9a",
        ] {
            assert!(!is_run_id(wrong), "{wrong}");
        }
    }

    #[test]
    fn the_end_of_an_update_is_told_only_when_it_ended_by_itself() {
        let root = ScratchDir::new("update-run-end");
        let error =
            |code: &str, text: &str| json!({"type": "error", "code": code, "sentence": text});
        let partly = "Automations still has the old version.";
        assert_eq!(end_sentence(&root, "ab"), None);
        write(
            &root,
            ID,
            &[start(), error("partly_updated", partly), end("partly")],
        );
        assert_eq!(end_sentence(&root, "ab").as_deref(), Some(partly));
        assert_eq!(end_sentence(&root, "cd"), None, "another update");

        // The next run was refused, so the update is as the first one left it.
        write(
            &root,
            "20261222T170000Z-4f9a",
            &[start(), error("busy", "Busy."), end("failed")],
        );
        assert_eq!(end_sentence(&root, "ab").as_deref(), Some(partly));

        // The one after it was cut off.
        write(&root, "20261222T180000Z-4f9a", &[start()]);
        assert_eq!(end_sentence(&root, "ab"), None);
    }

    #[test]
    fn update_run_forwards_error_causes_in_order() {
        let causes = json!([
            {"code": "not_approved", "group": "permission", "started": "no"},
            {"code": "verify_declined", "group": "permission", "module": "subc"}
        ]);
        let recorded = lines(&[
            start(),
            json!({"type": "error", "code": "cannot_verify", "sentence": "Old words.", "causes": causes}),
            end("failed"),
        ]);
        let reply = sorted(&parse(ID, &recorded).run).unwrap();
        let mut expected = causes;
        expected[0]["module"] = json!("ck");
        assert_eq!(reply["error"]["causes"], expected);
        assert_eq!(reply["error"]["code"], "cannot_verify");
        assert_eq!(reply["error"]["sentence"], "Old words.");
    }

    #[test]
    fn a_run_is_running_only_while_its_writer_holds_the_lock() {
        let root = ScratchDir::new("update-runs-lock");
        assert!(newest(&root).unwrap().is_none());
        let mut file = write(&root, ID, &[]);
        subc_os::hold_readable_lock(&file).unwrap();
        let seen = read(&root, ID).unwrap().unwrap();
        assert_eq!(seen.run, UpdateRun::running(ID));

        file.write_all(&lines(&[
            start(),
            json!({"type": "phase", "phase": "download"}),
            json!({"type": "part", "component": "core"}),
        ]))
        .unwrap();
        // A half-written line counts only when it is complete.
        file.write_all(br#"{"type":"phase","phase":"inst"#).unwrap();
        let seen = newest(&root).unwrap().unwrap();
        assert_eq!(seen.run.state, UpdateRunState::Running);
        assert_eq!(seen.run.plan_digest.as_deref(), Some("ab"));
        assert_eq!(seen.run.started_at_ms, Some(5));
        assert_eq!(seen.phase.as_deref(), Some("download"));
        assert_eq!(seen.component.as_deref(), Some("core"));

        drop(file);
        let run = newest(&root).unwrap().unwrap().run;
        assert_eq!(run.state, UpdateRunState::Interrupted);
        let error = run.error.unwrap();
        assert_eq!(error.code, "interrupted");
        assert_eq!(error.extra["causes"][0]["code"], "update_cut_off");
        assert_eq!(error.extra["causes"][0]["module"], "subc");
        assert!(error.extra["causes"][0].get("started").is_none());
        assert_eq!((run.result, run.finished_at_ms), (None, None));
    }

    /// Somebody typed `ck upgrade` and closed the terminal at its question.
    #[test]
    fn a_run_left_at_its_question_changed_nothing() {
        let root = ScratchDir::new("update-runs-question");
        let plan = json!({"type": "plan", "parts": [{"component": "insula"}]});
        let mut file = write(&root, ID, &[start(), plan]);
        subc_os::hold_readable_lock(&file).unwrap();
        let seen = read(&root, ID).unwrap().unwrap();
        assert_eq!(seen.run.state, UpdateRunState::Running);
        drop(file);
        let run = newest(&root).unwrap().unwrap().run;
        assert_eq!(run.state, UpdateRunState::Failed);
        assert_eq!(run.result, Some(UpdateRunResult::NothingChanged));
        assert_eq!(run.reason.as_deref(), Some("not_approved"));
        assert_eq!(run.error, None);
        // It says nothing about an update that was cut off earlier.
        assert_eq!(progress(&root, "ab"), None);

        // Once it had begun to work, it was cut off.
        file = fs::OpenOptions::new()
            .append(true)
            .open(super::file(&root, ID))
            .unwrap();
        file.write_all(&lines(&[json!({"type": "phase", "phase": "download"})]))
            .unwrap();
        drop(file);
        let run = newest(&root).unwrap().unwrap().run;
        assert_eq!(run.state, UpdateRunState::Interrupted);
        assert_eq!(progress(&root, "ab"), Some((0, 1)));
    }

    /// The power went away before the lines were on the disk.
    #[test]
    fn a_run_without_a_readable_line_was_cut_off_at_the_time_in_its_name() {
        let root = ScratchDir::new("update-runs-lost");
        write(
            &root,
            "20261222T150000Z-0000",
            &[start(), end("nothing_changed")],
        );
        for lost in [&b""[..], &[0; 300], b"{\"type\":\"sta", b"no json\n"] {
            fs::write(file(&root, ID), lost).unwrap();
            let run = newest(&root).unwrap().unwrap().run;
            assert_eq!(run.run_id, ID);
            assert_eq!(run.state, UpdateRunState::Interrupted);
            assert_eq!(run.error.unwrap().code, INTERRUPTED.0);
            assert_eq!(run.started_at_ms, Some(1_797_955_200_000));
        }
    }

    #[test]
    fn the_name_of_a_run_says_when_it_began() {
        for (stamp, seconds) in [
            ("19700101T000000Z", 0),
            ("20000229T235959Z", 951_868_799),
            ("20000301T000000Z", 951_868_800),
            ("20261222T160000Z", 1_797_955_200),
            ("21000301T000000Z", 4_107_542_400),
        ] {
            let id = format!("{stamp}-0000");
            assert_eq!(began_ms(&id), Some(seconds * 1000), "{stamp}");
        }
    }

    #[test]
    fn the_last_line_and_the_reason_say_how_a_run_ended() {
        let error = json!({"type": "error", "code": "download_failed", "sentence": "No."});
        let nothing = |reason: &str| json!({"type": "nothing_changed", "reason": reason});
        for (between, result, state, code, reason) in [
            (vec![], "updated", UpdateRunState::Succeeded, None, None),
            (
                vec![nothing("up_to_date")],
                "nothing_changed",
                UpdateRunState::Succeeded,
                None,
                Some("up_to_date"),
            ),
            (
                vec![nothing("not_approved")],
                "nothing_changed",
                UpdateRunState::Failed,
                None,
                Some("not_approved"),
            ),
            (
                vec![error.clone()],
                "partly",
                UpdateRunState::Failed,
                Some("download_failed"),
                None,
            ),
            (
                vec![error.clone()],
                "failed",
                UpdateRunState::Failed,
                Some("download_failed"),
                None,
            ),
        ] {
            let mut all = vec![start()];
            all.extend(between);
            all.push(end(result));
            let run = parse(ID, &lines(&all)).run;
            assert_eq!(run.state, state, "{result} {reason:?}");
            assert_eq!(run.error.map(|error| error.code).as_deref(), code);
            assert_eq!(run.reason.as_deref(), reason);
            assert_eq!(run.finished_at_ms, Some(9));
        }
    }

    #[test]
    fn the_newest_run_goes_by_its_id_and_not_by_its_clock() {
        let root = ScratchDir::new("update-runs-newest");
        write(&root, "20261222T160001Z-0000", &[start(), end("updated")]);
        let late = json!({"type": "start", "plan_digest": "cd", "at_ms": 99});
        write(&root, ID, &[late, end("failed")]);
        fs::write(folder(&root).join("notes.jsonl"), "x").unwrap();
        assert_eq!(ids(&root).unwrap(), [ID, "20261222T160001Z-0000"]);
        let run = newest(&root).unwrap().unwrap().run;
        assert_eq!(run.run_id, "20261222T160001Z-0000");
        assert_eq!(newest_value(&root).unwrap().unwrap()["state"], "succeeded");
    }
}
