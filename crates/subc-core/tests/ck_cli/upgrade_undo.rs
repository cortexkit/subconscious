use super::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeSet;
use subc_core::window::update::{ChangeAction, ChangeState, UpdateMetadata};

#[cfg(unix)]
pub(super) const STORE_PROGRAM: &str = "ck-mc";
#[cfg(windows)]
pub(super) const STORE_PROGRAM: &str = "ck-auth";
#[cfg(unix)]
pub(super) const STORE_MODULE: &str = "magic-context";
#[cfg(windows)]
pub(super) const STORE_MODULE: &str = "claustrum";
pub(super) const COMPANION: &str = "ck-script-runner-python";
pub(super) const NOW: u64 = 1_704_067_200_000;
const NOTICES: &str = "THIRD-PARTY-NOTICES.md";
const OLD_NOTICE: &str = "License text for the original program.";
const NEW_NOTICE: &str = "License text for the replacement program.";
const COMPANION_NOTICE: &str = "License text for the new companion.";

pub(super) fn install_root(fixture: &UpgradeFixture) -> PathBuf {
    // Join cortexkit to the data home just as setup does. The Windows task
    // XML preserves this spelling when it writes the daemon command.
    fixture.home.join(".local/share").join("cortexkit")
}

pub(super) fn command(fixture: &UpgradeFixture, index: &SignedIndex, args: &[&str]) -> Command {
    let template = fixture.command(index, args);
    let mut command = Command::new(
        install_root(fixture)
            .join("bin")
            .join(platform_binary("ck")),
    );
    command.args(template.get_args());
    for (key, value) in template.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    command
        .env("CK_TEST_UPGRADE_FREE_BYTES", (10_u64 << 30).to_string())
        .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
        .env("CK_TEST_UPGRADE_NOW_MS", NOW.to_string())
        .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
        // Service-manager jobs use fixed names outside the fixture's XDG
        // directories. Keep the stack lock and definition check, not the job.
        .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1");
    command
}

