use super::*;
use chrono::{Local, TimeZone};
use std::collections::{BTreeMap, BTreeSet};
use subc_core::window::update::{ChangeAction, ChangeState, UpdateMetadata};

const GIB: u64 = 1024 * 1024 * 1024;

/// A finished update that began at 1700000000000, with a folder for its copies.
fn add_finished_update(
    root: &Path,
    nonce: u16,
    title: &str,
    modules: Vec<String>,
    finished: u64,
) -> PathBuf {
    use std::io::Write;
    use subc_core::window::journal::Record;

    let id = format!("20231114-221320-{nonce:04x}");
    let directory = root.join("windows").join(&id);
    fs::create_dir_all(directory.join("saved")).unwrap();
    let mut journal = create_private_journal(&directory.join("journal"));
    writeln!(
        journal,
        "{}",
        serde_json::to_string(&Record::Begin {
            version: 1,
            id,
            began_ms: 1_700_000_000_000,
            unprotected: true,
            note: None,
        })
        .unwrap()
    )
    .unwrap();
    let mut meta = UpdateMetadata::new(title.into(), None);
    meta.finished_ms = Some(finished);
    meta.modules = modules;
    meta.write(&directory).unwrap();
    directory
}

/// What a day of looks by the service leaves in the update's record.
fn seen_running_for_a_day(update: &Path) {
    let path = update.join("update.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta["seen_running_ms"] = json!(24 * 60 * 60 * 1000);
    meta["health"] = json!({"module": {
        "status": "healthy", "sampled_ms": 0, "first_unhealthy_ms": null,
        "healthy_ms": 24 * 60 * 60 * 1000,
    }});
    fs::write(&path, meta.to_string()).unwrap();
}

/// What the service runs. It deletes in silence and leaves a line in the log, and
/// an undo then says why there is nothing to go back to.
#[test]
fn a_clean_up_waits_for_other_commands_and_an_undo_then_says_why_it_is_too_late() {
    let (fixture, index, root, _, _) = setup();
    // An installation is private to its owner once an update has run.
    let first = run(&fixture, &index, &["--no-backup"], GIB);
    assert_exit(&first, 0);
    fs::remove_dir_all(root.join("windows")).unwrap();
    let update = add_finished_update(
        &root,
        1,
        "Previous backup",
        vec!["module".into()],
        1_700_000_000_000,
    );
    fs::write(update.join("saved/copy"), b"old program").unwrap();
    let ck = |args: &[&str]| {
        let command = fixture.command(&index, args);
        let environment = command.get_envs();
        ck_command()
            .args(args)
            .envs(environment.filter_map(|(key, value)| Some((key, value?))))
            .env("CK_TEST_UPGRADE_NOW_MS", "1700000000001")
            .output()
            .unwrap()
    };
    let clean_up = || {
        let output = ck(&["upgrade", "--clean-up"]);
        assert_exit(&output, 0);
        assert_eq!(text(&output.stdout) + &text(&output.stderr), "");
    };
    clean_up();
    assert!(update.join("saved/copy").is_file(), "deleted before a day");

    seen_running_for_a_day(&update);
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("installer.lock"))
        .unwrap();
    lock.lock().unwrap();
    clean_up();
    assert!(
        update.join("saved/copy").is_file(),
        "deleted beside an update"
    );
    drop(lock);
    // A check may run at any time, and changes nothing.
    assert_exit(&ck(&["upgrade", "--check"]), 0);
    assert!(update.join("saved/copy").is_file(), "deleted by a check");
    clean_up();
    assert!(!update.join("saved").exists());

    let logs = files_named(&fixture.home, |name| name.ends_with(".log"));
    let logged: Vec<_> = logs
        .iter()
        .flat_map(|path| {
            let log = fs::read_to_string(path).unwrap();
            log.lines().map(str::to_owned).collect::<Vec<_>>()
        })
        .filter(|line| line.contains("Previous backup"))
        .collect();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("1 file(s), 11 bytes"), "{logged:?}");

    let sentence = "The last update can no longer be undone: the new version has run well for a day, so CortexKit has deleted the old programs.";
    let undo = ck(&["upgrade", "--undo"]);
    assert_exit(&undo, 2);
    assert_eq!(text(&undo.stderr).trim_end(), sentence);
    let undo = ck(&["--json", "upgrade", "--undo"]);
    assert_exit(&undo, 2);
    let undo: Value = serde_json::from_slice(&undo.stdout).unwrap();
    assert_eq!(
        undo["error"],
        json!({"code": "none_open", "message": sentence})
    );
}

