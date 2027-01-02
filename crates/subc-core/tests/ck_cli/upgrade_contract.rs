use super::*;
use chrono::{Local, TimeZone};
use std::io::Write;
use subc_core::window::{
    journal::Record,
    update::{Change, ChangeAction, ChangeState, UpdateMetadata},
};

#[cfg(unix)]
#[test]
fn upgrade_of_standard_installation_does_not_add_chat_bots() {
    let fixture = UpgradeFixture::new("upgrade-optional-chat-bots");
    let data = upgrade_undo::install_root(&fixture);
    let bin = data.join("bin");
    let ck = bin.join("ck");
    common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &ck);
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"][0]["path"] = json!(ck);
    fs::write(manifest, inventory.to_string()).unwrap();

    let index = serve_signed_index(|base| {
        let (mut index, mut archives) = current_upgrade_index(base);
        let target = host_target();
        for (program, version) in [("ck", "0.17.10"), ("ck-wernicke", "0.1.0")] {
            let archive = fixture_archive(
                fixture._root.path(),
                program,
                &format!("{program} {version}"),
                0,
            );
            let path = format!("/{program}.zip");
            let asset = fixture_asset(
                format!("{base}{path}"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some(version),
            );
            if program == "ck" {
                index["components"]["core"]["version"] = json!(version);
                index["components"]["core"]["assets"][&target][program] = asset;
            } else {
                index["components"]["wernicke"] =
                    index_component("v0.1.0", Some(version), &target, [(program, asset)]);
            }
            archives.insert(path, archive);
        }
        (index, archives)
    });
    let output = upgrade_undo::command(&fixture, &index, &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(fs::read(ck).unwrap(), b"#!/bin/sh\necho 'ck 0.17.10'\n");
    assert!(!bin.join("ck-wernicke").exists());
    let (_, config) =
        subc_jsonc::read_document(&fixture.home.join(".config/cortexkit/subc.jsonc")).unwrap();
    assert!(config["modules"].get("wernicke").is_none());
    let requests = index.requests.lock().unwrap();
    assert!(requests.iter().any(|path| path == "/ck.zip"));
    assert!(!requests.iter().any(|path| path == "/ck-wernicke.zip"));
}

#[cfg(target_os = "linux")]
#[path = "upgrade_contract/menu_lifecycle.rs"]
mod menu_lifecycle;

#[cfg(target_os = "linux")]
#[path = "upgrade_contract/next_ck.rs"]
mod next_ck;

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
    json_report(&output, empty_check_report());
    assert!(text(&output.stderr).contains("Backup size: 0 bytes.\n"));
}

fn empty_check_report() -> Value {
    json!({"schema":"ck.upgrade/v1", "backup":false, "backup_bytes":0, "updates":[], "left_stopped":[]})
}

fn check_update(
    component: &str,
    target: &str,
    module_id: Option<&str>,
    from: &str,
    to: &str,
    reason: Option<&str>,
) -> Value {
    json!({"component":component, "target":target, "module_id":module_id,
           "from":from, "to":to, "reason":reason})
}

fn assert_pending_updates(output: &Output, updates: &[Value]) {
    let report = pending_updates(output, updates);
    assert!(report["backup_bytes"].as_u64().is_some_and(|size| size > 0));
}

fn pending_updates(output: &Output, updates: &[Value]) -> Value {
    assert_exit(output, 0);
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(report["schema"], "ck.upgrade/v1");
    assert_eq!(report["backup"], false);
    assert_eq!(report["updates"], json!(updates));
    report
}

#[test]
fn upgrade_check_json_lists_core_only_others_only_and_mixed() {
    for (core, others) in [(true, false), (false, true), (true, true)] {
        let fixture = UpgradeFixture::new("upgrade-json-pending");
        let index = serve_signed_index(|base| {
            upgrade_index(
                base,
                if others { "0.55.2" } else { "0.55.1" },
                &if others { "aa" } else { "22" }.repeat(32),
                if core { "0.17.10" } else { "0.17.9" },
                &if core { "bb" } else { "44" }.repeat(32),
                VAULT_VERSION,
                &"55".repeat(32),
            )
        });
        let output = fixture
            .command(&index, &["upgrade", "--check", "--json"])
            .output()
            .unwrap();
        let mut updates = Vec::new();
        if others {
            updates.push(check_update(
                "aft",
                "ck-aft",
                Some("aft"),
                "0.55.1",
                "0.55.2",
                None,
            ));
        }
        if core {
            updates.push(check_update("core", "ck", None, "0.17.9", "0.17.10", None));
        }
        assert_pending_updates(&output, &updates);
        assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
    }
}

