use super::*;
use crate::program_origin::{
    kept_lists::ReleaseRule,
    unstamped::tests::{component, publish, release_test_sandbox},
};
use serde_json::json;
use std::fs;
use subc_protocol::peer::CallerOrigin;

#[path = "release_mark_tests.rs"]
mod release_mark;

fn launch_rig() -> (impl Drop, Arc<RuntimeOwner>, Supervisor) {
    let (rig, owner) = RuntimeOwner::unstamped_for_test();
    let handle = SupervisorHandle::new();
    handle.capture_registration_channels_for_test();
    let supervisor = Supervisor::new_for_test(
        Arc::new(Registry::default()),
        RestartPolicy::new(0, Duration::ZERO),
    )
    .with_handle(handle)
    .with_config_runtime(owner.clone());
    (rig, owner, supervisor)
}

fn sign(root: &std::path::Path, executable: &std::path::Path) {
    let name = executable.file_name().unwrap().to_str().unwrap();
    let hash = format!("{:x}", Sha256::digest(fs::read(executable).unwrap()));
    publish(
        &root.join("data/cortexkit/release-index"),
        &json!({"widget": component(json!("1.0.0"), name, &hash)}),
        true,
    );
}

fn copy_distinct_image(original: &std::path::Path, replacement: &std::path::Path) {
    fs::copy(original, replacement).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;

        // Appending bytes changes the signed digest without changing the ELF
        // image's behavior or relying on a program's executable name.
        fs::OpenOptions::new()
            .append(true)
            .open(replacement)
            .unwrap()
            .write_all(b"second fixture image")
            .unwrap();
    }
    #[cfg(target_os = "macos")]
    {
        // Use a distinct signature without relocating a system executable,
        // which can exit before the suspended-image check.
        assert!(std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "org.cortexkit.recheck-v2"
            ])
            .arg(replacement)
            .status()
            .unwrap()
            .success());
    }
}

fn image_spec(program: PathBuf, args: Vec<String>) -> ModuleSpec {
    ModuleSpec {
        module_id: "release-image".into(),
        program,
        script: None,
        args,
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    }
}

#[cfg(target_os = "linux")]
fn shell_spec(program: PathBuf, command: String) -> ModuleSpec {
    image_spec(program, vec!["-c".into(), command])
}

async fn launch(supervisor: &Supervisor, spec: &ModuleSpec) -> SupervisedChild {
    spawn_child_in_slot_async(spec, &supervisor.runtime_config(), SpawnRole::Plain, false)
        .await
        .unwrap()
}

async fn origin_and_stop(mut child: SupervisedChild) -> CallerOrigin {
    let status = child.try_wait().unwrap();
    assert!(
        status.is_none(),
        "proof must not refuse launch: {status:?}, {:?}",
        child.spawn_failure
    );
    let authority = child.config_delivery.as_ref().unwrap().authority().unwrap();
    let _ = finished_image_proof(authority).await;
    let origin = authority.capture().unwrap().origin;
    assert!(
        child.try_wait().unwrap().is_none(),
        "proof must not refuse launch"
    );
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();
    origin
}

async fn carried_launch_evidence(
    sandbox: &std::path::Path,
) -> (
    impl Drop,
    SupervisedChild,
    super::handover::UnstampedOriginWitness,
) {
    let executable = sandbox.join("program");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &executable,
    )
    .unwrap();
    sign(sandbox, &executable);
    let (rig, owner, supervisor) = launch_rig();
    let child = launch(&supervisor, &image_spec(executable, vec!["60".into()])).await;
    #[cfg(target_os = "macos")]
    let child = {
        let mut child = child;
        child.confirm_privacy_exec().await;
        child
    };
    let authority = mark_image_for_recheck(&owner, &child).await;
    let evidence = authority.carried_launch_origin().unwrap();
    (rig, child, evidence)
}