pub(super) fn release(
    base: &str,
    upgraded: bool,
    with_notice: bool,
) -> (Value, BTreeMap<String, Vec<u8>>) {
    let mut release = current_upgrade_index(base);
    // Setup installed the CortexKit account program, so upgrade needs its release.
    release.0["components"]["account"] =
        account_fixture_release(base, &mut release.1, &host_target());
    let stores = json!({"state.sqlite": if upgraded { 2 } else { 1 }});
    let notice = if upgraded { NEW_NOTICE } else { OLD_NOTICE };
    #[cfg(unix)]
    {
        let version = if upgraded {
            "ck-mc-alpha.93d7abc1"
        } else {
            "ck-mc-alpha.22464bf2"
        };
        let mc = format!("#!/bin/sh\nif [ \"$1\" = open-store ]; then exec 3< \"$2\"; exit $?; fi\nif [ \"$#\" -eq 0 ] && [ -n \"$FAKE_AFT_PID_PATH\" ]; then echo $$ > \"$FAKE_AFT_PID_PATH\"; fi\necho 'ck-mc {version}'\n");
        let mut files = vec![(STORE_PROGRAM, mc.as_bytes())];
        if with_notice {
            files.push((NOTICES, notice.as_bytes()));
        }
        let archive = stored_zip(&files);
        release.0["components"]["mc"] = index_component(
            version,
            None,
            &host_target(),
            [(
                STORE_PROGRAM,
                fixture_asset(
                    format!("{base}/mc.zip"),
                    sha256_hex(&archive),
                    archive.len() as u64,
                    Some(version),
                ),
            )],
        );
        release.0["components"]["mc"]["stores"] = stores;
        release.1.insert("/mc.zip".into(), archive);
    }
    #[cfg(windows)]
    {
        // Setup does not offer magic-context on Windows. Replace a companion
        // of the installed vault instead so the test still exercises a signed
        // artifact and its owning module's store format change.
        let auth = tagged_vault_fixture("undo-auth-upgrade");
        let program = platform_binary(STORE_PROGRAM);
        let mut files = vec![(program.as_str(), auth.as_slice())];
        if with_notice {
            files.push((NOTICES, notice.as_bytes()));
        }
        let archive = stored_zip(&files);
        let vault = &mut release.0["components"][STORE_MODULE];
        vault["assets"][host_target()][STORE_PROGRAM] = fixture_asset(
            format!("{base}/auth.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some(VAULT_VERSION),
        );
        vault["stores"] = stores;
        release.1.insert("/auth.zip".into(), archive);
    }
    let core = release.0["components"]["core"]["assets"][host_target()]
        .as_object_mut()
        .unwrap();
    if upgraded {
        #[cfg(unix)]
        let companion = b"#!/bin/sh\necho 'ck-script-runner-python 0.1.0'\n".to_vec();
        #[cfg(windows)]
        let companion = tagged_vault_fixture("python-runner");
        let archive = stored_zip(&[
            (&platform_binary(COMPANION), &companion),
            (NOTICES, COMPANION_NOTICE.as_bytes()),
        ]);
        core.insert(
            COMPANION.into(),
            fixture_asset(
                format!("{base}/python.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                None,
            ),
        );
        release.1.insert("/python.zip".into(), archive);
    }
    release
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Artifact {
    Bytes(Vec<u8>),
    Symlink(PathBuf),
}

fn artifact(path: &Path) -> Artifact {
    if fs::symlink_metadata(path).unwrap().is_symlink() {
        Artifact::Symlink(fs::read_link(path).unwrap())
    } else {
        Artifact::Bytes(fs::read(path).unwrap())
    }
}

pub(super) fn installation(
    fixture: &UpgradeFixture,
    root: &Path,
    db: Option<&Path>,
) -> BTreeMap<PathBuf, Artifact> {
    let mut excluded = vec![
        root.join("windows"),        // Persistent update records and their copies.
        root.join("installer.lock"), // Installer coordination, not installed state.
        root.join("stack.lock"),     // Stack coordination, not installed state.
        root.join("stack-stopped"),  // The service manager could not restart the stack.
        root.join("updates"),        // What each update said while it ran.
        root.join("setup"),          // Setup's log, which only Windows keeps here.
        root.join("nats"),           // Bus trust written by ck-bus install-apply.
        root.join("claustrum"),      // The vault owns this data.
        root.join("run"),            // The daemon owns runtime state.
    ];
    if let Some(db) = db {
        // SQLite is checked separately, including all three sidecar files.
        excluded.push(db.to_owned());
        excluded.extend(
            ["sqlite-wal", "sqlite-shm", "sqlite-journal"].map(|suffix| db.with_extension(suffix)),
        );
    }
    fn walk(path: &Path, excluded: &[PathBuf], tree: &mut BTreeMap<PathBuf, Artifact>) {
        if excluded.iter().any(|name| name == path) {
            return;
        }
        let metadata = fs::symlink_metadata(path).unwrap();
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(&entry.unwrap().path(), excluded, tree);
            }
        } else {
            tree.insert(path.to_owned(), artifact(path));
        }
    }
    let mut tree = BTreeMap::new();
    walk(root, &excluded, &mut tree);
    walk(&fixture.home.join(".config"), &excluded, &mut tree);
    walk(&runtime_definition(&fixture.home), &excluded, &mut tree);
    tree
}

fn update_directories(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root.join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect()
}

fn report(output: &Output, action: &str) -> Value {
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", text(&output.stdout)));
    assert_eq!(report["schema"], "ck.upgrade.undo/v1");
    assert_eq!(report["action"], action);
    report
}

fn contents(connection: &Connection) -> (Vec<String>, Vec<(i64, String)>) {
    let schema = connection
        .prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let rows = connection
        .prepare("SELECT id, value FROM notes ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    (schema, rows)
}

#[test]
fn upgrade_undo_restores_a_signed_update_and_leaves_the_rest_of_the_install_unchanged() {
    signed_upgrade_round_trip(false, true, false);
}

#[cfg(unix)]
#[test]
fn motor_is_silent_when_absent_and_its_update_can_be_undone() {
    const CORE: &str = "0.25.66";
    let (fixture, root) = undoable_installation();
    write_fixture_daemon(&root.join("bin"), CORE);
    let motor = root.join("bin/ck-motor");
    let config_file = fixture.home.join(".config/cortexkit/subc.jsonc");
    let program = |version| format!("#!/bin/sh\necho 'ck-motor {version}'\n");
    let list = |version| {
        serve_signed_index(move |base| {
            let (mut index, mut archives) = current_upgrade_index(base);
            let core = &mut index["components"]["core"];
            core["version"] = json!(CORE);
            core["release"] = json!(format!("subc-core-v{CORE}"));
            for name in ["ck-subc", "ck"] {
                core["assets"][host_target()][name]["reports"] = json!(CORE);
            }
            index["components"]["account"] =
                account_fixture_release(base, &mut archives, &host_target());
            let body = program(version);
            let archive = stored_zip(&[("ck-motor", body.as_bytes())]);
            index["components"]["motor"] = index_component(
                &format!("v{version}"),
                Some(version),
                &host_target(),
                [(
                    "ck-motor",
                    fixture_asset(
                        format!("{base}/motor.zip"),
                        sha256_hex(&archive),
                        archive.len() as u64,
                        Some(version),
                    ),
                )],
            );
            index["components"]["motor"]["requires_core"] = json!("0.25.37");
            index["components"]["motor"]["stores"] = json!({});
            index["components"]["motor"]["restore"] =
                json!({"how": "nothing", "keep_settings": ["/worktree_roots"]});
            archives.insert("/motor.zip".into(), archive);
            (index, archives)
        })
    };
    let old = list("0.1.0");
    let new = list("0.1.1");

    let run = |index, args: &[&str]| {
        command(&fixture, index, args)
            .env("CK_TEST_CK_VERSION", CORE)
            .output()
            .unwrap()
    };
    let check = run(&new, &["upgrade", "--check"]);
    assert_exit(&check, 0);
    assert!(!text(&check.stdout).contains("motor"));
    let doctor = run(&new, &["doctor", "--json"]);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(!report["findings"].as_array().unwrap().iter().any(|row| {
        row["evidence"]["component"] == "motor"
            || row["evidence"]["binary"] == "ck-motor"
            || row["summary"]
                .as_str()
                .is_some_and(|line| line.contains("Remote Builds"))
    }));

    write_executable(&motor, &program("0.1.0"));
    let (_, mut config) = subc_jsonc::read_document(&config_file).unwrap();
    config["modules"]["motor"] = json!({"program": motor});
    fs::write(&config_file, subc_jsonc::to_string_pretty_sorted(&config)).unwrap();
    let setup = run(&old, &["setup", "motor"]);
    assert_exit(&setup, 0);
    assert_eq!(fs::read_to_string(&motor).unwrap(), program("0.1.0"));
    let (_, config) = subc_jsonc::read_document(&config_file).unwrap();
    assert_eq!(config["modules"]["motor"]["reserved"], true);

    let check = run(&new, &["upgrade", "--check"]);
    assert_exit(&check, 0);
    assert!(text(&check.stdout).contains("ck-motor 0.1.0 → 0.1.1"));
    assert_exit(&run(&new, &["upgrade", "--backup"]), 0);
    assert_eq!(fs::read_to_string(&motor).unwrap(), program("0.1.1"));
    assert_exit(&run(&new, &["upgrade", "--undo"]), 0);
    assert_eq!(fs::read_to_string(&motor).unwrap(), program("0.1.0"));
}

#[test]
fn upgrade_undo_resumes_a_signed_update_after_ck_exits_mid_restore() {
    signed_upgrade_round_trip(true, true, false);
}

#[test]
fn release_notices_upgrade_to_an_archive_without_notices_removes_stale_text() {
    signed_upgrade_round_trip(false, false, false);
}

#[cfg(unix)]
#[test]
fn upgrade_undo_restores_the_configured_off_program_and_store_without_starting_it() {
    signed_upgrade_round_trip(false, true, true);
}

/// An installation whose own `ck` and service definition the undo can restore.
pub(super) fn undoable_installation() -> (UpgradeFixture, PathBuf) {
    #[cfg(target_os = "macos")]
    let fixture = {
        // Setup sees its executable through /private/var, even when the temp
        // directory was created through /var. Use one spelling for the data
        // home, inventory paths and setup's adjacent ckni link.
        let scratch = TempDir::new("upgrade-undo-signed");
        let home = scratch.path().canonicalize().unwrap().join("home");
        UpgradeFixture::with_home(scratch, home)
    };
    #[cfg(not(target_os = "macos"))]
    let fixture = UpgradeFixture::new("upgrade-undo-signed");
    let root = install_root(&fixture);
    SetupFixture::write_runtime_definition_at(&fixture.home, &root, false);
    let manifest = root.join("installer-manifest.json");
    let ck = root.join("bin").join(platform_binary("ck"));
    common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &ck);
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"][0]["path"] = json!(ck);
    inventory["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "runtime-definition", "path": runtime_definition(&fixture.home),
    }));
    fs::write(&manifest, subc_jsonc::to_string_pretty_sorted(&inventory)).unwrap();
    (fixture, root)
}

/// An installation that can be updated with one program, and that has version
/// 1.2.3 of the desktop app. Returns the app's main program and its lock file.
pub(super) fn installation_with_app() -> (UpgradeFixture, PathBuf, PathBuf, PathBuf) {
    let (fixture, root) = undoable_installation();
    let companion = root.join("bin").join(platform_binary(COMPANION));
    fs::remove_file(&companion).unwrap();
    let home = fs::canonicalize(&fixture.home).unwrap();
    let home = if cfg!(target_os = "macos") {
        home
    } else {
        fixture.home.clone()
    };
    let (folder, lock) = if cfg!(target_os = "macos") {
        (
            home.join("Applications/Alfonso.app"),
            home.join("Library/Application Support/Alfonso/io.cortexkit.alfonso.desktop.lock"),
        )
    } else if cfg!(windows) {
        (
            home.join(".local/share").join("Programs").join("Alfonso"),
            home.join("roaming").join("Alfonso").join("running.lock"),
        )
    } else {
        (
            root.join("apps/alfonso-desktop"),
            home.join(".config/Alfonso/running.lock"),
        )
    };
    let main = folder.join(setup_desktop_app::programs()[0]);
    fs::create_dir_all(main.parent().unwrap()).unwrap();
    fs::write(&main, b"the installed app").unwrap();
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let manifest = root.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let rows = inventory["mutations"].as_array_mut().unwrap();
    rows.retain(|row| Path::new(row["path"].as_str().unwrap()) != companion);
    rows.push(json!({
        "kind": "managed-binary", "path": main, "component": setup_desktop_app::APP,
        "version": "1.2.3", "sha256": sha256_hex(b"the installed app"),
        "archive_sha256": "cd".repeat(32),
    }));
    fs::write(&manifest, subc_jsonc::to_string_pretty_sorted(&inventory)).unwrap();
    (fixture, root, main, lock)
}

