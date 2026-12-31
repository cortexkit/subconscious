//! Whole updates of an installation whose service runs, as a person runs them:
//! the service is replaced and restarted, and in the end the new one runs.
//!
//! On macOS the service is an app bundle, which an update places, checks and
//! undoes in another way than a single file. These tests go that way with the
//! system's own `codesign`, `openssl` and `ditto`. Linux runs the same
//! scenarios with the service as a single file.

use super::*;

#[cfg(target_os = "linux")]
#[path = "upgrade_whole/fresh_start.rs"]
mod fresh_start;
#[path = "upgrade_whole/service.rs"]
mod service;

use service::{assert_same, module, release, Origin, Release, Service, CORE, MODULES};
use std::{
    io::{BufRead as _, BufReader},
    process::Stdio,
};
use subc_core::window::update::UpdateMetadata;

const UNDO: [&str; 2] = ["upgrade", "--undo"];

fn said(output: &Output, service: &Service) -> String {
    format!(
        "{}\n{}\n{}",
        text(&output.stdout),
        text(&output.stderr),
        service.log()
    )
}

/// Runs the update and checks everything that a finished one leaves.
fn update(service: &Service, new: &Release, backup: &str) {
    update_read_by(service, new, backup, |mut command| {
        command.output().unwrap()
    });
}

fn update_read_by(
    service: &Service,
    new: &Release,
    backup: &str,
    run: impl FnOnce(Command) -> Output,
) {
    let before = service.until_everything_runs();
    let output = run(service.command(&new.index, &["upgrade", backup]));
    let said = said(&output, service);
    assert_eq!(output.status.code(), Some(0), "{said}");
    service.assert_whole(&service.program(), CORE, &said);
    assert_same(&new.service, &service.installed_service(), &said);
    let program = json!(service.program());
    let rows = service.inventory();
    let row = rows.iter().find(|row| row["path"] == program).unwrap();
    assert_eq!(row["archive_sha256"], new.archive, "{said}");
    // The service was restarted, and its modules with it.
    let after = service.until_everything_runs();
    for (module, _) in MODULES {
        assert_ne!(before[module], after[module], "{module}\n{said}");
    }

    let updates: Vec<_> = fs::read_dir(service.root.join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(updates.len(), 1, "{said}");
    let record = UpdateMetadata::read(&updates[0]).unwrap().unwrap();
    assert!(record.finished_ms.is_some(), "{said}");
    let closed = (backup == "--no-backup").then_some("no-backup");
    assert_eq!(record.close_reason.as_deref(), closed, "{said}");

    // Nothing is left to do.
    let again = service.ck(&new.index, &["upgrade", "--check"]);
    let again = format!("{}{}", text(&again.stdout), text(&again.stderr));
    assert!(
        again.contains("Everything is up to date"),
        "{again}\n{said}"
    );
}

fn update_and_undo(from: Origin) {
    let service = Service::start(from);
    let new = release(&[]);
    let before = service.state();
    let old_program = service
        .inventory()
        .iter()
        .map(|row| PathBuf::from(row["path"].as_str().unwrap()))
        .find(|path| path.ends_with("ck-subc"))
        .unwrap();
    let old_version = service.running_version();
    update(&service, &new, "--backup");
    if cfg!(target_os = "macos") {
        assert!(!service.flat_file().exists());
    }

    let undone = service.ck(&new.index, &UNDO);
    let said = said(&undone, &service);
    assert_eq!(undone.status.code(), Some(0), "{said}");
    let mut after = service.state();
    if !before.contains_key(Path::new("apps")) {
        // The folder that the update made for the bundle stays, without it.
        after.remove(Path::new("apps"));
    }
    assert_same(&before, &after, &said);
    service.assert_whole(&old_program, &old_version, &said);
}

#[test]
fn upgrade_whole_replaces_a_running_service_and_undo_puts_it_back() {
    update_and_undo(Origin::Usual);
}

/// The service was a file in `bin` before it became an app bundle.
#[cfg(target_os = "macos")]
#[test]
fn upgrade_whole_turns_a_flat_service_into_a_bundle_and_undo_puts_it_back() {
    update_and_undo(Origin::FlatFile);
}

#[test]
fn upgrade_whole_without_a_backup_replaces_a_running_service() {
    let service = Service::start(Origin::Usual);
    update(&service, &release(&[]), "--no-backup");
}

#[test]
fn upgrade_whole_refuses_a_hand_built_service_before_downloading() {
    let service = Service::start(Origin::Usual);
    let new = release(&["ck-aft"]);
    let shown = service.ck(&new.index, &["--json", "upgrade", "--dry-run"]);
    let plan: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let digest = plan["plan"]["digest"]
        .as_str()
        .expect("release service has a plan");

    // The disk image is now hand-built, while the old service still runs.
    service.put_hand_built_service_on_disk();
    let before = service.state();
    let shown = service.ck(&new.index, &["--json", "upgrade", "--check", "--report"]);
    let report: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let reason = &report["index"]["reason"];
    assert_eq!(report["index"]["state"], "unavailable", "{report}");
    assert_eq!(reason["code"], "service_not_installed_by_setup");
    assert_eq!(reason["retry"], false);
    assert_eq!(reason["causes"][0]["code"], reason["code"]);
    assert!(report["plan_digest"].is_null(), "{report}");
    assert_eq!(report["updates"], json!([]));

    let output = service.ck(
        &new.index,
        &["upgrade", "--stream", "--plan", digest, "--no-backup"],
    );
    let events = upgrade_run::lines(&output.stdout);
    let error = events.iter().find(|line| line["type"] == "error").unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", said(&output, &service));
    assert_eq!(error["code"], reason["code"]);
    assert_eq!(error["retry"], false);
    assert_eq!(error["sentence"], reason["message"]);
    assert_eq!(error["causes"], reason["causes"]);
    assert_eq!(events.last().unwrap()["upgrade"]["result"], "failed");
    let last = service.ck(&new.index, &["--json", "upgrade", "--last"]);
    let last: Value = serde_json::from_slice(&last.stdout).unwrap();
    assert_eq!(last["run"]["error"]["causes"], error["causes"]);
    assert_eq!(last["run"]["result"], "failed");
    assert!(new
        .index
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|path| !path.ends_with(".zip")));
    assert_same(&before, &service.state(), &said(&output, &service));
}