#[tokio::test]
async fn carried_origin_rejects_mismatched_pid_start_time_and_loader_check() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::carried_origin_rejects_mismatched_pid_start_time_and_loader_check"
    )) else {
        return;
    };
    let (_rig, mut child, evidence) = carried_launch_evidence(&sandbox).await;
    let birth = child.process_identity.unwrap();
    let derive = |evidence| {
        running_image::derive_resumed("release-image", birth, evidence, ReleaseRule::Pointer)
    };
    assert_eq!(
        derive(evidence.clone()).unwrap().candidate,
        Some(CallerOrigin::Release)
    );
    let mut wrong_pid = evidence.clone();
    wrong_pid.pid ^= 1;
    assert!(derive(wrong_pid).is_none(), "must reject a different pid");
    let mut wrong_start = evidence.clone();
    wrong_start.start_time ^= 1;
    assert!(
        derive(wrong_start).is_none(),
        "must reject a different start time"
    );
    let mut loader_variables_present = evidence;
    loader_variables_present.loader_variables_clear = false;
    assert!(
        derive(loader_variables_present).is_none(),
        "must reject a failed loader check"
    );
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn carried_origin_rejects_mismatched_running_image() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::carried_origin_rejects_mismatched_running_image"
    )) else {
        return;
    };
    let (_rig, mut child, evidence) = carried_launch_evidence(&sandbox).await;
    let birth = child.process_identity.unwrap();
    let derive = |evidence| {
        running_image::derive_resumed("release-image", birth, evidence, ReleaseRule::Pointer)
    };
    let replacement = sandbox.join("replacement");
    fs::copy(sandbox.join("program"), &replacement).unwrap();
    fs::rename(replacement, sandbox.join("program")).unwrap();
    let replacement = subc_os::file_identity(&sandbox.join("program")).unwrap();
    // The path now names a byte-identical copy, but the live child still runs
    // its original inode. Only evidence about that original inode qualifies.
    assert_eq!(
        derive(evidence.clone()).unwrap().candidate,
        Some(CallerOrigin::Release)
    );
    let mut wrong_image = evidence;
    wrong_image.image.inode = replacement.inode;
    assert!(derive(wrong_image).is_none());
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();
}