/// The release that adds a program, with or without a new version of the app.
pub(super) fn release_with_app(app: bool) -> SignedIndex {
    serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        if app {
            let archive = setup_desktop_app::app_archive_of("1.3.0", None);
            setup_desktop_app::add_app_version(&mut document, &mut assets, base, &archive, "1.3.0");
        }
        (document, assets)
    })
}

#[cfg(target_os = "macos")]
#[test]
fn macos_undo_leaves_the_app_where_the_upgrade_put_it() {
    use std::os::unix::fs::MetadataExt;
    for moves in [true, false] {
        let (fixture, root, legacy_main, _) = installation_with_app();
        let legacy = legacy_main.ancestors().nth(3).unwrap();
        let folder = fixture
            ._root
            .path()
            .canonicalize()
            .unwrap()
            .join("Applications");
        fs::create_dir_all(&folder).unwrap();
        let system = folder.join("Alfonso.app");
        let system_main = system.join(setup_desktop_app::programs()[0]);
        let manifest = root.join("installer-manifest.json");
        let mut receipt: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        // A later upgrade starts with both the app and its receipt already at
        // the system location.
        if !moves {
            fs::rename(legacy, &system).unwrap();
            receipt["mutations"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["path"] == json!(legacy_main))
                .unwrap()["path"] = json!(system_main);
            fs::write(&manifest, subc_jsonc::to_string_pretty_sorted(&receipt)).unwrap();
        }
        let old_inode = fs::metadata(if moves { legacy } else { &system })
            .unwrap()
            .ino();
        let release = release_with_app(true);
        let run = |args: &[&str]| {
            command(&fixture, &release, args)
                .env("CK_TEST_MACOS_APPLICATIONS", &folder)
                .env(
                    "CK_TEST_MACOS_APP_REQUIREMENT",
                    "identifier \"io.cortexkit.alfonso.desktop\"",
                )
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        };
        assert_exit(&run(&["upgrade", "--backup"]), 0);
        assert!(!legacy.exists());
        assert_eq!(fs::metadata(&system).unwrap().ino(), old_inode);
        assert_ne!(fs::read(&system_main).unwrap(), b"the installed app");
        let updated = fs::read(&system_main).unwrap();
        assert_exit(&run(&["upgrade", "--undo"]), 0);
        // As on every system, an undo leaves the installed app alone.
        assert_eq!(fs::read(&system_main).unwrap(), updated);
        assert_eq!(fs::metadata(&system).unwrap().ino(), old_inode);
        assert!(!legacy_main.exists());
        let document: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        let owned: Vec<_> = document["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["component"] == setup_desktop_app::APP)
            .map(|row| row["path"].clone())
            .collect();
        assert_eq!(owned, [json!(system_main)]);
    }
}

fn undo_with_app(app_in_the_same_update: bool, place_app: bool) {
    let (fixture, root, main, lock) = installation_with_app();
    let companion = root.join("bin").join(platform_binary(COMPANION));
    let waiting = root.join("setup/app-next");
    // The app is open all the time.
    let held = fs::File::create(lock).unwrap();
    held.lock().unwrap();
    let run = |index: &SignedIndex, now: u64, args: &[&str]| {
        let output = command(&fixture, index, args)
            .env("APPDATA", fixture.home.join("roaming"))
            // The test's app is signed without a certificate.
            .env("CK_TEST_MACOS_APP_FLOOR", "1.0.0")
            .env(
                "CK_TEST_MACOS_APP_REQUIREMENT",
                "identifier \"io.cortexkit.alfonso.desktop\"",
            )
            .env("CK_TEST_UPGRADE_NOW_MS", now.to_string())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_exit(&output, 0);
        output
    };
    let json = |output: Output| serde_json::from_slice::<Value>(&output.stdout).unwrap();
    let first = release_with_app(app_in_the_same_update);
    run(&first, NOW, &["upgrade", "--backup"]);
    assert!(companion.is_file());
    assert_eq!(waiting.exists(), app_in_the_same_update);
    let undo = ["--json", "upgrade", "--undo"];

    let installed = if place_app {
        held.unlock().unwrap();
        let placed = json(run(&first, NOW + 1000, &["--json", "app", "place-waiting"]));
        assert_eq!(placed["state"], "placed", "{placed}");
        let bytes = fs::read(&main).unwrap();
        assert_ne!(bytes, b"the installed app");
        bytes
    } else {
        b"the installed app".to_vec()
    };

    if !app_in_the_same_update {
        // The next update brings only the app.
        let second = release_with_app(true);
        run(&second, NOW + 1000, &["upgrade", "--backup"]);
        assert!(waiting.exists());
        let list = json(run(
            &second,
            NOW + 2000,
            &["--json", "upgrade", "--undo", "--list"],
        ));
        assert_eq!(list["waiting_app"], "1.3.0");
        assert_eq!(list["updates"].as_array().unwrap().len(), 1);
        let undone = run(&second, NOW + 2000, &["upgrade", "--undo"]);
        assert_eq!(
            text(&undone.stdout),
            "Alfonso 1.3.0 won't be installed. Nothing else changed. The next update offers it again.\nTo undo the update before it, run ck upgrade --undo again.\n"
        );
        assert!(!waiting.exists());
        assert!(companion.is_file(), "the older update was undone as well");
    }

    let undone = json(run(&first, NOW + 3000, &undo));
    assert_eq!(undone["updates"].as_array().unwrap().len(), 1);
    if place_app {
        assert_eq!(undone["app_unchanged"], "1.3.0");
        assert!(undone.get("waiting_app_removed").is_none());
    } else if app_in_the_same_update {
        assert_eq!(undone["waiting_app_removed"], "1.3.0");
        assert!(undone.get("app_unchanged").is_none());
    } else {
        assert!(undone.get("waiting_app_removed").is_none());
        assert!(undone.get("app_unchanged").is_none());
    }
    assert!(!companion.exists());
    assert!(!waiting.exists());
    assert_eq!(fs::read(main).unwrap(), installed);
}

#[test]
fn upgrade_undo_deletes_the_app_version_that_came_with_other_parts() {
    undo_with_app(true, false);
}

#[test]
fn upgrade_undo_reports_the_app_version_already_placed() {
    undo_with_app(true, true);
}

#[test]
fn upgrade_undo_of_an_app_only_update_leaves_the_update_before_it() {
    undo_with_app(false, false);
}

/// Service Connections is installed and current. The release adds the programs
/// for local MCP servers, and undoing the update takes them away again.
#[cfg(unix)]
#[test]
fn upgrade_adds_the_programs_for_local_mcp_servers_and_undo_removes_them() {
    let (fixture, root) = undoable_installation();
    let config = fixture.home.join(".config/cortexkit/subc.jsonc");
    let catalog = root.join("plexus/catalog");
    fs::create_dir_all(&catalog).unwrap();
    let mut rows = vec![json!({
        "kind": "plexus-catalog", "path": catalog, "archive_sha256": "aa".repeat(32),
        "tree_sha256": sha256_hex(b""),
    })];
    for binary in ["ck-plexus", "ck-plexus-admin"] {
        let path = root.join("bin").join(binary);
        write_executable(&path, &format!("#!/bin/sh\necho '{binary} 1.2.3'\n"));
        rows.push(
            json!({"kind": "managed-binary", "path": path, "archive_sha256": "bb".repeat(32)}),
        );
    }
    upgrade_contract::add_upgrade_inventory_rows(&root, rows);
    let programs = ["ck-mcp-stdio-adapter", "ck-sandbox-launch"];
    let index = serve_signed_index(|base| {
        let (mut index, mut blobs) = current_upgrade_index(base);
        let asset =
            |digest: &str| fixture_asset(format!("{base}/unused.zip"), digest.repeat(32), 1, None);
        index["components"]["plexus"] = index_component(
            "v1.2.3",
            Some("1.2.3"),
            &host_target(),
            [
                ("ck-plexus", asset("bb")),
                ("ck-plexus-admin", asset("bb")),
                ("ck-plexus-catalog", asset("aa")),
            ],
        );
        for binary in programs {
            let body = format!("#!/bin/sh\necho '{binary} 0.10.1'\n");
            let archive = stored_zip(&[
                (binary, body.as_bytes()),
                (NOTICES, COMPANION_NOTICE.as_bytes()),
            ]);
            index["components"]["core"]["assets"][host_target()][binary] = fixture_asset(
                format!("{base}/{binary}.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                None,
            );
            blobs.insert(format!("/{binary}.zip"), archive);
        }
        (index, blobs)
    });

    let check = command(&fixture, &index, &["upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&check, 0);
    for binary in programs {
        assert!(
            text(&check.stdout).contains(&format!("{binary} → release ")),
            "{}",
            text(&check.stdout)
        );
    }
    assert!(!text(&check.stdout).contains("ck-plexus →"));

    // A program at one of these places that setup didn't install stops the
    // whole upgrade before anything changes.
    let adapter = root.join("bin").join(programs[0]);
    fs::write(&adapter, "mine").unwrap();
    let refused = command(&fixture, &index, &["upgrade", "--backup"])
        .output()
        .unwrap();
    assert_exit(&refused, 1);
    assert!(text(&refused.stdout).contains(programs[0]));
    assert_eq!(fs::read_to_string(&adapter).unwrap(), "mine");
    fs::remove_file(&adapter).unwrap();

    let before = fs::read(&config).unwrap();
    let upgrade = command(&fixture, &index, &["upgrade", "--backup"])
        .output()
        .unwrap();
    let output = format!("{}\n{}", text(&upgrade.stdout), text(&upgrade.stderr));
    assert_exit(&upgrade, 0);
    let notice = |binary: &str| root.join("licenses/plexus").join(format!("{binary}.md"));
    for binary in programs {
        assert!(root.join("bin").join(binary).is_file(), "{output}");
        assert_eq!(
            fs::read_to_string(notice(binary)).unwrap(),
            COMPANION_NOTICE
        );
    }
    let (_, settings) = subc_jsonc::read_document(&config).unwrap();
    assert_eq!(
        settings["modules"]["mcp-stdio-adapter"],
        json!({"program": adapter, "reserved": true, "registration_channel": true}),
        "{output}"
    );

    let undone = command(&fixture, &index, &["upgrade", "--undo"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_exit(&undone, 0);
    for binary in programs {
        assert!(!root.join("bin").join(binary).exists());
        assert!(!notice(binary).exists());
    }
    assert_eq!(fs::read(&config).unwrap(), before);
    let manifest = fs::read_to_string(root.join("installer-manifest.json")).unwrap();
    assert!(!manifest.contains(programs[0]), "{manifest}");
}

fn signed_upgrade_round_trip(interrupt: bool, upgrade_has_notice: bool, configured_off: bool) {
    let (mut fixture, root) = undoable_installation();
    let manifest = root.join("installer-manifest.json");
    let companion = root.join("bin").join(platform_binary(COMPANION));
    let binary = root.join("bin").join(platform_binary(STORE_PROGRAM));
    let store_component = if cfg!(windows) { "claustrum" } else { "mc" };
    let notice = root
        .join("licenses")
        .join(store_component)
        .join(format!("{STORE_PROGRAM}.md"));
    let companion_notice = root.join("licenses/core").join(format!("{COMPANION}.md"));

    #[cfg(unix)]
    {
        let old = serve_signed_index(|base| release(base, false, true));
        let setup = command(&fixture, &old, &["setup", "mc"]).output().unwrap();
        assert_exit(&setup, 0);
        assert!(!text(&setup.stdout).contains(OLD_NOTICE));
        assert!(!text(&setup.stderr).contains(OLD_NOTICE));
    }
    #[cfg(windows)]
    {
        fs::create_dir_all(notice.parent().unwrap()).unwrap();
        fs::write(&notice, OLD_NOTICE).unwrap();
    }
    assert_eq!(fs::read_to_string(&notice).unwrap(), OLD_NOTICE);
    assert!(!companion_notice.exists());
    // Setup needs the current core, but the install we upgrade from predates
    // the optional Python runner.
    fs::remove_file(&companion).unwrap();
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let rows = inventory["mutations"].as_array_mut().unwrap();
    rows.retain(|entry| Path::new(entry["path"].as_str().unwrap()) != companion);
    #[cfg(windows)]
    {
        let installed = rows
            .iter_mut()
            .find(|entry| Path::new(entry["path"].as_str().unwrap()) == binary)
            .unwrap();
        installed["stores"] = json!({"state.sqlite": 1});
    }
    fs::write(
        &manifest,
        format!("{}\n", subc_jsonc::to_string_pretty_sorted(&inventory)),
    )
    .unwrap();
    let old_binary = fs::read(&binary).unwrap();
    let (_, mut config) =
        subc_jsonc::read_document(&fixture.home.join(".config/cortexkit/subc.jsonc")).unwrap();
    let config_file = fixture.home.join(".config/cortexkit/subc.jsonc");
    config["version"] = json!(1);
    config["storage"] = json!({"backend":"sqlite", "data_home":fixture.home.join(".local/share")});
    let mut daemon = None;
    let offline_connection = fixture.connection_file.clone();
    if configured_off {
        let entry = json!({"program":binary,"protocol":"none","enabled":false});
        config["modules"][STORE_MODULE] = entry.clone();
        let kit = common::kit::Kit::boot("upgrade-undo-disabled", &[(STORE_MODULE, entry)]);
        fixture.connection_file = kit.connection();
        assert_module_configured_off(&kit);
        daemon = Some(kit);
    }
    fs::write(&config_file, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let db = root.join(STORE_MODULE).join("state.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let writer = Connection::open(&db).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE notes (id INTEGER PRIMARY KEY, value TEXT NOT NULL); INSERT INTO notes VALUES (1, 'checkpointed'); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let main_before = fs::read(&db).unwrap();
    writer
        .execute("INSERT INTO notes VALUES (2, 'wal-only')", [])
        .unwrap();
    assert_eq!(
        fs::read(&db).unwrap(),
        main_before,
        "the second transaction must not have reached the main file"
    );
    let expected = contents(&writer);
    let mut expected_after_undo = installation(&fixture, &root, Some(&db));

    let new = serve_signed_index(|base| release(base, true, upgrade_has_notice));
    // A first install's kept app download is of no use after either command.
    let kept = root.join("setup/first-app");
    let keep = || {
        fs::create_dir_all(kept.join("pair")).unwrap();
        fs::write(kept.join("pair/app.zip"), b"download").unwrap();
    };
    keep();
    let upgrade = if configured_off {
        let dry_run = command(&fixture, &new, &["--json", "upgrade", "--dry-run"])
            .env_remove("CK_TEST_SETUP_MODULES")
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .output()
            .unwrap();
        assert_exit(&dry_run, 0);
        let json: Value = serde_json::from_slice(&dry_run.stdout).unwrap();
        assert_eq!(json["left_stopped"], json!([STORE_MODULE]));
        assert!(text(&dry_run.stderr).contains(&format!("{STORE_MODULE} will be left stopped.")));
        let upgrade = command(
            &fixture,
            &new,
            &["--json", "upgrade", "--backup", "--verbose"],
        )
        .env_remove("CK_TEST_SETUP_MODULES")
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
        assert_exit(&upgrade, 0);
        let json: Value = serde_json::from_slice(&upgrade.stdout).unwrap();
        assert_eq!(json["left_stopped"], json!([STORE_MODULE]));
        assert!(text(&upgrade.stderr).contains("binary SHA-256 verified; module left stopped"));
        assert_module_configured_off(daemon.as_ref().unwrap());
        upgrade
    } else {
        command(&fixture, &new, &["upgrade", "--backup"])
            .output()
            .unwrap()
    };
    // Undo runs with the isolated stack fixture. Disconnect the upgrade's
    // daemon before restoring, then load the restored config into a fresh one.
    drop(daemon);
    fixture.connection_file = offline_connection;
    assert_exit(&upgrade, 0);
    assert!(!kept.exists());
    expect_kept_history(&mut expected_after_undo, &root, &new);
    assert!(
        fs::read(&binary).unwrap() != old_binary,
        "{STORE_PROGRAM} was not replaced:\n{}\n{}",
        text(&upgrade.stdout),
        text(&upgrade.stderr),
    );
    assert!(companion.is_file(), "N+1 must place a new companion");
    if upgrade_has_notice {
        assert_eq!(fs::read_to_string(&notice).unwrap(), NEW_NOTICE);
    } else {
        assert!(
            !notice.exists(),
            "replacing an asset must remove stale notices"
        );
    }
    assert_eq!(
        fs::read_to_string(&companion_notice).unwrap(),
        COMPANION_NOTICE
    );
    let directories = update_directories(&root);
    assert_eq!(directories.len(), 1);
    let directory = &directories[0];
    let metadata = UpdateMetadata::read(directory).unwrap().unwrap();
    // The copy from before the update gave way to one made after the module had stopped.
    let index = metadata
        .changes
        .iter()
        .filter(|change| change.state != ChangeState::Undone)
        .find_map(|change| match change.action {
            ChangeAction::Snapshot { index, .. } => Some(index),
            _ => None,
        });
    // On Windows, only a companion of the module changes, which opens no database.
    // So the update keeps no copy, and undo leaves the database alone.
    assert_eq!(
        index.is_some(),
        cfg!(unix),
        "copy of the store: {:#?}\n{}\n{}",
        metadata.changes,
        text(&upgrade.stdout),
        text(&upgrade.stderr)
    );
    let saved = index.map(|index| {
        let saved = directory
            .join("saved")
            .join(index.to_string())
            .join("snapshot");
        let snapshot =
            Connection::open_with_flags(&saved, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            contents(&snapshot),
            expected,
            "the snapshot includes the WAL transaction"
        );
        drop(snapshot);
        let sha256 = sha256_hex(&fs::read(&saved).unwrap());
        (saved, sha256)
    });
    writer.execute_batch("ALTER TABLE notes ADD COLUMN upgraded INTEGER; INSERT INTO notes VALUES (3, 'lost on undo', 1);").unwrap();
    let expected = if saved.is_some() {
        expected
    } else {
        contents(&writer)
    };
    drop(writer);

    keep();
    let list = command(&fixture, &new, &["--json", "upgrade", "--undo", "--list"])
        .output()
        .unwrap();
    assert_exit(&list, 0);
    let stores = if saved.is_some() {
        json!([{"path":db.canonicalize().unwrap(), "snapshot_time":NOW}])
    } else {
        json!([])
    };
    assert_eq!(report(&list, "list")["updates"][0]["stores"], stores);
    assert!(kept.join("pair/app.zip").is_file());
    let forget = command(&fixture, &new, &["--json", "upgrade", "--undo", "--forget"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_exit(&forget, 2);
    assert!(report(&forget, "forget")["error"]["message"]
        .as_str()
        .unwrap()
        .contains("terminal"));

    if interrupt {
        let stopped = command(&fixture, &new, &["upgrade", "--undo"])
            .env("CK_TEST_UPGRADE_UNDO_EXIT_AT", "before-undo-mark")
            .output()
            .unwrap();
        // The process that does the work ended there.
        assert_exit(&stopped, 2);
        assert!(
            text(&stopped.stderr).contains("The undo ended before it was finished."),
            "{}",
            text(&stopped.stderr)
        );
        let list = command(&fixture, &new, &["--json", "upgrade", "--undo", "--list"])
            .output()
            .unwrap();
        assert_exit(&list, 0);
        assert_eq!(
            report(&list, "list")["updates"][0]["state"],
            "revert-interrupted"
        );
        if let Some((saved, _)) = &saved {
            assert!(saved.is_file(), "the next try needs it");
        }
    }

    let undone = command(&fixture, &new, &["upgrade", "--undo"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_exit(&undone, 0);
    if configured_off {
        assert_eq!(fs::read(&binary).unwrap(), old_binary);
        let (_, config) = subc_jsonc::read_document(&config_file).unwrap();
        let entry = config["modules"][STORE_MODULE].clone();
        assert_eq!(entry["enabled"], false);
        let restarted =
            common::kit::Kit::boot("upgrade-undo-restored-disabled", &[(STORE_MODULE, entry)]);
        assert_module_configured_off(&restarted);
    }
    assert_eq!(
        fs::read_to_string(&notice).unwrap(),
        OLD_NOTICE,
        "undo must restore the previous notices"
    );
    assert!(
        !companion_notice.exists(),
        "undo must remove notices absent before the upgrade"
    );
    assert!(!kept.exists());
    let stderr = text(&undone.stderr);
    assert!(
        stderr.starts_with(
            "Waiting for you to verify it's you on this computer to undo the update.\n"
        ),
        "{stderr}"
    );
    let timestamp = chrono::DateTime::from_timestamp_millis(NOW as i64)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string();
    let path = super::ordinary(&db.canonicalize().unwrap());
    for output in [&undone.stderr, &undone.stdout] {
        let output = text(output);
        assert_eq!(output.contains(&path), saved.is_some(), "{output}");
        assert!(saved.is_none() || output.contains(&timestamp), "{output}");
    }
    let after = installation(&fixture, &root, Some(&db));
    assert_same_install(&expected_after_undo, &after);
    assert!(!companion.exists());
    if let Some((_, sha256)) = &saved {
        assert_eq!(&sha256_hex(&fs::read(&db).unwrap()), sha256);
    }
    assert!(
        !directory.join("saved").exists(),
        "nobody needs it any more"
    );
    for suffix in ["sqlite-wal", "sqlite-shm", "sqlite-journal"] {
        assert!(
            !db.with_extension(suffix).exists(),
            "unexpected store sidecar: {suffix}"
        );
    }
    let restored = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(contents(&restored), expected);
    assert_eq!(
        restored
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    drop(restored);
    assert!(Command::new(&binary)
        .arg("open-store")
        .arg(&db)
        .status()
        .unwrap()
        .success());
    let empty = command(&fixture, &new, &["--json", "upgrade", "--undo", "--list"])
        .output()
        .unwrap();
    assert_eq!(report(&empty, "list")["updates"], json!([]));
    let refused = command(&fixture, &new, &["--json", "upgrade", "--undo"])
        .output()
        .unwrap();
    assert_exit(&refused, 2);
    assert_eq!(report(&refused, "undo")["error"]["code"], "none_open");

    let retry = command(&fixture, &new, &["upgrade", "--backup"])
        .output()
        .unwrap();
    assert_exit(&retry, 0);
    let retry = update_directories(&root)
        .into_iter()
        .find(|other| other != directory)
        .unwrap();
    let metadata = UpdateMetadata::read(&retry).unwrap().unwrap();
    assert!(metadata
        .changes
        .iter()
        .any(|change| matches!(change.action, ChangeAction::Snapshot { .. })));
}

fn assert_module_configured_off(daemon: &common::kit::Kit) {
    let list = daemon.ck(&["--json", "module", "list"]);
    assert_exit(&list, 0);
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    let module = list["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == STORE_MODULE)
        .unwrap();
    assert_eq!(module["configured_enabled"], false);
    assert_eq!(module["enabled"], false);
    assert_eq!(module["live"], false);
    assert!(!daemon.root().join(format!("{STORE_MODULE}.pid")).exists());
}

pub(super) fn expect_kept_history(
    expected: &mut BTreeMap<PathBuf, Artifact>,
    root: &Path,
    index: &SignedIndex,
) {
    // Undo restores `current` when the update replaced a list; it leaves the
    // newly published pair in history. The first list of a computer stays current.
    let pointer = cortexkit_release_index::kept::current_path(&root.join("release-index"));
    if !expected.contains_key(&pointer) {
        expected.insert(pointer.clone(), artifact(&pointer));
    }
    let [body, signature] = upgrade_backup::kept_index_files(root, index);
    for (path, bytes) in [
        (body, index.body.clone()),
        (signature, index.signature.as_bytes().to_vec()),
    ] {
        assert_eq!(expected.insert(path, Artifact::Bytes(bytes)), None);
    }
}

pub(super) fn assert_same_install(
    expected: &BTreeMap<PathBuf, Artifact>,
    after: &BTreeMap<PathBuf, Artifact>,
) {
    let differences: BTreeSet<_> = expected
        .keys()
        .chain(after.keys())
        .filter(|path| expected.get(*path) != after.get(*path))
        .collect();
    let text = |side: &BTreeMap<PathBuf, Artifact>, path: &Path| match side.get(path) {
        Some(Artifact::Bytes(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        other => format!("{other:?}"),
    };
    for path in differences
        .iter()
        .filter(|path| path.extension().is_some_and(|kind| kind == "json"))
    {
        eprintln!(
            "{} before: {}\nafter: {}",
            path.display(),
            text(expected, path),
            text(after, path)
        );
    }
    assert!(
        differences.is_empty(),
        "install differs after undo: {differences:#?}"
    );
}

// Unix resolves the manager stub through the child's PATH. On Windows a PATH
// entry cannot shadow System32's schtasks.exe reliably; the real scheduler's
// fixed task name is not isolated by the fixture's data and config directories.
#[cfg(unix)]
#[test]
fn upgrade_undo_with_daemon_down_restores_files_and_reports_failed_restart() {
    let (fixture, _, root, _, _) = upgrade_backup::setup();
    SetupFixture::write_runtime_definition_at(&fixture.home, &root, false);
    let index = upgrade_backup::replacement_auth_index();
    let manifest = root.join("installer-manifest.json");
    let inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    fs::write(
        &manifest,
        format!("{}\n", subc_jsonc::to_string_pretty_sorted(&inventory)),
    )
    .unwrap();
    let mut expected_after_undo = installation(&fixture, &root, None);
    let upgrade = upgrade_backup::run(&fixture, &index, &["--backup"], 2 << 30);
    assert_exit(&upgrade, 0);
    let upgraded = installation(&fixture, &root, None);
    assert_ne!(upgraded, expected_after_undo);
    expect_kept_history(&mut expected_after_undo, &root, &index);
    fs::remove_file(&fixture.connection_file).unwrap();

    let tools = fixture._root.join("offline-tools");
    fs::create_dir(&tools).unwrap();
    let manager = if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    };
    write_executable(
        &tools.join(manager),
        "#!/bin/sh\ncase \"$1 $2\" in
          'print '*) echo 'state = not running' ;;
          'print-disabled '*) echo '{}' ;;
          'bootout '* | '--user stop') exit 0 ;;
          '--user is-enabled') echo enabled ;;
          '--user is-active') echo inactive; exit 3 ;;
          '--user show') printf 'FragmentPath=%s\\n' \"$CK_TEST_OFFLINE_DEFINITION\" ;;
          'kickstart '* | '--user start') echo 'fixture manager refused to start the daemon' >&2; exit 1 ;;
          *) echo \"unexpected manager call: $*\" >&2; exit 1 ;;
        esac\n",
    );
    let undone = upgrade_backup::backup_command(&fixture, &index, &["upgrade", "--undo"], 2 << 30)
        .env("PATH", &tools)
        .env(
            "CK_TEST_OFFLINE_DEFINITION",
            runtime_definition(&fixture.home),
        )
        .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
        .env_remove("CK_TEST_UPGRADE_UNDO_STACK_OK")
        .output()
        .unwrap();
    assert_exit(&undone, 2);
    assert_same_install(&expected_after_undo, &installation(&fixture, &root, None));
    let output = format!("{}\n{}", text(&undone.stdout), text(&undone.stderr));
    assert!(
        output.contains("Undo put the previous files back, but the service didn't start"),
        "{output}"
    );
    assert!(
        output.contains("fixture manager refused to start the daemon"),
        "{output}"
    );
    assert!(
        output.contains("Run: ck upgrade --undo (only retries starting the stack)"),
        "{output}"
    );
    assert!(root.join("stack-stopped").is_file());
}

#[cfg(unix)]
fn protected_undo_manager(fixture: &UpgradeFixture) -> (PathBuf, PathBuf) {
    let tools = fixture._root.join("protected-undo-tools");
    fs::create_dir(&tools).unwrap();
    let manager = if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    };
    let trace = fixture._root.join("protected-undo-trace");
    write_executable(
        &tools.join(manager),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$CK_TEST_PROTECTED_TRACE"
case "$1 $2" in
  'print '*) [ "$CK_TEST_PROTECTED_MANAGER" = known ] || exit 1; echo 'state = not running' ;;
  'print-disabled '*)
    case "$CK_TEST_PROTECTED_LOGIN" in
      on) echo '"cortexkit.subc" => enabled' ;;
      off) echo '"cortexkit.subc" => disabled' ;;
      unknown) exit 1 ;;
    esac ;;
  '--user is-enabled')
    case "$CK_TEST_PROTECTED_LOGIN" in
      on) echo enabled ;;
      off) echo disabled; exit 1 ;;
      unknown) echo bad; exit 1 ;;
    esac ;;
  '--user is-active') [ "$CK_TEST_PROTECTED_MANAGER" = known ] || exit 1; echo inactive; exit 3 ;;
  *) echo "unexpected manager call: $*" >&2; exit 1 ;;