fn files_named(folder: &Path, wanted: fn(&str) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_named(&path, wanted));
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(wanted)
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn doctor_sweeps_but_an_override_and_undo_list_do_not() {
    let (fixture, index, root, _, _) = setup();
    let start = 1_700_000_000_000_u64;
    let day = 24 * 60 * 60 * 1000;
    let add = |nonce, title: &str, modules, finished| {
        add_finished_update(&root, nonce, title, modules, finished)
    };
    let run_at = |args: &[&str], now: u64, free: u64, use_override| {
        let fixture_command = fixture.command(&index, args);
        let mut cmd = if use_override {
            fixture_command
        } else {
            let mut command = ck_command();
            command.args(args).envs(
                fixture_command
                    .get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            );
            command
        };
        cmd.env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_NOW_MS", now.to_string())
            .env("CK_TEST_UPGRADE_FREE_BYTES", free.to_string())
            .output()
            .unwrap()
    };
    let old = add(1, "Previous backup", Vec::new(), start);
    let next = start + 7 * day;
    let preview = run_at(&["upgrade", "--check"], next, 10 * GIB, true);
    assert_exit(&preview, 0);
    assert!(old.join("saved").is_dir());
    let upgrade = run_at(&["--json", "upgrade", "--backup"], next, 10 * GIB, true);
    assert_exit(&upgrade, 0);
    assert_eq!(result(&upgrade)["backup"], true);
    assert!(old.join("saved").is_dir());
    seen_running_for_a_day(&old);
    let doctor = run_at(&["--json", "doctor"], next, 10 * GIB, false);
    // The fixture has no running daemon, so a completed diagnosis exits 1.
    assert_exit(&doctor, 1);
    let doctor_output = |doctor: &Output| {
        format!(
            "doctor stdout:\n{}\ndoctor stderr:\n{}",
            text(&doctor.stdout),
            text(&doctor.stderr)
        )
    };
    assert!(
        !old.join("saved").exists(),
        "doctor did not remove the expired backup at {}\n{}",
        old.display(),
        doctor_output(&doctor)
    );
    assert_eq!(
        UpdateMetadata::read(&old)
            .unwrap()
            .unwrap()
            .close_reason
            .as_deref(),
        Some("expired"),
        "{}",
        doctor_output(&doctor)
    );

    let older = add(2, "Unverified backup", vec!["not-in-roster".into()], next);
    let doctor = run_at(&["--json", "doctor"], next + day, 4 * GIB, false);
    assert_exit(&doctor, 1);
    let report: Value = serde_json::from_slice(&doctor.stdout)
        .unwrap_or_else(|error| panic!("{error}\n{}", doctor_output(&doctor)));
    let findings = report["findings"].as_array().unwrap();
    let note = findings
        .iter()
        .find(|item| item["id"] == "window.low_space_blocked")
        .unwrap_or_else(|| {
            panic!(
                "doctor did not report the low-space blocker\n{}",
                doctor_output(&doctor)
            )
        });
    assert_eq!(note["severity"], "info");
    assert_eq!(note["evidence"]["title"], "Unverified backup");
    assert!(older.join("saved").is_dir());

    let list = run_at(
        &["--json", "upgrade", "--undo", "--list"],
        next + 7 * day,
        10 * GIB,
        false,
    );
    assert_exit(&list, 0);
    let listed: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(listed["schema"], "ck.upgrade.undo/v1");
    assert!(listed["updates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|update| update["title"] == "Unverified backup"));
    assert!(older.join("saved").is_dir());
}

pub(super) fn setup() -> (UpgradeFixture, SignedIndex, PathBuf, PathBuf, Vec<u8>) {
    let fixture = UpgradeFixture::new("upgrade-backup");
    let root = fixture.home.join(".local/share/cortexkit");
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    let (_, mut text) = subc_jsonc::read_document(&config).unwrap();
    text["modules"]["aft"] =
        json!({ "program": root.join("bin").join(platform_binary("ck-aft")), "enabled": false });
    let before = serde_json::to_vec_pretty(&text).unwrap();
    fs::write(&config, &before).unwrap();
    let index = serve_signed_index(current_upgrade_index);
    (fixture, index, root, config, before)
}

pub(super) fn run(
    fixture: &UpgradeFixture,
    index: &SignedIndex,
    flags: &[&str],
    free: u64,
) -> Output {
    let mut args = vec!["--json", "upgrade"];
    args.extend(flags);
    backup_command(fixture, index, &args, free)
        .output()
        .unwrap()
}

pub(super) fn backup_command(
    fixture: &UpgradeFixture,
    index: &SignedIndex,
    args: &[&str],
    free: u64,
) -> Command {
    // Compute the instant in the same local zone the child inherits. Windows
    // does not use the TZ environment variable for chrono's Local clock.
    let now = Local.with_ymd_and_hms(2024, 1, 4, 0, 0, 0).unwrap();
    let mut command = fixture.command(index, args);
    command
        .env("CK_TEST_UPGRADE_FREE_BYTES", free.to_string())
        .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
        .env("CK_TEST_UPGRADE_NOW_MS", now.timestamp_millis().to_string());
    command
}

fn result(output: &Output) -> Value {
    let result: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", text(&output.stdout)));
    assert_eq!(result["schema"], "ck.upgrade/v1");
    result
}

fn updates(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("windows")) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect()
}

#[test]
fn upgrade_backup_records_an_ancillary_only_write_and_guards_changed_paths() {
    let (fixture, index, root, config, before_config) = setup();
    let before_files = install_files(&root, config.parent().unwrap());
    let output = run(&fixture, &index, &[], GIB * 2);
    assert_exit(&output, 0);
    assert_eq!(
        result(&output),
        json!({"schema": "ck.upgrade/v1", "backup": true, "backup_bytes": before_config.len(), "left_stopped": []})
    );
    assert!(
        !text(&output.stderr).contains("undo"),
        "{}",
        text(&output.stderr)
    );

    let directories = updates(&root);
    assert_eq!(directories.len(), 1);
    let directory = &directories[0];
    let update = UpdateMetadata::read(directory).unwrap().unwrap();
    assert!(update.finished_ms.is_some());
    assert!(!root.join("installer.journal").exists());
    let windows = if cfg!(target_os = "macos") {
        // This fixture overrides the data home even on macOS.
        root.canonicalize().unwrap()
    } else {
        root.clone()
    };
    let id = directory.file_name().unwrap().to_str().unwrap();
    let journal_bytes = fs::read_to_string(directory.join("journal")).unwrap();
    assert!(journal_bytes.lines().next().unwrap().contains(id));
    let saved = directory.join("saved/1");
    assert_eq!(fs::read(saved).unwrap(), before_config);
    let covered: BTreeSet<_> = journal_bytes
        .lines()
        .filter_map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            record["step"]["target"].as_str().map(PathBuf::from)
        })
        .chain(update.changes.iter().filter_map(|item| match &item.action {
            ChangeAction::AbsentFile { path, .. } | ChangeAction::Symlink { path, .. }
                if item.state == ChangeState::Done =>
            {
                Some(path.clone())
            }
            _ => None,
        }))
        .collect();
    let after_files = install_files(&windows, config.parent().unwrap());
    let changed: BTreeSet<_> = before_files
        .keys()
        .chain(after_files.keys())
        .filter(|path| before_files.get(*path) != after_files.get(*path))
        .cloned()
        .collect();
    let release_paths = recorded_release_index_paths(&root, &index, &update);
    let release_paths = BTreeSet::from(release_paths);
    assert_eq!(
        changed,
        release_paths
            .iter()
            .cloned()
            .chain([config.canonicalize().unwrap()])
            .collect()
    );
    for path in changed.difference(&release_paths) {
        assert!(
            covered.contains(path),
            "unrecorded upgrade write at {}",
            path.display()
        );
    }
}