/// The credential vault hides its program file from its first moment on. It is
/// CortexKit's own program all the same.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_program_that_hides_its_file_is_marked_at_its_start_and_after_an_upgrade() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::a_program_that_hides_its_file_is_marked_at_its_start_and_after_an_upgrade"
    )) else {
        return;
    };
    let program = sandbox.join("program");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    sign(&sandbox, &program);
    let (_rig, owner, supervisor) = launch_rig();
    let (go, log) = (sandbox.join("go"), sandbox.join("log"));
    // Not earlier: where /proc hides such a process completely, the daemon
    // must read the start time before the program hides.
    let release = go.clone();
    supervisor.set_admission_hook_for_test(move |_, stage, _| {
        if stage == "before_image_binding" {
            fs::write(&release, "").unwrap();
        }
        true
    });
    let args = [
        "hide-sleep".into(),
        go.display().to_string(),
        log.display().to_string(),
    ];
    let mut child = launch(&supervisor, &image_spec(program.clone(), args.into())).await;
    let authority = mark_image_for_recheck(&owner, &child).await;

    tokio::time::timeout(Duration::from_secs(10), async {
        while !log.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the program must hide its file");
    let birth = child.process_identity.unwrap();
    let own = subc_os::file_identity(&program).unwrap();
    let other = subc_os::file_identity(&std::env::current_exe().unwrap()).unwrap();
    assert!(running_image::runs_image(birth, own, Some(own)));
    if !rustix::process::geteuid().is_root() {
        assert!(!running_image::runs_image(birth, own, None));
        assert!(!running_image::runs_image(birth, own, Some(other)));
        // Where /proc hides the process completely, only the child itself says
        // that its pid wasn't reused.
        if subc_os::start_time(birth.pid).is_some() {
            let mut reused = birth;
            reused.start_time += 1;
            assert!(!running_image::runs_image(reused, own, Some(own)));
        }
    }

    let evidence = authority.carried_launch_origin().unwrap();
    assert_eq!(
        running_image::derive_resumed("release-image", birth, evidence, ReleaseRule::Pointer)
            .unwrap()
            .candidate,
        Some(CallerOrigin::Release)
    );
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();
}

/// Starts `count` copies of a program that hides its file before the daemon
/// looks at it, side by side, and returns what each child's start record says.
#[cfg(target_os = "linux")]
async fn start_records_of_early_hiders(
    sandbox: &std::path::Path,
    count: usize,
) -> Vec<(Option<subc_os::FileIdentity>, CallerOrigin)> {
    let (_rig, _owner, supervisor) = launch_rig();
    let root = sandbox.to_path_buf();
    // A second round in the same folder must wait for its own programs.
    for entry in fs::read_dir(&root).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|kind| kind == "go" || kind == "log")
        {
            fs::remove_file(path).unwrap();
        }
    }
    // The daemon has read the child's start time here, but not yet its file.
    supervisor.set_admission_hook_for_test(move |module, stage, _| {
        if stage == "before_image_binding" {
            fs::write(root.join(format!("{module}.go")), "").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !root.join(format!("{module}.log")).exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{module} must hide its file"
                );
                std::thread::yield_now();
            }
        }
        true
    });
    let starts = (0..count).map(|index| {
        let module_id = format!("early-hider-{index}");
        let file = |kind: &str| {
            sandbox
                .join(format!("{module_id}.{kind}"))
                .display()
                .to_string()
        };
        let args = vec!["hide-sleep".into(), file("go"), file("log")];
        let mut spec = image_spec(sandbox.join("program"), args);
        spec.module_id = module_id;
        let supervisor = supervisor.clone();
        tokio::spawn(async move {
            // Starts that meet at the settings lock are put off, and the real
            // caller tries again, too.
            let child = loop {
                match spawn_child_in_slot_async(
                    &spec,
                    &supervisor.runtime_config(),
                    SpawnRole::Plain,
                    false,
                )
                .await
                {
                    Err(SuperviseError::ConfigDeliveryDeferred { .. }) => {
                        tokio::task::yield_now().await
                    }
                    started => break started.unwrap(),
                }
            };
            let birth = child.process_identity.unwrap();
            let seen = supervisor.child_roster.retained_view().image_at_start(
                &spec.module_id,
                birth.pid,
                birth.start_time,
            );
            (seen, origin_and_stop(child).await)
        })
    });
    let mut records = Vec::new();
    for start in starts.collect::<Vec<_>>() {
        records.push(start.await.unwrap());
    }
    records
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_signed_program_that_hides_first_always_gets_its_start_record() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::a_signed_program_that_hides_first_always_gets_its_start_record"
    )) else {
        return;
    };
    let program = sandbox.join("program");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    sign(&sandbox, &program);
    let own = subc_os::file_identity(&program).unwrap();
    for record in start_records_of_early_hiders(&sandbox, 24).await {
        assert_eq!(record, (Some(own), CallerOrigin::Release));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_unsigned_program_that_hides_first_gets_no_start_record() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::an_unsigned_program_that_hides_first_gets_no_start_record"
    )) else {
        return;
    };
    if rustix::process::geteuid().is_root() {
        return; // Root may read every program file.
    }
    let program = sandbox.join("program");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    // Without any release list the program may still turn out to be a release when the first
    // list appears, so its start is recorded.
    let own = subc_os::file_identity(&program).unwrap();
    for record in start_records_of_early_hiders(&sandbox, 4).await {
        assert_eq!(record, (Some(own), CallerOrigin::Other));
    }
    publish(
        &sandbox.join("data/cortexkit/release-index"),
        &serde_json::json!({}),
        true,
    );
    for record in start_records_of_early_hiders(&sandbox, 4).await {
        assert_eq!(record, (None, CallerOrigin::Other));
    }
}

