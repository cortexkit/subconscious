use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;
use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

const COMPONENT: Component = Component::Basal;
const TARGET: AlphaTarget = AlphaTarget::LinuxX64;
const PRIMARY: &str = "ck-basal";
const WORKER: &str = "ck-basal-worker";

fn named_setup(component: Component) -> SetupRequest {
    SetupRequest {
        check_installed_program_files: true,
        ..SetupRequest::install(vec![component])
    }
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x35; 32])
}

fn program(binary: &str, version: &str) -> String {
    format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '{binary} {version}'; else exit 1; fi\n"
    )
}

fn release(root: &ScratchDir, version: &str) -> SignedIndex {
    let mut assets = Map::new();
    for binary in [PRIMARY, WORKER] {
        let archive = root.join(format!("{binary}-{version}.zip"));
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        zip.start_file(binary, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(program(binary, version).as_bytes()).unwrap();
        zip.finish().unwrap();
        assets.insert(
            binary.into(),
            json!({
                "url": format!("file://{}", archive.display()),
                "sha256": components::digest_file(&archive).unwrap(),
                "reports": format!("{binary} {version}"),
                "bytes": fs::metadata(archive).unwrap().len()
            }),
        );
    }
    let bytes = serde_json::to_vec(&json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": { "basal": { "version": version, "release": format!("v{version}"),
                                  "assets": { "linux-x64": assets } } }
    }))
    .unwrap();
    let signature = STANDARD.encode(key().sign(&bytes).to_bytes());
    let index = serde_json::from_slice(&bytes).unwrap();
    SignedIndex {
        bytes,
        signature,
        next_signature: None,
        index,
    }
}

fn own_pair(backend: &mut SetupBackend, release: &SignedIndex, version: &str) {
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    for binary in [PRIMARY, WORKER] {
        let path = backend.paths.binary_home.join(binary);
        write_program(&path, &program(binary, version));
        backend.inventory.record(
            "managed-binary",
            &path,
            json!({
                "component": COMPONENT.label(), "version": version,
                "archive_sha256": release.components["basal"].assets["linux-x64"][binary].sha256,
                "sha256": components::digest_file(&path).unwrap()
            })
            .as_object()
            .unwrap()
            .clone(),
        );
    }
    backend.inventory.save().unwrap();
}