#[test]
fn upgrade_backup_records_replaced_binary_and_its_inventory_row_with_config() {
    let (fixture, _, root, config, before_config) = setup();
    let auth = root.join("bin").join(platform_binary("ck-auth"));
    let before_auth = fs::read(&auth).unwrap();
    let index = replacement_auth_index();
    let before = install_files(&root, config.parent().unwrap());
    let output = run(&fixture, &index, &["--backup"], GIB * 2);
    assert_exit(&output, 0);
    assert_eq!(
        result(&output)["backup_bytes"],
        before_config.len() + before_auth.len()
    );
    let dir = updates(&root).pop().unwrap();
    let saved: Value = serde_json::from_slice(&fs::read(dir.join("update.json")).unwrap()).unwrap();
    assert!(saved["parts"]
        .as_array()
        .unwrap()
        .contains(&json!("claustrum")));
    let update = UpdateMetadata::read(&dir).unwrap().unwrap();
    let auth = auth.canonicalize().unwrap();
    let config = config.canonicalize().unwrap();
    let targets: BTreeMap<_, _> = fs::read_to_string(dir.join("journal"))
        .unwrap()
        .lines()
        .filter_map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            let step = record.get("step")?;
            Some((
                PathBuf::from(step["target"].as_str()?),
                step["action"]["before"].clone(),
            ))
        })
        .collect();
    let after = install_files(&root, config.parent().unwrap());
    let changed: BTreeSet<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect();
    assert_eq!(
        changed,
        recorded_release_index_paths(&root, &index, &update)
            .into_iter()
            .chain([auth.clone(), config.clone()])
            .collect()
    );
    assert_eq!(targets[&auth], sha256_hex(&before_auth));
    assert_eq!(targets[&config], sha256_hex(&before_config));
    assert!(update.changes.iter().any(|change| matches!(&change.action, ChangeAction::Inventory { path, before: Some(old), after: Some(new), .. } if path.canonicalize().unwrap() == auth && old["archive_sha256"] != new["archive_sha256"])));
}

