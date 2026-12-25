//! Setup and updates on a macOS that CortexKit doesn't support.

use super::*;
use crate::upgrade_run::{error_codes, lines, types, Install};
use std::collections::BTreeSet;

const OLD: &str = "14.7";
const FACT: &str = "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7.";
const SETUP: &str = "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7. Update macOS in System Settings, General, Software Update, then run setup again.";
const UPDATE: &str = "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7. Update macOS in System Settings, General, Software Update, then update CortexKit again.";

/// Every path below `root`, with the bytes of the files.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            let bytes = if kind.is_file() {
                fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            if kind.is_dir() {
                folders.push(path.clone());
            }
            found.insert(path, bytes);
        }
    }
    found
}

/// Runs `command` on the old macOS. It may ask for nothing on the network and
/// change nothing below `root`.
fn refused(mut command: Command, root: &Path, index: &SignedIndex) -> Output {
    let before = tree(root);
    let output = command
        .env("CK_TEST_MACOS_VERSION", OLD)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let requests = index.requests.lock().unwrap();
    assert!(requests.is_empty(), "{command:?} fetched {requests:?}");
    let after = tree(root);
    let changed = after
        .keys()
        .chain(before.keys())
        .filter(|path| after.get(*path) != before.get(*path))
        .collect::<BTreeSet<_>>();
    assert!(changed.is_empty(), "{command:?} changed {changed:?}");
    output
}

#[test]
fn setup_on_an_old_macos_refuses_before_any_download_or_change() {
    for fixture in [
        SetupFixture::fresh("setup-old-macos-fresh"),
        installed("setup-old-macos-installed"),
    ] {
        let index = mc_index(&fixture);
        for args in [
            &["setup"][..],
            &["setup", "--yes"],
            &["setup", "mc", "--yes"],
            &["setup", "mc", "--dry-run"],
        ] {
            let command = stream_command(&fixture, &index, args);
            let output = refused(command, fixture._root.path(), &index);
            assert_exit(&output, 1);
            assert!(output.stdout.is_empty(), "{output:?}");
            assert_eq!(text(&output.stderr), format!("{SETUP}\n"));
        }
    }
}

#[test]
fn setup_stream_on_an_old_macos_ends_with_its_own_code() {
    let fixture = SetupFixture::fresh("setup-stream-old-macos");
    let index = mc_index(&fixture);
    for (args, sample) in [
        (&["setup", "--stream"][..], Some("macos-too-old")),
        (&["setup", "mc", "--stream", "--dry-run"], None),
        (&["setup", "--stream", "--choose"], None),
        (&["setup", "--stream", "--bootstrap-desktop"], None),
        (&["setup", "--stream", "--continue-desktop-setup"], None),
    ] {
        let output = refused(
            stream_command(&fixture, &index, args),
            fixture._root.path(),
            &index,
        );
        assert_exit(&output, 2);
        let said = lines(&output.stdout);
        assert_eq!(types(&said), ["start", "error", "end"], "{args:?}");
        assert_eq!(said[1]["code"], "macos_too_old");
        assert_eq!(said[1]["sentence"], SETUP);
        assert_eq!(said[1]["retry"], false);
        if sample.is_some() {
            let mut command = stream_command(&fixture, &index, args);
            SetupRun::new(command.env("CK_TEST_MACOS_VERSION", OLD))
                .finish_recording(2, sample, true);
        }
    }
}

#[test]
fn the_program_that_the_install_script_starts_refuses_an_old_macos() {
    let fixture = SetupFixture::fresh("bootstrap-old-macos");
    let index = mc_index(&fixture);
    let digest = "ab".repeat(32);
    let args = ["__install-bootstrap", &digest, "0.25.36"];
    let command = stream_command(&fixture, &index, &args);
    let output = refused(command, fixture._root.path(), &index);
    assert_exit(&output, 1);
    assert_eq!(text(&output.stderr), format!("{SETUP}\n"));
}

#[test]
fn setup_goes_on_when_the_macos_version_is_supported_or_unreadable() {
    let fixture = installed("setup-stream-readable-macos");
    let index = mc_index(&fixture);
    for (version, noted) in [("15.0", 0), ("26.1", 0), ("", 1), ("Sequoia", 1)] {
        let args = ["setup", "mc", "--stream", "--dry-run"];
        let mut command = stream_command(&fixture, &index, &args);
        let mut run = SetupRun::new(command.env("CK_TEST_MACOS_VERSION", version));
        run.event("plan");
        run.event("summary");
        let log = run.log();
        run.finish(0, None);
        let notes = log.matches("could not read which macOS this is").count();
        assert_eq!(notes, noted, "{version:?}: {log}");
    }
}

