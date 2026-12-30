use super::*;
use subc_control::{UpgradeCheckIndexState, UpgradeCheckReport, UpgradeCheckSchema};

const NOW: u64 = 1_000_000_000;
const FRESH: u64 = NOW - 1;
const STALE: u64 = NOW - 8 * 24 * 60 * 60 * 1000;
const REPORT_ARGS: &[&str] = &["--json", "upgrade", "--check", "--report"];

fn report_command(fixture: &UpgradeFixture, index: &SignedIndex) -> Command {
    let mut command = fixture.command(index, REPORT_ARGS);
    command
        .env("CK_TEST_UPGRADE_NOW_MS", NOW.to_string())
        .env("CK_TEST_NO_DESKTOP_SESSION", "1");
    command
}

fn parse_report(output: Output) -> UpgradeCheckReport {
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: UpgradeCheckReport = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(report.schema, UpgradeCheckSchema::V1);
    assert_eq!(report.checked_at_ms, NOW);
    report
}

fn run_report(command: &mut Command) -> UpgradeCheckReport {
    parse_report(command.output().unwrap())
}

fn reason<'a>(report: &'a UpgradeCheckReport, expected: &str, signed_at: Option<u64>) -> &'a str {
    assert_eq!(report.index.state, UpgradeCheckIndexState::Unavailable);
    assert_eq!(report.index.signed_at_ms, signed_at);
    assert!(report.updates.is_empty());
    assert!(report.held.is_empty());
    assert_eq!(report.plan_digest, None);
    let reason = report.index.reason.as_ref().unwrap();
    assert_eq!(reason.code, expected);
    assert!(!reason.message.is_empty());
    &reason.message
}

fn fixture_data(fixture: &UpgradeFixture) -> PathBuf {
    fixture.home.join(".local/share/cortexkit")
}

fn dated_index(base: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
    let (mut value, assets) = current_upgrade_index(base);
    value["generated_at_ms"] = json!(FRESH);
    (value, assets)
}

#[test]
fn report_requires_check_and_json() {
    let fixture = UpgradeFixture::new("upgrade-report-flags");
    let index = serve_signed_index(dated_index);
    for args in [
        &["--json", "upgrade", "--report"][..],
        &["upgrade", "--check", "--report"],
        &["--json", "upgrade", "--dry-run", "--report"],
        &["--json", "upgrade", "--undo", "--report"],
    ] {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(text(&output.stderr).contains("--report"), "{output:?}");
    }
    assert!(index.requests.lock().unwrap().is_empty());
}

#[test]
fn report_unavailable_codes_do_not_depend_on_the_supervised_roster() {
    for (code, signed_at, requested) in [
        ("offline", None, Some("/missing.json")),
        ("index_stale", Some(STALE), Some("/index.json")),
        ("signature_invalid", None, Some("/index.json")),
        ("index_invalid", None, Some("/index.json")),
        ("release_incomplete", Some(FRESH), Some("/index.json")),
        ("discovery_failed", None, None),
        ("check_refused", None, None),
    ] {
        let fixture = UpgradeFixture::new(code);
        let manifest = fixture_data(&fixture).join("installer-manifest.json");
        match code {
            "discovery_failed" => fs::write(&manifest, "not JSON").unwrap(),
            "check_refused" => {
                // Leave no installed or unowned destinations, not even a stale manifest.
                fs::remove_dir_all(fixture_data(&fixture)).unwrap();
            }
            _ => {}
        }
        let index = serve_signed_index(|base| {
            let (mut value, assets) = dated_index(base);
            match code {
                "index_stale" => value["generated_at_ms"] = json!(STALE),
                "index_invalid" => value["components"] = json!(false),
                "release_incomplete" => value["components"]["aft"]["assets"] = json!({}),
                _ => {}
            }
            (value, assets)
        });
        let mut reports = Vec::new();
        for modules in ["", "aft,claustrum"] {
            let mut command = report_command(&fixture, &index);
            command.env("CK_TEST_SETUP_MODULES", modules);
            if code == "offline" {
                command.env(
                    "CK_RELEASE_INDEX_URL",
                    index.url.replace("index.json", "missing.json"),
                );
            }
            if code == "signature_invalid" {
                let wrong_key = SigningKey::from_bytes(&[0x97; 32]).verifying_key();
                command.env(
                    "CK_TEST_RELEASE_INDEX_PUBKEY",
                    base64::engine::general_purpose::STANDARD.encode(wrong_key),
                );
            }
            let report = run_report(&mut command);
            let message = reason(&report, code, signed_at);
            assert_eq!(report.app.is_none(), code == "discovery_failed");
            assert!(report.unmanaged.is_empty());
            if code == "check_refused" {
                assert!(
                    message.starts_with("No CortexKit programs installed by ck setup were found."),
                    "{message}"
                );
            }
            if code == "release_incomplete" {
                assert!(message.contains("ck-aft"), "{message}");
            }
            let requests = std::mem::take(&mut *index.requests.lock().unwrap());
            assert_eq!(
                requests,
                requested.into_iter().collect::<Vec<_>>(),
                "{code}"
            );
            reports.push(report);
        }
        assert_eq!(reports[0], reports[1], "{code}");
        if requested.is_none() {
            assert!(
                !fixture._root.join("update-metadata.json").exists(),
                "{code}"
            );
        }
    }
}