#[test]
fn upgrade_backup_reports_start_size_and_completion_in_a_pipe_and_stream() {
    #[cfg(windows)]
    subc_jobobject::ensure_root_job().unwrap();
    for stream in [false, true] {
        let (fixture, _, root, _, before_config) = setup();
        let auth = root.join("bin").join(platform_binary("ck-auth"));
        let total = fs::metadata(&auth).unwrap().len() + before_config.len() as u64;
        let index = replacement_auth_index();
        let run = |args: &[&str]| {
            backup_command(&fixture, &index, args, GIB * 2)
                .output()
                .unwrap()
        };
        if stream {
            let preview = run(&["--json", "upgrade", "--dry-run"]);
            assert_exit(&preview, 0);
            let preview = result(&preview);
            let digest = preview["plan"]["digest"]
                .as_str()
                .unwrap_or_else(|| panic!("{preview}"));
            let output = run(&["upgrade", "--stream", "--plan", digest, "--backup"]);
            assert_exit(&output, 0);
            let lines = super::upgrade_run::lines(&output.stdout);
            let backup: Vec<_> = lines
                .iter()
                .filter(|line| line["phase"] == "backup")
                .collect();
            assert!(backup.len() >= 2, "{lines:?}");
            assert_eq!(backup[0]["component"], "claustrum");
            assert_eq!(backup[0]["done_bytes"], 0);
            assert!(backup[0]["elapsed_ms"].is_null());
            assert_eq!(backup.last().unwrap()["done_bytes"], total);
            assert!(backup.last().unwrap()["elapsed_ms"].as_u64().is_some());
            for entry in &backup {
                assert_eq!(entry["type"], "phase");
                assert_eq!(entry["total_bytes"], total);
                assert!(entry["done_bytes"].as_u64().unwrap() <= total);
            }
        } else {
            let output = run(&["upgrade", "--backup"]);
            assert_exit(&output, 0);
            let stdout = text(&output.stdout);
            let backup: Vec<_> = stdout
                .lines()
                .filter(|line| line.contains("a backup of"))
                .collect();
            let size = subc_core::setup::presentation::rough_size(total);
            assert_eq!(backup.len(), 2, "{stdout}");
            assert_eq!(backup[0], format!("Saving a backup of {size}."));
            let seconds = backup[1]
                .strip_prefix(&format!("Saved a backup of {size} in "))
                .and_then(|line| line.strip_suffix(" s."));
            assert!(
                seconds.is_some_and(|number| number.parse::<f64>().is_ok()),
                "{stdout}"
            );
            assert!(!stdout.contains('\r') || cfg!(windows), "{stdout:?}");
        }
    }
}