#[test]
fn upgrade_check_json_keeps_a_same_version_digest_repair() {
    let fixture = UpgradeFixture::new("upgrade-json-digest-repair");
    let manifest = fixture
        .home
        .join(".local/share/cortexkit/installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let aft = fixture
        .home
        .join(".local/share/cortexkit/bin")
        .join(platform_binary("ck-aft"))
        .canonicalize()
        .unwrap();
    let row = inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| {
            // Windows can spell the same file with different path separators.
            row["path"]
                .as_str()
                .and_then(|path| Path::new(path).canonicalize().ok())
                .as_ref()
                == Some(&aft)
        })
        .expect("owned ck-aft fixture");
    assert_eq!(
        row.as_object_mut().unwrap().remove("archive_sha256"),
        Some(json!("22".repeat(32)))
    );
    fs::write(manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();

    let index = serve_signed_index(current_upgrade_index);
    let output = fixture
        .command(&index, &["upgrade", "--check", "--json"])
        .output()
        .unwrap();
    assert_pending_updates(
        &output,
        &[check_update(
            "aft",
            "ck-aft",
            Some("aft"),
            "0.55.1",
            "0.55.1",
            Some("no recorded digest; replacing to establish one"),
        )],
    );
}

#[test]
fn upgrade_check_json_failed_check_keeps_exit_code_and_empty_array() {
    let fixture = UpgradeFixture::new("upgrade-json-failure");
    let index = serve_signed_index(|base| {
        let (mut index, assets) = current_upgrade_index(base);
        index["generated_at_ms"] = json!(1);
        (index, assets)
    });
    let output = fixture
        .command(&index, &["upgrade", "--check", "--json"])
        .output()
        .unwrap();
    assert_exit(&output, 1);
    json_report(&output, empty_check_report());
    assert!(text(&output.stderr).contains("updates: index stale"));
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
}

#[cfg(target_os = "linux")]
const MENU_LIBRARIES: &str = "libgtk-3.so.0,libayatana-appindicator3.so.1";

fn menu_desktop(command: &mut Command) -> &mut Command {
    // macOS and Windows report Ready without consulting the host session.
    command.env_remove("CK_TEST_NO_DESKTOP_SESSION");
    #[cfg(target_os = "linux")]
    command
        .env("DISPLAY", ":80")
        .env("XDG_CURRENT_DESKTOP", "fixture-desktop")
        .env("CK_TEST_MENU_LIBRARIES", MENU_LIBRARIES);
    command
}

#[cfg(target_os = "linux")]
fn menu_upgrade_index(base: &str, menu_version: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
    let (mut index, mut assets) = current_upgrade_index(base);
    let script = format!("#!/bin/sh\necho 'ck-menu {menu_version}'\n");
    let archive = stored_zip(&[("ck-menu", script.as_bytes())]);
    index["components"]["core"]["version"] = json!(menu_version);
    index["components"]["core"]["assets"][host_target()]["ck-menu"] = fixture_asset(
        format!("{base}/ck-menu.zip"),
        sha256_hex(&archive),
        archive.len() as u64,
        Some(menu_version),
    );
    assets.insert("/ck-menu.zip".into(), archive);
    (index, assets)
}

#[cfg(target_os = "linux")]
#[test]
fn package_roster_upgrade_checks_and_places_only_the_missing_menu() {
    let fixture = UpgradeFixture::new("upgrade-menu-first-placement");
    let data = fixture.home.join(".local/share/cortexkit");
    let menu = data.join("bin/ck-menu");
    let old_index = serve_signed_index(current_upgrade_index);
    let output = menu_desktop(&mut fixture.command(&old_index, &["upgrade", "--check", "--json"]))
        .output()
        .unwrap();
    assert_exit(&output, 0);
    json_report(&output, empty_check_report());

    let index = serve_signed_index(|base| menu_upgrade_index(base, "0.17.9"));
    let output = menu_desktop(&mut fixture.command(&index, &["upgrade", "--check", "--json"]))
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let first = check_update(
        "core",
        "ck-menu",
        None,
        "",
        "0.17.9",
        Some("first placement"),
    );
    json_report(
        &output,
        json!({"schema":"ck.upgrade/v1", "backup":false, "backup_bytes":0, "updates":[first], "left_stopped":[]}),
    );
    assert!(
        !menu.exists(),
        "checking for updates must not place the menu"
    );

    let output = menu_desktop(&mut fixture.command(&index, &["upgrade", "--no-backup"]))
        .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let version = Command::new(&menu).arg("--version").output().unwrap();
    assert_exit(&version, 0);
    assert_eq!(text(&version.stdout), "ck-menu 0.17.9\n");
    let manifest: Value =
        serde_json::from_slice(&fs::read(data.join("installer-manifest.json")).unwrap()).unwrap();
    assert!(manifest["mutations"].as_array().unwrap().iter().any(|row| {
        row["kind"] == "binary-placement"
            && row["path"] == json!(menu)
            && row["version"] == "0.17.9"
    }));
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/index.json", "/ck-menu.zip"]
    );

    let next_index = serve_signed_index(|base| menu_upgrade_index(base, "0.17.10"));
    let output = menu_desktop(&mut fixture.command(&next_index, &["upgrade", "--check", "--json"]))
        .output()
        .unwrap();
    assert_pending_updates(
        &output,
        &[check_update(
            "core", "ck-menu", None, "0.17.9", "0.17.10", None,
        )],
    );
    let output = fixture
        .command(&next_index, &["upgrade", "--check", "--json"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    json_report(&output, empty_check_report());
}

#[cfg(target_os = "linux")]
#[test]
fn package_roster_upgrade_excludes_menu_without_a_session_or_required_libraries() {
    let fixture = UpgradeFixture::new("upgrade-menu-headless");
    let tools = fixture._root.join("tools");
    fs::create_dir(&tools).unwrap();
    let loginctl = tools.join("loginctl");
    write_executable(&loginctl, "#!/bin/sh\necho tty\n");
    let path = std::env::join_paths(
        std::iter::once(tools).chain(std::env::split_paths(&system_path_only())),
    )
    .unwrap();
    let index = serve_signed_index(|base| menu_upgrade_index(base, "0.17.9"));
    let check = || {
        let mut command = fixture.command(&index, &["upgrade", "--check", "--json", "--verbose"]);
        command
            .env_remove("CK_TEST_NO_DESKTOP_SESSION")
            .env("CK_TEST_MENU_LIBRARIES", MENU_LIBRARIES)
            .env("PATH", &path)
            .env_remove("SSH_CONNECTION")
            .env_remove("XDG_SESSION_ID")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY");
        command
    };
    for (ssh, display, libraries) in [
        (false, false, MENU_LIBRARIES),
        (true, false, MENU_LIBRARIES),
        (false, true, "libayatana-appindicator3.so.1"),
        (false, true, "libgtk-3.so.0"),
    ] {
        let mut command = check();
        if ssh {
            command.env("SSH_CONNECTION", "127.0.0.1 41111 127.0.0.1 22");
        }
        if display {
            command
                .env("DISPLAY", ":0")
                .env("CK_TEST_MENU_LIBRARIES", libraries);
        }
        let output = command.output().unwrap();
        assert_exit(&output, 0);
        json_report(&output, empty_check_report());
    }
    write_executable(&loginctl, "#!/bin/sh\necho wayland\n");
    let output = check().output().unwrap();
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["updates"][0]["target"], "ck-menu");
}

#[test]
fn package_roster_setup_refuses_a_missing_menu_asset_only_on_desktop() {
    let fixture = SetupFixture::installed("setup-menu-asset");
    let index = serve_signed_index(setup_stack_index);
    let args = ["setup", "--dry-run", "--verbose"];
    let command = |index: &SignedIndex| {
        // A custom launcher must get the same session isolation as ck_command.
        fixture.command_from(
            Command::new(env!("CARGO_BIN_EXE_ck-under-test")),
            index,
            &args,
        )
    };
    let output = command(&index).output().unwrap();
    assert_exit(&output, 0);
    let output = menu_desktop(&mut command(&index)).output().unwrap();
    assert_exit(&output, 1);
    let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        combined.contains("This CortexKit release (0.17.9) has no menu app for this computer"),
        "{combined}"
    );
    assert!(
        combined.contains(&format!("ck-menu-{}.zip", host_target())),
        "{combined}"
    );
    let index = serve_signed_index(|base| {
        let (mut index, assets) = setup_stack_index(base);
        index["components"]["core"]["assets"][host_target()]["ck-menu"] = fixture_asset(
            format!("{base}/ck-menu.zip"),
            "12".repeat(32),
            100,
            Some("0.17.9"),
        );
        (index, assets)
    });
    let output = menu_desktop(&mut command(&index)).output().unwrap();
    assert_exit(&output, 0);
    assert!(
        text(&output.stdout).contains("would download and verify ck-menu"),
        "{output:?}"
    );
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
}

