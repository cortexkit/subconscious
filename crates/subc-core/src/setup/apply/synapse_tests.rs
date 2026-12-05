use super::*;
use crate::setup::{
    components::{component_binaries, host_alpha_target},
    release_index::{IndexAsset, IndexComponent, ReleaseIndex},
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
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes: bytes.len() as u64,
        reports: Some("1.0.0".into()),
    }
}

fn backend(root: &ScratchDir, exit: i32) -> SetupBackend {
    let mut backend = tests::backend_without_user_manager(root);
    backend.inventory = module_steps_tests::inventory(root.path());
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    write_executable(&backend.executable, b"#!/bin/sh\nexit 0\n");
    let target = host_alpha_target();
    let synapse = format!(
        "#!/bin/sh\ncase \"$1\" in\n--version) echo 1.0.0 ;;\n--manifest) echo '{{\"cli_faces\":[{{\"name\":\"local-ai-test\",\"binary\":\"ck-synapse\"}}]}}' ;;\n--check-backend) echo 'no usable GPU'; exit {exit} ;;\n*) exit 7 ;;\nesac\n"
    );
    let component = IndexComponent {
        release: "v1.0.0".into(),
        version: Some("1.0.0".into()),
        requires_core: None,
        stores: None,
        assets: BTreeMap::from([(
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
    };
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
    assert!(backend.paths.binary_home.join("ck-synapse").is_file());
    assert!(backend.paths.binary_home.join("ck-local-ai-test").is_file());
    let settings = fs::read_to_string(&backend.paths.config_path).unwrap();
    assert!(settings.contains("\"synapse\""), "{settings}");
}

fn assert_skipped(exit: i32, reason: &str) {
    let root = ScratchDir::new("setup-synapse-skipped");
    let mut backend = backend(&root, exit);
    apply(&mut backend, true);
    assert!(backend.synapse_backend_skipped());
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

    let fake_home = root.join("probe");
    fs::create_dir(&fake_home).unwrap();
    write_executable(
        &fake_home.join("ck-synapse"),
        format!("#!/bin/sh\necho 'no usable GPU' >&2\nexit {exit}\n").as_bytes(),
    );
    assert_eq!(
        super::super::synapse::backend_skip_reason(&fake_home).as_deref(),
        Some(reason)
    );
}

#[test]
fn synapse_backend_unsupported_undoes_only_its_install() {
    assert_skipped(2, "not supported on this computer: no usable GPU");
}

#[test]
fn synapse_backend_probe_failure_leaves_nothing_installed() {
    assert_skipped(
        1,
        "could not check GPU support; setup will check again next time",
    );
}

#[test]
fn synapse_backend_unavailable_check_leaves_nothing_installed() {
    assert_skipped(
        3,
        "could not check GPU support; setup will check again next time",
    );
}