/// A format floor stops `ck upgrade --undo` from putting this update back. The
/// update still takes its backup and records that undo is unavailable, and it
/// prints nothing about undo at the end.
#[test]
fn upgrade_that_cannot_be_undone_records_refusal_without_printing_it() {
    let (fixture, _, root, _, _) = setup();
    let index = replacement_auth_index();
    let floor = root.join("claustrum/format-floor.json");
    fs::create_dir_all(floor.parent().unwrap()).unwrap();
    fs::write(floor, r#"{"floors":{"vault.sqlite":99}}"#).unwrap();
    let output = run(&fixture, &index, &["--backup"], GIB * 2);
    assert_exit(&output, 0);
    assert_eq!(result(&output)["backup"], true);
    let shown = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        !shown.contains("undo") && !shown.contains("undone"),
        "{shown}"
    );

    let runs = subc_daemon::update_runs::ids(&root).unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    let record = fs::read_to_string(subc_daemon::update_runs::file(&root, &runs[0])).unwrap();
    let end = record
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["type"] == "end")
        .unwrap_or_else(|| panic!("no end line in {record}"));
    assert_eq!(end["upgrade"]["result"], "updated");
    assert_eq!(end["upgrade"]["undo"], Value::Null, "{end}");
}

pub(super) fn kept_index_files(root: &Path, index: &SignedIndex) -> [PathBuf; 2] {
    let root = root.join("release-index");
    let generation = cortexkit_release_index::kept::current_generation(&root).unwrap();
    let pair = ["index.json", "index.json.sig"].map(|name| root.join(&generation).join(name));
    assert_eq!(fs::read(&pair[0]).unwrap(), index.body);
    assert_eq!(fs::read_to_string(&pair[1]).unwrap(), index.signature);
    pair
}

fn recorded_release_index_paths(
    root: &Path,
    index: &SignedIndex,
    update: &UpdateMetadata,
) -> [PathBuf; 3] {
    let root = root.canonicalize().unwrap();
    let [body, signature] = kept_index_files(&root, index);
    let generation = body.parent().unwrap().file_name().unwrap();
    let mut records = update
        .changes
        .iter()
        .filter_map(|change| match &change.action {
            ChangeAction::ReleaseIndex {
                before,
                after,
                backup,
            } => Some((change.state, before, after.as_path(), backup)),
            _ => None,
        });
    assert_eq!(
        records.next(),
        Some((ChangeState::Done, &None, Path::new(generation), &None))
    );
    assert!(records.next().is_none());
    [root.join("release-index/current"), body, signature]
}

pub(super) fn replacement_auth_index() -> SignedIndex {
    #[cfg(unix)]
    let binary = {
        let program = env!("CARGO_BIN_EXE_vault-cli-fixture").replace('\'', "'\\''");
        format!("#!/bin/sh\nexec '{program}' \"$@\"\n").into_bytes()
    };
    #[cfg(windows)]
    let binary = tagged_vault_fixture("auth-repacked");
    let archive = stored_zip(&[(&platform_binary("ck-auth"), &binary)]);
    serve_signed_index(move |base| {
        let (mut index, mut assets) = current_upgrade_index(base);
        index["components"]["claustrum"]["assets"][host_target()]["ck-auth"] = fixture_asset(
            format!("{base}/auth-guard.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some(VAULT_VERSION),
        );
        assets.insert("/auth-guard.zip".into(), archive);
        (index, assets)
    })
}

// The recorder metadata and install lock are not install artifacts. The bus
// subprocess and vault own their own data, not the install transaction.
fn install_files(root: &Path, config: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(path: &Path, root: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if [
                "windows",
                "installer.lock",
                "installer-manifest.json",
                "nats",
                "claustrum",
                "updates", // What the update said while it ran.
                "setup",   // Setup's log, which only Windows keeps in this folder.
            ]
            .into_iter()
            .any(|name| path == root.join(name))
            {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                walk(&path, root, files);
            } else if entry.file_type().unwrap().is_symlink() {
                files.insert(
                    path,
                    fs::read_link(entry.path())
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec(),
                );
            } else {
                files.insert(path, fs::read(entry.path()).unwrap());
            }
        }
    }
    let root = root.canonicalize().unwrap();
    let config = config.canonicalize().unwrap();
    let mut files = BTreeMap::new();
    walk(&root, &root, &mut files);
    walk(&config, &root, &mut files);
    files
}