#[test]
fn late_index_becomes_offline_without_retry() {
    let delay = subc_core::setup::TARGET_CHECK_BUDGET + Duration::from_secs(1);
    let fixture = UpgradeFixture::new("upgrade-report-late-index");
    let index = serve_signed_index_after(delay, dated_index);
    let report = run_report(&mut report_command(&fixture, &index));
    reason(&report, "offline", None);
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
    assert!(!fixture._root.join("update-metadata.json").exists());
}

fn add_placements(fixture: &UpgradeFixture, additions: impl IntoIterator<Item = Value>) {
    let path = fixture_data(fixture).join("installer-manifest.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    document["mutations"]
        .as_array_mut()
        .unwrap()
        .extend(additions);
    fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
}

#[test]
fn report_keeps_eligible_rows_and_held_components_without_touching_the_install() {
    let fixture = UpgradeFixture::new("upgrade-report-rows");
    let data = fixture_data(&fixture);
    let bin = data.join("bin");
    add_placements(&fixture, ["ck-basal", "ck-basal-worker"].map(|binary| {
        let path = bin.join(platform_binary(binary));
        fs::write(&path, binary).unwrap();
        json!({"kind":"binary-placement", "path":path, "version":"1.0.0", "archive_sha256":"00".repeat(32)})
    }));
    let index = serve_signed_index(|base| {
        let (mut value, assets) = dated_index(base);
        let target = host_target();
        let aft = &mut value["components"]["aft"];
        aft["version"] = Value::Null;
        aft["assets"][&target]["ck-aft"] =
            fixture_asset(format!("{base}/aft.zip"), "aa".repeat(32), 1, None);
        value["components"]["claustrum"]["version"] = json!("0.9.0");
        value["components"]["claustrum"]["assets"][&target]["ck-claustrum"]["sha256"] =
            json!("bb".repeat(32));
        value["components"]["core"]["version"] = json!("0.17.11");
        value["components"]["core"]["assets"][&target]["ck"]["sha256"] = json!("cc".repeat(32));
        value["components"]["basal"] = index_component(
            "v2.0.0",
            Some("2.0.0"),
            &target,
            ["ck-basal", "ck-basal-worker"].map(|binary| {
                (
                    binary,
                    fixture_asset(
                        format!("{base}/{binary}.zip"),
                        "dd".repeat(32),
                        1,
                        Some("2.0.0"),
                    ),
                )
            }),
        );
        (value, assets)
    });
    let manifest = data.join("installer-manifest.json");
    let before = fs::read(&manifest).unwrap();
    let claustrum = bin.join(platform_binary("ck-claustrum"));
    let binary = fs::read(&claustrum).unwrap();
    let cache_parent = data.join("not-a-directory");
    fs::write(&cache_parent, "leave this file alone").unwrap();
    let report = run_report(
        report_command(&fixture, &index)
            .env("CK_TEST_DAEMON_UNREACHABLE", "daemon stopped")
            .env("CK_TEST_AUTH_VERSION", "version unknown")
            .env("CK_TEST_BASAL_WORKER_VERSION", "version unknown")
            .env("CK_UPDATE_CACHE_PATH", cache_parent.join("metadata.json")),
    );
    assert_eq!(report.index.state, UpgradeCheckIndexState::Ok);
    assert_eq!(report.index.signed_at_ms, Some(FRESH));
    assert_eq!(report.index.reason, None);
    assert_eq!(
        report
            .updates
            .iter()
            .map(|row| (
                row.id.as_str(),
                row.from.as_deref(),
                row.to.as_str(),
                row.finish.as_str(),
                &row.notes_url
            ))
            .collect::<Vec<_>>(),
        [
            ("aft", None, "v0.55.2", "module_restart", &None),
            (
                "claustrum",
                Some(VAULT_VERSION),
                "0.9.0",
                "module_restart",
                &None
            ),
            ("core", Some("0.17.9"), "0.17.11", "service_restart", &None),
        ]
    );
    assert_eq!(
        report
            .held
            .iter()
            .map(|held| (held.id.as_str(), held.code.as_str()))
            .collect::<Vec<_>>(),
        [
            ("basal", "version_unknown"),
            ("claustrum", "version_unknown"),
        ]
    );
    let preimage = format!(
        concat!(
            r#"{{"rows":["#,
            r#"{{"finish":"module_restart","from":null,"id":"aft","targets":[{{"label":"ck-aft","sha256":"{}"}}],"to":"v0.55.2"}},"#,
            r#"{{"finish":"module_restart","from":"{}","id":"claustrum","targets":[{{"label":"ck-claustrum","sha256":"{}"}}],"to":"0.9.0"}},"#,
            r#"{{"finish":"service_restart","from":"0.17.9","id":"core","targets":[{{"label":"ck","sha256":"{}"}}],"to":"0.17.11"}}],"schema":"ck.upgrade.plan/v2"}}"#,
        ),
        "aa".repeat(32),
        VAULT_VERSION,
        "bb".repeat(32),
        "cc".repeat(32)
    );
    assert_eq!(
        report.plan_digest.as_deref(),
        Some(sha256_hex(preimage.as_bytes()).as_str())
    );
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
    assert_eq!(fs::read(&manifest).unwrap(), before);
    assert_eq!(fs::read(&claustrum).unwrap(), binary);
    assert_eq!(
        fs::read_to_string(cache_parent).unwrap(),
        "leave this file alone"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn current_desktop_is_reported_as_installed_not_as_an_update() {
    let fixture = UpgradeFixture::new("upgrade-report-desktop-repair");
    let app_id = cortexkit_release_index::linux::LINUX_APP_ID;
    let executable = fixture_data(&fixture)
        .join("apps")
        .join(app_id)
        .join(app_id);
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::write(&executable, "desktop").unwrap();
    add_placements(
        &fixture,
        [
            json!({"kind":"binary-placement", "path":executable, "version":"1.2.3", "archive_sha256":"ef".repeat(32)}),
        ],
    );
    let index = serve_signed_index(|base| {
        let (mut value, assets) = dated_index(base);
        value["components"]["alfonso-desktop"] = index_component(
            "v1.2.3",
            Some("1.2.3"),
            &host_target(),
            [(
                "alfonso-desktop",
                fixture_asset(format!("{base}/desktop.zip"), "ef".repeat(32), 1, None),
            )],
        );
        (value, assets)
    });
    let report = run_report(&mut report_command(&fixture, &index));
    assert_eq!(report.index.state, UpgradeCheckIndexState::Ok);
    assert!(report.updates.is_empty(), "{report:?}");
    assert!(report.plan_digest.is_some());
    let app = report.app.as_ref().unwrap();
    assert_eq!(app.installed.as_deref(), Some("1.2.3"));
    assert_eq!(app.staged, None);
    assert!(!app.restart_needed);
    assert!(report.unmanaged.is_empty());
    let offline = run_report(report_command(&fixture, &index).env(
        "CK_RELEASE_INDEX_URL",
        index.url.replace("index.json", "missing.json"),
    ));
    reason(&offline, "offline", None);
    assert_eq!(offline.app, report.app);
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/missing.json"]
    );
}

#[test]
fn report_observes_only_inventory_destinations_without_executing_them() {
    let fixture = UpgradeFixture::new("upgrade-report-unmanaged");
    let daemon_bin = fixture_data(&fixture).join("bin");
    let module_bin = fixture._root.join("module-bin");
    fs::create_dir(&module_bin).unwrap();
    let aft = platform_binary("ck-aft");
    let moved_aft = module_bin.join(&aft);
    fs::rename(daemon_bin.join(&aft), &moved_aft).unwrap();
    fs::write(daemon_bin.join(platform_binary("ck-striatum")), "outside").unwrap();
    fs::write(module_bin.join(platform_binary("ck-engram")), "outside").unwrap();

    let data_home = fixture._root.join("alternate-data");
    let data = data_home.join("cortexkit");
    let bin = data.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(
        &fs::read(fixture_data(&fixture).join("installer-manifest.json")).unwrap(),
    )
    .unwrap();
    let aft_row = inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| Path::new(row["path"].as_str().unwrap()).ends_with(&aft))
        .unwrap();
    aft_row["path"] = json!(moved_aft);
    fs::write(&manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();

    let uninstalled = bin.join(platform_binary("ck-fusiform"));
    write_executable(
        &uninstalled,
        "#!/bin/sh\nprintf ran > \"$0.ran\"\necho 'ck-fusiform 1.0.0'\n",
    );
    fs::create_dir(bin.join(platform_binary("ck-models"))).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("missing", bin.join("ck-astrocyte")).unwrap();

    let index = serve_signed_index(dated_index);
    let mut command = report_command(&fixture, &index);
    command
        .env("XDG_DATA_HOME", &data_home)
        .env("LOCALAPPDATA", &data_home)
        .env(
            "CK_RELEASE_INDEX_URL",
            index.url.replace("index.json", "missing.json"),
        );
    let report = run_report(&mut command);
    reason(&report, "offline", None);
    assert_eq!(
        report
            .unmanaged
            .iter()
            .map(|program| (program.id.as_str(), program.name.as_str(), &program.version))
            .collect::<Vec<_>>(),
        [
            #[cfg(unix)]
            ("ck-astrocyte", "Spending Tracker", &None),
            ("ck-fusiform", "Model Catalog", &None),
            ("ck-models", "Model Catalog", &None),
        ]
    );
    assert_eq!(
        std::mem::take(&mut *index.requests.lock().unwrap()),
        ["/missing.json"]
    );

    fs::write(manifest, "not JSON").unwrap();
    let report = run_report(&mut command);
    reason(&report, "discovery_failed", None);
    assert!(report.app.is_none());
    assert!(report.unmanaged.is_empty());
    assert!(index.requests.lock().unwrap().is_empty());
    assert!(!bin.join("ck-fusiform.ran").exists());
}

#[test]
fn report_lists_an_unowned_companion_once_and_gate_only_ck_only_in_the_message() {
    let fixture = UpgradeFixture::new("upgrade-report-unowned-companion");
    let data = fixture_data(&fixture);
    let bin = data.join("bin");
    let index = serve_signed_index(dated_index);
    // Drop ownership of the installed vault's companion, not its module.
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let auth = platform_binary("ck-auth");
    inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|row| !Path::new(row["path"].as_str().unwrap()).ends_with(&auth));
    fs::write(&manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
    let ck = platform_binary("ck");
    fs::write(bin.join(&ck), "another unowned program").unwrap();
    let report = run_report(&mut report_command(&fixture, &index));
    let message = reason(&report, "check_refused", None);
    assert!(
        message.contains(&format!("bin{}{ck}", std::path::MAIN_SEPARATOR)),
        "{message}"
    );
    assert!(message.contains(&auth), "{message}");
    assert_eq!(
        report
            .unmanaged
            .iter()
            .map(|program| program.id.as_str())
            .collect::<Vec<_>>(),
        ["ck-auth"]
    );
    assert!(index.requests.lock().unwrap().is_empty());
}

#[test]
fn report_does_not_recover_or_print_a_pending_install_journal() {
    use std::io::Write;

    let fixture = UpgradeFixture::new("upgrade-report-pending-journal");
    let journal = fixture_data(&fixture).join("installer.journal");
    let pending = b"{\"record\":\"begin\",\"version\":1,\"id\":\"abc-def\"}\n";
    create_private_journal(&journal).write_all(pending).unwrap();
    let index = serve_signed_index(current_upgrade_index);
    let report = run_report(&mut report_command(&fixture, &index));
    // The journal has no update behind it, so setup left it.
    let message = reason(&report, "recovery_needed", None);
    assert!(message.starts_with("Setup was cut off"), "{message}");
    assert!(index.requests.lock().unwrap().is_empty());
    assert_eq!(fs::read(&journal).unwrap(), pending);

    let plain = fixture
        .command(&index, &["upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&plain, 1);
    assert!(text(&plain.stdout).contains(message), "{plain:?}");

    let json = fixture
        .command(&index, &["--json", "upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&json, 1);
    let output: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(output["error"]["code"], "recovery_needed");
    assert_eq!(output["error"]["sentence"], message);
    assert!(output.get("updates").is_none(), "{output}");
    assert!(index.requests.lock().unwrap().is_empty());
    assert_eq!(fs::read(&journal).unwrap(), pending);
}

fn implicit_command(fixture: &UpgradeFixture, index: &SignedIndex, args: &[&str]) -> Command {
    let mut command = ck_command();
    command.args(args).env_remove("SUBC_CONNECTION_FILE");
    for (name, value) in fixture.command(index, &[]).get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_reaches_the_catalog_and_roster_without_warning_on_a_stale_connection() {
    let fixture = UpgradeFixture::new("upgrade-report-stale-connection");
    let runtime = fixture._root.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let name = subc_transport::connection_file::CONNECTION_FILE_NAME;
    fs::copy(&fixture.connection_file, runtime.join(name)).unwrap();

    let catalog = || ScriptedControlStep {
        expected: ClientControlRequest::CatalogList { module_id: None },
        action: ScriptedControlAction::Reply(Box::new(ClientControlResponse::CatalogList {
            generation: 1,
            modules: vec![serde_json::from_value(
                json!({"module_id":"aft", "module_version":"0.55.0", "roles":[], "control_ops":[]}),
            )
            .unwrap()],
            subc_ops: Vec::new(),
        })),
    };
    let mut daemon = ScriptedDaemon::start_sessions(
        "upgrade-report-connection",
        vec![
            vec![catalog()],
            vec![ScriptedControlStep {
                expected: ClientControlRequest::SupervisorList {},
                action: ScriptedControlAction::Reply(Box::new(
                    ClientControlResponse::SupervisorList {
                        generation: 1,
                        modules: vec![scripted_supervisor_entry("aft", Some(0))],
                        daemon: None,
                        agent_commands: None,
                    },
                )),
            }],
            vec![catalog()],
        ],
    )
    .await;
    let installed = fixture_data(&fixture).join("run");
    fs::create_dir(&installed).unwrap();
    fs::copy(&daemon.connection_file_path, installed.join(name)).unwrap();

    let index = serve_signed_index(|base| {
        let (mut value, assets) = current_upgrade_index(base);
        value["components"]["aft"]["assets"][host_target()]["ck-aft"]["sha256"] =
            json!("dd".repeat(32));
        (value, assets)
    });
    let report = run_report(
        implicit_command(&fixture, &index, REPORT_ARGS)
            .env("CK_TEST_UPGRADE_NOW_MS", NOW.to_string())
            .env_remove("CK_TEST_SETUP_MODULES")
            .env("CK_TEST_NO_DESKTOP_SESSION", "1"),
    );
    assert_eq!(report.updates.len(), 1);
    assert_eq!(report.updates[0].id, "aft");
    assert_eq!(report.updates[0].from.as_deref(), Some("0.55.0"));
    let legacy = implicit_command(&fixture, &index, &["--json", "upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&legacy, 0);
    assert!(
        text(&legacy.stderr).contains("warning: skipped stale connection file"),
        "{legacy:?}"
    );
    daemon.assert_complete().await;
}

fn kept_lists(fixture: &UpgradeFixture) -> PathBuf {
    fixture_data(fixture).join("release-index")
}

/// An install as `ck` 0.24.99 leaves it: a manifest with rows, no kept list,
/// and a folder that only its owner can open.
fn install_without_list(name: &str) -> UpgradeFixture {
    let fixture = UpgradeFixture::new(name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(fixture_data(&fixture), fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(!kept_lists(&fixture).exists());
    fixture
}

/// Only the check that the service runs keeps a list, and only the first one.
/// `ck upgrade --check` is what a person types.
#[test]
fn only_the_report_keeps_a_list_and_only_the_first() {
    use cortexkit_release_index::kept;

    let fixture = install_without_list("upgrade-report-first-list");
    let manifest = fixture_data(&fixture).join("installer-manifest.json");
    let receipts = fs::read(&manifest).unwrap();
    let current = serve_signed_index(current_upgrade_index);
    for args in [
        &["upgrade", "--check"][..],
        &["--json", "upgrade", "--check"],
    ] {
        let output = fixture.command(&current, args).output().unwrap();
        assert_exit(&output, 0);
        assert!(!kept_lists(&fixture).exists(), "{args:?}");
    }

    let index = serve_signed_index(dated_index);
    let report = run_report(&mut report_command(&fixture, &index));
    assert_eq!(report.index.state, UpgradeCheckIndexState::Ok);
    let root = kept_lists(&fixture);
    let generation = kept::current_generation(&root).unwrap();
    let folder = root.join(&generation);
    assert_eq!(fs::read(folder.join("index.json")).unwrap(), index.body);
    assert_eq!(
        fs::read_to_string(folder.join("index.json.sig")).unwrap(),
        index.signature
    );
    assert_eq!(fs::read(&manifest).unwrap(), receipts);

    // A newer list doesn't replace it. Only an upgrade does that.
    let newer = serve_signed_index(|base| {
        let (mut value, assets) = dated_index(base);
        value["generated_at_ms"] = json!(NOW);
        (value, assets)
    });
    let report = run_report(&mut report_command(&fixture, &newer));
    assert_eq!(report.index.signed_at_ms, Some(NOW));
    assert_eq!(kept::current_generation(&root).unwrap(), generation);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
}

/// What the report can't keep doesn't change the report.
#[test]
fn upgrade_check_repairs_a_damaged_list_but_rejects_an_older_signed_list() {
    use cortexkit_release_index::kept;

    let fixture = install_without_list("upgrade-check-damaged-list");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let signed = |time| {
        serve_signed_index(move |base| {
            let (mut value, assets) = current_upgrade_index(base);
            value["generated_at_ms"] = json!(time);
            (value, assets)
        })
    };
    let older = signed(now - 2);
    let retained = signed(now - 1);
    let current = signed(now);
    assert_eq!(
        run_report(&mut report_command(&fixture, &current))
            .index
            .state,
        UpgradeCheckIndexState::Ok
    );
    let root = kept_lists(&fixture);
    kept::stage_generation(&root, &retained.body, &retained.signature).unwrap();
    let generation = kept::current_generation(&root).unwrap();
    fs::write(root.join(&generation).join("index.json"), b"damaged").unwrap();
    let check = |index| {
        fixture
            .command(index, &["upgrade", "--check"])
            .output()
            .unwrap()
    };
    let refused = check(&older);
    assert_exit(&refused, 1);
    assert!(text(&refused.stderr).contains("older than a verified kept list"));
    assert_eq!(kept::current_generation(&root).unwrap(), generation);

    assert_exit(&check(&retained), 0);
    let repaired = kept::current_generation(&root).unwrap();
    assert_ne!(repaired, generation);
    assert_eq!(
        fs::read(root.join(repaired).join("index.json")).unwrap(),
        retained.body
    );
}

#[test]
fn a_list_that_cannot_be_kept_does_not_fail_the_report() {
    let fixture = install_without_list("upgrade-report-list-fails");
    let index = serve_signed_index(dated_index);
    fs::write(kept_lists(&fixture), "in the way").unwrap();
    let blocked = run_report(&mut report_command(&fixture, &index));
    assert_eq!(blocked.index.state, UpgradeCheckIndexState::Ok);
    assert_eq!(fs::read(kept_lists(&fixture)).unwrap(), b"in the way");
    fs::remove_file(kept_lists(&fixture)).unwrap();

    // Somebody else installs at this moment.
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(fixture_data(&fixture).join("installer.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let busy = run_report(&mut report_command(&fixture, &index));
    assert_eq!(busy, blocked);
    assert!(!kept_lists(&fixture).exists());
    lock.unlock().unwrap();
    assert_eq!(run_report(&mut report_command(&fixture, &index)), blocked);
    assert!(kept_lists(&fixture).exists());
}

/// CortexKit 0.24.99 kept no release list, and its own `ck` runs the update to
/// this version. The modules that the new service then starts are recognised as
/// soon as its check for updates has kept the first list.
#[cfg(unix)]
#[test]
fn modules_started_before_the_first_list_are_recognized_after_the_services_check() {
    // The fixture serves the module's own bytes as the released program.
    let module = Path::new(env!("CARGO_BIN_EXE_channel-module-rs"));
    let state = unique_temp_dir("ck-first-list");
    let index = serve_signed_index(|base| {
        let (mut value, assets) = dated_index(base);
        for (component, binary) in [("aft", "ck-aft"), ("claustrum", "ck-claustrum")] {
            value["components"][component]["assets"][host_target()][binary]["executable_sha256"] =
                json!(sha256_hex(&fs::read(module).unwrap()));
        }
        (value, assets)
    });
    let modules = [("aft", "ck-aft"), ("claustrum", "ck-claustrum")].map(|(id, binary)| {
        let folder = state.path().join(id);
        fs::create_dir_all(&folder).unwrap();
        let program = folder.join(binary);
        common::copy_executable(module, &program);
        let entry = json!({
            "program": program,
            "enabled": true,
            "registration_channel": true,
            "health": {"cadence_ms": 100},
            "env": {
                "CHANNEL_MODULE_ROOT": folder,
                "CHANNEL_MODULE_UPGRADE_FIXTURE": "own-code",
            },
        });
        (id, entry)
    });
    let daemon = common::kit::Kit::boot_with_config_gate_and_env(
        "ck-first-list",
        &modules,
        &[("CK_TEST_RELEASE_INDEX_PUBKEY", &index.public_key)],
    );
    // The installed files of the service's own computer, as the old `ck` left
    // them: a manifest with rows, and no kept list.
    let mut installed = install_without_list("ck-first-list-install");
    installed.connection_file = daemon.connection();
    let data = daemon.data_home().join("cortexkit");
    fs::copy(
        fixture_data(&installed).join("installer-manifest.json"),
        data.join("installer-manifest.json"),
    )
    .unwrap();
    assert!(!data.join("release-index").exists());

    let catalog = || -> Value {
        let output = daemon.ck(&["--json", "catalog"]);
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    };
    let marks = |catalog: &Value| -> Vec<(Value, Value)> {
        let rows = catalog.as_array().cloned().unwrap_or_default();
        ["aft", "claustrum"]
            .into_iter()
            .filter_map(|id| rows.iter().find(|row| row["module_id"] == id))
            .filter(|row| row["state"] == "running" && row["ready"] == true)
            .map(|row| (row["first_party"].clone(), row["spawn"].clone()))
            .collect()
    };
    let wait = |expected: bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let catalog = catalog();
            let marks = marks(&catalog);
            if marks.len() == 2 && marks.iter().all(|(mark, _)| *mark == json!(expected)) {
                return marks;
            }
            assert!(std::time::Instant::now() < deadline, "{catalog:#}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let before = wait(false);

    let mut check = report_command(&installed, &index);
    check
        .env("XDG_DATA_HOME", daemon.data_home())
        .env("LOCALAPPDATA", daemon.data_home());
    let report = run_report(&mut check);
    assert_eq!(report.index.state, UpgradeCheckIndexState::Ok, "{report:?}");
    let kept = data.join("release-index");
    let generation = cortexkit_release_index::kept::current_generation(&kept).unwrap();
    assert_eq!(
        fs::read(kept.join(generation).join("index.json")).unwrap(),
        index.body
    );

    let after = wait(true);
    let spawns = |marks: &[(Value, Value)]| -> Vec<Value> {
        marks.iter().map(|(_, spawn)| spawn.clone()).collect()
    };
    assert_eq!(spawns(&before), spawns(&after), "nothing was restarted");
}
