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

const EXE: &str = "ck-synapse-worker-cuda.exe";
const DLL: &str = "cudart64_13.dll";
const OLD_DLL: &str = "cublas64_13.dll";
const LICENSE: &str = "licenses/cuda_cudart/LICENSE.txt";

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(in crate::setup) fn archive(manifest: Value, files: &[(&str, &[u8])]) -> Vec<u8> {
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

pub(in crate::setup) fn manifest(worker: &[u8], runtimes: &[(&str, &[u8])]) -> Value {
    let runtime: Vec<_> = runtimes.iter().map(|(name, bytes)| json!({
        "file": name, "sha256": digest(bytes), "component": "cuda_runtime", "source": format!("bin/x64/{name}")
    })).collect();
    json!({"schema": 1, "worker_sha256": digest(worker), "runtime_files": runtime, "driver": "system-installed"})
}

/// One archive for whatever is asked for.
pub(in crate::setup) struct FixtureZip(pub Vec<u8>);

impl UpgradeAssetFetcher for FixtureZip {
    fn fetch_archive(
        &mut self,
        target: UpgradeTarget,
        platform: AlphaTarget,
        path: &Path,
    ) -> Result<String, UpgradeAssetError> {
        assert!(applies(target.component, platform, target.binary));
        fs::write(path, &self.0).unwrap();
        Ok(digest(&self.0))
    }
}

fn prepare(bytes: Vec<u8>) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
    prepare_for(AlphaTarget::WindowsX64, bytes)
}

