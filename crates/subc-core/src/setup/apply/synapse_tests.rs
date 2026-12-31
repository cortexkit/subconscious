use super::*;
use crate::setup::{
    components::{component_binaries, host_alpha_target},
    release_index::{fixture_component, IndexAsset, ReleaseIndex},
    test_exec::write_executable,
};
use cortexkit_test_support::ScratchDir;
use sha2::{Digest, Sha256};
use std::io::Write;

fn asset(root: &ScratchDir, name: &str, body: &str) -> IndexAsset {
    let path = root.join(format!("{name}.zip"));
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(body.as_bytes()).unwrap();
    zip.finish().unwrap();
    let bytes = fs::read(&path).unwrap();
    IndexAsset {
        url: format!("file://{}", path.display()),
        source_url: None,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes: bytes.len() as u64,
        reports: Some("1.0.0".into()),
        executable_sha256: None,
    }
}

fn backend(root: &ScratchDir, exit: i32) -> SetupBackend {
    let usable = exit == 0;
    let stdout = format!(
        "{{\"usable\":{usable},\"backends\":[{{\"backend\":\"metal\",\"reason\":\"fixture\",\"runnable\":{usable}}}]}}"
    );
    backend_with_probe(root, exit, &stdout)
}

fn backend_with_probe(root: &ScratchDir, exit: i32, stdout: &str) -> SetupBackend {
    let mut backend = tests::backend_without_user_manager(root);
    backend.inventory = module_steps_tests::inventory(root.path());
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    write_executable(
        &backend.executable,
        b"#!/bin/sh\nif [ \"$1 $2\" = '--json health' ]; then echo '{\"status\":\"ok\"}'; fi\nexit 0\n",
    );
    let target = host_alpha_target();
    let synapse = format!(
        "#!/bin/sh\ncase \"$1\" in\n--version) echo 1.0.0 ;;\n--manifest) echo '{{\"cli_faces\":[{{\"name\":\"local-ai-test\",\"binary\":\"ck-synapse\"}}]}}' ;;\n--check-backend) [ \"$2\" = --json ] || exit 7; printf '%s\\n' '{stdout}'; exit {exit} ;;\n*) exit 7 ;;\nesac\n"
    );
    let component = fixture_component(
        "v1.0.0",
        "1.0.0",
        BTreeMap::from([(
            target.label().into(),
            component_binaries(Component::Synapse)
                .iter()
                .map(|&name| {
                    let body = if name == "ck-synapse" {
                        &synapse
                    } else {
                        "#!/bin/sh\necho 1.0.0\n"
                    };
                    (name.into(), asset(root, name, body))
                })
                .collect(),
        )]),
    );
    backend.artifacts = ReleaseArtifactSource::from_index(
        ReleaseIndex {
            schema: 1,
            channel: "alpha".into(),
            generated_at_ms: 0,
            components: BTreeMap::from([("synapse".into(), component)]),
        },
        target,
    );
    backend
}

fn apply(backend: &mut SetupBackend, try_registration: bool) {
    let component = Component::Synapse;
    let mut operations = vec![
        SetupOperation::InstallComponent { component },
        SetupOperation::ConfigureComponent { component },
    ];
    if try_registration {
        operations.extend([
            SetupOperation::RescanComponent { component },
            SetupOperation::EnableComponent { component },
        ]);
    }
    operations.push(SetupOperation::ConfigureComponent {
        component: Component::Fusiform,
    });
    backend
        .execute_transactions(
            &SetupPlan {
                operations,
                outcomes: Vec::new(),
                validation: vec![component],
                permission_repair: false,
            },
            false,
        )
        .unwrap();
}

#[test]
fn synapse_backend_supported_keeps_the_install() {
    let root = ScratchDir::new("setup-synapse-supported");
    let mut backend = backend(&root, 0);
    apply(&mut backend, false);
    assert!(!backend.synapse_backend_skipped());
    assert_eq!(
        backend.synapse_backend_check(),
        super::super::SynapseBackendCheck::Usable
    );
    assert!(backend.paths.binary_home.join("ck-synapse").is_file());
    assert!(backend.paths.binary_home.join("ck-local-ai-test").is_file());
    let settings = fs::read_to_string(&backend.paths.config_path).unwrap();
    assert!(settings.contains("\"synapse\""), "{settings}");
}

