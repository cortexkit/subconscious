//! The engine's program for NVIDIA cards during an update: it comes and goes
//! with a new version of the engine, by whether NVIDIA's driver is there.

use super::*;
use crate::{
    setup::{
        install_journal::files,
        planner::plan_upgrade,
        synapse::cuda_bundle::tests::{archive, manifest, FixtureZip},
        update_cache::{CachedRelease, UPDATE_CACHE_FORMAT_VERSION},
        upgrade_backup::plan_backup_at,
        UpgradeOperation,
    },
    window::{RevertOutcome, Windows},
};
use cortexkit_test_support::ScratchDir;
use serde_json::json;
use std::os::unix::fs::PermissionsExt as _;

const ENGINE: &str = "ck-synapse";
const LIBRARY: &str = "libcublas.so.13";
const LICENSE: &str = "licenses/cuda_cudart/LICENSE.txt";

fn target(binary: &'static str) -> UpgradeTarget {
    let component = if binary == "ck-aft" {
        Component::Aft
    } else {
        Component::Synapse
    };
    UpgradeTarget {
        component,
        binary,
        module_id: components::supervised_module_id(binary),
    }
}

struct Rig {
    root: ScratchDir,
    backend: SystemUpgradeBackend,
    discovered: Vec<ManagedUpgradeTarget>,
    observed: UpgradeObserved,
    index: ReleaseIndex,
    plan: super::super::UpgradePlan,
}