#[test]
fn upgrade_backup_checks_space_without_touching_an_open_update_then_closes_it_without_backup() {
    let (fixture, index, root, config, before) = setup();
    let first = run(&fixture, &index, &["--backup"], GIB + before.len() as u64);
    assert_exit(&first, 0);
    assert_eq!(result(&first)["backup"], true);
    let saved = updates(&root).pop().unwrap();
    let journal = fs::read(saved.join("journal")).unwrap();
    let metadata = fs::read(saved.join("update.json")).unwrap();
    fs::write(&config, &before).unwrap();
    for flags in [&["--backup"][..], &[]] {
        let output = run(&fixture, &index, flags, GIB + before.len() as u64 - 1);
        assert_ne!(output.status.code(), Some(0));
        assert_eq!(result(&output)["backup"], false);
        let said = text(&output.stderr);
        assert!(
            said.contains("it needs 1 MB, and 1 GB has to stay free"),
            "{said}"
        );
        // Somebody who follows this advice also loses the way back that is there.
        assert!(
            said.contains("The backups of earlier updates are then deleted, too."),
            "{said}"
        );
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(fs::read(saved.join("journal")).unwrap(), journal);
        assert_eq!(fs::read(saved.join("update.json")).unwrap(), metadata);
        assert_eq!(updates(&root), std::slice::from_ref(&saved));
    }
    let skipped = run(&fixture, &index, &["--no-backup"], 0);
    assert_exit(&skipped, 0);
    assert_eq!(result(&skipped)["backup"], false);
    assert!(
        !text(&skipped.stderr).contains("undo"),
        "{}",
        text(&skipped.stderr)
    );
    let dirs = updates(&root);
    assert_eq!(dirs.len(), 2);
    let unbacked = dirs.iter().find(|dir| **dir != saved).unwrap();
    assert_eq!(
        UpdateMetadata::read(unbacked)
            .unwrap()
            .unwrap()
            .close_reason
            .as_deref(),
        Some("no-backup")
    );
    assert_eq!(
        UpdateMetadata::read(&saved)
            .unwrap()
            .unwrap()
            .close_reason
            .as_deref(),
        Some("no-backup")
    );
    assert!(!saved.join("saved").exists());
}

#[test]
fn terminal_answer_and_enter_are_written_together() {
    #[derive(Default)]
    struct Writes(Vec<Vec<u8>>);

    impl std::io::Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (no, default): (&[u8], &[u8]) = if cfg!(windows) {
        (b"n\r", b"\r")
    } else {
        (b"n\n", b"\n")
    };
    for (answer, expected) in [("n", no), ("", default)] {
        let mut writes = Writes::default();
        common::terminal::write_answer(&mut writes, answer).unwrap();
        assert_eq!(writes.0, [expected]);
    }
}

#[test]
fn upgrade_backup_prompt_accepts_no_and_defaults_to_yes() {
    for (answer, close_reason) in [("n", Some("no-backup")), ("", None)] {
        let (fixture, index, root, config, before) = setup();
        let command = backup_command(&fixture, &index, &["upgrade"], 2 * GIB);
        let screen = common::terminal::answer_prompt(&command, "[Y/n]", answer);
        let output = screen.screen().contents();
        assert!(output.contains("Back up before upgrading?"), "{output}");
        assert!(!output.contains("undo"), "{output}");
        assert_ne!(fs::read(config).unwrap(), before);
        let dirs = updates(&root);
        assert_eq!(dirs.len(), 1);
        assert_eq!(
            UpdateMetadata::read(&dirs[0])
                .unwrap()
                .unwrap()
                .close_reason
                .as_deref(),
            close_reason
        );
    }
}

#[test]
fn upgrade_backup_preview_and_protected_paths_do_not_publish_records() {
    let (fixture, index, root, config, before) = setup();
    for flag in ["--check", "--dry-run"] {
        let output = run(&fixture, &index, &[flag, "--backup"], 0);
        assert_exit(&output, 0);
        assert_eq!(result(&output)["backup"], false);
        assert!(text(&output.stderr).contains("Backup size:"));
        assert!(updates(&root).is_empty());
        assert_eq!(fs::read(&config).unwrap(), before);
    }
    let output = fixture
        .command(&index, &["--json", "upgrade", "--backup"])
        .env("CK_TEST_UPGRADE_PROTECTION", "protected")
        .env("CK_TEST_UPGRADE_FREE_BYTES", "0")
        .output()
        .unwrap();
    assert_exit(&output, 1);
    assert_eq!(result(&output)["backup"], false);
    assert!(
        text(&output.stderr).contains("A backup could not be taken: configuration is protected")
    );
    assert_eq!(fs::read(&config).unwrap(), before);
    assert!(updates(&root).is_empty());
}
