use super::*;
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};

#[test]
fn resolves_standard_relocated_and_flat_layouts_without_path_lookup() {
    const ISOLATED: &str = "SUBC_TEST_RESOLVE_CK_PATH";
    let root = ScratchDir::new("resolve-ck");
    let name = if cfg!(windows) { "ck.exe" } else { "ck" };
    if std::env::var_os(ISOLATED).is_none() {
        let unrelated = root.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join(name), "not the installed ck").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(unrelated.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "updates::tests::resolves_standard_relocated_and_flat_layouts_without_path_lookup",
            ])
            .env(ISOLATED, "1")
            .env("PATH", unrelated)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}"
        );
        return;
    }
    for parent in ["apps", "other"] {
        assert_eq!(
            ck_places(
                &root
                    .join(parent)
                    .join("Subconscious.app/Contents/MacOS/ck-subc")
            ),
            [root.join("cmd").join(name), root.join("bin").join(name)]
        );
    }
    let flat = root.join("flat");
    let daemon_name = if cfg!(windows) {
        "ck-subc.exe"
    } else {
        "ck-subc"
    };
    assert_eq!(
        ck_places(&root.join("bin").join(daemon_name)),
        [root.join("cmd").join(name), root.join("bin").join(name)]
    );
    assert_eq!(ck_places(&flat.join(daemon_name)), [flat.join(name)]);
    let different_bundle = root.join("apps/Other.app/Contents/MacOS");
    assert_eq!(
        ck_places(&different_bundle.join("ck-subc")),
        [different_bundle.join(name)]
    );
}

#[test]
fn ck_is_looked_up_for_each_run_and_the_current_place_wins() {
    let root = ScratchDir::new("updates-ck-places");
    let [current, older] = ["cmd", "bin"].map(|directory| {
        fs::create_dir(root.join(directory)).unwrap();
        root.join(directory).join("ck")
    });
    let updates = Updates::new([current.clone(), older.clone()], None, || 12);
    assert_eq!(updates.ck(), Some(current.as_path()));
    fs::write(&older, "").unwrap();
    assert_eq!(updates.ck(), Some(older.as_path()));
    fs::write(&current, "").unwrap();
    assert_eq!(updates.ck(), Some(current.as_path()));
}

#[test]
fn no_owned_run_directory_disables_checks_after_publication() {
    let root = ScratchDir::new("updates-no-run-dir");
    let updates = Updates::new(Some(root.join("ck")), None, || 12);
    assert!(updates.snapshot().refreshing);
    assert!(updates
        .start_after_publication(root.join("connection.json"))
        .is_none());
    assert_eq!(updates.snapshot(), UpdatesStatus::new(None, false));
    assert!(!root.join(REPORT_FILE).exists());
}

#[test]
fn a_restart_does_not_read_the_previous_diagnostic_report() {
    let root = ScratchDir::new("updates-restart");
    let report: UpgradeCheckReport = serde_json::from_value(future_report(false)).unwrap();
    let diagnostic = root.join(REPORT_FILE);
    write_report(&diagnostic, &report).unwrap();
    let restarted = Updates::new(Some(root.join("ck")), Some(root.to_path_buf()), || 12);
    let snapshot = restarted.snapshot();
    assert!(snapshot.refreshing);
    assert!(snapshot.report.is_none());
    assert_eq!(
        serde_json::from_slice::<UpgradeCheckReport>(&fs::read(diagnostic).unwrap()).unwrap(),
        report
    );
}

#[tokio::test]
async fn updates_status_reads_the_stop_boundary_and_result_without_a_release_check() {
    use std::{fs::OpenOptions, io::Write as _};

    let root = ScratchDir::new("updates-stop-status");
    let updates = Updates::new(Some(root.join("ck")), None, || 12);
    updates.read_app_records_in(root.to_path_buf());
    let report = serde_json::from_value(future_report(false)).unwrap();
    updates
        .state
        .lock()
        .unwrap()
        .publish(UpdatesStatus::new(Some(report), false));

    let id = "20261222T160000Z-4f9a";
    fs::create_dir(update_runs::folder(&root)).unwrap();
    let mut run = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(update_runs::file(&root, id))
        .unwrap();
    subc_os::hold_readable_lock(&run).unwrap();

    let read = || async {
        let reply = updates.status_with_current_run(false).await;
        let apply = reply.status.apply.unwrap();
        assert_eq!(Some(&apply), reply.status.report.unwrap().apply_value());
        apply
    };
    writeln!(
        run,
        "{}",
        json!({"type":"start", "at_ms":12, "can_stop":true})
    )
    .unwrap();
    assert_eq!(read().await["can_stop"], true);
    assert!(read().await.get("progress").is_none());
    writeln!(run, "{}", json!({"type":"plan", "parts":[{}]})).unwrap();
    writeln!(run, "{}", json!({"type":"phase", "phase":"download"})).unwrap();
    writeln!(run, "{}", json!({"type":"part", "component":"example", "state":"working", "done_bytes":20, "total_bytes":40})).unwrap();
    assert_eq!(
        read().await["progress"],
        json!({"phase":"download", "part":"example", "done":0, "of":1,
        "done_bytes":20, "total_bytes":40})
    );
    writeln!(run, "{}", json!({"type":"can_stop", "can_stop":false})).unwrap();
    assert_eq!(read().await["can_stop"], false);

    let sentence = "The update was stopped. Nothing was changed.";
    writeln!(
        run,
        "{}",
        json!({"type":"end", "at_ms":15, "exit_code":1,
        "can_stop":false, "upgrade":{"result":"stopped"}, "sentence":sentence})
    )
    .unwrap();
    drop(run);
    let ended = read().await;
    assert_eq!(ended["result"], "stopped");
    assert_eq!(ended["sentence"], sentence);
    assert!(ended.get("progress").is_none());
}

