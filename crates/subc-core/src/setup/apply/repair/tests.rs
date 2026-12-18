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