fn prepare_for(
    platform: AlphaTarget,
    bytes: Vec<u8>,
) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
    upgrade_assets::prepare_upgrade_asset(
        &mut FixtureZip(bytes),
        UpgradeTarget {
            component: Component::Synapse,
            binary: WORKER,
            module_id: None,
        },
        platform,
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

const LINUX: [AlphaTarget; 2] = [AlphaTarget::LinuxX64, AlphaTarget::LinuxArm64];
const SO: &str = "libcublas.so.13";

#[test]
fn synapse_cuda_linux_bundle_places_its_libraries_beside_the_program() {
    for platform in LINUX {
        let root = ScratchDir::new("setup-synapse-cuda-linux");
        let data = root.join("data");
        let bin = data.join("bin");
        let mut inventory = Inventory::load_locked(
            data.join("installer-manifest.json"),
            platform.label(),
            "CUDA test",
            Duration::from_secs(2),
        )
        .unwrap();
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let described = manifest(b"worker", &[(SO, b"library")]).to_string();
        // The archive marks everything executable. Only the program may be.
        for (name, bytes) in [
            (MANIFEST, described.as_bytes()),
            (WORKER, b"worker"),
            (SO, b"library"),
            (LICENSE, b"license"),
        ] {
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o777);
            zip.start_file(name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        let asset = prepare_for(platform, zip.finish().unwrap().into_inner()).unwrap();
        assert_eq!(asset.names.binary, WORKER);
        let worker = bin.join(WORKER);
        inventory.start_transaction().unwrap();
        let bundle = asset.cuda_bundle.as_ref().unwrap();
        assert!(bundle.has_side_files());
        bundle
            .place(&worker, &asset.candidate, &mut inventory)
            .unwrap();
        inventory.commit_transaction(&mut FileRecovery).unwrap();
        let library = bin.join(SO);
        let license = data.join("share/synapse").join(LICENSE);
        assert_eq!(fs::read(&library).unwrap(), b"library");
        assert_eq!(fs::read(&license).unwrap(), b"license");
        assert_eq!(
            owned_paths(&bin, &inventory)
                .unwrap()
                .into_iter()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([library.clone(), license.clone()])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for path in [&library, &license] {
                assert_eq!(
                    fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o644,
                    "{}",
                    path.display()
                );
            }
        }
        asset.cleanup();
    }
}

#[test]
fn synapse_cuda_linux_bundle_refuses_changed_libraries_links_and_other_names() {
    let refused = |bytes: Vec<u8>, expected: &str| {
        for platform in LINUX {
            let error = prepare_for(platform, bytes.clone()).unwrap_err();
            assert!(
                matches!(&error, UpgradeAssetError::Extraction { reason, .. } if reason.contains(expected)),
                "{expected}: {error}"
            );
        }
    };
    let files = [(WORKER, &b"worker"[..]), (SO, &b"library"[..])];
    refused(
        archive(manifest(b"worker", &[(SO, b"another")]), &files),
        "SHA-256 mismatch",
    );
    refused(
        archive(manifest(b"another", &[(SO, b"library")]), &files),
        "SHA-256 mismatch",
    );
    refused(
        archive(manifest(b"worker", &[(SO, b"library")]), &files[..1]),
        "did not contain",
    );
    let mut newer = manifest(b"worker", &[(SO, b"library")]);
    newer["schema"] = json!(2);
    refused(archive(newer, &files), "manifest schema");
    refused(
        archive(json!({"schema": 1}), &files),
        "invalid CUDA bundle manifest",
    );
    for name in [
        "../libx.so",
        "lib..so",
        "lib/x.so",
        "/libx.so",
        "x.so",
        "libx.sox",
        "libx.a",
        "libxso",
        "ck-synapse",
        "libx.so\u{0}",
        "",
    ] {
        refused(
            archive(
                manifest(b"worker", &[(name, b"library")]),
                &[(WORKER, b"worker")],
            ),
            "runtime filename",
        );
    }
    for path in ["licenses/../../escape", "licenses/a/../b"] {
        refused(
            archive(
                manifest(b"worker", &[]),
                &[(WORKER, b"worker"), (path, b"text")],
            ),
            "archive entry",
        );
    }
    for link in [SO, "licenses/link"] {
        let runtimes = [(SO, &b"library"[..])];
        let listed = if link == SO { &runtimes[..] } else { &[] };
        let mut zip = zip::ZipWriter::new(io::Cursor::new(archive(
            manifest(b"worker", listed),
            &files[..1],
        )));
        zip = zip::ZipWriter::new_append(zip.finish().unwrap()).unwrap();
        zip.add_symlink(
            link,
            "/etc/passwd",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        refused(zip.finish().unwrap().into_inner(), "symlink entry");
    }
}

#[test]
fn synapse_cuda_linux_library_names() {
    for name in [
        "libx.so",
        "libx.so.13",
        "libcublasLt.so.13",
        "libstdc++.so.6",
    ] {
        assert!(linux_library(name), "{name}");
    }
}

#[test]
fn synapse_cuda_linux_archive_without_a_manifest_places_the_program_alone() {
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    for (name, bytes) in [(WORKER, b"worker"), (SO, b"unlist")] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    for platform in LINUX {
        let asset = prepare_for(platform, bytes.clone()).unwrap();
        assert_eq!(fs::read(&asset.candidate).unwrap(), b"worker");
        let root = ScratchDir::new("setup-synapse-cuda-alone");
        let mut inventory = Inventory::load_locked(
            root.join("installer-manifest.json"),
            platform.label(),
            "CUDA test",
            Duration::from_secs(2),
        )
        .unwrap();
        let bundle = asset.cuda_bundle.as_ref().unwrap();
        assert!(!bundle.has_side_files());
        inventory.start_transaction().unwrap();
        bundle
            .place(
                &root.join("bin").join(WORKER),
                &asset.candidate,
                &mut inventory,
            )
            .unwrap();
        inventory.commit_transaction(&mut FileRecovery).unwrap();
        assert!(!root.join("bin").join(SO).exists());
        asset.cleanup();
    }
    // Windows releases always had a manifest.
    let error = prepare(bytes).unwrap_err();
    assert!(error.to_string().contains("manifest.json"), "{error}");
}

#[test]
fn doctor_misses_the_nvidia_part_only_on_a_computer_with_the_driver() {
    use crate::setup::{local_mcp::missing_nvidia_part, synapse::nvidia_driver};

    let root = ScratchDir::new("doctor-nvidia-part");
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let mut inventory = Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
    let missing = |driver, inventory: &Inventory| {
        nvidia_driver::with(driver, || {
            missing_nvidia_part(&bin, AlphaTarget::LinuxX64, inventory).unwrap()
        })
    };
    // The engine was installed without this part.
    assert_eq!(missing(true, &inventory), None);
    let worker = bin.join(WORKER);
    let library = bin.join(SO);
    inventory.record(KIND, &worker, Map::new());
    inventory.record(
        KIND,
        &library,
        json!({"component": "synapse", "release_asset": WORKER})
            .as_object()
            .unwrap()
            .clone(),
    );
    for (path, present) in [(&worker, None), (&library, Some(&worker))] {
        if let Some(present) = present {
            fs::write(present, b"worker").unwrap();
        }
        let found = missing(true, &inventory).unwrap();
        assert_eq!(&found.path, path);
        assert!(found.missing);
        assert_eq!(found.component, Component::Synapse);
        assert_eq!(missing(false, &inventory), None);
    }
    fs::write(&library, b"library").unwrap();
    assert_eq!(missing(true, &inventory), None);
}