#[test]
fn synapse_backend_processor_only_keeps_the_engine_and_a_graphics_card_still_works() {
    use super::super::SynapseBackendCheck::{ProcessorOnly, Usable, UsableExperimental};

    for (graphics, expected) in [("false", ProcessorOnly), ("true", Usable)] {
        let root = ScratchDir::new("setup-synapse-processor");
        let stdout = format!(
            r#"{{"usable":true,"backends":[{{"backend":"cpu","runnable":true}},{{"backend":"metal","runnable":{graphics}}}]}}"#
        );
        let mut backend = backend_with_probe(&root, 0, &stdout);
        apply(&mut backend, false);
        assert_eq!(backend.synapse_backend_check(), expected);
        assert!(!backend.synapse_backend_skipped());
        assert!(backend.paths.binary_home.join("ck-synapse").is_file());
        assert!(!super::super::synapse::known_unsupported(
            &backend.inventory,
            "1.0.0"
        ));
    }
    // What the engine really answers on a server without a graphics card.
    let root = ScratchDir::new("setup-synapse-processor-recorded");
    let mut backend = backend_with_probe(
        &root,
        0,
        include_str!("../../../tests/fixtures/processor-search-v1/check-backend.json"),
    );
    apply(&mut backend, false);
    assert_eq!(backend.synapse_backend_check(), ProcessorOnly);
    let root = ScratchDir::new("setup-synapse-processor-and-experimental");
    let mut backend = backend_with_probe(
        &root,
        0,
        r#"{"usable":true,"backends":[{"backend":"cpu","runnable":true},{"backend":"vulkan","runnable":true,"experimental":true}]}"#,
    );
    apply(&mut backend, false);
    assert_eq!(backend.synapse_backend_check(), UsableExperimental);
}

