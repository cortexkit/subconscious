use super::*;
use chrono::{Local, TimeZone};
use std::io::Write;
use subc_core::window::{
    journal::Record,
    update::{Change, ChangeAction, ChangeState, UpdateMetadata},
};

fn json_report(output: &Output, expected: Value) {
    // Parsing the whole stream rejects a second object or any progress text.
    let actual: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(actual, expected);
}

#[test]
fn upgrade_preview_prints_one_json_document_and_no_progress_on_stdout() {
    let fixture = UpgradeFixture::new("upgrade-json-contract");
    let index = serve_signed_index(current_upgrade_index);
    let output = fixture
        .command(&index, &["--json", "upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    json_report(
        &output,
        json!({"schema":"ck.upgrade/v1", "backup":false, "backup_bytes":0}),
    );
    assert!(text(&output.stderr).contains("Backup size: 0 bytes.\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_hub_step_creates_a_hub_after_apply() {
    let (output, mut daemon) = upgrade_with_hub_steps(new_hub_steps()).await;
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["backup"], true);
    assert_eq!(
        report["hub_step"],
        json!({"status":"completed","message":HUB_COMPLETED})
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.find("Done.").unwrap() < stderr.find(HUB_COMPLETED).unwrap(),
        "{stderr}"
    );
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_hub_step_leaves_a_previously_linked_computer_alone() {
    let (output, mut daemon) = upgrade_with_hub_steps(vec![
        read_no_hub(),
        hub_health(json!({"fed.hub_state":"not_set_up","fed.hub_never_linked":false})),
    ])
    .await;
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("hub_step").is_none());
    assert!(!text(&output.stderr).contains("Message-bus hub:"));
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_hub_step_refusal_reports_retry_without_failing_the_upgrade() {
    let (output, mut daemon) = upgrade_with_hub_steps(vec![
        read_no_hub(),
        hub_health(json!({"fed.hub_state":"not_set_up","fed.hub_never_linked":true})),
        setup_hub_call(
            "callosum",
            "callosum.hub_set",
            json!({"self":true,"only_if_lone":true}),
            Err(subc_protocol::ErrorBody::new(
                "fed_operator_confirmation_refused",
                "fixture decline",
            )),
        ),
    ])
    .await;
    assert_exit(&output, 0);
    let message = "Message-bus hub: not done — hub approval was declined or unavailable. Run `ck callosum hub set self` later.";
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["hub_step"],
        json!({"status":"failed","message":message})
    );
    assert!(text(&output.stderr).contains(message));
    daemon.assert_complete().await;
}

async fn upgrade_with_hub_steps(steps: Vec<ScriptedControlStep>) -> (Output, ScriptedDaemon) {
    let (mut fixture, index, _, config, before_config) = super::upgrade_backup::setup();
    let daemon = ScriptedDaemon::start_sessions(
        "upgrade-hub-step",
        vec![
            vec![ScriptedControlStep {
                expected: ClientControlRequest::CatalogList { module_id: None },
                action: ScriptedControlAction::Reply(Box::new(
                    ClientControlResponse::CatalogList {
                        generation: 1,
                        modules: Vec::new(),
                        subc_ops: Vec::new(),
                    },
                )),
            }],
            steps,
        ],
    )
    .await;
    fixture.connection_file = daemon.connection_file_path.clone();
    let output = super::upgrade_backup::run(&fixture, &index, &[], 2 << 30);
    assert_exit(&output, 0);
    assert_ne!(fs::read(config).unwrap(), before_config);
    (output, daemon)
}

fn seed_update(root: &Path, id: &str, title: &str, at: u64, stores: &[&str]) -> Vec<PathBuf> {
    let dir = root.join("windows").join(id);
    fs::create_dir_all(&dir).unwrap();
    let mut file = create_private_journal(&dir.join("journal"));
    writeln!(
        file,
        "{}",
        serde_json::to_string(&Record::Begin {
            version: 1,
            id: id.into(),
            began_ms: at,
            unprotected: true,
            note: None,
        })
        .unwrap(),
    )
    .unwrap();

    let data_folder = root.join("worker");
    fs::create_dir_all(&data_folder).unwrap();
    let mut metadata = UpdateMetadata::new(title.into(), None);
    metadata.finished_ms = Some(at + 1);
    metadata.modules = vec!["worker".into()];
    let paths = stores
        .iter()
        .map(|store| {
            let path = data_folder.join(store);
            let directory = subc_os::open_directory_nofollow_all(&data_folder).unwrap();
            let identity = subc_os::retained_file_identity(&directory).unwrap();
            #[cfg(unix)]
            let (volume, id) = {
                let mut id = [0; 16];
                id[..8].copy_from_slice(&identity.inode.to_le_bytes());
                (identity.device, id)
            };
            #[cfg(windows)]
            let (volume, id) = (identity.volume_serial_number, identity.file_id);
            metadata.changes.push(Change {
                transaction: None,
                state: ChangeState::Done,
                action: ChangeAction::AbsentStore {
                    module: "worker".into(),
                    data_folder: data_folder.clone(),
                    relative: (*store).into(),
                    captured_ms: at,
                    anchor: serde_json::from_value(serde_json::json!({
                        "target": path, "parent": data_folder, "volume": volume, "id": id,
                    }))
                    .unwrap(),
                },
            });
            fs::write(&path, b"store created by the upgrade").unwrap();
            path
        })
        .collect();
    metadata.write(&dir).unwrap();
    paths
}

#[test]
fn upgrade_undo_stdout_and_store_confirmation_match_the_contract() {
    let data = TempDir::new("upgrade-undo-output-contract");
    let root = data.join("cortexkit");
    let missing = data.join("missing.json");
    let time = Local.with_ymd_and_hms(2024, 1, 2, 12, 34, 56).unwrap();
    let at = u64::try_from(time.timestamp_millis()).unwrap();
    let run = |args: &[&str]| {
        let mut command = ck_command();
        command
            .env("HOME", data.path())
            .env("USERPROFILE", data.path())
            .env("XDG_CONFIG_HOME", data.join(".config"))
            .env("XDG_DATA_HOME", data.path())
            .env("LOCALAPPDATA", data.path())
            .env("CK_TEST_UPGRADE_NOW_MS", (at + 2000).to_string())
            .env("CK_TEST_UPGRADE_FREE_BYTES", (10_u64 << 30).to_string())
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1")
            .arg("--subc")
            .arg(&missing)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    let expected = |action, updates, restored, error| {
        json!({"schema":"ck.upgrade.undo/v1", "action":action, "updates":updates,
               "restored":restored, "error":error})
    };
    let empty = run(&["upgrade", "--undo", "--list"]);
    assert_exit(&empty, 0);
    assert_eq!(text(&empty.stdout), "No open updates.\n");
    assert!(empty.stderr.is_empty());
    let empty = run(&["--json", "upgrade", "--undo", "--list"]);
    assert_exit(&empty, 0);
    json_report(&empty, expected("list", json!([]), json!([]), Value::Null));

    let older = format!(
        "{}-0001",
        (time.to_utc() - chrono::Duration::seconds(1)).format("%Y%m%d-%H%M%S")
    );
    let newer = format!("{}-0002", time.to_utc().format("%Y%m%d-%H%M%S"));
    fs::create_dir_all(&root).unwrap();
    SetupFixture::write_runtime_definition_at(data.path(), &root, false);
    let root = root.canonicalize().unwrap();
    let old_paths = seed_update(
        &root,
        &older,
        "Updated Older Worker",
        at - 1000,
        &["old.db"],
    );
    let new_paths = seed_update(&root, &newer, "Updated Worker", at, &["a.db", "b.db"]);
    let offset = time.format("%:z");
    let store_line = |path: &Path, second: u8| {
        format!(
            "  {} (snapshot: 2024-01-02 12:34:{second} {offset})\n",
            path.display().to_string().escape_debug()
        )
    };
    let new_store_lines = format!(
        "{}{}",
        store_line(&new_paths[0], 56),
        store_line(&new_paths[1], 56)
    );
    let old_store_line = store_line(&old_paths[0], 55);
    let listed = run(&["upgrade", "--undo", "--list"]);
    assert_exit(&listed, 0);
    assert_eq!(
        text(&listed.stdout),
        format!(
            "Updated Worker (open)\n{new_store_lines}Updated Older Worker (open)\n{old_store_line}"
        )
    );

    let row = |id, title, captured: u64, paths: &[PathBuf]| {
        json!({"id":id, "title":title, "finished":captured + 1, "state":"open",
               "modules":["worker"], "stores":paths.iter().map(|path| json!({"path":path, "snapshot_time":captured})).collect::<Vec<_>>()})
    };
    let newest = row(&newer, "Updated Worker", at, &new_paths);
    let oldest = row(&older, "Updated Older Worker", at - 1000, &old_paths);
    let listed = run(&["--json", "upgrade", "--undo", "--list"]);
    assert_exit(&listed, 0);
    json_report(
        &listed,
        expected("list", json!([newest, oldest]), json!([]), Value::Null),
    );

    let forgotten = run(&["--json", "upgrade", "--undo", "--forget"]);
    assert_exit(&forgotten, 2);
    json_report(
        &forgotten,
        expected(
            "forget",
            json!([newest]),
            json!([]),
            json!({"code":"refused", "message":"Forgetting an update requires confirmation in a terminal."}),
        ),
    );

    let undone = run(&["upgrade", "--undo"]);
    assert_exit(&undone, 0);
    let intent = if cfg!(windows) {
        "Modules will be told to stop and give up long-running work."
    } else {
        "Modules will be told the stack is restarting and may keep long-running work."
    };
    assert_eq!(text(&undone.stderr), format!("Waiting for confirmation on this computer's screen to undo the update.\nUndo Updated Worker and restart the stack? {intent}\nWrites since these store snapshots will be discarded:\n{new_store_lines}"));
    assert_eq!(
        text(&undone.stdout),
        format!("Undid Updated Worker.\nStores rolled back:\n{new_store_lines}")
    );
    assert!(new_paths.iter().all(|path| !path.exists()));

    let undone = run(&["--json", "upgrade", "--undo"]);
    assert_exit(&undone, 0);
    json_report(
        &undone,
        expected("undo", json!([oldest]), json!(old_paths), Value::Null),
    );
    assert!(old_paths.iter().all(|path| !path.exists()));

    let refused = run(&["--json", "upgrade", "--undo"]);
    assert_exit(&refused, 2);
    json_report(
        &refused,
        expected(
            "undo",
            json!([]),
            json!([]),
            json!({"code":"none_open", "message":"No open update."}),
        ),
    );
}
