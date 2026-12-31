use super::*;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs;

const VERSION: &str = "0.2.0";

/// The app shows these sentences to people who never open a terminal.
fn assert_plain(sentence: &str) {
    for unwanted in ["`", "/", "\\", "_", "ck ", "alfonso", ".app", ".exe"] {
        assert!(!sentence.contains(unwanted), "{unwanted:?} in {sentence:?}");
    }
    for component in crate::setup::Component::ALL {
        let ids = [Some(component.label()), component.module_id()];
        for id in ids.into_iter().flatten() {
            let named = sentence
                .split(|c: char| !c.is_alphanumeric() && c != '-')
                .any(|word| word == id);
            assert!(!named, "{id} in {sentence:?}");
        }
    }
}

#[test]
fn waiting_app_answers_match_the_samples() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-app-place-v1");
    let version = || VERSION.to_owned();
    let failed = |why| Outcome::Failed(version(), why, "the technical cause".into());
    let mut samples = BTreeMap::new();
    for (name, outcome, reopened) in [
        ("nothing", Outcome::Nothing, false),
        ("started", Outcome::Started(version()), false),
        ("placed", Outcome::Placed(version()), false),
        ("placed-reopened", Outcome::Placed(version()), true),
        (
            "waiting-app_running",
            Outcome::Waiting(version(), StillWaiting::AppRunning),
            false,
        ),
        (
            "waiting-app_state_unknown",
            Outcome::Waiting(
                version(),
                StillWaiting::AppStateUnknown("the technical cause".into()),
            ),
            false,
        ),
        (
            "waiting-busy",
            Outcome::Waiting(version(), StillWaiting::Busy),
            false,
        ),
        (
            "waiting-placing",
            Outcome::Waiting(version(), StillWaiting::Placing),
            false,
        ),
        (
            "failed-download_changed",
            failed(Failure::DownloadChanged),
            false,
        ),
        ("failed-withdrawn", failed(Failure::Withdrawn), false),
        ("failed-not_managed", failed(Failure::NotManaged), false),
        ("failed-place_failed", failed(Failure::PlaceFailed), false),
        (
            "failed-app_needs_newer_system",
            failed(Failure::NeedsNewerSystem(Unmet::sample())),
            false,
        ),
        (
            "failed-place_failed-reopened",
            failed(Failure::PlaceFailed),
            true,
        ),
    ] {
        let report = outcome.report(reopened);
        let line = serde_json::to_string(&report).unwrap();
        assert!(!line.contains("technical"), "{name}: {line}");
        assert_plain(&report.sentence);
        assert_eq!(outcome.is_failure(), name.starts_with("failed"));
        samples.insert(format!("{name}.json"), format!("{line}\n"));
    }
    let sums = samples
        .iter()
        .map(|(name, body)| format!("{:x}  {name}\n", Sha256::digest(body)))
        .collect::<String>();
    samples.insert("SHA256SUMS".into(), sums);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::create_dir_all(&directory).unwrap();
        for (name, body) in &samples {
            fs::write(directory.join(name), body).unwrap();
        }
    }
    let mut files = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "README.md")
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(files, samples.keys().cloned().collect::<Vec<_>>());
    for (name, body) in samples {
        assert_eq!(fs::read_to_string(directory.join(&name)).unwrap(), body);
    }
}

#[test]
fn waiting_app_last_result_is_replaced_and_read_back() {
    let root = cortexkit_test_support::ScratchDir::new("waiting-app-result");
    assert!(last_result(&root).is_none());
    let waiting = Outcome::Waiting(VERSION.into(), StillWaiting::AppRunning);
    write_result(&root, &waiting.result("ab", 7).unwrap()).unwrap();
    let failed = Outcome::Failed(VERSION.into(), Failure::PlaceFailed, "no space".into());
    write_result(&root, &failed.result("ab", 8).unwrap()).unwrap();
    assert_eq!(
        last_result(&root).unwrap(),
        serde_json::json!({"version": VERSION, "sha256": "ab", "state": "failed", "reason": null, "at_ms": 8,
            "error": {"code": "place_failed", "message": "no space"}})
    );
}

/// Undoing an update deletes the version that it kept, but not one that was
/// already waiting when it began.
#[test]
fn waiting_app_is_deleted_only_with_the_update_that_kept_it() {
    let root = cortexkit_test_support::ScratchDir::new("waiting-app-undo");
    let folder = records::folder(&root).join("ab");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(records::ARCHIVE), b"archive").unwrap();
    let record = serde_json::json!({"version": "1.3.0", "target": "any",
        "archive_sha256": "ab", "index_pair_sha256": "cd", "verified_at_ms": 100});
    fs::write(folder.join(records::RECORD), record.to_string()).unwrap();
    note(
        &root,
        &Outcome::Waiting("1.3.0".into(), StillWaiting::AppRunning),
        "ab",
    );
    assert!(undo_update(&root, 101, None).is_none());
    assert!(find(&root).is_some() && last_result(&root).is_some());
    assert!(undo_update(&root, 100, None).is_none());
    assert!(find(&root).is_none() && last_result(&root).is_none());
    assert!(!records::folder(&root).exists());
}

/// The path decides while there is one. A name decides only for a program whose
/// path is hidden, and only the name of a helper: the app itself has its lock.
#[test]
fn waiting_app_counts_helpers_by_path_and_hidden_ones_by_name() {
    let folder = Path::new("/fixture/app");
    let runs = |path: Option<&str>, name: &str| {
        let program = subc_os::RunningProgram {
            pid: 7,
            path: path.map(Into::into),
            names: vec![name.into(), name.into()],
        };
        running::any_runs(&[program], folder)
    };
    assert!(runs(Some("/fixture/app/helper"), "helper"));
    for name in super::super::desktop::helper_names() {
        assert!(runs(None, name), "{name}");
        for elsewhere in ["/downloads/app/helper", "/fixture/app-2/helper"] {
            assert!(!runs(Some(elsewhere), name), "{elsewhere}");
        }
    }
    assert!(!runs(None, super::super::desktop::PROGRAM));
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn waiting_app_only_ignores_the_installed_launcher_path() {
    let folder = Path::new("/fixture/app");
    let name = super::super::desktop::LAUNCHER.unwrap();
    let launcher = |path| subc_os::RunningProgram {
        pid: 7,
        path,
        names: vec![name.into()],
    };
    assert!(!running::any_runs(
        &[launcher(Some(folder.join(name)))],
        folder
    ));
    assert!(running::any_runs(
        &[launcher(Some(folder.join("nested").join(name)))],
        folder
    ));
    assert!(running::any_runs(&[launcher(None)], folder));
}