#[test]
fn uninstall_works_on_an_old_macos() {
    let fixture = installed("uninstall-old-macos");
    let index = mc_index(&fixture);
    let run = |args: &[&str]| {
        let output = stream_command(&fixture, &index, args)
            .env("CK_TEST_MACOS_VERSION", OLD)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_exit(&output, 0);
        assert!(!text(&output.stdout).contains(FACT), "{output:?}");
        assert!(!text(&output.stderr).contains(FACT), "{output:?}");
    };
    let program = fixture.data_home.join(if cfg!(target_os = "macos") {
        "cortexkit/apps/Subconscious.app/Contents/MacOS/ck-subc"
    } else {
        "cortexkit/bin/ck-subc"
    });
    run(&["setup", "--uninstall", "--dry-run"]);
    run(&["setup", "--uninstall", "--stream", "--dry-run"]);
    assert!(program.exists());
    run(&["setup", "--uninstall", "--yes"]);
    assert!(!program.exists());
}

#[test]
fn updates_on_an_old_macos_refuse_before_any_download_or_change() {
    let install = Install::new();
    let index = release_index();
    let root = install.fixture._root.path();
    for args in [
        &["upgrade"][..],
        &["upgrade", "--no-backup"],
        &["upgrade", "--check"],
        &["upgrade", "--dry-run"],
    ] {
        let output = refused(install.command(&index, args), root, &index);
        assert_exit(&output, 1);
        assert_eq!(text(&output.stdout), format!("{UPDATE}\n"), "{args:?}");

        let args = [&["--json"], args].concat();
        let output = refused(install.command(&index, &args), root, &index);
        assert_exit(&output, 1);
        assert_eq!(text(&output.stderr), format!("{UPDATE}\n"), "{args:?}");
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer["error"]["code"], "macos_too_old");
        assert_eq!(answer["error"]["sentence"], UPDATE);
        assert_eq!(
            answer.get("plan"),
            args.contains(&"--dry-run").then_some(&Value::Null)
        );
    }

    let digest = "ab".repeat(32);
    let output = refused(install.stream(&index, &digest, "--no-backup"), root, &index);
    assert_exit(&output, 2);
    let said = lines(&output.stdout);
    assert_eq!(types(&said), ["start", "error", "end"]);
    assert_eq!(error_codes(&said), ["macos_too_old"]);
    assert_eq!(said[1]["sentence"], UPDATE);

    let args = ["--json", "upgrade", "--check", "--report"];
    let output = refused(install.command(&index, &args), root, &index);
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["index"]["state"], "unavailable");
    assert_eq!(report["index"]["reason"]["code"], "macos_too_old");
    assert_eq!(report["index"]["reason"]["message"], UPDATE);
    assert_eq!(report["updates"], json!([]));
}

#[test]
fn an_update_goes_on_and_notes_a_macos_version_it_cannot_read() {
    let install = Install::new();
    let index = release_index();
    let digest = install.digest(&index);
    let output = install
        .stream(&index, &digest, "--no-backup")
        .env("CK_TEST_MACOS_VERSION", "Sequoia")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let log = lines(&output.stdout)[0]["log_path"]
        .as_str()
        .unwrap()
        .to_owned();
    let log = fs::read_to_string(log).unwrap();
    let notes = log.matches("could not read which macOS this is").count();
    assert_eq!(notes, 1, "{log}");
}

#[test]
fn undo_works_on_an_old_macos() {
    let install = Install::new();
    let index = release_index();
    let digest = install.digest(&index);
    let updated = install
        .stream(&index, &digest, "--backup")
        .output()
        .unwrap();
    assert_exit(&updated, 0);
    let added = install
        .root
        .join("bin")
        .join(platform_binary(crate::upgrade_undo::COMPANION));
    assert!(added.is_file());
    let undone = install
        .command(&index, &["upgrade", "--undo"])
        .env("CK_TEST_MACOS_VERSION", OLD)
        .output()
        .unwrap();
    assert_exit(&undone, 0);
    assert!(!added.exists());
}

fn release_index() -> SignedIndex {
    crate::upgrade_undo::release_with_app(false)
}