/// The child replaces itself with another program before the daemon looks. The
/// record names the program seen then, not the file the daemon started.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_signed_program_seen_running_another_file_is_recorded_with_that_file() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::a_signed_program_seen_running_another_file_is_recorded_with_that_file"
    )) else {
        return;
    };
    let (program, other) = (sandbox.join("program"), sandbox.join("other"));
    fs::copy("/bin/sh", &program).unwrap();
    copy_distinct_image(
        &crate::config_gate::program::native_fixture_for_test(),
        &other,
    );
    sign(&sandbox, &program);
    let (_rig, _owner, supervisor) = launch_rig();
    let expected = subc_os::file_identity(&other).unwrap();
    supervisor.set_admission_hook_for_test(move |_, stage, pid| {
        if stage == "before_image_binding" {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while subc_os::opened_process_executable_identity(pid.unwrap()).ok() != Some(expected) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the other program must run"
                );
                std::thread::yield_now();
            }
        }
        true
    });
    let spec = shell_spec(program, format!("exec '{}' 60", other.display()));
    let child = launch(&supervisor, &spec).await;
    let birth = child.process_identity.unwrap();
    assert_eq!(
        supervisor.child_roster.retained_view().image_at_start(
            &spec.module_id,
            birth.pid,
            birth.start_time
        ),
        Some(expected)
    );
    assert_eq!(origin_and_stop(child).await, CallerOrigin::Other);
}

#[tokio::test]
async fn origin_recheck_floor_lowers_v1_after_replacing_its_program_but_not_running_v2() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::origin_recheck_floor_lowers_v1_after_replacing_its_program_but_not_running_v2"
    )) else {
        return;
    };
    let program = sandbox.join("program");
    let replacement = sandbox.join("replacement");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    copy_distinct_image(&program, &replacement);
    sign(&sandbox, &program);

    let (_rig, owner, supervisor) = launch_rig();
    let mut spec = image_spec(program.clone(), vec!["60".into()]);
    let mut v1 = launch(&supervisor, &spec).await;
    #[cfg(target_os = "macos")]
    v1.confirm_privacy_exec().await;
    let first = mark_image_for_recheck(&owner, &v1).await;

    fs::rename(replacement, &program).unwrap();
    let hash = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
    let mut widget = component(json!("2.0.0"), "program", &hash);
    widget["min_version"] = json!("2.0.0");
    publish(
        &sandbox.join("data/cortexkit/release-index"),
        &json!({"widget": widget}),
        true,
    );
    spec.module_id = "release-image-v2".into();
    let mut v2 = launch(&supervisor, &spec).await;
    #[cfg(target_os = "macos")]
    v2.confirm_privacy_exec().await;
    let second = mark_image_for_recheck(&owner, &v2).await;

    let before_poll = crate::program_origin::unstamped::next_origin_read_sequence();
    let worker = tokio::spawn(owner.origin_rechecks.clone().run(Arc::downgrade(&owner)));
    owner.origin_rechecks.poll_settings_tick();
    tokio::time::timeout(Duration::from_secs(5), async {
        while [&first, &second].into_iter().any(|spawn| {
            spawn
                .origin_recheck_input(before_poll, false, false)
                .is_some()
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both live spawns must be rechecked");
    assert_eq!(first.capture().unwrap().origin, CallerOrigin::Other);
    assert!(second.first_party());
    assert!(v1.try_wait().unwrap().is_none());
    assert!(v2.try_wait().unwrap().is_none());
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    for mut child in [v1, v2] {
        let _ = child.start_admission_kill();
        child.wait().await.unwrap();
    }
}

/// Poll until the recheck worker has seen the present list pointer, then once
/// more, so that everything it does about that pointer is done.
async fn poll_twice(owner: &Arc<RuntimeOwner>) {
    for _ in 0..2 {
        let rechecks = owner.origin_rechecks.clone();
        let owner = Arc::downgrade(owner);
        tokio::task::spawn_blocking(move || rechecks.poll_for_test(&owner))
            .await
            .unwrap();
    }
}

async fn ready_child(owner: &RuntimeOwner, child: &mut SupervisedChild) {
    #[cfg(target_os = "macos")]
    child.confirm_privacy_exec().await;
    let delivery = child.config_delivery.as_ref().unwrap();
    let authority = delivery.authority().unwrap();
    finished_image_proof(authority).await;
    assert!(authority
        .freeze_declarations(Default::default(), true, Some(false))
        .is_some());
    owner.mark_ready(delivery).unwrap();
    assert_eq!(authority.capture().unwrap().origin, CallerOrigin::Other);
}

/// An update by an old `ck` leaves no release list. The list appears later,
/// while the modules run.
#[tokio::test]
async fn first_release_list_marks_a_running_module_only_with_its_launch_proof() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::first_release_list_marks_a_running_module_only_with_its_launch_proof"
    )) else {
        return;
    };
    let fixture = crate::config_gate::program::native_fixture_for_test();
    let program = sandbox.join("program");
    fs::copy(&fixture, &program).unwrap();
    let index = sandbox.join("data/cortexkit/release-index");
    let (_rig, owner, supervisor) = launch_rig();

    let mut proven = launch(&supervisor, &image_spec(program.clone(), vec!["60".into()])).await;
    ready_child(&owner, &mut proven).await;

    // This one runs another file than the one that was hashed for it.
    let swapped_dir = sandbox.join("swapped");
    fs::create_dir(&swapped_dir).unwrap();
    let swapped_program = swapped_dir.join("program");
    fs::copy(&fixture, &swapped_program).unwrap();
    let replacement = swapped_dir.join("replacement");
    copy_distinct_image(&swapped_program, &replacement);
    let target = swapped_program.clone();
    owner.set_spawn_exec_hook_for_test(move || {
        if replacement.exists() {
            fs::rename(&replacement, &target).unwrap();
        }
    });
    let mut spec = image_spec(swapped_program, vec!["60".into()]);
    spec.module_id = "swapped-image".into();
    let mut swapped = launch(&supervisor, &spec).await;
    ready_child(&owner, &mut swapped).await;

    let record = |child: &SupervisedChild| {
        let delivery = child.config_delivery.as_ref().unwrap();
        delivery.authority().unwrap().clone()
    };
    let (first, second) = (record(&proven), record(&swapped));
    assert!(first.program_awaiting_first_list().is_some());
    assert!(second.program_awaiting_first_list().is_none());

    // Without a list, and with a damaged one, nobody is marked. A module that
    // starts beside the damaged list doesn't wait for a better one either.
    poll_twice(&owner).await;
    assert!(!first.first_party());
    let hash = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
    let widget = json!({"widget": component(json!("1.0.0"), "program", &hash)});
    publish(&index, &widget, false);
    poll_twice(&owner).await;
    assert!(!first.first_party());
    let mut spec = image_spec(program.clone(), vec!["60".into()]);
    spec.module_id = "started-beside-damage".into();
    let mut beside = launch(&supervisor, &spec).await;
    ready_child(&owner, &mut beside).await;
    let third = record(&beside);
    assert!(third.program_awaiting_first_list().is_none());

    publish(&index, &widget, true);
    poll_twice(&owner).await;
    let marked = first.capture().unwrap();
    assert!(marked.first_party);
    assert_eq!(marked.origin, CallerOrigin::Release);
    assert_eq!(second.capture().unwrap().origin, CallerOrigin::Other);
    assert_eq!(third.capture().unwrap().origin, CallerOrigin::Other);

    // From here on, it is a mark like any other: a list without the program
    // withdraws it, and the old list doesn't bring it back.
    publish(&index, &json!({}), true);
    poll_twice(&owner).await;
    assert!(!first.first_party());
    publish(&index, &widget, true);
    poll_twice(&owner).await;
    assert!(!first.first_party());
    for mut child in [proven, swapped, beside] {
        assert!(child.try_wait().unwrap().is_none());
        let _ = child.start_admission_kill();
        child.wait().await.unwrap();
    }
}

