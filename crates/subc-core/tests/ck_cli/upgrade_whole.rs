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