#[test]
fn a_lagging_subscriber_drains_four_ordered_changes_then_reopens_at_the_current_snapshot() {
    let updates = Updates::new(None, None, || 12);
    let (opening, mut slow) = updates.subscribe();
    assert_eq!(*opening, UpdatesStatus::new(None, true));
    let (_, mut fast) = updates.subscribe();
    for checked_at_ms in 1..=5 {
        let report = Observations::default().failure_report(CheckFailure::Missing, checked_at_ms);
        let status = UpdatesStatus::new(Some(report), false);
        updates.state.lock().unwrap().publish(status.clone());
        assert_eq!(*fast.try_recv().unwrap(), status);
    }
    for checked_at_ms in 1..=4 {
        assert_eq!(
            slow.try_recv()
                .unwrap()
                .report
                .as_ref()
                .unwrap()
                .checked_at_ms,
            checked_at_ms
        );
    }
    assert_eq!(
        slow.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Disconnected
    );
    let (reopened, mut changes) = updates.subscribe();
    assert_eq!(*reopened, updates.snapshot());
    assert_eq!(reopened.report.as_ref().unwrap().checked_at_ms, 5);
    assert_eq!(
        changes.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Empty
    );
}

#[test]
fn notes_alone_change_the_update_watch_and_are_passed_through_status() {
    let report: Value = serde_json::from_str(include_str!(
        "../../../../vectors/updates-v1/ck-changelogs.json"
    ))
    .unwrap();
    let status: Value = serde_json::from_str(include_str!(
        "../../../../vectors/updates-v1/daemon-changelogs.json"
    ))
    .unwrap();
    let updates = Updates::new(None, None, || 12);
    let mut before = report.clone();
    before["updates"][2]["changelog"]["entries"][0]["notes"] =
        json!("Previously recorded changes.");
    let publish = |wire| {
        let report = serde_json::from_value(wire).unwrap();
        updates
            .state
            .lock()
            .unwrap()
            .publish(UpdatesStatus::new(Some(report), false));
    };
    publish(before);
    let (opening, mut watch) = updates.subscribe();
    publish(report);
    let change = watch
        .try_recv()
        .expect("a changelog-only change must be published");
    assert_eq!(
        opening.report.as_ref().unwrap().plan_digest,
        change.report.as_ref().unwrap().plan_digest
    );
    assert_ne!(opening, change);
    assert_eq!(serde_json::to_value(&*change).unwrap(), status);
    assert_eq!(serde_json::to_value(updates.snapshot()).unwrap(), status);
}

fn future_report(unavailable: bool) -> Value {
    let mut report = json!({
        "schema": "ck.upgrade.check/v1",
        "checked_at_ms": 11,
        "index": {"state": "ok", "signed_at_ms": 10, "reason": null, "extra_index": true},
        "plan_digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "updates": [{
            "id": "example", "name": "Example", "from": "1.0.0", "to": "2.0.0",
            "finish": "future_restart_kind", "notes_url": null, "extra_row": [42]
        }],
        "held": [{"id": "example", "name": "Example", "code": "future_hold_kind", "extra_held": true}],
        "app": {
            "installed": "1.0.0", "restart_needed": true, "extra_app": ["a", 2],
            "staged": {"version": "2.0.0", "sha256": "future digest", "verified_at_ms": 9, "extra_staged": 1}
        },
        "unmanaged": [{"id": "external", "name": "External", "version": null, "extra_unmanaged": true}],
        "extra_report": {"future": true}
    });
    if unavailable {
        report["checked_at_ms"] = json!(12);
        report["index"]["state"] = json!("unavailable");
        report["index"]["signed_at_ms"] = Value::Null;
        report["index"]["reason"] =
            json!({"code": "future_reason", "message": "Later", "extra_reason": 2});
        report["plan_digest"] = Value::Null;
        report["updates"] = json!([]);
        report["held"] = json!([]);
        report["app"]["installed"] = json!("2.0.0");
        report["unmanaged"][0]["id"] = json!("different-program");
    }
    report
}

#[cfg(unix)]
mod process;

#[cfg(windows)]
#[tokio::test]
async fn stdout_can_close_on_windows_while_the_writer_is_still_open() {
    use tokio::io::AsyncReadExt;

    let (mut stdout, mut writer) = child::windows_stdout().await.unwrap();
    writer.write_all(b"r").unwrap();
    assert_eq!(stdout.read_u8().await.unwrap(), b'r');

    time::pause();
    assert!(time::timeout(child::CHECK_DEADLINE, stdout.read_u8())
        .await
        .is_err());
    drop(stdout);
    // The pipe handle closes once the runtime processes the cancelled read,
    // so the writer sees the closed reader after a few turns, not at once.
    time::resume();
    let mut closed = false;
    for _ in 0..200 {
        if writer.write_all(b"x").is_err() {
            closed = true;
            break;
        }
        time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(closed, "the writer never saw the reader close");
}
