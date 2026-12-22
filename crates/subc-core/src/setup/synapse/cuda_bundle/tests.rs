use super::*;
use crate::setup::{
    components,
    install_journal::bootstrap::FileRecovery,
    model::UpgradeTarget,
    upgrade_assets::{self, PreparedUpgradeAsset, UpgradeAssetError, UpgradeAssetFetcher},
};
use cortexkit_test_support::ScratchDir;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{io::Write, time::Duration};

const DLL: &str = "cudart64_13.dll";
const OLD_DLL: &str = "cublas64_13.dll";
const LICENSE: &str = "licenses/cuda_cudart/LICENSE.txt";

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn archive(manifest: Value, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    let manifest = manifest.to_string();
    for (name, bytes) in
        std::iter::once((MANIFEST, manifest.as_bytes())).chain(files.iter().copied())
    {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn manifest(worker: &[u8], runtimes: &[(&str, &[u8])]) -> Value {
    let runtime: Vec<_> = runtimes.iter().map(|(name, bytes)| json!({
        "file": name, "sha256": digest(bytes), "component": "cuda_runtime", "source": format!("bin/x64/{name}")
    })).collect();
    json!({"schema": 1, "worker_sha256": digest(worker), "runtime_files": runtime, "driver": "system-installed"})
}

struct FixtureZip(Vec<u8>);

impl UpgradeAssetFetcher for FixtureZip {
    fn fetch_archive(
        &mut self,
        target: UpgradeTarget,
        platform: AlphaTarget,
        path: &Path,
    ) -> Result<String, UpgradeAssetError> {
        assert_eq!(target.binary, WORKER);
        assert_eq!(platform, AlphaTarget::WindowsX64);
        fs::write(path, &self.0).unwrap();
        Ok(digest(&self.0))
    }
}

fn prepare(bytes: Vec<u8>) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
    upgrade_assets::prepare_upgrade_asset(
        &mut FixtureZip(bytes),
        UpgradeTarget {
            component: Component::Synapse,
            binary: WORKER,
            module_id: None,
        },
        AlphaTarget::WindowsX64,
    )
}

#[test]
fn synapse_cuda_bundle_refuses_bad_schema_hashes_paths_and_missing_files() {
    let good = manifest(b"worker", &[(DLL, b"runtime")]);
    let mut newer = good.clone();
    newer["schema"] = json!(2);
    let files = [(EXE, &b"worker"[..]), (DLL, &b"runtime"[..])];
    for (manifest, files, expected) in [
        (newer, &files[..], "unknown CUDA bundle manifest schema"),
        (manifest(b"wrong", &[(DLL, b"runtime")]), &files[..], EXE),
        (manifest(b"worker", &[(DLL, b"wrong")]), &files[..], DLL),
        (
            manifest(b"worker", &[("../escape.dll", b"runtime")]),
            &files[..],
            "filename",
        ),
        (
            manifest(b"worker", &[(r"dir\escape.dll", b"runtime")]),
            &files[..],
            "filename",
        ),
        (good, &files[..1], "did not contain"),
    ] {
        let error = prepare(archive(manifest, files)).unwrap_err();
        assert!(
            matches!(error, UpgradeAssetError::Extraction { reason, .. } if reason.contains(expected))
        );
    }
}

#[test]
fn synapse_cuda_repair_restores_owned_runtime_and_license_from_the_same_bundle() {
    let root = ScratchDir::new("setup-repair-cuda-sidecars");
    let mut inventory = Inventory::load_locked(
        root.join("installer-manifest.json"),
        "windows-x64",
        "CUDA test",
        Duration::from_secs(2),
    )
    .unwrap();
    let worker = root.join("bin").join(EXE);
    let runtime = root.join("bin").join(DLL);
    let license = root.join("share/synapse").join(LICENSE);
    let asset = prepare(archive(
        manifest(b"worker", &[(DLL, b"runtime")]),
        &[(EXE, b"worker"), (DLL, b"runtime"), (LICENSE, b"license")],
    ))
    .unwrap();
    let bundle = asset.cuda_bundle.as_ref().unwrap();
    inventory.start_transaction().unwrap();
    bundle
        .place(&worker, &asset.candidate, &mut inventory)
        .unwrap();
    inventory.commit_transaction(&mut FileRecovery).unwrap();
    fs::write(&runtime, b"changed").unwrap();
    fs::remove_file(&license).unwrap();
    inventory.start_transaction().unwrap();
    bundle
        .repair(&worker, &asset.candidate, &mut inventory)
        .unwrap();
    assert_eq!(fs::read(&runtime).unwrap(), b"runtime");
    assert_eq!(fs::read(&license).unwrap(), b"license");
    inventory.undo_transaction(&mut FileRecovery).unwrap();
    assert_eq!(fs::read(&runtime).unwrap(), b"changed");
    assert!(!license.exists());
    asset.cleanup();
}

#[test]
fn release_notices_cuda_extracts_the_root_notice_alongside_vendor_licenses() {
    let asset = prepare(archive(
        manifest(b"worker", &[]),
        &[
            (EXE, b"worker"),
            (LICENSE, b"vendor license"),
            (crate::setup::release_notices::NAME, b"release license"),
        ],
    ))
    .unwrap();
    assert_eq!(asset.notices.as_deref(), Some("release license"));
    assert_eq!(
        fs::read(asset.candidate.with_file_name(LICENSE)).unwrap(),
        b"vendor license"
    );
    asset.cleanup();
}

#[test]
fn synapse_cuda_bundle_places_only_selected_files_and_manages_replacement_undo_and_removal() {
    let root = ScratchDir::new("setup-synapse-cuda");
    let data = root.join("data");
    let mut inventory = Inventory::load_locked(
        data.join("installer-manifest.json"),
        "windows-x64",
        "CUDA test",
        Duration::from_secs(2),
    )
    .unwrap();
    let bin = root.join("bin");
    let worker = bin.join(EXE);
    let dll = bin.join(DLL);
    let retired = bin.join(OLD_DLL);
    let license = data.join("share/synapse").join(LICENSE);
    let first = prepare(archive(
        manifest(b"worker", &[(DLL, b"runtime"), (OLD_DLL, b"old runtime")]),
        &[
            (EXE, b"worker"),
            (DLL, b"runtime"),
            (OLD_DLL, b"old runtime"),
            (LICENSE, b"license"),
            ("unlisted.dll", b"ignore"),
        ],
    ))
    .unwrap();
    let staging = first.candidate.parent().unwrap();
    assert!(!staging.join(MANIFEST).exists());
    assert!(!staging.join("unlisted.dll").exists());

    let place = |inventory: &mut Inventory, asset: &PreparedUpgradeAsset| {
        inventory.start_transaction().unwrap();
        inventory
            .transaction()
            .unwrap()
            .replace(&worker, &asset.candidate)
            .unwrap();
        asset
            .cuda_bundle
            .as_ref()
            .unwrap()
            .place(&worker, &asset.candidate, inventory)
            .unwrap();
    };
    place(&mut inventory, &first);
    inventory.commit_transaction(&mut FileRecovery).unwrap();
    first.cleanup();
    for (path, bytes) in [
        (&dll, &b"runtime"[..]),
        (&retired, &b"old runtime"[..]),
        (&license, &b"license"[..]),
    ] {
        assert_eq!(fs::read(path).unwrap(), bytes);
        let row = inventory.entry_for_path(KIND, path).unwrap();
        assert_eq!(row["component"], "synapse");
        assert_eq!(row[ASSET_FIELD], WORKER);
        assert_eq!(row["sha256"], digest(bytes));
    }

    let replacement = prepare(archive(
        manifest(b"new worker", &[(DLL, b"new runtime")]),
        &[
            (EXE, b"new worker"),
            (DLL, b"new runtime"),
            (LICENSE, b"new license"),
        ],
    ))
    .unwrap();
    place(&mut inventory, &replacement);
    assert_eq!(fs::read(&worker).unwrap(), b"new worker");
    assert_eq!(fs::read(&dll).unwrap(), b"new runtime");
    assert!(!retired.exists());
    assert!(!inventory.owns_path(KIND, &retired));
    inventory.undo_transaction(&mut FileRecovery).unwrap();
    assert_eq!(fs::read(&worker).unwrap(), b"worker");
    assert_eq!(fs::read(&dll).unwrap(), b"runtime");
    assert_eq!(fs::read(&license).unwrap(), b"license");
    assert_eq!(fs::read(&retired).unwrap(), b"old runtime");
    assert_eq!(
        inventory.entry_for_path(KIND, &dll).unwrap()["sha256"],
        digest(b"runtime")
    );
    assert!(inventory.owns_path(KIND, &retired));
    replacement.cleanup();

    inventory.start_transaction().unwrap();
    for path in components::removal_binary_paths(Component::Synapse, &bin, &inventory).unwrap() {
        if inventory.owns_path(KIND, &path) {
            inventory.transaction().unwrap().remove(&path).unwrap();
            inventory.remove_owned_path(KIND, &path);
        }
    }
    inventory.commit_transaction(&mut FileRecovery).unwrap();
    for path in [dll, retired, license] {
        assert!(
            !path.exists(),
            "{} survived Synapse removal",
            path.display()
        );
        assert!(!inventory.owns_path(KIND, &path));
    }
}