esac
"#,
    );
    (tools, trace)
}

#[cfg(unix)]
fn assert_no_undo_launch(trace: &Path) {
    let calls = fs::read_to_string(trace).unwrap();
    assert!(!calls.is_empty());
    assert!(
        calls.lines().all(|line| {
            line.starts_with("print ")
                || line.starts_with("print-disabled ")
                || line.starts_with("--user is-enabled ")
                || line.starts_with("--user is-active ")
        }),
        "manager should only be queried:\n{calls}"
    );
}

/// Without an answer from the service manager, nobody knows whether the service
/// runs, also when a marker says that the person stopped it once.
#[cfg(unix)]
fn assert_not_asked(output: &std::process::Output) {
    let said = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(!output.status.success(), "{said}");
    assert!(
        said.contains(
            "This computer didn't say whether CortexKit is running, so nothing was changed."
        ) && said.contains("try again"),
        "{said}"
    );
    assert!(!said.contains("Done."), "{said}");
}

#[cfg(unix)]
#[test]
fn protected_cli_upgrade_installs_with_unavailable_authorization_daemon() {
    for (login, manager, readable) in [
        ("on", "known", true),
        ("off", "known", false),
        ("unknown", "known", true),
        ("on", "failed", false),
    ] {
        let (fixture, _, root, _, _) = upgrade_backup::setup();
        SetupFixture::write_runtime_definition_at(&fixture.home, &root, false);
        let index = upgrade_backup::replacement_auth_index();
        let before = fs::read(root.join("bin/ck-auth")).unwrap();
        let marker = root.join("stack-stopped");
        fs::write(&marker, "person's marker").unwrap();
        fs::remove_file(&fixture.connection_file).unwrap();
        let settings = fixture.home.join(".config/cortexkit/daemon.jsonc");
        if readable {
            fs::write(&settings, r#"{"confirm_module_control":true}"#).unwrap();
        } else {
            if settings.is_file() {
                fs::remove_file(&settings).unwrap();
            }
            fs::create_dir(&settings).unwrap();
        }
        let (tools, trace) = protected_undo_manager(&fixture);
        let host_path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&host_path)))
                .unwrap();
        let upgraded =
            upgrade_backup::backup_command(&fixture, &index, &["upgrade", "--backup"], 2 << 30)
                .env("PATH", path)
                .env("CK_TEST_PROTECTED_TRACE", &trace)
                .env("CK_TEST_PROTECTED_LOGIN", login)
                .env("CK_TEST_PROTECTED_MANAGER", manager)
                .env_remove("CK_TEST_UPGRADE_INITIAL_RUNNING")
                .output()
                .unwrap();
        if manager == "failed" {
            assert_not_asked(&upgraded);
            assert_eq!(fs::read(root.join("bin/ck-auth")).unwrap(), before);
        } else {
            assert_exit(&upgraded, 0);
            assert!(
                text(&upgraded.stdout).contains("The new version runs at the next ck stack start.")
            );
            assert_ne!(fs::read(root.join("bin/ck-auth")).unwrap(), before);
        }
        assert_eq!(fs::read_to_string(marker).unwrap(), "person's marker");
        assert_no_undo_launch(&trace);
    }
}