#[test]
fn synapse_backend_notice_requires_all_runnable_backends_to_be_experimental() {
    let unavailable = r#"{"backend":"ane","runnable":false,"reason":"not available"}"#;
    let cuda = r#"{"backend":"cuda","runnable":true,"reason":null,"experimental":true}"#;
    let vulkan = r#"{"backend":"vulkan","runnable":true,"reason":null,"experimental":true}"#;
    let metal = r#"{"backend":"metal","runnable":true,"reason":null}"#;
    let probe = |rows: &[&str]| format!(r#"{{"usable":true,"backends":[{}]}}"#, rows.join(","));
    for (name, stdout, notice) in [
        (
            "all-experimental",
            probe(&[cuda, unavailable, vulkan]),
            Some("Experimental on this computer: not yet tested on this hardware."),
        ),
        ("mixed", probe(&[cuda, metal]), None),
        ("none-experimental", probe(&[metal, unavailable]), None),
        ("nothing-runnable", probe(&[unavailable]), None),
        ("malformed", "not JSON".into(), None),
    ] {
        let root = ScratchDir::new("setup-synapse-probe");
        let mut backend = backend_with_probe(&root, 0, &stdout);
        apply(&mut backend, false);
        assert!(!backend.synapse_backend_skipped(), "{name}");
        assert_eq!(
            backend.synapse_backend_check().experimental_notice(),
            notice,
            "{name}"
        );
    }
}

fn assert_skipped(exit: i32, check: super::super::SynapseBackendCheck) {
    assert_skipped_with(exit, "", check);
}

fn assert_skipped_with(exit: i32, stdout: &str, check: super::super::SynapseBackendCheck) {
    let root = ScratchDir::new("setup-synapse-skipped");
    let mut backend = backend_with_probe(&root, exit, stdout);
    apply(&mut backend, true);
    assert!(backend.synapse_backend_skipped());
    assert_eq!(backend.synapse_backend_check(), check);
    let restored = Inventory::load_snapshot(backend.inventory.manifest(), "test").unwrap();
    assert_eq!(
        super::super::synapse::known_unsupported(&restored, "1.0.0"),
        check == super::super::SynapseBackendCheck::Unsupported,
        "only an unsupported check is remembered on disk"
    );
    for binary in component_binaries(Component::Synapse) {
        let path = backend.paths.binary_home.join(binary);
        assert!(!path.exists(), "{} survived rollback", path.display());
        assert!(!components::owned_binary_paths(&backend.inventory).contains(&path));
    }
    let command = backend.paths.binary_home.join("ck-local-ai-test");
    assert!(command.symlink_metadata().is_err());
    assert!(!backend.inventory.owns_path("managed-link", &command));
    assert!(backend.component_steps[&Component::Synapse]
        .rescan_activation
        .is_none());
    let settings = fs::read_to_string(&backend.paths.config_path).unwrap();
    assert!(!settings.contains("\"synapse\""), "{settings}");
    assert!(settings.contains("\"fusiform\""), "{settings}");
}

#[test]
fn synapse_backend_unsupported_undoes_only_its_install() {
    assert_skipped(2, super::super::SynapseBackendCheck::Unsupported);
}

#[test]
fn synapse_backend_inconclusive_retry_clears_the_previous_unsupported_check() {
    use super::super::synapse;

    for (exit, stdout) in [
        (1, ""),
        (
            2,
            r#"{"backends":[{"reason_details":"Restart this computer."}]}"#,
        ),
    ] {
        let root = ScratchDir::new("setup-synapse-inconclusive-retry");
        let mut backend = backend_with_probe(&root, exit, stdout);
        synapse::remember_unsupported(&mut backend.inventory, "1.0.0").unwrap();

        apply(&mut backend, true);

        let restored = Inventory::load_snapshot(backend.inventory.manifest(), "test").unwrap();
        assert!(!synapse::known_unsupported(&restored, "1.0.0"));
    }
}

#[test]
fn synapse_backend_says_in_its_own_words_what_a_person_can_change() {
    use super::super::SynapseBackendCheck::{Blocked, Unsupported};
    let row = |details: &str| {
        format!(
            r#"{{"usable":false,"backends":[{{"backend":"vulkan","runnable":false,"reason":"no device"}},{{"backend":"cuda","runnable":false,"reason":"driver mismatch","reason_details":{details}}}]}}"#
        )
    };
    let sentence = "The NVIDIA driver was updated but this computer was not restarted since then.";
    assert_skipped_with(
        2,
        &row(&format!("\"{sentence}\"")),
        Blocked(sentence.into()),
    );
    let too_long = format!("\"{}\"", "a".repeat(301));
    for unusable in ["null", r#""""#, r#""two\nlines""#, &too_long] {
        assert_skipped_with(2, &row(unusable), Unsupported);
    }
    assert_skipped_with(2, "not JSON", Unsupported);
}

#[test]
fn synapse_backend_probe_failure_leaves_nothing_installed() {
    assert_skipped(1, super::super::SynapseBackendCheck::Uncertain);
}

#[test]
fn synapse_backend_unavailable_check_leaves_nothing_installed() {
    assert_skipped(3, super::super::SynapseBackendCheck::Uncertain);
}

#[cfg(target_os = "linux")]
#[test]
fn synapse_setup_fetches_the_nvidia_part_only_with_the_driver_and_adds_it_later() {
    use crate::setup::synapse::{cuda_bundle::WORKER, nvidia_driver};

    let component = Component::Synapse;
    let root = ScratchDir::new("setup-synapse-nvidia");
    // The release always has the part.
    let mut backend = nvidia_driver::with(true, || backend(&root, 0));
    let index = backend.artifacts.cloned_index().unwrap();
    let assets = &index.components["synapse"].assets[host_alpha_target().label()];
    let all: u64 = assets.values().map(|asset| asset.bytes).sum();
    let part = assets[WORKER].bytes;
    assert_eq!(
        nvidia_driver::with(true, || backend.install_download_bytes(component)),
        Some(all)
    );
    assert_eq!(backend.install_download_bytes(component), Some(all - part));

    // What an interrupted run has fetched isn't fetched again, so it isn't announced.
    let engine = &assets["ck-synapse"];
    let folder = backend
        .inventory
        .manifest()
        .with_file_name("release-archives");
    let kept = folder.join(&engine.sha256);
    fs::create_dir_all(&folder).unwrap();
    let archive = fs::File::create(&kept).unwrap();
    archive.set_len(engine.bytes - 1).unwrap();
    assert_eq!(backend.install_download_bytes(component), Some(all - part));
    archive.set_len(engine.bytes).unwrap();
    assert_eq!(
        backend.install_download_bytes(component),
        Some(all - part - engine.bytes)
    );
    fs::remove_dir_all(&folder).unwrap();

    apply(&mut backend, false);
    let home = backend.paths.binary_home.clone();
    assert!(home.join("ck-synapse").is_file());
    assert!(!home.join(WORKER).exists());
    let partial = |backend: &SetupBackend, index: &ReleaseIndex| {
        components::partial_install(
            component,
            &home,
            &backend.inventory,
            index,
            host_alpha_target(),
        )
    };
    assert_eq!(partial(&backend, &index), None);

    // The person has installed the driver since.
    nvidia_driver::with(true, || {
        assert!(components::is_installed(
            component,
            &home,
            &backend.inventory
        ));
        assert_eq!(partial(&backend, &index), Some((vec![WORKER], true)));
        // A part of another version never joins the installed engine.
        let mut newer = index.clone();
        newer
            .components
            .get_mut("synapse")
            .unwrap()
            .assets
            .get_mut(host_alpha_target().label())
            .unwrap()
            .get_mut("ck-synapse")
            .unwrap()
            .sha256 = "00".repeat(32);
        assert_eq!(partial(&backend, &newer), Some((vec![WORKER], false)));

        assert_eq!(backend.install_download_bytes(component), Some(part));
        apply(&mut backend, false);
        assert!(home.join(WORKER).is_file());
        assert_eq!(partial(&backend, &index), None);
    });
    // Setup takes nothing away, also when the driver is gone again.
    apply(&mut backend, false);
    assert!(home.join(WORKER).is_file());
    let removal = components::removal_binary_paths(component, &home, &backend.inventory).unwrap();
    assert!(removal.contains(&home.join(WORKER)));
}
