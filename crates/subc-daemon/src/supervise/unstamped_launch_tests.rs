use crate::config_gate::runtime::RuntimeOwner;

use super::*;

#[cfg(all(unix, feature = "test-support"))]
#[path = "running_image_launch_tests.rs"]
mod image_launch;

#[cfg(all(feature = "dev-placement", feature = "test-support"))]
#[test]
fn dev_placement_derivation_requires_module_hash_and_launch_eligibility() {
    use crate::program_origin::unstamped::tests::release_test_sandbox;
    use crate::spawn_authority::CapturedProgram;
    use serde_json::json;
    use std::{collections::BTreeSet, fs};
    use subc_protocol::peer::CallerOrigin;

    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::dev_placement_derivation_requires_module_hash_and_launch_eligibility"
    )) else {
        return;
    };
    let program = sandbox.join(if cfg!(windows) {
        "widget.exe"
    } else {
        "widget"
    });
    let bytes = b"program bytes";
    let hash = format!("{:x}", Sha256::digest(bytes));
    let commit = "b".repeat(40);
    let record = sandbox.join("data/cortexkit/run/dev-origin/widget.json");
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    let write = |module_id: &str, digest: &str| {
        fs::write(
            &record,
            serde_json::to_vec(&json!({
                "schema": 1,
                "module_id": module_id,
                "program_sha256": digest,
                "published_commit": commit,
            }))
            .unwrap(),
        )
        .unwrap();
    };
    let spec = ModuleSpec {
        module_id: "widget".into(),
        program: program.clone(),
        script: None,
        args: vec![],
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let derive = |path: &std::path::Path, script, loaders| {
        fs::write(path, bytes).unwrap();
        let file = fs::File::open(path).unwrap();
        let identity = subc_os::retained_file_identity(&file).unwrap();
        let captured = CapturedProgram::read(path, path, &file, identity).unwrap();
        running_image::derive(
            &spec,
            Some(captured),
            script,
            loaders,
            crate::program_origin::kept_lists::ReleaseRule::Pointer,
        )
        .candidate
    };
    write("other", &hash);
    assert_eq!(derive(&program, false, BTreeSet::new()), None);
    write("widget", &"c".repeat(64));
    assert_eq!(derive(&program, false, BTreeSet::new()), None);
    write("widget", &hash);
    assert_eq!(
        derive(&program, false, BTreeSet::new()),
        Some(CallerOrigin::Development)
    );
    assert_eq!(
        derive(&program, false, BTreeSet::from(["LD_PRELOAD".into()])),
        None
    );
    assert_eq!(derive(&program, true, BTreeSet::new()), None);
    let code_host = sandbox.join(if cfg!(windows) {
        "CK-SCRIPT-RUNNER-BUN.EXE"
    } else {
        "ck-script-runner-bun"
    });
    assert_eq!(derive(&code_host, false, BTreeSet::new()), None);
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn unstamped_launch_derives_release_outside_authority_locks() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::program_origin::unstamped::{release_index_root, tests::*};
    use serde_json::json;
    use subc_protocol::peer::CallerOrigin;

    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::unstamped_launch_derives_release_outside_authority_locks"
    )) else {
        return;
    };
    let home = if cfg!(windows) {
        "windows-data"
    } else {
        "data"
    };
    let index = sandbox.join(home).join("cortexkit/release-index");
    assert_eq!(release_index_root().as_deref(), Some(index.as_path()));
    #[cfg(unix)]
    let (binary, resolved, args) = {
        let resolved =
            std::fs::canonicalize(crate::config_gate::program::native_fixture_for_test()).unwrap();
        let binary = resolved.file_name().unwrap().to_str().unwrap().to_owned();
        std::os::unix::fs::symlink(&resolved, sandbox.join("path-alias")).unwrap();
        (binary, resolved, vec!["60".into()])
    };
    #[cfg(windows)]
    let (binary, resolved, args) = {
        let source =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        let path = sandbox.join("path-alias.exe");
        std::fs::copy(source, &path).unwrap();
        (
            "path-alias".to_owned(),
            std::fs::canonicalize(path).unwrap(),
            vec!["/C".into(), "ping -n 60 127.0.0.1 > nul".into()],
        )
    };
    let hash = format!("{:x}", Sha256::digest(std::fs::read(&resolved).unwrap()));
    let (_rig, owner) = RuntimeOwner::unstamped_for_test();
    let seen = Arc::new(AtomicUsize::new(0));
    let reads = seen.clone();
    let hook_owner = owner.clone();
    let pointer = index.join("current");
    let placement = sandbox.join("data/cortexkit/run/dev-origin/release-start-0.json");
    watch_evidence_reads(move |path| {
        hook_owner.assert_origin_read_unlocked_for_test();
        if path == pointer {
            reads.fetch_add(1, Ordering::Relaxed);
        } else {
            assert_eq!(path, placement);
        }
    });
    let handle = SupervisorHandle::new();
    handle.capture_registration_channels_for_test();
    let supervisor = Supervisor::new_for_test(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::ZERO),
    )
    .with_handle(handle)
    .with_config_runtime(owner.clone());
    let runtime = supervisor.runtime_config();
    let spec = |number| ModuleSpec {
        module_id: format!("release-start-{number}"),
        program: "path-alias".into(),
        script: None,
        args: args.clone(),
        env: vec![("PATH".into(), sandbox.to_string_lossy().into_owned())],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    // Keep a byte-identical start alive across the first publication. No
    // recheck runs yet, and it must not inherit the new starts' mark.
    let mut incumbent = spawn_child_in_slot_async(&spec(0), &runtime, SpawnRole::Plain, false)
        .await
        .unwrap();
    #[cfg(target_os = "macos")]
    incumbent.confirm_privacy_exec().await;
    let incumbent_delivery = incumbent.config_delivery.as_ref().unwrap();
    let incumbent_record = incumbent_delivery.authority().unwrap();
    assert!(incumbent_record
        .freeze_declarations(Default::default(), true, Some(false))
        .is_some());
    owner.mark_ready(incumbent_delivery).unwrap();
    assert_eq!(
        incumbent_record.capture().unwrap().origin,
        CallerOrigin::Other
    );

    let mut previous_sequence = 0;
    let mut busy = 0;
    for (number, version) in [(1, "1.0.0"), (2, "2.0.0")] {
        let (generation, digest) = publish(
            &index,
            &json!({"widget": component(json!(version), &binary, &hash)}),
            true,
        );
        let spec = spec(number);
        // The launch before may still be publishing settings. The supervisor then tries
        // again, so this test does, too.
        let mut child = loop {
            let launched = if number == 1 {
                let snapshot = Arc::new(Mutex::new(SupervisorSnapshot::starting()));
                spawn_and_mark_running(&spec, &runtime, &snapshot)
            } else {
                spawn_child_in_slot_async(&spec, &runtime, SpawnRole::Plain, false).await
            };
            match launched {
                Err(SuperviseError::ConfigDeliveryDeferred { .. }) if busy < 100 => {
                    busy += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                launched => break launched.unwrap(),
            }
        };
        #[cfg(target_os = "macos")]
        child.confirm_privacy_exec().await;
        let delivery = child.config_delivery.as_ref().unwrap();
        let authority = delivery.authority().unwrap();
        let launch = finished_image_proof(authority).await;
        let before_ready = authority.capture().unwrap();
        assert!(authority
            .freeze_declarations(Default::default(), true, Some(false))
            .is_some());
        owner.mark_ready(delivery).unwrap();
        let ready = authority.capture().unwrap();
        owner.mark_ready(incumbent_delivery).unwrap();
        assert!(!incumbent_record.first_party());
        assert_eq!(
            incumbent_record.capture().unwrap().origin,
            CallerOrigin::Other
        );
        let _ = child.start_admission_kill();
        child.wait().await.unwrap();

        assert_eq!(seen.load(Ordering::Relaxed), number + 1);
        assert!(launch.admitted_unstamped && launch.eligible_for_origin);
        assert_eq!(launch.program.unwrap().resolved, resolved);
        let evidence = launch.release.expect("missing signed release evidence");
        assert_eq!(evidence.matched.component, "widget");
        assert_eq!(evidence.matched.binary, binary);
        assert_eq!(evidence.matched.version.unwrap().to_string(), version);
        assert_eq!(evidence.current_generation, generation);
        assert_eq!(evidence.current_pair_sha256, digest);
        assert!(evidence.read_sequence > previous_sequence);
        previous_sequence = evidence.read_sequence;
        assert_eq!(before_ready.origin, CallerOrigin::Release);
        assert!(!before_ready.first_party);
        assert_eq!(ready.origin, CallerOrigin::Release);
        assert!(ready.first_party);
    }
    let worker = tokio::spawn(owner.origin_rechecks.clone().run(Arc::downgrade(&owner)));
    owner.origin_rechecks.poll_settings_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !incumbent_record.first_party() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first recheck with a list must mark the start without one");
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    let _ = incumbent.start_admission_kill();
    incumbent.wait().await.unwrap();
}

#[cfg(feature = "test-support")]
async fn finished_image_proof(
    authority: &crate::spawn_authority::SpawnAuthorityRecord,
) -> crate::spawn_authority::LaunchEvidence {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let launch = authority.launch_evidence();
            if !launch.image_proof_pending() {
                break launch;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("running-image proof did not settle")
}

#[tokio::test]
async fn unstamped_launch_carries_capture_birth_and_shared_authority() {
    let root = cortexkit_test_support::ScratchDir::new("unstamped-launch-capture");
    #[cfg(unix)]
    let (program, executable, args) = {
        let alias = root.join("sleep");
        let executable = std::fs::canonicalize("/bin/sleep").unwrap();
        std::os::unix::fs::symlink(&executable, &alias).unwrap();
        ("sleep", executable, vec!["60".into()])
    };
    #[cfg(windows)]
    let (program, executable, args) = {
        let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        let executable = root.join("unstamped-capture-child.exe");
        std::fs::copy(shell, &executable).unwrap();
        (
            "unstamped-capture-child",
            std::fs::canonicalize(executable).unwrap(),
            vec!["/C".into(), "ping -n 60 127.0.0.1 > nul".into()],
        )
    };
    let expected_hash = <[u8; 32]>::from(Sha256::digest(std::fs::read(&executable).unwrap()));
    let (_rig, owner) = RuntimeOwner::unstamped_for_test();
    let handle = SupervisorHandle::new();
    handle.capture_registration_channels_for_test();
    let supervisor = Supervisor::new_for_test(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::ZERO),
    )
    .with_handle(handle)
    .with_config_runtime(owner);
    let runtime = supervisor.runtime_config();

    for (module_id, asynchronous) in [("sync-capture", false), ("async-capture", true)] {
        let spec = ModuleSpec {
            module_id: module_id.into(),
            program: program.into(),
            script: None,
            args: args.clone(),
            env: vec![("PATH".into(), root.to_string_lossy().into_owned())],
            reserved: false,
            reserved_prefixes: vec![],
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
            carry_containment: false,
        };
        let mut child = if asynchronous {
            spawn_child_in_slot_async(&spec, &runtime, SpawnRole::Plain, false).await
        } else {
            let snapshot = Arc::new(Mutex::new(SupervisorSnapshot::starting()));
            spawn_and_mark_running(&spec, &runtime, &snapshot)
        }
        .unwrap();
        #[cfg(target_os = "macos")]
        child.confirm_privacy_exec().await;

        let delivery = child.config_delivery.clone().unwrap();
        let registration = child.registration_spawn.clone().unwrap();
        let authority = delivery.authority().unwrap();
        let launch = authority.launch_evidence();
        let public_origin = authority.capture().unwrap().origin;
        let pid = child.pid;
        #[cfg(unix)]
        let observed_start_time = crate::provenance::process_start_time(pid);
        #[cfg(windows)]
        let observed_start_time = launch
            .windows_image
            .as_ref()
            .and_then(|image| image.process().observe())
            .map(|observed| observed.start_time);
        #[cfg(windows)]
        let replaced = {
            let old = root.join("old.exe");
            std::fs::rename(&executable, &old).and_then(|()| std::fs::rename(&old, &executable))
        };
        let _ = child.start_admission_kill();
        child.wait().await.unwrap();

        assert!(Arc::ptr_eq(authority, &registration.authority));
        assert!(delivery.admitted_unstamped());
        assert!(!delivery.stamped());
        assert!(launch.admitted_unstamped);
        assert_eq!(public_origin, subc_protocol::peer::CallerOrigin::Other);
        let program = launch
            .program
            .expect("supervised launch retained no capture");
        assert_eq!(program.resolved, executable);
        assert_eq!(program.sha256, expected_hash);
        assert_eq!(
            launch.birth,
            Some(ProcessIdentity {
                pid,
                start_time: observed_start_time.expect("running child has no start time"),
            })
        );
        #[cfg(unix)]
        {
            assert_eq!(program.path, root.join("sleep"));
            assert_eq!(
                program.identity,
                subc_os::file_identity(&executable).unwrap()
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(program.path, spec.program);
            let image = launch
                .windows_image
                .expect("missing suspended image witness");
            assert_eq!(image.identity(), program.identity);
            assert_eq!(image.start_time(), launch.birth.unwrap().start_time);
            replaced.expect("process evidence must not pin the program against replacement");
        }
    }
}

/// The MCP gateway runs the code of others. It must not count as ours, but the
/// service has to know that the process runs the file which was hashed.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn a_program_that_runs_others_code_is_proven_without_an_origin() {
    // The test runner sets loader variables, and a program with them isn't proven.
    if crate::program_origin::unstamped::tests::release_test_sandbox(concat!(
        module_path!(),
        "::a_program_that_runs_others_code_is_proven_without_an_origin"
    ))
    .is_none()
    {
        return;
    }
    let root = cortexkit_test_support::ScratchDir::new("others-code-launch");
    #[cfg(unix)]
    let (source, name, args) = (
        crate::config_gate::program::native_fixture_for_test(),
        "ck-subc-mcp",
        vec!["60".into()],
    );
    #[cfg(windows)]
    let (source, name, args) = (
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe"),
        "ck-subc-mcp.exe",
        vec!["/C".into(), "ping -n 60 127.0.0.1 > nul".into()],
    );
    let program = root.join(name);
    std::fs::copy(source, &program).unwrap();
    let expected = <[u8; 32]>::from(Sha256::digest(std::fs::read(&program).unwrap()));
    let (_rig, owner) = RuntimeOwner::unstamped_for_test();
    let handle = SupervisorHandle::new();
    handle.capture_registration_channels_for_test();
    let runtime = Supervisor::new_for_test(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::ZERO),
    )
    .with_handle(handle)
    .with_config_runtime(owner.clone())
    .runtime_config();
    let spec = ModuleSpec {
        module_id: "subc-mcp".into(),
        program,
        script: None,
        args,
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let mut child = spawn_child_in_slot_async(&spec, &runtime, SpawnRole::Plain, false)
        .await
        .unwrap();
    #[cfg(target_os = "macos")]
    child.confirm_privacy_exec().await;
    let delivery = child.config_delivery.as_ref().unwrap();
    let authority = delivery.authority().unwrap();
    finished_image_proof(authority).await;
    assert!(authority
        .freeze_declarations(Default::default(), true, Some(false))
        .is_some());
    owner.mark_ready(delivery).unwrap();
    let capture = authority.capture().unwrap();
    let proven = authority.proven_program();
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();

    assert_eq!(proven.expect("no proof of the program").sha256, expected);
    assert_eq!(capture.origin, subc_protocol::peer::CallerOrigin::Other);
    assert!(!capture.first_party);
}

#[cfg(unix)]
#[test]
fn unstamped_launch_hash_reads_the_captured_descriptor_after_replacement() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let root = cortexkit_test_support::ScratchDir::new("unstamped-launch-hash");
    let executable = root.join("release-name");
    let alias = root.join("configured-name");
    std::fs::write(&executable, b"captured bytes").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&executable, &alias).unwrap();
    let spec = ModuleSpec {
        module_id: "hash-capture".into(),
        program: "configured-name".into(),
        script: None,
        args: vec![],
        env: vec![("PATH".into(), root.to_string_lossy().into_owned())],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let binding = SpawnProgramBinding::capture(&spec).unwrap();
    std::fs::rename(&executable, root.join("old")).unwrap();
    std::fs::write(&executable, b"replaced bytes").unwrap();

    let evidence = crate::spawn_authority::CapturedProgram::read(
        &binding.path,
        &binding.resolved,
        &binding._file,
        binding.identity,
    )
    .unwrap();
    assert_eq!(evidence.path, alias);
    assert_eq!(evidence.resolved.file_name().unwrap(), "release-name");
    assert_eq!(
        evidence.sha256,
        <[u8; 32]>::from(Sha256::digest(b"captured bytes"))
    );
    assert_ne!(Some(evidence.identity), subc_os::file_identity(&executable));
}