#[cfg(unix)]
#[test]
fn protected_upgrade_undo_restores_files_without_waking_the_stack() {
    for (login, manager) in [
        ("on", "known"),
        ("off", "known"),
        ("unknown", "known"),
        ("on", "failed"),
    ] {
        let (fixture, _, root, _, _) = upgrade_backup::setup();
        SetupFixture::write_runtime_definition_at(&fixture.home, &root, false);
        let index = upgrade_backup::replacement_auth_index();
        let before = fs::read(root.join("bin/ck-auth")).unwrap();
        assert_exit(
            &upgrade_backup::run(&fixture, &index, &["--backup"], 2 << 30),
            0,
        );
        let updated = fs::read(root.join("bin/ck-auth")).unwrap();
        assert_ne!(before, updated);
        let marker = root.join("stack-stopped");
        fs::write(&marker, "person's marker").unwrap();
        fs::remove_file(&fixture.connection_file).unwrap();
        let (tools, trace) = protected_undo_manager(&fixture);
        let undone =
            upgrade_backup::backup_command(&fixture, &index, &["upgrade", "--undo"], 2 << 30)
                .env("PATH", tools)
                .env("CK_TEST_PROTECTED_TRACE", &trace)
                .env("CK_TEST_PROTECTED_LOGIN", login)
                .env("CK_TEST_PROTECTED_MANAGER", manager)
                .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
                .env_remove("CK_TEST_UPGRADE_UNDO_STACK_OK")
                .output()
                .unwrap();
        if manager == "failed" {
            assert_not_asked(&undone);
            assert_eq!(fs::read(root.join("bin/ck-auth")).unwrap(), updated);
        } else {
            assert_exit(&undone, 0);
            assert!(
                text(&undone.stdout).contains("The new version runs at the next ck stack start.")
            );
            assert_eq!(fs::read(root.join("bin/ck-auth")).unwrap(), before);
        }
        assert_eq!(fs::read_to_string(marker).unwrap(), "person's marker");
        assert_no_undo_launch(&trace);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn upgrade_undo_rediscovers_the_older_daemon_after_the_first_health_attempt() {
    use std::{io::Write, os::unix::fs::PermissionsExt};
    use subc_core::window::journal::{Action, Owner, Record, Step};

    let (fixture, index, root, _, _) = upgrade_backup::setup();
    SetupFixture::write_runtime_definition_at(&fixture.home, &root, false);
    fixture.set_core_version("0.54.7");
    let daemon_path = fixture_binary_path(&root.join("bin"), "ck-subc")
        .canonicalize()
        .unwrap();
    let old_image = fs::read(&daemon_path).unwrap();
    let new_image = b"#!/bin/sh\necho 'ck-subc 0.54.19'\n";
    let before = installation(&fixture, &root, None);
    let id = "20231114-221320-0001";
    let update = root.join("windows").join(id);
    fs::create_dir_all(update.join("saved")).unwrap();
    fs::copy(&daemon_path, update.join("saved/1")).unwrap();
    let mut journal = create_private_journal(&update.join("journal"));
    let began_ms = 1_700_000_000_000;
    for record in [
        Record::Begin {
            version: 1,
            id: id.into(),
            began_ms,
            unprotected: true,
            note: None,
        },
        Record::Step {
            step: Box::new(Step {
                target: daemon_path.clone(),
                action: Action::File {
                    before: Some(sha256_hex(&old_image)),
                    after: Some(sha256_hex(new_image)),
                    mode: Some(fs::metadata(&daemon_path).unwrap().permissions().mode() & 0o777),
                },
                owner: Owner::current().unwrap(),
                module: None,
                role: None,
                config_generation: None,
            }),
        },
        Record::Done { index: 1 },
    ] {
        writeln!(journal, "{}", serde_json::to_string(&record).unwrap()).unwrap();
    }
    drop(journal);
    let mut metadata = UpdateMetadata::new("Older daemon fixture".into(), None);
    metadata.finished_ms = Some(began_ms + 1);
    metadata.write(&update).unwrap();
    fs::write(&daemon_path, new_image).unwrap();

    let tools = fixture._root.join("undo-tools");
    fs::create_dir(&tools).unwrap();
    let started = fixture._root.join("manager-started");
    let manager = if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    };
    write_executable(
        &tools.join(manager),
        "#!/bin/sh\ncase \"$1 $2\" in
          'print '*) echo 'state = not running' ;;
          'print-disabled '*) echo '{}' ;;
          'bootout '* | '--user stop') exit 0 ;;
          '--user is-enabled') echo enabled ;;
          '--user is-active') echo inactive; exit 3 ;;
          '--user show') printf 'FragmentPath=%s\\n' \"$CK_TEST_OFFLINE_DEFINITION\" ;;
          'kickstart '* | '--user start') : > \"$CK_TEST_MANAGER_STARTED\" ;;
          *) echo \"unexpected manager call: $*\" >&2; exit 1 ;;
        esac\n",
    );

    let temp = fixture._root.join("temp-connection");
    fs::create_dir(&temp).unwrap();
    let stale = temp.join(format!(
        "subc-{}.connection.json",
        subc_transport::connection_file::user_connection_token()
    ));
    let retired = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stale_info = subc_transport::connection_file::read(&fixture.connection_file).unwrap();
    stale_info.endpoints[0].port = retired.local_addr().unwrap().port();
    write_atomic(&stale, &stale_info).unwrap();

    let template = upgrade_backup::backup_command(&fixture, &index, &[], 2 << 30);
    let mut command = ck_command();
    command
        .envs(
            template
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        )
        .args(["upgrade", "--undo"])
        .env("PATH", tools)
        .env("TMPDIR", temp)
        .env(
            "CK_TEST_OFFLINE_DEFINITION",
            runtime_definition(&fixture.home),
        )
        .env("CK_TEST_MANAGER_STARTED", &started)
        .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
        .env_remove("CK_TEST_UPGRADE_UNDO_STACK_OK")
        .env_remove("SUBC_CONNECTION_FILE");
    let mut command = tokio::process::Command::from(command);
    command
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);

    let start_old_daemon = async {
        // The temp file is the only candidate until a health check has tried it.
        // Dropping the accepted socket makes the stale credentials unusable.
        loop {
            drop(retired.accept().await.unwrap());
            if started.is_file() {
                break;
            }
        }
        assert_eq!(fs::read(daemon_path).unwrap(), old_image);
        let daemon = tokio::task::spawn_blocking(|| common::kit::Kit::boot("undo-old-daemon", &[]))
            .await
            .unwrap();
        let live = subc_transport::connection_file::read(daemon.connection()).unwrap();
        let port = live.endpoints[0].port;
        let installed = root.join("run/subc-connection.json");
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        // Model the 0.54.7 file, which advertised both TCP loopbacks but no
        // local_endpoint field. Use the fixture daemon's live key and PID.
        let older = serde_json::from_value(json!({
            "schema": 1, "wire_version": 2,
            "endpoints": [{"host": "127.0.0.1", "port": port}, {"host": "::1", "port": port}],
            "key": live.key, "daemon_id": live.daemon_id, "pid": live.pid, "daemon_ver": "0.54.7",
        }))
        .unwrap();
        write_atomic(installed, &older).unwrap();
        daemon
    };
    let (output, daemon) = timeout(Duration::from_secs(40), async {
        tokio::join!(command.output(), start_old_daemon)
    })
    .await
    .expect("undo did not find the daemon published after its first health attempt");
    let output = output.unwrap();
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("Undone: "));
    assert_same_install(&before, &installation(&fixture, &root, None));
    daemon.assert_answering();
}

