use super::*;
use crate::config_gate::{program, runtime::RuntimeOwner};
use cortexkit_test_support::ScratchDir;

fn shell_copy(path: &std::path::Path) {
    let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
    std::fs::copy(shell, path).unwrap();
}

fn spec(program: PathBuf) -> ModuleSpec {
    ModuleSpec {
        script: None,
        module_id: "windows-launch-image".into(),
        program,
        args: vec!["/C".into(), "ping -n 60 127.0.0.1 > nul".into()],
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::None,
        overlap: Default::default(),
        carry_containment: false,
    }
}

#[tokio::test]
async fn windows_approved_launch_refuses_a_child_running_another_file() {
    let scratch = ScratchDir::new("windows-launch-image");
    let approved = scratch.join("approved.exe");
    let same_bytes = scratch.join("same-bytes.exe");
    shell_copy(&approved);
    shell_copy(&same_bytes);
    let (_rig, owner) = RuntimeOwner::unstamped_for_test();
    let supervisor = Supervisor::new_for_test(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::ZERO),
    );
    let runtime = supervisor.runtime_config();
    let launch = |started: &std::path::Path| {
        let started = spec(started.to_path_buf());
        let mut prepared = prepare_child_in_slot(
            &started,
            None,
            None,
            None,
            &runtime.child_roster,
            None,
            SpawnRole::Plain,
            false,
            false,
        )
        .unwrap();
        // The child will match the file captured for its own spawn. Only the
        // approval names another file.
        let approved = spec(approved.clone());
        let mut admission = owner.prepare_spawn(&approved).unwrap();
        admission.launch = Some(program::capture(&approved, &[]).unwrap());
        prepared.spawn_admission = Some(admission);
        launch_child_in_slot(
            &started,
            &runtime.stderr_ring,
            &runtime.child_roster,
            prepared,
            Duration::from_secs(30),
        )
    };

    let mut child = launch(&approved).expect("the approved file starts");
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();

    match launch(&same_bytes) {
        Err(SuperviseError::ConfigHeld { code, detail, .. }) => {
            assert_eq!(code, "program_refused");
            assert_eq!(detail, "the started program is not the approved executable");
        }
        Err(error) => panic!("refused for another reason: {error}"),
        Ok(mut child) => {
            let _ = child.start_admission_kill();
            panic!("a file nobody approved was started");
        }
    }
    // The refused child was ended, so nothing keeps its program busy.
    std::fs::remove_file(&same_bytes).expect("the refused child still runs");
}

#[tokio::test]
async fn windows_extensionless_program_captures_the_file_the_spawn_runs() {
    let scratch = ScratchDir::new("windows-launch-extensionless");
    let bare = scratch.join("helper");
    std::fs::write(&bare, b"not a program").unwrap();
    shell_copy(&scratch.join("helper.exe"));
    let capture = windows_spawn_capture(&spec(bare.clone())).unwrap();
    assert_eq!(capture.path().extension().unwrap(), "exe");
    drop(capture);

    let supervisor = Supervisor::new_for_test(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::ZERO),
    );
    let module = supervisor.spawn_async(spec(bare)).await.unwrap();
    module.stop().await.unwrap();

    std::fs::remove_file(scratch.join("helper.exe")).unwrap();
    let capture = windows_spawn_capture(&spec(scratch.join("helper"))).unwrap();
    assert_eq!(capture.path().extension(), None);
}
