//! What setup writes and what the service takes for a standard installation
//! come from one table. These tests write with setup's own steps and let the
//! service judge the result.

use std::collections::BTreeSet;

use super::super::{
    components::{component_binaries_for_target, component_optional_binaries_for_target},
    local_mcp, message_plane,
    model::{AlphaTarget, Component},
    synapse::cuda_bundle,
};
use super::*;
use cortexkit_test_support::ScratchDir;
use standard::{Installation, System};

fn system(target: AlphaTarget) -> System {
    match target {
        AlphaTarget::DarwinArm64 | AlphaTarget::DarwinX64 => System::Macos,
        AlphaTarget::LinuxX64 | AlphaTarget::LinuxArm64 => System::Linux,
        AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64 => System::Windows,
    }
}

fn components() -> impl Iterator<Item = Component> {
    Component::ALL
        .into_iter()
        .filter(|component| !matches!(component, Component::Account | Component::AlfonsoDesktop))
}

#[test]
fn everything_that_setup_writes_into_an_empty_file_is_standard() {
    let root = ScratchDir::new("setup-standard-table");
    let path = root.join("config/subc.jsonc");
    let installation = Installation {
        system: System::current(),
        data_dir: root.join("cortexkit"),
        connections: vec![root.join("run/subc-connection.json")],
    };
    let programs = installation.data_dir.join("bin");
    for component in components() {
        if let Some(change) = plan_component(&path, component, &programs).unwrap() {
            apply(&change).unwrap();
        }
    }
    let connection = &installation.connections[0];
    let hub = message_plane::plan_hub(&path, &programs, &installation.data_dir, connection);
    apply(&hub.unwrap().unwrap()).unwrap();
    // Planned after the hub was written, because a plan holds the whole file.
    let adapter = local_mcp::plan_entry(&path, &programs);
    apply(&adapter.unwrap().unwrap()).unwrap();
    let (_, document) = read_component_config(&path).unwrap();
    assert_eq!(standard::compare_service_settings(&document), []);
    let written = document["modules"].as_object().unwrap();
    for (id, entry) in written {
        assert_eq!(
            standard::compare(id, entry, &installation),
            [],
            "{id}: {entry}"
        );
    }
    // The bus and its server have a step of their own, tested in
    // `bus/tests_activation.rs`.
    let expected: BTreeSet<_> = standard::MODULES
        .iter()
        .map(|module| module.id)
        .filter(|id| ![standard::BUS, standard::BUS_SERVER].contains(id))
        .collect();
    assert_eq!(
        written.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        expected
    );
}

#[test]
fn setup_use_small_setup_writes_only_standard_entries() {
    use crate::setup::{
        installation_use::{installation_parts, UseFile, UseFor},
        inventory::Inventory,
    };

    let root = ScratchDir::new("small-setup-standard-table");
    let path = root.join("config/subc.jsonc");
    let installation = Installation {
        system: System::current(),
        data_dir: root.join("cortexkit"),
        connections: vec![root.join("run/subc-connection.json")],
    };
    let inventory = Inventory::load_snapshot(root.join("installer-manifest.json"), "test").unwrap();
    let answer = UseFile::default().with_use(UseFor::OwnApps);
    let parts = installation_parts(Some(&answer), &inventory);
    let programs = installation.data_dir.join("bin");
    for component in parts.components() {
        if let Some(change) = plan_component(&path, component, &programs).unwrap() {
            apply(&change).unwrap();
        }
    }
    let hub = message_plane::plan_hub(
        &path,
        &programs,
        &installation.data_dir,
        &installation.connections[0],
    );
    apply(&hub.unwrap().unwrap()).unwrap();
    let (_, document) = read_component_config(&path).unwrap();
    assert_eq!(standard::compare_service_settings(&document), []);
    let written = document["modules"].as_object().unwrap();
    for (id, entry) in written {
        assert_eq!(
            standard::compare(id, entry, &installation),
            [],
            "{id}: {entry}"
        );
    }
    assert_eq!(
        written.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "aft",
            "claustrum",
            "entorhinal",
            "fusiform",
            "magic-context",
            "nats-hub",
            "striatum",
            "subc-mcp",
            "thalamus-harness",
        ])
    );
}

#[test]
fn the_table_names_the_programs_that_setup_installs_on_every_system() {
    for component in components().filter(|component| *component != Component::Core) {
        let module = standard::module(component.module_id().unwrap()).unwrap();
        assert_eq!(module.component, component.label());
        for system in System::ALL {
            let installed: BTreeSet<_> = AlphaTarget::ALL
                .into_iter()
                .filter(|target| self::system(*target) == system)
                .flat_map(|target| {
                    component_binaries_for_target(component, target)
                        .iter()
                        .chain(component_optional_binaries_for_target(component, target))
                        // Setup brings this one only where NVIDIA's driver is.
                        .chain(
                            cuda_bundle::applies(component, target, cuda_bundle::WORKER)
                                .then_some(&cuda_bundle::WORKER),
                        )
                })
                .copied()
                .collect();
            let table: BTreeSet<_> = std::iter::once(module.program)
                .chain(module.companions(system).iter().copied())
                .collect();
            assert_eq!(table, installed, "{component} on {}", system.name());
        }
    }
    let adapter = standard::module(local_mcp::MODULE).unwrap();
    for target in AlphaTarget::ALL {
        let mut programs = adapter.companions(system(target)).to_vec();
        programs.push(adapter.program);
        assert_eq!(programs, local_mcp::programs(target));
    }
}