fn write_program(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn inspect_pair(backend: &SetupBackend, index: &SignedIndex) -> Result<Inspection, String> {
    inspect(
        index,
        TARGET,
        COMPONENT,
        &backend.paths.binary_home,
        &backend.inventory,
    )
}

#[test]
fn setup_program_check_detects_changed_bytes_even_at_the_same_version() {
    let root = ScratchDir::new("setup-check-program-bytes");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    let index = release(&root, "0.1.0");
    own_pair(&mut backend, &index, "0.1.0");
    assert!(inspect_pair(&backend, &index).unwrap().problems.is_empty());
    let worker = backend.paths.binary_home.join(WORKER);
    write_program(&worker, &format!("{}# edit\n", program(WORKER, "0.1.0")));
    let inspection = inspect_pair(&backend, &index).unwrap();
    assert_eq!(
        inspection.problems,
        [format!(
            "{}: {} has changed.",
            COMPONENT.repair_name(),
            components::display_home_path(&worker)
        )]
    );
    assert_eq!(inspection.programs.len(), 2);
}

#[test]
fn setup_program_check_uses_verified_archive_for_legacy_receipt() {
    let root = ScratchDir::new("setup-legacy-receipt");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    let index = release(&root, "0.1.0");
    own_pair(&mut backend, &index, "0.1.0");
    let worker = backend.paths.binary_home.join(WORKER);
    backend
        .inventory
        .remove_owned_string("managed-binary", &worker, "sha256")
        .unwrap();
    assert!(inspect_pair(&backend, &index).unwrap().problems.is_empty());
    fs::remove_file(&worker).unwrap();
    let inspection = inspect_pair(&backend, &index).unwrap();
    assert!(inspection.problems[0].ends_with("ck-basal-worker is missing."));
}

#[test]
fn setup_program_check_refuses_an_unlisted_installed_release() {
    let root = ScratchDir::new("setup-repair-release-gone");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    own_pair(&mut backend, &release(&root, "0.1.0"), "0.1.0");
    let error = inspect_pair(&backend, &release(&root, "0.2.0"))
        .err()
        .unwrap();
    assert_eq!(
        error,
        "Automations 0.1.0 isn't in the release list any more; run `ck upgrade`."
    );
}

#[test]
fn setup_legacy_ownership_without_release_evidence_uses_ordinary_setup() {
    let root = ScratchDir::new("setup-ownership-only-receipt");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    backend.inventory.record(
        "managed-binary",
        &backend.paths.binary_home.join(PRIMARY),
        Map::new(),
    );
    assert!(backend
        .observe_installed_module(COMPONENT, &named_setup(COMPONENT))
        .unwrap()
        .is_none());
}

#[derive(Default)]
struct Lifecycle {
    enabled: bool,
    starts: usize,
    stops: usize,
}

struct Service(Arc<Mutex<Lifecycle>>);

impl CommandRunner for Service {
    fn run(&mut self, command: &str, args: &[String]) -> Result<runtime::CommandResult, String> {
        let mut lifecycle = self.0.lock().unwrap();
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let stdout = match (command, args.as_slice()) {
            ("systemctl", _) => "enabled".into(),
            (_, ["--json", "module", "list"]) => {
                json!({"modules": [{"module_id": "basal", "enabled": lifecycle.enabled}]})
                    .to_string()
            }
            (_, ["--json", "provenance", "basal"]) => {
                let observed = if lifecycle.enabled {
                    json!({"pid": 100 + lifecycle.starts, "spawned_at_ms": 1, "running_image": {"status":"match"}})
                } else {
                    json!({"running_image": {"reason":"not_running"}})
                };
                json!({"modules": [{"module_id": "basal", "daemon_observed": observed}]})
                    .to_string()
            }
            (_, ["module", "stop", "basal"]) => {
                lifecycle.stops += 1;
                lifecycle.enabled = false;
                String::new()
            }
            (_, ["module", "start", "basal"]) => {
                lifecycle.starts += 1;
                lifecycle.enabled = true;
                String::new()
            }
            _ => panic!("unexpected command: {command} {args:?}"),
        };
        Ok(runtime::CommandResult {
            success: true,
            exit_code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }
}

#[test]
fn setup_restores_changed_worker_without_enabling_a_stopped_module() {
    let root = ScratchDir::new("setup-repair-stopped-module");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    let index = release(&root, "0.1.0");
    own_pair(&mut backend, &index, "0.1.0");
    backend.artifacts = ReleaseArtifactSource::from_signed_index(index, TARGET);
    let lifecycle = Arc::new(Mutex::new(Lifecycle::default()));
    backend.runner = Box::new(Service(lifecycle.clone()));
    backend.runtime_status.live = true;
    let worker = backend.paths.binary_home.join(WORKER);
    fs::write(&worker, "broken worker").unwrap();
    let request = named_setup(COMPONENT);
    let observed = backend
        .observe_installed_module(COMPONENT, &request)
        .unwrap()
        .unwrap();
    let plan = super::super::super::planner::plan_setup(&observed, &request);
    backend.apply_plan(&plan, &request).unwrap();
    assert_eq!(
        fs::read_to_string(&worker).unwrap(),
        program(WORKER, "0.1.0")
    );
    let lifecycle = lifecycle.lock().unwrap();
    assert!(!lifecycle.enabled);
    assert_eq!((lifecycle.starts, lifecycle.stops), (0, 0));
}

#[test]
fn setup_matching_backup_program_still_applies_the_declared_open_grant() {
    struct Vault(Arc<Mutex<Vec<Vec<String>>>>);
    impl CommandRunner for Vault {
        fn run(
            &mut self,
            command: &str,
            args: &[String],
        ) -> Result<runtime::CommandResult, String> {
            let stdout = if command == "systemctl" {
                "enabled"
            } else {
                assert!(command.ends_with("/ck-auth"), "{command}");
                let mut calls = self.0.lock().unwrap();
                calls.push(args.to_vec());
                if calls.len() == 1 {
                    "granted"
                } else {
                    "already granted (no change)"
                }
            };
            Ok(runtime::CommandResult {
                success: true,
                exit_code: Some(0),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
    }
    let root = ScratchDir::new("setup-backup-grant");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    let mut index = release(&root, "0.1.0").index;
    let mut entry = index.components.remove("basal").unwrap();
    let assets = entry.assets.get_mut(TARGET.label()).unwrap();
    let asset = assets.remove(PRIMARY).unwrap();
    let archive_sha256 = asset.sha256.clone();
    assets.insert("ck-engram".into(), asset);
    index.components.insert("engram".into(), entry);
    backend.artifacts = ReleaseArtifactSource::from_index(index, TARGET);
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    let program = backend.paths.binary_home.join("ck-engram");
    fs::write(&program, "unchanged program bytes").unwrap();
    backend.inventory.record(
        "managed-binary",
        &program,
        json!({
            "component": "engram", "version": "0.1.0", "archive_sha256": archive_sha256,
            "sha256": components::digest_file(&program).unwrap()
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    backend.inventory.save().unwrap();
    backend.runtime_status.live = true;
    let calls = Arc::new(Mutex::new(Vec::new()));
    backend.runner = Box::new(Vault(calls.clone()));
    let request = named_setup(Component::Engram);
    for _ in 0..2 {
        let observed = backend
            .observe_installed_module(Component::Engram, &request)
            .unwrap()
            .unwrap();
        let plan = super::super::super::planner::plan_setup(&observed, &request);
        assert!(plan
            .operations
            .contains(&SetupOperation::GrantComponentVault {
                component: Component::Engram
            }));
        backend.apply_plan(&plan, &request).unwrap();
    }
    assert_eq!(
        fs::read_to_string(&program).unwrap(),
        "unchanged program bytes"
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|args| args
        == &[
            "grant",
            "--principal",
            "reserved:engram",
            "--selector-kind",
            "exact",
            "--selector",
            "kem:bus-seal:1",
            "--operation",
            "open",
        ]));
}

#[test]
fn setup_repairs_missing_worker_from_the_retained_installed_release() {
    const CHILD: &str = "CK_SETUP_REPAIR_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = format!(
            "{}::setup_repairs_missing_worker_from_the_retained_installed_release",
            module_path!()
        );
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                test.strip_prefix("subc_core::").unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                STANDARD.encode(key().verifying_key()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = ScratchDir::new("setup-repair-installed-version");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    let installed = release(&root, "0.1.0");
    own_pair(&mut backend, &installed, "0.1.0");
    let history = index_publication::root(backend.inventory.manifest());
    kept::stage_generation(&history, &installed.bytes, &installed.signature).unwrap();
    backend.artifacts = ReleaseArtifactSource::from_signed_index(release(&root, "0.2.0"), TARGET);
    let lifecycle = Arc::new(Mutex::new(Lifecycle {
        enabled: true,
        ..Default::default()
    }));
    backend.runner = Box::new(Service(lifecycle.clone()));
    backend.runtime_status.live = true;
    let worker = backend.paths.binary_home.join(WORKER);
    fs::remove_file(&worker).unwrap();
    fs::write(&backend.paths.config_path, "operator settings").unwrap();
    let request = named_setup(COMPONENT);
    let observed = backend
        .observe_installed_module(COMPONENT, &request)
        .unwrap()
        .unwrap();
    let plan = super::super::super::planner::plan_setup(&observed, &request);
    assert!(
        plan.render()
            .contains("put back Automations 0.1.0 program files"),
        "{}",
        plan.render()
    );

    let mut dry_run = request.clone();
    dry_run.dry_run = true;
    backend.apply_plan(&plan, &dry_run).unwrap();
    assert!(!worker.exists());

    // Missing health executable makes validation fail immediately, after the
    // two files were placed and start acknowledged. Rollback restores the gap.
    let error = backend.apply_plan(&plan, &request).unwrap_err();
    assert!(error.contains("rolled back its file changes"), "{error}");
    assert!(!worker.exists());
    let health = root.join("checked-health");
    write_program(&backend.executable, &format!("#!/bin/sh\ncase \"$*\" in 'daemon triage') exit 0;; 'health basal') touch '{}';; *) exit 1;; esac\n", health.display()));
    backend.apply_plan(&plan, &request).unwrap();
    assert_eq!(
        fs::read_to_string(&worker).unwrap(),
        program(WORKER, "0.1.0")
    );
    assert_eq!(
        fs::read_to_string(&backend.paths.config_path).unwrap(),
        "operator settings"
    );
    assert!(health.exists());
    let lifecycle = lifecycle.lock().unwrap();
    assert!(lifecycle.enabled);
    assert_eq!((lifecycle.stops, lifecycle.starts), (3, 3));
}

/// A module whose release brings its program in an app, on a Mac.
mod module_app {
    use super::*;
    use crate::setup::app_bundle::{
        linked_app, placed_tree, program_file,
        test_apps::{app_entries, tree, write_zip, MacTools},
        TREE_DIGEST,
    };

    const NAME: &str = "Automations.app";
    const MAC: AlphaTarget = AlphaTarget::DarwinArm64;

    struct Mac(Service);

    impl CommandRunner for Mac {
        fn run(
            &mut self,
            command: &str,
            args: &[String],
        ) -> Result<runtime::CommandResult, String> {
            MacTools::answer(command, args).unwrap_or_else(|| self.0.run(command, args))
        }
    }

    fn release(root: &ScratchDir, version: &str) -> SignedIndex {
        let mut index = super::release(root, version).index;
        let assets = &mut index.components.get_mut("basal").unwrap().assets;
        let mut mac = assets.remove(TARGET.label()).unwrap();
        let archive = root.join(format!("{PRIMARY}-app-{version}.zip"));
        write_zip(
            &archive,
            &app_entries(
                NAME,
                PRIMARY,
                &program(PRIMARY, version),
                "io.cortexkit.projects",
            ),
        );
        let asset = mac.get_mut(PRIMARY).unwrap();
        asset.url = format!("file://{}", archive.display());
        asset.sha256 = components::digest_file(&archive).unwrap();
        assets.insert(MAC.label().into(), mac);
        SignedIndex::unsigned_fixture(index)
    }

    struct Fixture {
        root: ScratchDir,
        backend: SetupBackend,
        index: SignedIndex,
        launch: PathBuf,
    }

    /// Set the module up as a fresh installation does.
    fn installed() -> Fixture {
        let root = ScratchDir::new("setup-module-app");
        let mut backend = super::super::super::tests::backend_without_user_manager(&root);
        let index = release(&root, "0.1.0");
        backend.runner = Box::new(Mac(Service(Arc::default())));
        backend.runtime_status.live = true;
        let mut source = source(&index);
        backend.inventory.start_transaction().unwrap();
        components::install_component_for_target(
            COMPONENT,
            MAC,
            &backend.paths.binary_home,
            &mut backend.inventory,
            &mut source,
        )
        .unwrap();
        commit(&mut backend);
        let launch = backend.paths.binary_home.join(PRIMARY);
        Fixture {
            root,
            backend,
            index,
            launch,
        }
    }

    fn source(index: &SignedIndex) -> ReleaseArtifactSource {
        let mut source = ReleaseArtifactSource::from_signed_index(index.clone(), MAC);
        source.runner = Box::new(MacTools);
        source
    }

    fn commit(backend: &mut SetupBackend) {
        let mut runner = Mac(Service(Arc::default()));
        let mut recovery = SystemRecovery {
            module_control: None,
            lifecycle: Default::default(),
            executable: &backend.executable,
            connection: None,
            platform: backend.platform,
            paths: &backend.paths.runtime_paths,
            runner: &mut runner,
        };
        backend.inventory.commit_transaction(&mut recovery).unwrap();
    }

    fn inspect_mac(fixture: &Fixture) -> Result<Inspection, String> {
        inspect(
            &fixture.index,
            MAC,
            COMPONENT,
            &fixture.backend.paths.binary_home,
            &fixture.backend.inventory,
        )
    }

    #[test]
    fn setup_places_the_app_the_link_and_the_plain_helper() {
        let fixture = installed();
        let app = linked_app(&fixture.launch).unwrap();
        assert_eq!(app.bundle, fixture.root.join("apps/basal").join(NAME));
        assert_eq!(
            fs::read_link(&fixture.launch).unwrap(),
            Path::new("../apps/basal/Automations.app/Contents/MacOS/ck-basal")
        );
        let worker = fixture.backend.paths.binary_home.join(WORKER);
        assert!(fs::symlink_metadata(&worker).unwrap().is_file());
        let row = fixture
            .backend
            .inventory
            .entry_for_path("managed-binary", &fixture.launch)
            .unwrap();
        assert_eq!(
            row[TREE_DIGEST].as_str().unwrap(),
            placed_tree(&fixture.launch).unwrap().unwrap()
        );
        assert_eq!(row["version"], "0.1.0");
        assert!(components::is_installed(
            COMPONENT,
            &fixture.backend.paths.binary_home,
            &fixture.backend.inventory
        ));
        assert_eq!(
            fs::read_to_string(fixture.root.join("licenses/basal/ck-basal.md")).unwrap(),
            "licenses of ck-basal"
        );
        assert!(inspect_mac(&fixture).unwrap().problems.is_empty());
    }

    #[test]
    fn setup_adopts_only_the_same_program_in_the_same_app() {
        for (change, adopted) in [
            ("nothing", true),
            ("a resource", false),
            ("the form", false),
        ] {
            let mut fixture = installed();
            let app = linked_app(&fixture.launch).unwrap();
            match change {
                "nothing" => {}
                "a resource" => {
                    fs::write(app.bundle.join("Contents/Info.plist"), "changed").unwrap();
                }
                _ => {
                    // The same bytes, taken out of the app: macOS refuses them.
                    let bytes = fs::read(&app.executable).unwrap();
                    fs::remove_file(&fixture.launch).unwrap();
                    fs::write(&fixture.launch, bytes).unwrap();
                }
            }
            let found = source(&fixture.index)
                .adopt_if_identical(COMPONENT, PRIMARY, &fixture.launch)
                .unwrap();
            assert_eq!(found.is_some(), adopted, "{change}");
            fixture.backend.inventory.release_lock();
        }
    }

    #[test]
    fn setup_repairs_an_app_that_is_missing_changed_or_no_longer_linked() {
        type Damage = fn(&Fixture);
        let damages: [(&str, &str, Damage); 5] = [
            ("the app is gone", "is missing", |fixture| {
                fs::remove_dir_all(fixture.root.join("apps")).unwrap();
            }),
            ("only the program is gone", "is missing", |fixture| {
                fs::remove_file(program_file(&fixture.launch)).unwrap();
            }),
            ("the link is gone", "is missing", |fixture| {
                fs::remove_file(&fixture.launch).unwrap();
            }),
            ("a resource changed", "has changed in its app", |fixture| {
                let app = linked_app(&fixture.launch).unwrap();
                fs::write(app.bundle.join("Contents/Info.plist"), "changed").unwrap();
            }),
            (
                "the program was taken out",
                "has changed in its app",
                |fixture| {
                    let bytes = fs::read(&fixture.launch).unwrap();
                    fs::remove_file(&fixture.launch).unwrap();
                    fs::write(&fixture.launch, bytes).unwrap();
                },
            ),
        ];
        for (case, words, damage) in damages {
            let mut fixture = installed();
            let whole = |fixture: &Fixture| {
                let mut all = tree(&fixture.root.join("bin"));
                all.extend(tree(&fixture.root.join("apps")));
                all
            };
            let before = whole(&fixture);
            damage(&fixture);
            let mut inspection = inspect_mac(&fixture).unwrap();
            assert_eq!(inspection.problems.len(), 1, "{case}");
            assert!(
                inspection.problems[0].contains(words),
                "{case}: {:?}",
                inspection.problems
            );
            inspection.source.runner = Box::new(MacTools);
            fixture.backend.inventory.start_transaction().unwrap();
            fixture
                .backend
                .place_repair_programs(COMPONENT, &mut inspection)
                .unwrap();
            commit(&mut fixture.backend);
            assert_eq!(whole(&fixture), before, "{case}");
            assert!(inspect_mac(&fixture).unwrap().problems.is_empty(), "{case}");
        }
    }

    #[test]
    fn setup_refuses_to_repair_through_a_link_that_it_did_not_make() {
        let fixture = installed();
        fs::remove_file(&fixture.launch).unwrap();
        std::os::unix::fs::symlink("/usr/bin/true", &fixture.launch).unwrap();
        let error = inspect_mac(&fixture).err().unwrap();
        assert!(
            error.contains("is a link that setup didn't make"),
            "{error}"
        );
    }

    #[test]
    fn removing_a_module_takes_its_app_its_link_and_its_helper() {
        let mut fixture = installed();
        fixture.backend.inventory.start_transaction().unwrap();
        fixture
            .backend
            .remove_component_binaries(COMPONENT)
            .unwrap();
        commit(&mut fixture.backend);
        assert_eq!(tree(&fixture.backend.paths.binary_home), []);
        assert!(!fixture.root.join("apps").exists());
        assert!(!fixture
            .backend
            .inventory
            .owns_path("managed-binary", &fixture.launch));
    }

    #[test]
    fn a_full_uninstall_removes_an_app_and_keeps_a_changed_one() {
        for changed in [false, true] {
            let mut fixture = installed();
            let app = linked_app(&fixture.launch).unwrap();
            if changed {
                fs::write(app.bundle.join("Contents/Info.plist"), "mine").unwrap();
            }
            fixture.backend.inventory.start_transaction().unwrap();
            let paths = fixture.backend.paths.runtime_paths.clone();
            let report = crate::setup::uninstall::uninstall(
                RuntimePlatform::Macos,
                &paths,
                None,
                &mut MacTools,
                &mut fixture.backend.inventory,
                &fixture.backend.paths.config_path.clone(),
                &[],
            )
            .unwrap();
            commit(&mut fixture.backend);
            assert_eq!(report.removed.contains(&app.bundle), !changed);
            assert_eq!(app.bundle.exists(), changed);
            assert_eq!(fixture.launch.is_symlink(), changed);
            assert_eq!(fixture.root.join("apps").exists(), changed);
            assert_eq!(
                report.retained.iter().any(|note| note.contains(NAME)),
                changed
            );
            let shown: Vec<_> = report.kept_app_lines().collect();
            let path = crate::setup::components::display_home_path(&app.bundle);
            let name = NAME.strip_suffix(".app").unwrap();
            assert_eq!(
                shown,
                if changed {
                    vec![format!("Kept {name} because it was changed: {path}")]
                } else {
                    Vec::new()
                }
            );
        }
    }

    const HELPER_APPS: [(&str, Option<&str>); 4] = [
        ("ck-cerebellum", Some("Computer Use.app")),
        ("ck-cerebellum-native-host", None),
        ("ck-cerebellum-pim", Some("Calendar Access.app")),
        ("ck-cerebellum-fda", Some("Mail Access.app")),
    ];

    /// A module with two helpers that have apps of their own.
    fn installed_with_helper_apps() -> Fixture {
        let root = ScratchDir::new("setup-helper-apps");
        let mut assets = Map::new();
        for (binary, app) in HELPER_APPS {
            let archive = root.join(format!("{binary}.zip"));
            let content = program(binary, "0.1.0");
            let entries = match app {
                Some(name) => app_entries(name, binary, &content, "io.cortexkit.test"),
                None => vec![(binary.to_owned(), content)],
            };
            write_zip(&archive, &entries);
            let asset = json!({
                "url": format!("file://{}", archive.display()),
                "sha256": components::digest_file(&archive).unwrap(),
                "reports": null,
                "bytes": fs::metadata(archive).unwrap().len(),
            });
            assets.insert(binary.into(), asset);
        }
        let index = serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 1,
            "components": {"cerebellum": {
                "version": "0.1.0", "release": "v0.1.0",
                "assets": {MAC.label(): assets},
            }},
        }))
        .unwrap();
        let index = SignedIndex::unsigned_fixture(index);
        let mut backend = super::super::super::tests::backend_without_user_manager(&root);
        backend.runner = Box::new(Mac(Service(Arc::default())));
        backend.runtime_status.live = true;
        let mut source = source(&index);
        backend.inventory.start_transaction().unwrap();
        components::install_component_for_target(
            Component::Cerebellum,
            MAC,
            &backend.paths.binary_home,
            &mut backend.inventory,
            &mut source,
        )
        .unwrap();
        commit(&mut backend);
        let launch = backend.paths.binary_home.join("ck-cerebellum");
        Fixture {
            root,
            backend,
            index,
            launch,
        }
    }

    fn inspect_helper_apps(fixture: &Fixture) -> Inspection {
        inspect(
            &fixture.index,
            MAC,
            Component::Cerebellum,
            &fixture.backend.paths.binary_home,
            &fixture.backend.inventory,
        )
        .unwrap()
    }

    #[test]
    fn setup_places_and_repairs_each_helpers_app_by_itself() {
        let mut fixture = installed_with_helper_apps();
        for (binary, app) in HELPER_APPS {
            let path = fixture.backend.paths.binary_home.join(binary);
            assert_eq!(
                linked_app(&path).map(|found| found.bundle),
                app.map(|name| fixture.root.join("apps/cerebellum").join(name)),
                "{binary}"
            );
        }
        assert!(inspect_helper_apps(&fixture).problems.is_empty());
        let before = tree(&fixture.root.join("apps"));
        fs::remove_dir_all(fixture.root.join("apps/cerebellum/Mail Access.app")).unwrap();
        let damaged = crate::setup::app_bundle::damaged_in(&fixture.backend.inventory).unwrap();
        assert_eq!(damaged.len(), 1);
        assert!(damaged[0].path.ends_with("bin/ck-cerebellum-fda"));
        assert_eq!(damaged[0].component, "cerebellum");

        let mut inspection = inspect_helper_apps(&fixture);
        assert_eq!(inspection.problems.len(), 1, "{:?}", inspection.problems);
        inspection.source.runner = Box::new(MacTools);
        fixture.backend.inventory.start_transaction().unwrap();
        fixture
            .backend
            .place_repair_programs(Component::Cerebellum, &mut inspection)
            .unwrap();
        commit(&mut fixture.backend);
        assert_eq!(tree(&fixture.root.join("apps")), before);
    }

    #[test]
    fn a_full_uninstall_leaves_none_of_a_modules_apps() {
        let mut fixture = installed_with_helper_apps();
        fixture.backend.inventory.start_transaction().unwrap();
        let paths = fixture.backend.paths.runtime_paths.clone();
        let config = fixture.backend.paths.config_path.clone();
        crate::setup::uninstall::uninstall(
            RuntimePlatform::Macos,
            &paths,
            None,
            &mut MacTools,
            &mut fixture.backend.inventory,
            &config,
            &[],
        )
        .unwrap();
        commit(&mut fixture.backend);
        assert!(!fixture.root.join("apps").exists());
        assert_eq!(tree(&fixture.backend.paths.binary_home), []);
    }

    // Which helpers a module has depends on the computer that removes it.
    #[cfg(target_os = "macos")]
    #[test]
    fn removing_the_module_removes_all_of_its_apps() {
        let mut fixture = installed_with_helper_apps();
        fixture.backend.inventory.start_transaction().unwrap();
        fixture
            .backend
            .remove_component_binaries(Component::Cerebellum)
            .unwrap();
        commit(&mut fixture.backend);
        assert!(!fixture.root.join("apps").exists());
    }
}

/// `ck setup synapse` is what the engine's own check names when the driver is
/// there and the program isn't.
#[cfg(target_os = "linux")]
#[test]
fn setup_of_the_engine_adds_a_missing_nvidia_part_only_with_the_driver() {
    let root = ScratchDir::new("setup-check-nvidia-part");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    let mut assets = Map::new();
    for binary in [
        "ck-synapse",
        "ck-synapse-worker-llama",
        "ck-synapse-worker-vulkan",
        cuda_bundle::WORKER,
    ] {
        let sha256 = "44".repeat(32);
        let asset = json!({"url": "https://example.invalid/a.zip", "sha256": sha256, "bytes": 100});
        assets.insert(binary.into(), asset);
        if binary == cuda_bundle::WORKER {
            continue;
        }
        let path = backend.paths.binary_home.join(binary);
        write_program(&path, &program(binary, "0.1.0"));
        let row = json!({
            "component": "synapse", "version": "0.1.0", "archive_sha256": sha256,
            "sha256": components::digest_file(&path).unwrap(),
        });
        let row = row.as_object().unwrap().clone();
        backend.inventory.record("managed-binary", &path, row);
    }
    let index = serde_json::from_value(json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": {"synapse": {"version": "0.1.0", "release": "v0.1.0",
                                   "assets": {"linux-x64": assets}}}
    }))
    .unwrap();
    let index = SignedIndex {
        bytes: Vec::new(),
        signature: String::new(),
        next_signature: None,
        index,
    };
    let inspect = |driver| {
        nvidia_driver::with(driver, || {
            inspect(
                &index,
                TARGET,
                Component::Synapse,
                &backend.paths.binary_home,
                &backend.inventory,
            )
        })
        .unwrap()
    };
    let without = inspect(false);
    assert!(without.problems.is_empty(), "{:?}", without.problems);
    assert_eq!(without.download_bytes, 300);
    let with = inspect(true);
    assert_eq!(with.problems.len(), 1);
    assert!(with.problems[0].ends_with("ck-synapse-worker-cuda is missing."));
    assert_eq!(with.download_bytes, 400);
    assert!(with
        .programs
        .iter()
        .any(|program| program.binary == cuda_bundle::WORKER));
}