#[test]
fn doctor_fix_undoes_native_and_legacy_updates_through_upgrade_undo() {
    doctor_fix_undoes_updates(false);
}

#[cfg(unix)]
#[test]
fn protected_doctor_undo_leaves_the_person_stopped_stack_alone() {
    doctor_fix_undoes_updates(true);
}

fn doctor_fix_undoes_updates(person_stopped: bool) {
    use std::io::Write;
    use subc_core::window::{
        journal::{Action, Owner, Record, Step},
        update::{Change, ChangeState, Health, Observation},
    };

    const ID: &str = "20240101-000000-0001";
    for native in [true, false] {
        let fixture = UpgradeFixture::new("doctor-undo");
        let root = install_root(&fixture);
        SetupFixture::write_runtime_definition_to(
            &new_runtime_definition(&fixture.home, &root),
            &root,
            false,
        );
        let root = root.canonicalize().unwrap();
        let target = root.join("bin/added-companion");
        fs::write(&target, b"new companion").unwrap();
        let sha256 = sha256_hex(b"new companion");
        let directory = root.join("windows").join(ID);
        fs::create_dir_all(&directory).unwrap();
        let mut journal = create_private_journal(&directory.join("journal"));
        let begin = Record::Begin {
            version: 1,
            id: ID.into(),
            began_ms: NOW,
            unprotected: true,
            note: None,
        };
        writeln!(journal, "{}", serde_json::to_string(&begin).unwrap()).unwrap();
        if native {
            let mut metadata = UpdateMetadata::new("Added a companion".into(), None);
            metadata.finished_ms = Some(NOW);
            metadata.modules.push("mc".into());
            // It worked before, so an undo can help.
            metadata.down_before = Some(Default::default());
            metadata.health.insert(
                "mc".into(),
                Observation {
                    status: Health::Unhealthy,
                    sampled_ms: NOW,
                    first_unhealthy_ms: Some(NOW),
                    failing: true,
                    data_changed: false,
                    healthy_ms: 0,
                },
            );
            metadata.changes.push(Change {
                transaction: None,
                action: ChangeAction::AbsentFile {
                    path: target.clone(),
                    after_sha256: sha256,
                },
                state: ChangeState::Done,
            });
            metadata.write(&directory).unwrap();
        } else {
            let mut owner = Owner::current().unwrap();
            owner.start_time += 1;
            let step = Record::Step {
                step: Box::new(Step {
                    target: target.clone(),
                    action: Action::File {
                        before: None,
                        after: Some(sha256),
                        mode: None,
                    },
                    owner,
                    module: None,
                    role: None,
                    config_generation: None,
                }),
            };
            writeln!(journal, "{}", serde_json::to_string(&step).unwrap()).unwrap();
        }
        drop(journal);

        let mut command = ck_command();
        command
            .args(["doctor", "--fix", "--json"])
            .env("HOME", &fixture.home)
            .env("USERPROFILE", &fixture.home)
            .env("LOCALAPPDATA", fixture.home.join(".local/share"))
            .env("XDG_DATA_HOME", fixture.home.join(".local/share"))
            .env("XDG_CONFIG_HOME", fixture.home.join(".config"))
            .env_remove("SUBC_CONNECTION_FILE")
            .env("CK_TEST_UPGRADE_FREE_BYTES", (10_u64 << 30).to_string())
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_NOW_MS", NOW.to_string())
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1");
        #[cfg(unix)]
        let protected = person_stopped.then(|| {
            let (tools, trace) = protected_undo_manager(&fixture);
            let marker = root.join("stack-stopped");
            fs::write(&marker, "person's marker").unwrap();
            command
                .env("PATH", tools)
                .env("CK_TEST_PROTECTED_TRACE", &trace)
                .env(
                    "CK_TEST_PROTECTED_LOGIN",
                    if native { "on" } else { "unknown" },
                )
                .env("CK_TEST_PROTECTED_MANAGER", "known")
                .env_remove("CK_TEST_UPGRADE_UNDO_STACK_OK");
            (marker, trace)
        });
        let output = command.output().unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{error}: {}\n{}",
                text(&output.stdout),
                text(&output.stderr)
            )
        });
        let result = &report["fix"]["result"];
        assert_eq!(result["schema"], "ck.window.result/v1", "{report}");
        assert_eq!(result["outcome"], "reverted", "{result}");
        assert_eq!(result["window"], ID);
        if person_stopped {
            assert!(text(&output.stderr).contains("CortexKit will remain stopped."));
            assert_eq!(
                result["message"],
                "The new version runs at the next ck stack start."
            );
        } else {
            assert!(text(&output.stderr).contains(" and restart CortexKit?"));
        }
        assert_eq!(result["restored"], json!([target]));
        assert_exit(&output, i32::from(!report["ok"].as_bool().unwrap()));
        assert!(!target.exists());
        #[cfg(unix)]
        if let Some((marker, trace)) = protected {
            assert_eq!(fs::read_to_string(marker).unwrap(), "person's marker");
            assert_no_undo_launch(&trace);
        }
    }
}