impl Rig {
    /// An installation of the engine 0.1.0 and AFT, and a release list with new
    /// versions of `changed`.
    fn new(with_part: bool, changed: &[&str]) -> Self {
        let root = ScratchDir::new("nvidia-part-update");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let mut backend = tests::managed_backend(&root, target(ENGINE), &bin.join(ENGINE));
        backend.platform = components::host_alpha_target();
        let mut programs = vec![
            ENGINE,
            "ck-synapse-worker-llama",
            "ck-synapse-worker-vulkan",
            "ck-aft",
        ];
        programs.extend(with_part.then_some(cuda_bundle::WORKER));
        for binary in programs {
            let path = bin.join(binary);
            tests::version_binary(&path, "0.1.0");
            let row = json!({
                "component": target(binary).component.label(), "version": "0.1.0",
                "sha256": files::digest(&path).unwrap(), "archive_sha256": "33".repeat(32),
            });
            let row = row.as_object().unwrap().clone();
            // The helper has recorded the engine without its digests.
            backend.inventory.remove_owned_path("managed-binary", &path);
            backend.inventory.record("managed-binary", &path, row);
        }
        if with_part {
            for (path, bytes) in Self::side_files(&root) {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
                let row = json!({
                    "component": "synapse", "release_asset": cuda_bundle::WORKER,
                    "sha256": files::digest(&path).unwrap(),
                });
                let row = row.as_object().unwrap().clone();
                backend.inventory.record("managed-binary", &path, row);
            }
            let notices = Self::notices(&root);
            fs::create_dir_all(notices.parent().unwrap()).unwrap();
            fs::write(notices, "licenses of the program").unwrap();
        }
        let config = root.join("subc.jsonc");
        // Without its own data home, the undo would read this computer's real one.
        let settings = json!({
            "version": 1,
            "storage": {"backend": "sqlite", "data_home": root.join("data")},
        });
        fs::write(&config, settings.to_string()).unwrap();
        let row = serde_json::Map::new();
        backend.inventory.record("configuration", &config, row);
        backend.inventory.save().unwrap();

        let digest = |binary: &str| {
            if changed.contains(&binary) {
                "11".repeat(32)
            } else {
                "33".repeat(32)
            }
        };
        let listed = |binaries: &[&str]| {
            binaries
                .iter()
                .map(|binary| {
                    let asset = json!({
                        "url": "https://example.invalid/program.zip",
                        "sha256": digest(binary), "bytes": 1000,
                    });
                    (binary.to_string(), asset)
                })
                .collect::<serde_json::Map<_, _>>()
        };
        let platform = backend.platform.label();
        let engine = listed(&[
            ENGINE,
            "ck-synapse-worker-llama",
            cuda_bundle::WORKER,
            "ck-synapse-worker-vulkan",
        ]);
        let index: ReleaseIndex = serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 0,
            "components": {
                "synapse": {"release": "v0.2.0", "version": "0.2.0", "assets": {platform: engine}},
                "aft": {"release": "v0.2.0", "version": "0.2.0",
                        "assets": {platform: listed(&["ck-aft"])}},
            },
        }))
        .unwrap();
        backend.assets = ReleaseUpgradeAssetFetcher::from_index(index.clone());

        let discovered =
            discover_managed_upgrade_targets(&backend.inventory, &backend.executable, None)
                .unwrap();
        let metadata = UpdateMetadata {
            format_version: UPDATE_CACHE_FORMAT_VERSION,
            checked_at_unix_secs: 0,
            targets: discovered
                .iter()
                .map(|item| {
                    let release = CachedRelease {
                        version: "0.2.0".into(),
                        sha256: Some(digest(item.target.label())),
                        reports_release_version: true,
                    };
                    (item.target.label().into(), release)
                })
                .collect(),
        };
        let observed =
            observed_upgrade_targets(&metadata, &discovered, Ok(BTreeSet::new()), Some(&index));
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{}", plan.render());
        for item in &discovered {
            let label = item.target.label();
            backend.targets.insert(label.into(), item.clone());
            if item.installed_version.is_empty() {
                backend.new_companions.insert(label.into());
            }
            backend.set_expected_version(item.target, "0.2.0".into());
        }
        Self {
            root,
            backend,
            discovered,
            observed,
            index,
            plan,
        }
    }

    fn side_files(root: &Path) -> [(PathBuf, &'static [u8]); 2] {
        [
            (root.join("bin").join(LIBRARY), b"library \x00\xff"),
            (root.join("share/synapse").join(LICENSE), b"license"),
        ]
    }

    fn notices(root: &Path) -> PathBuf {
        super::super::release_notices::path(root, Component::Synapse, cuda_bundle::WORKER).unwrap()
    }

    /// Every file of the part, with what is in it.
    fn part(&self) -> BTreeMap<PathBuf, Option<(Vec<u8>, u32)>> {
        Self::side_files(&self.root)
            .into_iter()
            .map(|(path, _)| path)
            .chain([
                self.root.join("bin").join(cuda_bundle::WORKER),
                Self::notices(&self.root),
            ])
            .map(|path| {
                let bytes = fs::read(&path).ok();
                let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                let found = bytes.map(|bytes| (bytes, mode()));
                (path, found)
            })
            .collect()
    }

    fn placed(&self) -> Vec<&'static str> {
        self.plan
            .operations
            .iter()
            .filter_map(|operation| match operation {
                UpgradeOperation::ReplaceDestination { target } => Some(target.binary),
                _ => None,
            })
            .collect()
    }

    fn backup(&self) -> super::super::UpgradeBackupPlan {
        plan_backup_at(
            self.root.path().to_owned(),
            &self.backend.inventory,
            &self.plan,
            &self.discovered,
            &self.index,
            None,
            false,
        )
        .unwrap()
    }

    /// Carry out what the plan replaces, with a backup.
    fn update(&mut self) {
        let candidate = self.root.join("new-program");
        tests::version_binary(&candidate, "0.2.0");
        let bytes = fs::read(&candidate).unwrap();
        let placed = self.placed();
        let root = self.root.path().to_owned();
        let backend = &mut self.backend;
        let backup = plan_backup_at(
            root.clone(),
            &backend.inventory,
            &self.plan,
            &self.discovered,
            &self.index,
            None,
            false,
        )
        .unwrap();
        backup
            .apply(None, true, || {
                for binary in placed {
                    let target = target(binary);
                    if binary == cuda_bundle::WORKER {
                        let zip = archive(
                            manifest(&bytes, &[(LIBRARY, b"new library")]),
                            &[(binary, &bytes), (LIBRARY, b"new library")],
                        );
                        let prepared =
                            prepare_upgrade_asset(&mut FixtureZip(zip), target, backend.platform)
                                .unwrap();
                        backend.prepared.insert(binary.into(), prepared);
                    } else {
                        tests::stage_candidate(backend, &root, target, &bytes);
                    }
                    backend.create_rollback_copy(target).unwrap();
                    backend.replace_destination(target).unwrap();
                    backend.warm_execute(target).unwrap();
                    backend.post_verify(target).unwrap();
                    backend.finish_verified(target).unwrap();
                }
            })
            .unwrap();
    }

    fn undo(self) -> ScratchDir {
        let Self { root, backend, .. } = self;
        drop(backend);
        let result = Windows::at(&root, None).unwrap().undo_with_test_stack();
        assert_eq!(
            result.outcome,
            RevertOutcome::Reverted,
            "{}",
            result.human()
        );
        root
    }
}

fn contents(part: &BTreeMap<PathBuf, Option<(Vec<u8>, u32)>>) -> bool {
    let present = part.values().filter(|file| file.is_some()).count();
    assert!(present == 0 || present == part.len(), "{part:?}");
    present > 0
}