#[cfg(unix)]
pub(super) fn add_upgrade_inventory_rows(data: &Path, rows: impl IntoIterator<Item = Value>) {
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"].as_array_mut().unwrap().extend(rows);
    fs::write(manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn upgrade_check_json_lists_only_alfonso_desktop_when_it_has_an_update() {
    let fixture = UpgradeFixture::new("upgrade-json-desktop");
    let data = fixture.home.join(".local/share/cortexkit");
    let path = data.join("apps/alfonso-desktop/alfonso-desktop");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_executable(&path, "#!/bin/sh\nexit 99\n");
    add_upgrade_inventory_rows(
        &data,
        [json!({
            "kind": "managed-binary", "path": path, "archive_sha256": "aa".repeat(32), "version": "1.2.3",
        })],
    );
    let index = serve_signed_index(|base| {
        let (mut index, assets) = current_upgrade_index(base);
        let mut asset = fixture_asset(format!("{base}/desktop.zip"), "bb".repeat(32), 1, None);
        asset["executable_sha256"] = json!("cc".repeat(32));
        index["components"]["alfonso-desktop"] = index_component(
            "v1.2.4",
            Some("1.2.4"),
            &host_target(),
            [("alfonso-desktop", asset)],
        );
        (index, assets)
    });
    let output = fixture
        .command(&index, &["upgrade", "--check", "--json"])
        .output()
        .unwrap();
    // The upgrade only downloads the new version, so there is nothing to back up.
    let report = pending_updates(
        &output,
        &[check_update(
            "alfonso-desktop",
            "alfonso-desktop",
            None,
            "1.2.3",
            "1.2.4",
            None,
        )],
    );
    assert_eq!(report["backup_bytes"], 0);
}

#[cfg(target_os = "linux")]
#[test]
fn upgrade_check_json_lists_plexus_programs_and_catalog_when_the_asset_changes() {
    let fixture = UpgradeFixture::new("upgrade-json-plexus");
    let data = fixture.home.join(".local/share/cortexkit");
    let catalog = data.join("plexus/catalog");
    fs::create_dir_all(&catalog).unwrap();
    let mut rows = vec![json!({
        "kind": "plexus-catalog", "path": catalog, "archive_sha256": "aa".repeat(32),
        "tree_sha256": sha256_hex(b""),
    })];
    for binary in ["ck-plexus", "ck-plexus-admin"] {
        let path = data.join("bin").join(binary);
        write_executable(&path, &format!("#!/bin/sh\necho '{binary} 1.2.3'\n"));
        rows.push(
            json!({"kind": "managed-binary", "path": path, "archive_sha256": "bb".repeat(32)}),
        );
    }
    add_upgrade_inventory_rows(&data, rows);

    for catalog_changes in [true, false] {
        let index = serve_signed_index(|base| {
            let (mut index, assets) = current_upgrade_index(base);
            index["components"]["plexus"] = index_component(
                "v1.2.4",
                Some("1.2.4"),
                &host_target(),
                [
                    (
                        "ck-plexus",
                        fixture_asset(
                            format!("{base}/plexus.zip"),
                            "cc".repeat(32),
                            1,
                            Some("1.2.4"),
                        ),
                    ),
                    (
                        "ck-plexus-admin",
                        fixture_asset(
                            format!("{base}/admin.zip"),
                            "dd".repeat(32),
                            1,
                            Some("1.2.4"),
                        ),
                    ),
                    (
                        "ck-plexus-catalog",
                        fixture_asset(
                            format!("{base}/catalog.zip"),
                            if catalog_changes { "ee" } else { "aa" }.repeat(32),
                            1,
                            None,
                        ),
                    ),
                ],
            );
            (index, assets)
        });
        let output = fixture
            .command(&index, &["upgrade", "--check", "--json"])
            .output()
            .unwrap();
        let mut updates = vec![
            check_update("plexus", "ck-plexus-admin", None, "1.2.3", "1.2.4", None),
            check_update(
                "plexus",
                "ck-plexus",
                Some("plexus"),
                "1.2.3",
                "1.2.4",
                None,
            ),
        ];
        if catalog_changes {
            updates.push(check_update(
                "plexus",
                "ck-plexus-catalog",
                None,
                "",
                "1.2.4",
                None,
            ));
        }
        assert_pending_updates(&output, &updates);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_hub_step_creates_a_hub_after_apply() {
    let (output, mut daemon) = upgrade_with_hub_steps(new_hub_steps()).await;
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["backup"], true);
    assert!(report.get("updates").is_none());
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
    assert!(!text(&output.stderr).contains("Main computer:"));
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
    let message = "Main computer: not done — the question about the main computer was declined or couldn't be shown. Run `ck callosum hub set self` later.";
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["hub_step"],
        json!({"status":"failed","message":message})
    );
    assert!(text(&output.stderr).contains(message));
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_makes_no_hub_of_a_computer_that_joins_others() {
    let (output, mut daemon) = upgrade_after(
        |root| {
            let path = root.join("installer-manifest.json");
            let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            manifest["mutations"].as_array_mut().unwrap().push(json!({
                "kind": "computer-answer", "path": root, "joins_others": true,
            }));
            fs::write(&path, manifest.to_string()).unwrap();
        },
        vec![read_no_hub()],
    )
    .await;
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("hub_step").is_none());
    assert!(!text(&output.stderr).contains("Main computer:"));
    daemon.assert_complete().await;
}

async fn upgrade_with_hub_steps(steps: Vec<ScriptedControlStep>) -> (Output, ScriptedDaemon) {
    upgrade_after(|_| {}, steps).await
}

/// An update of an installation that `prepare` changes first.
async fn upgrade_after(
    prepare: impl FnOnce(&Path),
    steps: Vec<ScriptedControlStep>,
) -> (Output, ScriptedDaemon) {
    let (mut fixture, index, root, config, before_config) = super::upgrade_backup::setup();
    prepare(&root);
    let daemon = ScriptedDaemon::start_sessions_before_update_checks(
        "upgrade-hub-step",
        vec![
            vec![vault_is_open()],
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

const CHANGES_UNDONE: &str = "Changes you made in these parts since the update are undone, too.\nPermissions you removed since then may count again, and new ones may be gone. Look at Permissions.";

const GOES_AWAY: &str =
    "What was saved after these copies were made won't be in CortexKit any more:";
const KEPT_AND_WAITING: &str = "The files that are replaced stay in a folder, which is named at the end.\nA message or job that was waiting then can be sent or run a second time.";

fn seed_update(
    root: &Path,
    id: &str,
    title: &str,
    at: u64,
    store_module: &str,
    stores: &[&str],
) -> Vec<PathBuf> {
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
                    module: store_module.into(),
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
    SetupFixture::write_runtime_definition_to(
        &new_runtime_definition(data.path(), &root),
        &root,
        false,
    );
    let root = root.canonicalize().unwrap();
    let old_paths = seed_update(
        &root,
        &older,
        "Updated Older Worker",
        at - 1000,
        "claustrum",
        &["old.db"],
    );
    let new_paths = seed_update(
        &root,
        &newer,
        "Updated Worker",
        at,
        "worker",
        &["a.db", "b.db"],
    );
    let offset = time.format("%:z");
    let store_line = |path: &Path, second: u8| {
        format!(
            "  {} (2024-01-02 12:34:{second} {offset})\n",
            ordinary(path)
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
    let kept = format!(
        "What the newer version of worker saved is still in this folder. Delete it when you don't need it any more: {}\n",
        ordinary(&root.join("windows").join(&newer).join("aside"))
    );
    let intent = if cfg!(windows) {
        "This interrupts running work."
    } else {
        "This interrupts running work, except in parts that can go on with it."
    };
    assert_eq!(text(&undone.stderr), format!("Waiting for you to verify it's you on this computer to undo the update.\nUndo the update of Worker and restart CortexKit? {intent}\n{GOES_AWAY}\n{new_store_lines}{KEPT_AND_WAITING}\n{CHANGES_UNDONE}\n"));
    assert_eq!(
        text(&undone.stdout),
        format!(
            "Undone: the update of Worker.\nData that is back as it was then:\n{new_store_lines}{CHANGES_UNDONE}\n{kept}"
        )
    );
    assert!(new_paths.iter().all(|path| !path.exists()));

    let undone = run(&["--json", "upgrade", "--undo"]);
    assert_exit(&undone, 0);
    // Only an update that puts an older vault back says this.
    assert!(text(&undone.stderr).ends_with(&format!(
        "{GOES_AWAY}\n{old_store_line}{KEPT_AND_WAITING}\nSign-ins renewed since then may need to be done again.\n{CHANGES_UNDONE}\n"
    )));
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