async fn mark_image_for_recheck(
    owner: &RuntimeOwner,
    child: &SupervisedChild,
) -> Arc<crate::spawn_authority::SpawnAuthorityRecord> {
    let delivery = child.config_delivery.as_ref().unwrap();
    let authority = delivery.authority().unwrap();
    finished_image_proof(authority).await;
    assert!(authority
        .freeze_declarations(Default::default(), true, Some(false))
        .is_some());
    owner.mark_ready(delivery).unwrap();
    assert!(authority.first_party());
    authority.clone()
}

#[tokio::test]
async fn unstamped_image_swap_and_restore_stays_other() {
    let Some(root) = release_test_sandbox(concat!(
        module_path!(),
        "::unstamped_image_swap_and_restore_stays_other"
    )) else {
        return;
    };
    let cases = if cfg!(target_os = "linux") {
        &[(false, false), (true, false), (true, true)][..]
    } else {
        &[(false, false), (true, false)][..]
    };
    for &(restore, reexec) in cases {
        let run = root.join(format!("swap-{restore}-{reexec}"));
        fs::create_dir_all(&run).unwrap();
        let program = run.join("program");
        let saved = run.join("original");
        let replacement = run.join("replacement");
        #[cfg(target_os = "linux")]
        let marker = run.join("replacement-ran");
        #[cfg(target_os = "linux")]
        fs::copy("/bin/sh", &program).unwrap();
        #[cfg(target_os = "macos")]
        fs::copy(
            crate::config_gate::program::native_fixture_for_test(),
            &program,
        )
        .unwrap();
        #[cfg(target_os = "linux")]
        let hashed = subc_os::file_identity(&program).unwrap();
        #[cfg(target_os = "linux")]
        fs::copy("/bin/sh", &replacement).unwrap();
        #[cfg(target_os = "macos")]
        {
            let image = run.join("replacement-image");
            copy_distinct_image(&program, &image);
            std::os::unix::fs::symlink(image, &replacement).unwrap();
        }
        sign(&root, &program);

        let (_rig, owner, supervisor) = launch_rig();
        let moved = (program.clone(), saved.clone());
        owner.set_spawn_exec_hook_for_test(move || {
            fs::rename(&moved.0, &moved.1).unwrap();
            fs::rename(replacement, &moved.0).unwrap();
        });
        #[cfg(target_os = "linux")]
        if restore {
            let moved = (program.clone(), saved.clone());
            supervisor.set_admission_hook_for_test(move |_, stage, _| {
                if stage == "before_image_binding" {
                    fs::rename(&moved.1, &moved.0).unwrap();
                }
                true
            });
        }
        #[cfg(target_os = "linux")]
        let stay_alive = "while :; do /bin/sleep 1; done";
        #[cfg(target_os = "linux")]
        let shell = if reexec {
            // If the replacement ever runs, it leaves a marker even if it
            // immediately re-execs the original image under the same PID.
            format!(
                "if [ /proc/$$/exe -ef '{replacement_inode}' ]; then printf ran > '{marker}'; \
                exec '{original_inode}' -c '{stay_alive}'; fi; {stay_alive}",
                original_inode = run.join("original-inode").display(),
                replacement_inode = run.join("replacement-inode").display(),
                marker = marker.display()
            )
        } else {
            stay_alive.into()
        };
        #[cfg(target_os = "linux")]
        if reexec {
            // Preserve a name for the replacement's inode after the configured name is restored.
            fs::hard_link(run.join("replacement"), run.join("replacement-inode")).unwrap();
            fs::hard_link(&program, run.join("original-inode")).unwrap();
        }
        #[cfg(target_os = "linux")]
        let child = launch(&supervisor, &shell_spec(program.clone(), shell)).await;
        #[cfg(target_os = "macos")]
        let child = {
            let mut child =
                launch(&supervisor, &image_spec(program.clone(), vec!["60".into()])).await;
            if restore {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !subc_os::privacy_identity::SuspendedSignature::is_suspended(child.pid)
                        .unwrap()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                fs::rename(saved, program).unwrap();
            }
            child.confirm_privacy_exec().await;
            child
        };
        #[cfg(target_os = "linux")]
        assert_eq!(
            subc_os::opened_process_executable_identity(child.pid).unwrap(),
            hashed
        );
        assert_eq!(origin_and_stop(child).await, CallerOrigin::Other);
        #[cfg(target_os = "linux")]
        assert!(
            !marker.exists(),
            "replacement ran before the image observation"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unstamped_image_in_place_write_after_hash_stays_other() {
    use std::io::Write;

    let Some(root) = release_test_sandbox(concat!(
        module_path!(),
        "::unstamped_image_in_place_write_after_hash_stays_other"
    )) else {
        return;
    };
    let program = root.join("program");
    fs::copy("/bin/sh", &program).unwrap();
    sign(&root, &program);
    let hashed = subc_os::file_identity(&program).unwrap();
    let (_rig, owner, supervisor) = launch_rig();
    let path = program.clone();
    owner.set_spawn_exec_hook_for_test(move || {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(b"changed after hashing")
            .unwrap();
    });
    let child = launch(
        &supervisor,
        &shell_spec(program, "while :; do /bin/sleep 1; done".into()),
    )
    .await;
    assert_eq!(
        subc_os::opened_process_executable_identity(child.pid).unwrap(),
        hashed
    );
    assert_eq!(origin_and_stop(child).await, CallerOrigin::Other);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn unstamped_image_macos_verification_failure_resumes_and_non_candidate_is_unsuspended() {
    let Some(root) = release_test_sandbox(concat!(
        module_path!(),
        "::unstamped_image_macos_verification_failure_resumes_and_non_candidate_is_unsuspended"
    )) else {
        return;
    };
    let program = root.join("program");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    let (_rig, _owner, supervisor) = launch_rig();
    publish(&root.join("data/cortexkit/release-index"), &json!({}), true);
    for candidate in [false, true] {
        if candidate {
            sign(&root, &program);
        }
        let marker = root.join(format!("ran-{candidate}"));
        let args = vec![
            "mark-sleep".into(),
            "unused".into(),
            marker.to_string_lossy().into_owned(),
        ];
        let mut child = launch(&supervisor, &image_spec(program.clone(), args)).await;
        let privacy = child.privacy_exec.as_mut().unwrap();
        assert_eq!(privacy.checks_origin(), candidate);
        if candidate {
            privacy.force_origin_failure();
            assert!(!marker.exists(), "module ran before its suspended check");
        }
        child.confirm_privacy_exec().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while fs::read(&marker).as_deref().ok() != Some(b"started\n") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "candidate={candidate} module did not run: {:?}, {:?}",
                child.try_wait(),
                child.spawn_failure
            )
        });
        assert_eq!(origin_and_stop(child).await, CallerOrigin::Other);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn setup_main_witness_uses_existing_stamped_and_unstamped_acknowledgements() {
    let Some(root) = release_test_sandbox(concat!(
        module_path!(),
        "::setup_main_witness_uses_existing_stamped_and_unstamped_acknowledgements"
    )) else {
        return;
    };
    let program = root.join("ck-cerebellum");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    let mut spec = image_spec(program.clone(), vec!["60".into()]);
    spec.module_id = "cerebellum".into();

    let (_rig, _owner, unstamped) = launch_rig();
    publish(&root.join("data/cortexkit/release-index"), &json!({}), true);
    let handle = SupervisorHandle::new();
    handle.capture_registration_channels_for_test();
    let stamped = Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
        .with_handle(handle)
        .with_config_runtime(super::suspended_spawn_tests::gated_owner(
            &root, &spec, true,
        ));
    for (supervisor, verified) in [(&unstamped, false), (&unstamped, true), (&stamped, true)] {
        if verified {
            sign(&root, &program);
        }
        let mut child = launch(supervisor, &spec).await;
        let record = child.registration_spawn.as_ref().unwrap().authority.clone();
        let before = record.capture().unwrap();
        assert!(record.setup_image().is_none());
        child.confirm_privacy_exec().await;
        assert!(child.spawn_failure.is_none());
        assert_eq!(record.setup_image().is_some(), verified);
        if let Some(image) = record.setup_image() {
            assert_eq!(
                image.sha256,
                <[u8; 32]>::from(Sha256::digest(fs::read(&program).unwrap()))
            );
            assert!(image.stamp == FileStamp::read(&fs::File::open(&program).unwrap()).unwrap());
        }
        let after = record.capture().unwrap();
        assert_eq!(before.first_party, after.first_party);
        assert_eq!(before.approved, after.approved);
        assert_eq!(before.epoch, after.epoch);
        let _ = child.start_admission_kill();
        child.wait().await.unwrap();
        child.release_roster();
    }
}

#[cfg(feature = "dev-placement")]
#[tokio::test]
async fn dev_placement_launch_marks_without_index_and_rollback_uses_only_release() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::program_origin::unstamped::tests::watch_evidence_reads;

    let Some(root) = release_test_sandbox(concat!(
        module_path!(),
        "::dev_placement_launch_marks_without_index_and_rollback_uses_only_release"
    )) else {
        return;
    };
    let program = root.join("program");
    fs::copy(
        crate::config_gate::program::native_fixture_for_test(),
        &program,
    )
    .unwrap();
    let (_rig, owner, supervisor) = launch_rig();
    let spec = image_spec(program.clone(), vec!["sleep".into()]);
    let placement = root.join("data/cortexkit/run/dev-origin/release-image.json");
    fs::create_dir_all(placement.parent().unwrap()).unwrap();
    let hash = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
    fs::write(
        &placement,
        format!(
            "{{\"schema\":1,\"module_id\":\"release-image\",\"program_sha256\":\"{hash}\",\"published_commit\":\"{}\"}}\n",
            "a".repeat(40)
        ),
    )
    .unwrap();
    assert!(!root.join("data/cortexkit/release-index").exists());

    let reads = Arc::new(AtomicUsize::new(0));
    let watched = (placement.clone(), reads.clone(), owner.clone());
    watch_evidence_reads(move |path| {
        if path == watched.0 {
            watched.2.assert_origin_read_unlocked_for_test();
            watched.1.fetch_add(1, Ordering::Relaxed);
        }
    });
    #[allow(unused_mut)]
    let mut child = launch(&supervisor, &spec).await;
    #[cfg(target_os = "macos")]
    {
        assert!(child.privacy_exec.as_ref().unwrap().checks_origin());
        child.confirm_privacy_exec().await;
    }
    let delivery = child.config_delivery.as_ref().unwrap();
    let authority = delivery.authority().unwrap();
    finished_image_proof(authority).await;
    let requested = serde_json::from_value(json!({"provider":{"operation":"read"}})).unwrap();
    assert!(authority
        .freeze_declarations(requested, true, Some(false))
        .is_some());
    let before_ready = authority.capture().unwrap();
    assert_eq!(before_ready.origin, CallerOrigin::Development);
    assert!(!before_ready.first_party);
    assert!(before_ready.approved.entries.is_empty());
    owner.mark_ready(delivery).unwrap();
    let ready = authority.capture().unwrap();
    assert!(ready.first_party);
    assert!(ready.approved.entries.contains_key("provider"));
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "activation must not reread placement evidence"
    );
    assert_eq!(origin_and_stop(child).await, CallerOrigin::Development);

    // The same build in an app, started by the link in `bin/`.
    let data = root.join("data/cortexkit");
    fs::create_dir_all(data.join("bin")).unwrap();
    fs::copy(&program, data.join("bin/program")).unwrap();
    crate::program_place::tests::put_into_app(&data, "release-image", "Widget", "program");
    let mut in_app = spec.clone();
    in_app.program = data.join("bin/program");
    #[allow(unused_mut)]
    let mut child = launch(&supervisor, &in_app).await;
    #[cfg(target_os = "macos")]
    child.confirm_privacy_exec().await;
    assert_eq!(origin_and_stop(child).await, CallerOrigin::Development);

    fs::remove_file(&placement).unwrap();
    #[allow(unused_mut)]
    let mut rolled_back = launch(&supervisor, &spec).await;
    #[cfg(target_os = "macos")]
    rolled_back.confirm_privacy_exec().await;
    assert_eq!(origin_and_stop(rolled_back).await, CallerOrigin::Other);
    assert_eq!(reads.load(Ordering::Relaxed), 3);

    sign(&root, &program);
    for placed in [false, true] {
        if placed {
            fs::write(
                &placement,
                serde_json::to_vec(&json!({
                    "schema": 1,
                    "module_id": spec.module_id,
                    "program_sha256": hash,
                    "published_commit": "a".repeat(40),
                }))
                .unwrap(),
            )
            .unwrap();
        }
        #[allow(unused_mut)]
        let mut child = launch(&supervisor, &spec).await;
        #[cfg(target_os = "macos")]
        child.confirm_privacy_exec().await;
        assert_eq!(origin_and_stop(child).await, CallerOrigin::Release);
    }
    assert_eq!(
        reads.load(Ordering::Relaxed),
        3,
        "release takes precedence at start"
    );
}
