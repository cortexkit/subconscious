use super::*;
use crate::setup::{
    install_lock,
    runtime::{CommandResult, CommandRunner},
};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

/// Answers for one module and notes that it was stopped.
struct Service {
    module: &'static str,
    stopped: Arc<Mutex<bool>>,
}

impl CommandRunner for Service {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let mut stopped = self.stopped.lock().unwrap();
        let module = self.module;
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let stdout = match args.as_slice() {
            ["--json", "catalog"] => "[]".into(),
            ["--json", "module", "list"] => {
                serde_json::json!({"modules": [{"module_id": module, "enabled": !*stopped}]})
                    .to_string()
            }
            ["--json", "provenance", id] if *id == module => {
                let observed = if *stopped {
                    serde_json::json!({"running_image": {"reason": "not_running"}})
                } else {
                    serde_json::json!({"pid": 1, "spawned_at_ms": 1, "running_image": {"status": "match"}})
                };
                serde_json::json!({"modules": [{"module_id": module, "daemon_observed": observed}]})
                    .to_string()
            }
            ["module", "stop", id] if *id == module => {
                *stopped = true;
                "stop acknowledged".into()
            }
            ["--user", "is-active", ..] if program == "systemctl" => "active".into(),
            ["--user", "is-enabled", ..] if program == "systemctl" => "enabled".into(),
            _ => panic!("unexpected command {program} {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            stdout,
            ..Default::default()
        })
    }
}

/// A backend in which exactly the programs in `binaries` of one part are ready
/// to be replaced.
fn backend(
    root: &Path,
    component: Component,
    platform: AlphaTarget,
    binaries: &[&'static str],
) -> (SystemUpgradeBackend, UpgradeTarget, Arc<Mutex<bool>>) {
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let id = component.module_id().unwrap();
    let main = UpgradeTarget {
        component,
        binary: binaries[0],
        module_id: Some(id),
    };
    let mut backend = tests::managed_backend(root, main, &bin.join(main.binary));
    backend.platform = platform;
    for (index, binary) in binaries.iter().copied().enumerate() {
        let target = UpgradeTarget {
            component,
            binary,
            module_id: (index == 0).then_some(id),
        };
        let destination = bin.join(binary);
        backend.targets.insert(
            target.label().into(),
            ManagedUpgradeTarget {
                target,
                destination: destination.clone(),
                installed_version: "0.1.0".into(),
                installed_archive_sha256: None,
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            },
        );
        backend
            .inventory
            .record("managed-binary", &destination, serde_json::Map::new());
        let candidate = root.join(format!("candidate-{binary}"));
        for (path, text) in [(&destination, "old"), (&candidate, "new")] {
            fs::write(path, format!("#!/bin/sh\necho {text}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        backend.prepared.insert(
            target.label().into(),
            PreparedUpgradeAsset::test_candidate(candidate, target),
        );
    }
    backend.inventory.save().unwrap();
    let stopped = Arc::new(Mutex::new(false));
    backend.runner = Box::new(Service {
        module: id,
        stopped: stopped.clone(),
    });
    backend.inventory = Inventory::load_locked(
        backend.inventory.manifest(),
        platform.label(),
        "stop test",
        install_lock::WAIT,
    )
    .unwrap();
    (backend, main, stopped)
}

/// Some parts have helper programs on one system and none on another.
#[test]
fn every_part_that_stops_first_can_be_updated_on_every_system() {
    let mut alone = 0;
    for platform in AlphaTarget::ALL {
        for component in Component::ALL
            .into_iter()
            .filter(|component| component.stops_before_upgrade_on(platform))
        {
            let binaries = components::component_binaries_for_target(component, platform);
            alone += usize::from(binaries.len() == 1);
            let root = cortexkit_test_support::ScratchDir::new("upgrade-stop");
            let (mut backend, main, stopped) = backend(&root, component, platform, binaries);
            for binary in binaries {
                let target = backend.targets[*binary].target;
                backend.create_rollback_copy(target).unwrap();
            }
            backend
                .stop_module(main, Duration::from_secs(1))
                .unwrap_or_else(|error| panic!("{component} on {platform}: {error}"));
            assert!(*stopped.lock().unwrap(), "{component} on {platform}");
        }
    }
    assert!(alone > 0, "a release of one program is no longer covered");
}

#[test]
fn a_part_is_never_stopped_without_the_helpers_that_its_system_needs() {
    let root = cortexkit_test_support::ScratchDir::new("upgrade-stop-pair");
    let (mut backend, main, stopped) = backend(
        &root,
        Component::Basal,
        AlphaTarget::LinuxX64,
        &["ck-basal"],
    );
    backend.create_rollback_copy(main).unwrap();
    let error = backend
        .stop_module(main, Duration::from_secs(1))
        .unwrap_err();
    assert!(error.contains("no managed worker"), "{error}");
    assert!(!*stopped.lock().unwrap());
}