#[test]
fn nvidia_part_goes_with_a_new_engine_without_the_driver_and_undo_brings_it_back() {
    let mut rig = Rig::new(true, &[ENGINE, cuda_bundle::WORKER]);
    let before = rig.part();
    let rows = rig.backend.inventory.paths_for_kind("managed-binary");
    assert_eq!(rig.placed(), [ENGINE]);
    // The files that go need space in the backup.
    let removed: u64 = before
        .values()
        .map(|file| file.as_ref().unwrap().0.len() as u64)
        .sum();
    let engine = fs::metadata(rig.root.join("bin").join(ENGINE))
        .unwrap()
        .len();
    assert_eq!(rig.backup().bytes, removed + engine);

    rig.update();

    assert!(!contents(&rig.part()));
    for path in before.keys() {
        assert!(!rig.backend.inventory.owns_path("managed-binary", path));
    }
    let sentence = rig.backend.removed_nvidia_part().unwrap();
    assert_eq!(
        sentence,
        "Local AI Engine: the part for NVIDIA cards was removed, because this computer has no NVIDIA driver."
    );
    let told = rig.backend.lines.printed.iter();
    assert_eq!(told.filter(|line| *line == sentence).count(), 1);

    let manifest = rig.root.join("installer-manifest.json");
    let paths = before.clone();
    let _root = rig.undo();
    for (path, file) in paths {
        let (bytes, mode) = file.unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        let now = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(now, mode, "{}", path.display());
    }
    let inventory = Inventory::load_snapshot(manifest, "test").unwrap();
    let restored = inventory.paths_for_kind("managed-binary");
    assert_eq!(
        restored.into_iter().collect::<BTreeSet<_>>(),
        rows.into_iter().collect()
    );
}

#[test]
fn nvidia_part_stays_when_an_update_has_no_new_engine() {
    for driver in [true, false] {
        nvidia_driver::with(driver, || {
            let mut rig = Rig::new(true, &["ck-aft"]);
            let before = rig.part();
            assert_eq!(rig.placed(), ["ck-aft"]);
            rig.update();
            assert_eq!(rig.part(), before);
            assert_eq!(rig.backend.removed_nvidia_part(), None);
        });
    }
}

#[test]
fn nvidia_part_that_somebody_changed_stays_and_does_not_stop_the_engine() {
    for link in [false, true] {
        let mut rig = Rig::new(true, &[ENGINE, cuda_bundle::WORKER]);
        let library = rig.root.join("bin").join(LIBRARY);
        fs::write(rig.root.join("another"), b"another library").unwrap();
        fs::remove_file(&library).unwrap();
        if link {
            std::os::unix::fs::symlink(rig.root.join("another"), &library).unwrap();
        } else {
            fs::copy(rig.root.join("another"), &library).unwrap();
        }
        let before = rig.part();
        rig.update();
        assert_eq!(rig.part(), before);
        assert_eq!(rig.backend.removed_nvidia_part(), None);
        let engine = rig.root.join("bin").join(ENGINE);
        assert_eq!(binary_version(&engine).unwrap(), "0.2.0");
    }
}

#[test]
fn nvidia_part_comes_with_a_new_engine_on_a_computer_with_the_driver() {
    nvidia_driver::with(true, || {
        let mut rig = Rig::new(false, &[ENGINE, cuda_bundle::WORKER]);
        assert_eq!(rig.placed(), [ENGINE, cuda_bundle::WORKER]);
        let needed = rig.backup().needed_bytes() - rig.backup().bytes;
        // The placed copies come when the download has gone.
        assert_eq!(needed, 2 * cuda_bundle::UNPACKED_BYTES);
        rig.update();
        let bin = rig.root.join("bin");
        assert_eq!(fs::read(bin.join(LIBRARY)).unwrap(), b"new library");
        assert!(rig
            .backend
            .inventory
            .owns_path("binary-placement", &bin.join(cuda_bundle::WORKER)));
        let _root = rig.undo();
        for name in [LIBRARY, cuda_bundle::WORKER] {
            assert!(!bin.join(name).exists(), "{name}");
        }
    });
}

#[test]
fn missing_nvidia_part_is_no_update_of_its_own() {
    nvidia_driver::with(true, || {
        let rig = Rig::new(false, &["ck-aft"]);
        assert!(rig
            .discovered
            .iter()
            .any(|item| item.target.binary == cuda_bundle::WORKER));
        assert_eq!(rig.placed(), ["ck-aft"]);
        assert!(!rig.observed.roster.contains(&target(cuda_bundle::WORKER)));
    });
}

/// Windows replaces the engine and its programs as one group.
#[test]
fn nvidia_part_joins_the_group_of_a_new_engine_on_windows() {
    let part = target(cuda_bundle::WORKER);
    let mut observed = UpgradeObserved::for_roster(vec![target(ENGINE), part]);
    observed.platform = super::super::PlatformObservation::Supported(AlphaTarget::WindowsX64);
    observed.daemon_unreachable_reason = None;
    observed.targets = BTreeMap::from([
        (
            ENGINE.into(),
            UpgradeState::UpdateAvailable {
                from: "0.1.0".into(),
                to: "0.2.0".into(),
                reason: None,
            },
        ),
        (
            part.label().into(),
            UpgradeState::FirstPlacement { to: "0.2.0".into() },
        ),
    ]);
    let plan = plan_upgrade(&observed);
    assert!(plan
        .operations
        .contains(&UpgradeOperation::ReplaceDestination { target: part }));
    assert!(plan.outcomes.iter().any(|outcome| matches!(
        outcome,
        super::super::PlanOutcome::UpgradeAvailable { target, .. } if *target == part
    )));
}