#[test]
fn upgrade_whole_does_not_count_a_core_companion_when_service_replacement_fails() {
    let service = Service::start(Origin::Usual);
    let new = service::release_without_service_identity();
    let before = service.state();
    let version = service.running_version();
    let shown = service.ck(&new.index, &["--json", "upgrade", "--dry-run"]);
    let plan: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let digest = plan["plan"]["digest"]
        .as_str()
        .expect("installed service has a plan");
    let output = service.ck(
        &new.index,
        &["upgrade", "--stream", "--plan", digest, "--no-backup"],
    );
    let all = said(&output, &service);
    let events = upgrade_run::lines(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{all}");
    let core = events
        .iter()
        .find(|line| line["component"] == "core" && line["state"] == "failed")
        .unwrap();
    assert_eq!(core["text"], "not updated; the old version runs", "{all}");
    assert!(
        !events
            .iter()
            .any(|line| line["component"] == "core" && line["state"] == "done"),
        "{all}"
    );
    let error = events.iter().find(|line| line["type"] == "error").unwrap();
    assert_eq!(error["code"], "update_failed", "{all}");
    assert!(
        error["detail"].as_str().unwrap().contains(
            "ck-subc destination-replacement failed: service build does not report build_git_sha"
        ),
        "{all}"
    );
    let summary = events
        .iter()
        .find(|line| line["type"] == "summary")
        .unwrap();
    let log = fs::read_to_string(summary["log_path"].as_str().unwrap()).unwrap();
    assert!(
        log.contains("target: \"ck-nats-server\", stage: \"post-verification\", status: Ok"),
        "{log}"
    );
    assert_eq!(error["causes"][0]["code"], "update_failed");
    assert!(
        error["sentence"]
            .as_str()
            .unwrap()
            .contains("every part still has its old version"),
        "{all}"
    );
    assert_eq!(events.last().unwrap()["upgrade"]["result"], "failed");
    let last = service.ck(&new.index, &["--json", "upgrade", "--last"]);
    let last: Value = serde_json::from_slice(&last.stdout).unwrap();
    assert_eq!(last["run"]["error"]["causes"], error["causes"]);
    assert_eq!(last["run"]["error"]["sentence"], error["sentence"]);
    assert_eq!(last["run"]["result"], "failed");
    assert_same(&before, &service.state(), &all);
    assert_eq!(service.running_version(), version, "{all}");
}

/// As in `ck upgrade | head -1`.
#[test]
fn upgrade_whole_goes_on_when_nobody_reads_its_output_any_more() {
    let service = Service::start(Origin::Usual);
    update_read_by(&service, &release(&[]), "--no-backup", |mut command| {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        reader.read_line(&mut String::new()).unwrap();
        drop(reader);
        child.wait_with_output().unwrap()
    });
}

/// What a release of the whole core brings, together with a module of its own.
#[test]
fn upgrade_whole_replaces_the_service_with_its_modules_and_the_message_bus() {
    let service = Service::start(Origin::Usual);
    let new = release(&["ck-aft", "ck-bus", "ck-nats-server"]);
    let before = service.state();
    update(&service, &new, "--backup");
    let (old_module, new_module) = (module("old"), module("new"));
    let is = |binary: &str, bytes: &[u8]| {
        // Without the bytes in the message.
        assert!(
            fs::read(service.root.join("bin").join(binary)).unwrap() == bytes,
            "another version of {binary} is installed"
        );
    };
    for binary in ["ck-aft", "ck-bus", "ck-nats-server"] {
        is(binary, &new_module);
    }
    is("ck-claustrum", &old_module);

    let undone = service.ck(&new.index, &UNDO);
    let said = said(&undone, &service);
    assert_eq!(undone.status.code(), Some(0), "{said}");
    assert_same(&before, &service.state(), &said);
    service.until_everything_runs();
}

#[derive(Clone, Copy, Debug)]
enum CutOff {
    /// The new service is in its place, and the old one still runs.
    Placed,
    /// The new service was started, and `ck` hadn't heard of it yet.
    Restarted,
}

#[test]
fn keeper_brings_back_the_stopped_service_and_its_parts() {
    use super::upgrade_run::keeper::{crashed, keeper_ended, keeper_pid};

    let service = Service::start(Origin::Usual);
    let new = release(&[]);
    let installed = service.installed_service();
    let version = service.running_version();
    let pid_marker = service.folder.join("keeper-pid");
    let stopped = service.folder.join("held-stopped");
    fs::write(service.folder.join("hold-stopped"), []).unwrap();
    let output = fs::File::create(service.folder.join("cut-off")).unwrap();
    let mut ck = service
        .command(&new.index, &["upgrade", "--backup"])
        .env("CK_TEST_KEEPER_PID", &pid_marker)
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .unwrap();
    crashed(&mut ck, &stopped);
    fs::remove_file(stopped).unwrap();
    keeper_ended(keeper_pid(&pid_marker));
    service.until_everything_runs();
    service.assert_whole(&service.program(), &version, &service.log());
    assert_same(&installed, &service.installed_service(), &service.log());
}

/// The computer goes off in an update, and `next` is the first command after
/// it. Whichever version that leaves, it is one whole installation.
fn cut_off(from: Origin, point: CutOff, next: &[&str]) {
    let service = Service::start(from);
    let new = release(&[]);
    let before = service.state();
    let old_version = service.running_version();
    let old_program = service
        .inventory()
        .iter()
        .map(|row| PathBuf::from(row["path"].as_str().unwrap()))
        .find(|path| path.ends_with("ck-subc"))
        .unwrap();
    let args = ["upgrade", "--backup"];
    match point {
        CutOff::Placed if cfg!(target_os = "macos") => {
            service.cut_off_at(&new.index, &args, "bundle-act");
        }
        CutOff::Placed => service.cut_off_at(&new.index, &args, "file-act"),
        CutOff::Restarted => service.cut_off_at_restart(&new.index, &args),
    }
    assert!(service.root.join("installer.journal").exists());
    assert_same(&new.service, &service.installed_service(), &service.log());

    let mut all = String::new();
    // The first command may only clean up and ask for another run.
    for _ in 0..2 {
        let output = service.ck(&new.index, next);
        all += &format!("{point:?} {next:?}\n{}", said(&output, &service));
        assert_eq!(output.status.code(), Some(0), "{all}");
        if service.running_version() == CORE {
            service.assert_whole(&service.program(), CORE, &all);
            assert_same(&new.service, &service.installed_service(), &all);
            assert!(!cfg!(target_os = "macos") || !service.flat_file().exists());
        } else {
            service.assert_whole(&old_program, &old_version, &all);
            let now = service.state();
            assert!(
                before.keys().all(|path| now.contains_key(path)),
                "a file of the old installation is gone\n{all}"
            );
        }
    }
}

#[test]
fn upgrade_whole_cut_off_after_the_new_service_was_placed_ends_whole() {
    cut_off(Origin::Usual, CutOff::Placed, &["upgrade", "--backup"]);
}

#[test]
fn upgrade_whole_cut_off_after_the_restart_ends_whole() {
    cut_off(Origin::Usual, CutOff::Restarted, &["upgrade", "--backup"]);
}

#[test]
fn upgrade_whole_cut_off_after_the_new_service_was_placed_ends_whole_with_setup() {
    cut_off(Origin::Usual, CutOff::Placed, &["setup", "--yes"]);
}

#[test]
fn upgrade_whole_cut_off_after_the_restart_ends_whole_with_setup() {
    cut_off(Origin::Usual, CutOff::Restarted, &["setup", "--yes"]);
}

#[cfg(target_os = "macos")]
#[test]
fn upgrade_whole_cut_off_on_the_way_from_a_flat_service_ends_whole() {
    for point in [CutOff::Placed, CutOff::Restarted] {
        cut_off(Origin::FlatFile, point, &["upgrade", "--backup"]);
    }
}
