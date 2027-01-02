use super::*;
use crate::supervise::RestartPolicy;
use cortexkit_test_support::ScratchDir;
use subc_control::{ActivityActor, ActivityQueryRequest, ActivityRecordRequest};
#[cfg(unix)]
use tokio::time::timeout;

fn query() -> ActivityQueryRequest {
    serde_json::from_value(serde_json::json!({"op":"activity.query", "limit":1000})).unwrap()
}

async fn flush(handler: &ControlHandler) {
    let body: ActivityRecordRequest = serde_json::from_value(serde_json::json!({"op":"activity.record", "kind":"barrier.flushed", "summary":"Queue flushed"})).unwrap();
    handler
        .activity
        .as_ref()
        .unwrap()
        .record(
            "barrier".into(),
            body,
            ActivityActor {
                principal: Principal::Direct,
                scope_owner: None,
                agent_id: None,
                run_id: None,
                flow_id: None,
                project_root: None,
                workdir: None,
                project_id: None,
            },
            1,
        )
        .await
        .unwrap();
}

async fn request(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    body: ClientControlRequest,
) -> Vec<Frame> {
    handler
        .handle_client_control_request(
            ctx,
            Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap(),
            body,
            &mut None,
        )
        .await
        .unwrap()
}

#[cfg(unix)]
fn spec(home: &ScratchDir, protocol: subc_control::ModuleProtocol) -> ModuleSpec {
    ModuleSpec {
        script: None,
        carry_containment: false,
        module_id: "lifecycle-worker".into(),
        program: "/bin/sleep".into(),
        args: vec!["600".into()],
        env: ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"]
            .into_iter()
            .map(|key| (key.into(), home.path().display().to_string()))
            .collect(),
        reserved: false,
        reserved_prefixes: vec![],
        protocol,
        overlap: Default::default(),
    }
}

/// Modules that all run `program`, under one supervisor, which must outlive them.
/// `change` can change the supervisor before it starts them.
#[cfg(unix)]
fn modules_running(
    home: &ScratchDir,
    program: &std::path::Path,
    count: usize,
    change: impl FnOnce(Supervisor) -> Supervisor,
) -> (
    Supervisor,
    ControlHandler,
    Vec<crate::supervise::SupervisedModule>,
) {
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = change(
        Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
            .with_handle(handle.clone())
            .with_drain_timeout(Duration::ZERO),
    );
    let modules = (0..count)
        .map(|number| {
            let mut spec = spec(home, subc_control::ModuleProtocol::None);
            spec.module_id = format!("worker-{number}");
            spec.program = program.to_owned();
            supervisor.supervise_configured(spec, true).unwrap()
        })
        .collect();
    let handler = ControlHandler::new(registry).with_supervisor(handle);
    (supervisor, handler, modules)
}

/// One `supervisor.list`, with time enough for a busy computer.
#[cfg(unix)]
async fn list_with_time(handler: &ControlHandler) -> serde_json::Value {
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
    let replies = crate::control::list_diagnostics::within(
        Duration::from_secs(30),
        Box::pin(handler.handle_supervisor_list_inner(frame)),
    )
    .await
    .unwrap();
    serde_json::from_slice(&replies[0].body).unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_list_measures_the_image_of_every_module_with_the_same_program() {
    let home = ScratchDir::new("list-same-program");
    let program = home.path().join("sleep");
    copy_program(std::path::Path::new("/bin/sleep"), &program);
    let (probe, release, began) = crate::provenance::ExecutableIdentityProbe::held();
    let (_supervisor, handler, modules) = modules_running(&home, &program, 2, |supervisor| {
        supervisor.with_provenance_probe_for_test(probe)
    });
    let expected = std::fs::canonicalize(&program).unwrap();
    // Before its exec, a child still has the file of this test.
    let runs = |pid: u32| {
        std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|running| running == expected)
    };
    timeout(Duration::from_secs(10), async {
        for module in &modules {
            while module
                .status()
                .unwrap()
                .pid
                .filter(|pid| runs(*pid))
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await
    .expect("both modules must run the program");

    // The reads share a lock, and one that finds it taken gives up. So a list
    // must begin the second only after the first. The first is held until it has
    // begun: whoever began both together would have begun the second by then.
    let reads = Arc::new([const { std::sync::atomic::AtomicUsize::new(0) }; 2]);
    let (list, ()) = tokio::join!(
        crate::provenance::IMAGE_READS.scope(reads.clone(), list_with_time(&handler)),
        async {
            began.await.unwrap();
            drop(release);
        }
    );
    let [running, most] = &*reads;
    let count =
        |reads: &std::sync::atomic::AtomicUsize| reads.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!((count(running), count(most)), (0, 1));
    let listed = list["modules"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    for module in listed {
        let image = &module["pending_reload"]["image"];
        assert_eq!(image["status"], "match", "{list}");
    }
    for module in modules {
        module.stop().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_list_reads_the_resources_of_two_modules_at_a_time() {
    let home = ScratchDir::new("list-two-readers");
    let (_supervisor, handler, modules) =
        modules_running(&home, std::path::Path::new("/bin/sleep"), 4, |same| same);
    let reads = Arc::new([const { std::sync::atomic::AtomicUsize::new(0) }; 2]);
    let list = crate::subtree_resources::PROCESS_READS
        .scope(reads.clone(), list_with_time(&handler))
        .await;
    assert_eq!(list["modules"].as_array().unwrap().len(), 4);
    let [running, most] = &*reads;
    let count =
        |reads: &std::sync::atomic::AtomicUsize| reads.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(count(running), 0);
    // On a busy computer, one can end before the second begins.
    assert!((1..=2).contains(&count(most)), "{}", count(most));
    for module in modules {
        module.stop().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn lifecycle_requested_restart_disable_refusal_and_noop_use_verified_requester() {
    let home = ScratchDir::new("lifecycle-requester");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(
        registry.clone(),
        RestartPolicy::new(2, Duration::from_millis(300)),
    )
    .with_handle(handle.clone())
    .with_drain_timeout(Duration::ZERO);
    let handler = ControlHandler::new(registry.clone())
        .with_supervisor(handle.clone())
        .with_activity_ledger(home.path(), "requests".into());
    let module = supervisor
        .supervise_configured(spec(&home, subc_control::ModuleProtocol::None), true)
        .unwrap();
    let (ctx, _rx) = route_ctx(ConnectionId::new(303));
    registry
        .register_with_control_ops(
            manifest("caller", PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            ctx.connection_id,
            vec![],
        )
        .unwrap();
    let mut feed = handler
        .activity
        .as_ref()
        .unwrap()
        .subscribe(None)
        .await
        .unwrap();
    let reply = request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRestart {
            module_id: module.module_id().into(),
            drain_timeout_ms: Some(0),
        },
    )
    .await;
    assert_eq!(reply[0].header.ty, FrameType::Response);
    assert!(
        handler
            .activity
            .as_ref()
            .unwrap()
            .query(query())
            .await
            .unwrap()
            .entries
            .is_empty(),
        "initiation ack must not record completion"
    );
    let restarted = timeout(Duration::from_secs(5), feed.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restarted.kind, "subc.module_restarted");
    assert_eq!(
        restarted.actor.principal,
        Principal::Reserved {
            module_id: "caller".into()
        }
    );
    assert_eq!(
        module.state().unwrap(),
        crate::supervise::ModuleState::Running
    );
    request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: module.module_id().into(),
            enabled: false,
        },
    )
    .await;
    let disabled = timeout(Duration::from_secs(5), feed.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(disabled.kind, "subc.module_disabled");
    assert_eq!(disabled.actor.principal, restarted.actor.principal);
    assert_eq!(
        module.state().unwrap(),
        crate::supervise::ModuleState::Disabled
    );
    let noop = request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: module.module_id().into(),
            enabled: false,
        },
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&noop[0].body).unwrap()["applied"],
        false
    );
    let refused = request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRestart {
            module_id: module.module_id().into(),
            drain_timeout_ms: None,
        },
    )
    .await;
    assert_eq!(refused[0].header.ty, FrameType::Error);
    let unknown = request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: "unknown".into(),
            enabled: false,
        },
    )
    .await;
    assert_eq!(unknown[0].header.ty, FrameType::Error);
    flush(&handler).await;
    let entries = handler
        .activity
        .as_ref()
        .unwrap()
        .query(query())
        .await
        .unwrap()
        .entries;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.kind.starts_with("subc."))
            .count(),
        2
    );
}

/// The running-image evidence `supervisor.provenance` reports for `module`,
/// read once the supervisor is willing to report it.
///
/// On macOS the child first runs the `ck-subc` launch trampoline, and status
/// withholds the pid (so the image check reads `NotRunning`) until the
/// supervision loop has processed the trampoline's exec acknowledgement. That
/// acknowledgement is handled asynchronously, so a status read made as soon
/// as the module has registered can come back before it. Both the started
/// activity entry and status wait for exec confirmation. This waits for that withheld state
/// to end, yielding so the supervision task can run, and fails at once on any
/// other non-match. Elsewhere the pid is never withheld, so the first read
/// already matches.
#[cfg(unix)]
async fn reported_running_image(
    module: &crate::supervise::SupervisedModule,
) -> subc_control::RunningImageEvidence {
    loop {
        let (status, image) = module.status_and_running_image_agreement().await.unwrap();
        match image {
            subc_control::RunningImageAgreement::Match { evidence } => return evidence,
            subc_control::RunningImageAgreement::Unavailable {
                reason: subc_control::RunningImageUnavailableReason::NotRunning,
            } if status.pid.is_none()
                && status.state == crate::supervise::ModuleState::Running =>
            {
                tokio::task::yield_now().await
            }
            other => panic!("running image never matched: {other:?} with status {status:?}"),
        }
    }
}

/// A module that is started by a link into its app: the settings and the
/// answers name the link, the image is the file behind it, and an update that
/// replaces the app's folder makes the running image read as replaced.
#[cfg(unix)]
#[tokio::test]
async fn a_program_in_an_app_reads_as_replaced_after_its_folder_was_replaced() {
    use crate::program_place::tests::{copy, put_into_app};

    async fn image(
        module: &crate::supervise::SupervisedModule,
    ) -> subc_control::RunningImageAgreement {
        module.status_and_running_image_agreement().await.unwrap().1
    }

    let home = ScratchDir::new("lifecycle-app");
    let data = home.path().canonicalize().unwrap();
    std::fs::create_dir(data.join("bin")).unwrap();
    let program = data.join("bin/ck-widget");
    let install = |build: &str| {
        let staged = data.join("bin/staged");
        copy(
            &crate::config_gate::program::native_fixture_for_test(),
            &staged,
        );
        // Another build. macOS compares the file object and not the bytes, so
        // the copy is enough there. Bytes added at the end would also break the
        // program's signature, and macOS might refuse to start it.
        if cfg!(target_os = "linux") {
            let appended = std::process::Command::new("sh")
                .args(["-c", "printf %s \"$1\" >> \"$2\"", "sh", build])
                .arg(&staged)
                .status();
            assert!(appended.unwrap().success());
        }
        std::fs::rename(staged, &program).unwrap();
    };
    let install_app = |build: &str| {
        install(build);
        put_into_app(&data, "widget", "Widget", "ck-widget")
    };
    let registry = Arc::new(Registry::default());
    let supervisor = Supervisor::new_for_test(registry, RestartPolicy::new(0, Duration::ZERO))
        .with_drain_timeout(Duration::ZERO);
    let mut spec = spec(&home, subc_control::ModuleProtocol::None);
    spec.program = program.clone();
    spec.args = vec!["sleep".into()];

    // From a plain file to an app, from one version of the app to the next with
    // the old folder moved aside or gone, and back to a plain file.
    for (case, started_in_app) in [
        ("into an app", false),
        ("the next app, the old one kept", true),
        ("the next app, the old one deleted", true),
        ("out of the app", true),
    ] {
        let _ = std::fs::remove_dir_all(data.join("apps"));
        install("first");
        if started_in_app {
            put_into_app(&data, "widget", "Widget", "ck-widget");
        }
        let module = supervisor.spawn_async(spec.clone()).await.unwrap();
        timeout(Duration::from_secs(30), reported_running_image(&module))
            .await
            .unwrap_or_else(|_| panic!("{case}: the image never matched"));
        assert_eq!(
            module.status().unwrap().spawned_from.as_deref(),
            Some(&*program)
        );

        let folder = data.join("apps/widget/Widget.app");
        let old = data.join("apps/widget/old");
        match case {
            "into an app" => {
                install_app("second");
            }
            "out of the app" => {
                install("second");
                std::fs::remove_dir_all(&folder).unwrap();
            }
            _ => {
                std::fs::rename(&folder, &old).unwrap();
                install_app("second");
                if case.ends_with("deleted") {
                    std::fs::remove_dir_all(&old).unwrap();
                }
            }
        }
        let now = image(&module).await;
        assert!(
            matches!(now, subc_control::RunningImageAgreement::Mismatch { .. }),
            "{case}: {now:?}"
        );
        module.stop().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn lifecycle_registration_on_new_build_without_requester_matches_provenance() {
    let home = ScratchDir::new("lifecycle-registration");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
        .with_handle(handle.clone())
        .with_drain_timeout(Duration::ZERO);
    let handler = ControlHandler::new(registry)
        .with_supervisor(handle)
        .with_activity_ledger(home.path(), "registration".into());
    let module = supervisor
        .supervise_configured(spec(&home, subc_control::ModuleProtocol::Subc), true)
        .unwrap();
    let mut feed = handler
        .activity
        .as_ref()
        .unwrap()
        .subscribe(None)
        .await
        .unwrap();
    let (ctx, mut rx) = route_ctx(ConnectionId::new(7));
    hello_via_sink(
        &handler,
        &ctx,
        &mut rx,
        hello_frame(module.module_id(), PROTOCOL_VERSION, 1),
    )
    .await;
    let started = timeout(Duration::from_secs(5), feed.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.kind, "subc.module_started");
    assert_eq!(
        started.actor.principal,
        Principal::Reserved {
            module_id: "subc".into()
        }
    );
    let evidence = timeout(Duration::from_secs(5), reported_running_image(&module))
        .await
        .expect("sleep running image must have provenance evidence once exec is confirmed");
    assert_eq!(
        started.details["new_evidence"],
        serde_json::to_value(evidence).unwrap()
    );
    assert_eq!(started.details["old_evidence"], Value::Null);
    assert_eq!(
        handler.activity.as_ref().unwrap().lifecycle_digest_skips(),
        0
    );
    handler.cleanup_connection(ctx.connection_id).unwrap();
    module.stop().await.unwrap();
}

/// A running module that hides its program file, as the credential vault does.
#[cfg(target_os = "linux")]
struct HiddenProgram {
    home: ScratchDir,
    program: std::path::PathBuf,
    handler: ControlHandler,
    supervisor: Supervisor,
    module: crate::supervise::SupervisedModule,
}

#[cfg(target_os = "linux")]
impl HiddenProgram {
    /// `None` for root, which may read every program file.
    async fn start(label: &str) -> Option<Self> {
        let started = Self::start_without_waiting(label)?;
        started.hide().await;
        Some(started)
    }

    /// Lets the program hide its file. Before that, the daemon has seen which
    /// file it runs: the start returns only after that look.
    async fn hide(&self) {
        std::fs::write(self.home.path().join("go"), "").unwrap();
        let log = self.home.path().join("log");
        timeout(Duration::from_secs(10), async {
            while !log.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the program must hide its file");
    }

    fn start_without_waiting(label: &str) -> Option<Self> {
        if rustix::process::geteuid().is_root() {
            return None;
        }
        let home = ScratchDir::new(label);
        let (go, log) = (home.path().join("go"), home.path().join("log"));
        let program = home.path().join("program");
        copy_program(
            &crate::config_gate::program::native_fixture_for_test(),
            &program,
        );
        let mut spec = spec(&home, subc_control::ModuleProtocol::None);
        spec.program = program.clone();
        spec.args = vec![
            "hide-sleep".into(),
            go.display().to_string(),
            log.display().to_string(),
        ];
        let registry = Arc::new(Registry::default());
        let handle = SupervisorHandle::new();
        let supervisor =
            Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
                .with_handle(handle.clone())
                .with_drain_timeout(Duration::ZERO);
        let handler = ControlHandler::new(registry).with_supervisor(handle);
        let module = supervisor.supervise_configured(spec, true).unwrap();
        Some(Self {
            home,
            program,
            handler,
            supervisor,
            module,
        })
    }

    /// The image check as `ck provenance` receives it, asked once.
    async fn reported(&self) -> Value {
        let (ctx, _rx) = route_ctx(ConnectionId::new(9));
        let reply = request(
            &self.handler,
            &ctx,
            ClientControlRequest::SupervisorProvenance {
                module_id: Some(self.module.module_id().into()),
            },
        )
        .await;
        let body: Value = serde_json::from_slice(&reply[0].body).unwrap();
        body["modules"][0]["daemon_observed"]["running_image"].clone()
    }

    async fn listed(&self) -> Value {
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
        let reply = self.handler.handle_supervisor_list(frame).await.unwrap();
        let body: Value = serde_json::from_slice(&reply[0].body).unwrap();
        body["modules"][0]["pending_reload"]["image"].clone()
    }

    async fn wait_until_healthy(&self) {
        timeout(Duration::from_secs(10), async {
            while !self.module.status().unwrap().live {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the program must run");
    }
}

/// Copy with a child process: another test that forks meanwhile could
/// otherwise inherit the open copy, and Linux refuses to run a file that is
/// open for writing.
#[cfg(target_os = "linux")]
fn copy_program(from: &std::path::Path, to: &std::path::Path) {
    assert!(std::process::Command::new("cp")
        .args([from, to])
        .status()
        .unwrap()
        .success());
}

#[cfg(target_os = "linux")]
fn start_record_evidence(file: subc_os::FileIdentity) -> Value {
    serde_json::json!({
        "method": "linux_spawn_inode", "device": file.device, "inode": file.inode
    })
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hidden_program_matches_its_unchanged_file_by_the_start_record() {
    let Some(hidden) = HiddenProgram::start("hidden-unchanged").await else {
        return;
    };
    let file = subc_os::file_identity(&hidden.program).unwrap();
    let expected = serde_json::json!({"status": "match", "evidence": start_record_evidence(file)});
    assert_eq!(hidden.reported().await, expected);
    assert_eq!(hidden.listed().await, expected);
    hidden.module.stop().await.unwrap();
}

/// `ck upgrade` replaces the file, restarts the module, waits until it is
/// healthy and then asks once. Any answer but a match undoes the update.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hidden_program_answers_the_first_question_after_an_update() {
    let Some(hidden) = HiddenProgram::start_without_waiting("hidden-first-question") else {
        return;
    };
    hidden.wait_until_healthy().await;
    assert_eq!(hidden.reported().await["status"], "match");

    hidden.hide().await;
    let replacement = hidden.home.path().join("replacement");
    copy_program(&hidden.program, &replacement);
    std::fs::rename(&replacement, &hidden.program).unwrap();
    for file in ["go", "log"] {
        std::fs::remove_file(hidden.home.path().join(file)).unwrap();
    }
    let old_pid = hidden.module.status().unwrap().pid;
    hidden.module.restart(None).await.unwrap();
    hidden.wait_until_healthy().await;
    assert_ne!(hidden.module.status().unwrap().pid, old_pid);
    hidden.hide().await;
    assert_eq!(
        hidden.reported().await["evidence"]["method"],
        "linux_spawn_inode"
    );

    // Hashing the programs of other modules can use up a list's shared time.
    let late = crate::control::list_diagnostics::scope(async {
        let deadline = crate::control::list_diagnostics::deadline().unwrap();
        tokio::time::sleep_until(deadline + Duration::from_millis(1)).await;
        hidden.module.running_image_agreement().await
    })
    .await;
    assert!(
        matches!(late, subc_control::RunningImageAgreement::Match { .. }),
        "{late:?}"
    );
    hidden.module.stop().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hidden_program_whose_file_was_replaced_needs_a_restart() {
    let Some(hidden) = HiddenProgram::start("hidden-replaced").await else {
        return;
    };
    let running = subc_os::file_identity(&hidden.program).unwrap();
    let replacement = hidden.home.path().join("replacement");
    copy_program(&hidden.program, &replacement);
    std::fs::rename(&replacement, &hidden.program).unwrap();
    let disk = subc_os::file_identity(&hidden.program).unwrap();
    let expected = serde_json::json!({
        "status": "mismatch",
        "running": start_record_evidence(running),
        "disk": start_record_evidence(disk),
    });
    assert_eq!(hidden.reported().await, expected);
    assert_eq!(hidden.listed().await, expected);
    std::fs::remove_file(&hidden.program).unwrap();
    assert_eq!(
        hidden.reported().await,
        serde_json::json!({"status": "unavailable", "reason": "spawned_path_unreadable"})
    );
    hidden.module.stop().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hidden_program_stays_unknown_by_the_record_of_another_process() {
    let Some(hidden) = HiddenProgram::start("hidden-other-record").await else {
        return;
    };
    let status = hidden.module.status().unwrap();
    let pid = status.pid.unwrap();
    let own_start = status.process_start_time.unwrap();
    let own_file = subc_os::file_identity(&hidden.program).unwrap();
    // Where /proc hides such a process completely, the reason is another one.
    let reason = match subc_os::Process::open(pid).unwrap().unwrap().observe() {
        Some(_) => "running_executable_permission_denied",
        None => "process_hidden",
    };
    let other_file = subc_os::file_identity(&std::env::current_exe().unwrap()).unwrap();
    let roster = hidden.supervisor.roster();
    for (what, record_pid, start_time, file) in [
        ("an earlier start", pid, Some(own_start - 1), Some(own_file)),
        ("no known start", pid, None, Some(own_file)),
        ("another pid", pid + 1, Some(own_start), Some(own_file)),
        ("no file seen, by an earlier start", pid, Some(own_start - 1), None),
        ("an interpreter", pid, Some(own_start), Some(other_file)),
    ] {
        roster.edit_record_for_test(hidden.module.module_id(), |pid, recorded| {
            *pid = record_pid;
            recorded.start_time = start_time;
            recorded.executable = file.map(Into::into);
        });
        assert_eq!(
            hidden.reported().await,
            serde_json::json!({"status": "unavailable", "reason": reason}),
            "{what}"
        );
    }
    // A program that hid its file before the daemon saw it is known by the
    // file that its path named at the start.
    for file in [Some(own_file), None] {
        roster.edit_record_for_test(hidden.module.module_id(), |record_pid, recorded| {
            *record_pid = pid;
            recorded.start_time = Some(own_start);
            recorded.executable = file.map(Into::into);
        });
        assert_eq!(hidden.reported().await["status"], "match", "{file:?}");
    }
    let replacement = hidden.home.path().join("replacement");
    copy_program(&hidden.program, &replacement);
    std::fs::rename(&replacement, &hidden.program).unwrap();
    assert_eq!(hidden.reported().await["status"], "mismatch");
    hidden.module.stop().await.unwrap();
}

#[tokio::test]
async fn lifecycle_rescan_preview_noop_and_changes_record_only_applied_roster() {
    let home = ScratchDir::new("lifecycle-rescan");
    let config = home.path().join("daemon.jsonc");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
        .with_handle(handle.clone());
    let handler = ControlHandler::new(registry)
        .with_supervisor(handle)
        .with_activity_ledger(home.path(), "rescan".into())
        .with_supervisor_rescan(supervisor, &config, None);
    let (ctx, _rx) = route_ctx(ConnectionId::new(8));
    // Disabled modules exercise roster changes without platform-specific processes.
    std::fs::write(
        &config,
        r#"{"version":1,"modules":{"old":{"program":"unused", "enabled":false},"keep":{"program":"unused", "enabled":false}}}"#,
    )
    .unwrap();
    let preview = request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRescan { preview: true },
    )
    .await;
    assert_eq!(preview[0].header.ty, FrameType::Response);
    assert!(handler.supervisor.list().is_empty());
    flush(&handler).await;
    assert!(!handler
        .activity
        .as_ref()
        .unwrap()
        .query(query())
        .await
        .unwrap()
        .entries
        .iter()
        .any(|entry| entry.kind.starts_with("subc.")));
    request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRescan { preview: false },
    )
    .await;
    request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRescan { preview: false },
    )
    .await;
    flush(&handler).await;
    let entries = handler
        .activity
        .as_ref()
        .unwrap()
        .query(query())
        .await
        .unwrap()
        .entries;
    let config_changes = entries
        .iter()
        .filter(|entry| entry.kind == "subc.config_changed")
        .collect::<Vec<_>>();
    assert_eq!(
        config_changes.len(),
        1,
        "a no-change rescan adds no config activity entry"
    );
    assert_eq!(config_changes[0].summary, "settings changed");
    assert_eq!(
        config_changes[0].details,
        serde_json::json!({"added":["keep", "old"]})
            .as_object()
            .unwrap()
            .clone()
    );
    assert_eq!(config_changes[0].actor.principal, Principal::Direct);

    std::fs::write(
        &config,
        r#"{"version":1,"modules":{"keep":{"program":"changed", "enabled":false},"new":{"program":"unused", "enabled":false}}}"#,
    )
    .unwrap();
    request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRescan { preview: true },
    )
    .await;
    flush(&handler).await;
    let preview_entries = handler
        .activity
        .as_ref()
        .unwrap()
        .query(query())
        .await
        .unwrap()
        .entries;
    assert_eq!(
        preview_entries
            .iter()
            .filter(|entry| entry.kind == "subc.config_changed")
            .count(),
        1,
        "a preview is silent"
    );

    request(
        &handler,
        &ctx,
        ClientControlRequest::SupervisorRescan { preview: false },
    )
    .await;
    flush(&handler).await;
    let entries = handler
        .activity
        .as_ref()
        .unwrap()
        .query(query())
        .await
        .unwrap()
        .entries;
    let config_changes = entries
        .iter()
        .filter(|entry| entry.kind == "subc.config_changed")
        .collect::<Vec<_>>();
    assert_eq!(config_changes.len(), 2);
    assert_eq!(config_changes[0].summary, "settings changed");
    assert_eq!(
        config_changes[0].details,
        serde_json::json!({"added":["new"], "removed":["old"], "changed":["keep"]})
            .as_object()
            .unwrap()
            .clone()
    );
    assert!(config_changes
        .iter()
        .all(|entry| entry.actor.principal == Principal::Direct));

    let rescans = entries
        .iter()
        .filter(|entry| entry.kind == "subc.module_rescanned")
        .collect::<Vec<_>>();
    assert_eq!(rescans.len(), 2);
    assert_eq!(
        rescans[0].details,
        serde_json::json!({"added":["new"], "removed":["old"]})
            .as_object()
            .unwrap()
            .clone()
    );
    assert_eq!(
        rescans[1].details,
        serde_json::json!({"added":["keep", "old"], "removed":[]})
            .as_object()
            .unwrap()
            .clone()
    );
    assert!(rescans
        .iter()
        .all(|entry| entry.actor.principal == Principal::Direct));
    let stopped = entries
        .iter()
        .filter(|entry| entry.kind == "subc.module_stopped")
        .collect::<Vec<_>>();
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].actor.principal, Principal::Direct);
}

#[tokio::test(flavor = "current_thread")]
async fn lifecycle_dropped_append_warns_kind_and_describe_reports_counters() {
    let home = ScratchDir::new("lifecycle-describe");
    let mut handler = ControlHandler::new(Arc::new(Registry::default()));
    let pause = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
    let ledger = crate::activity::ActivityLedger::start(
        home.path().join("activity.jsonl"),
        "describe".into(),
        1,
        crate::activity::WriterHooks {
            pause: Some(pause.clone()),
            ..Default::default()
        },
    );
    handler.activity = Some(ledger.clone());
    let capture = EventCapture::default();
    let _subscriber =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    ledger.module_transition("subc.module_disabled", "worker", Principal::Direct);
    ledger.module_transition("subc.module_stopped", "worker", Principal::Direct);
    ledger.skip_start_digest();
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
    let response = handler.handle_server_describe(frame).unwrap();
    let body: Value = serde_json::from_slice(&response[0].body).unwrap();
    assert_eq!(body["counters"]["activity_lifecycle_append_failures"], 1);
    assert_eq!(body["counters"]["activity_started_digest_skips"], 1);
    assert!(body["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|capability| capability == "activity-ledger/v1"));
    let warning = capture
        .events()
        .into_iter()
        .find(|event| {
            event.fields.get("message").map(String::as_str)
                == Some("lifecycle activity append failed or dropped")
        })
        .expect("dropped lifecycle warning");
    assert_eq!(warning.level, tracing::Level::WARN);
    assert_eq!(
        warning.fields.get("kind").map(String::as_str),
        Some("subc.module_stopped")
    );
    *pause.0.lock().unwrap() = false;
    pause.1.notify_all();
}

#[cfg(unix)]
#[tokio::test]
async fn lifecycle_swap_records_at_cutover_not_candidate_start_or_refusal() {
    let home = ScratchDir::new("lifecycle-swap");
    let registry = Arc::new(Registry::default());
    let forwarding = Arc::new(ForwardingTable::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
        .with_handle(handle.clone())
        .with_forwarding(forwarding.clone())
        .with_drain_timeout(Duration::ZERO);
    let handler = ControlHandler::with_forwarding(registry.clone(), forwarding.clone())
        .with_supervisor(handle.clone())
        .with_activity_ledger(home.path(), "swap".into());
    let mut launch = spec(&home, subc_control::ModuleProtocol::Subc);
    launch.overlap = crate::supervise::ModuleOverlap::Safe;
    let module = supervisor.supervise_configured(launch, true).unwrap();
    let (incumbent, mut incumbent_rx) = route_ctx(ConnectionId::new(20));
    hello_via_sink(
        &handler,
        &incumbent,
        &mut incumbent_rx,
        hello_frame(module.module_id(), PROTOCOL_VERSION, 1),
    )
    .await;
    let (operator, _operator_rx) = route_ctx(ConnectionId::new(21));
    registry
        .register_with_control_ops(
            manifest("swapper", PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            operator.connection_id,
            vec![],
        )
        .unwrap();
    let (candidate, _candidate_rx) = route_ctx(ConnectionId::new(22));
    handle.record_crash_restart_for_observation_test(module.module_id());
    handle.record_crash_restart_for_observation_test(module.module_id());
    let traffic = forwarding.observed_traffic().unwrap();
    handle.check_observed_health(&traffic, &forwarding, &registry);
    let incumbent_status = module.status().unwrap();
    assert_eq!(handle.observed_health(module.module_id(), incumbent_status.spawned_at_ms, incumbent_status.spawn_generation).unwrap().reason, Some(subc_control::ObservedHealthReason::RestartLoop));
    let (reply, ()) = tokio::join!(
        request(
            &handler,
            &operator,
            ClientControlRequest::SupervisorSwap {
                module_id: module.module_id().into(),
                ready_timeout_ms: Some(5000)
            }
        ),
        async {
            timeout(Duration::from_secs(5), async {
                while !handle.swap_open(module.module_id()) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            flush(&handler).await;
            assert!(
                !handler
                    .activity
                    .as_ref()
                    .unwrap()
                    .query(query())
                    .await
                    .unwrap()
                    .entries
                    .iter()
                    .any(|entry| entry.kind == "subc.module_swapped"),
                "candidate warm-up is not a completed swap"
            );
            let mut manifest = manifest(module.module_id(), PROTOCOL_VERSION);
            manifest.ready = Some(true);
            registry
                .register_candidate_with_control_ops(
                    manifest,
                    PROTOCOL_VERSION,
                    candidate.connection_id,
                    vec![],
                )
                .unwrap();
            forwarding
                .register_candidate_module_connection(
                    candidate.connection_id,
                    module.module_id().into(),
                    PROTOCOL_VERSION,
                    Concurrency::ModuleManaged,
                    candidate.egress.clone(),
                )
                .unwrap();
        }
    );
    assert_eq!(reply[0].header.ty, FrameType::Response);
    handle.record_crash_restart_for_observation_test(module.module_id());
    handle.check_observed_health(&traffic, &forwarding, &registry);
    let promoted_status = module.status().unwrap();
    assert_ne!(incumbent_status.spawn_generation, promoted_status.spawn_generation);
    assert_eq!(handle.observed_health(module.module_id(), promoted_status.spawned_at_ms, promoted_status.spawn_generation).unwrap().state, subc_control::ObservedHealthState::Ok);
    flush(&handler).await;
    let swapped = handler
        .activity
        .as_ref()
        .unwrap()
        .query(query())
        .await
        .unwrap()
        .entries
        .into_iter()
        .filter(|entry| entry.kind == "subc.module_swapped")
        .collect::<Vec<_>>();
    assert_eq!(swapped.len(), 1);
    assert_eq!(
        swapped[0].actor.principal,
        Principal::Reserved {
            module_id: "swapper".into()
        }
    );
    assert_eq!(
        registry
            .get_module(module.module_id())
            .unwrap()
            .unwrap()
            .connection_id,
        candidate.connection_id
    );
    handler.cleanup_connection(incumbent.connection_id).unwrap();
    handler.cleanup_connection(candidate.connection_id).unwrap();
    request(
        &handler,
        &operator,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: module.module_id().into(),
            enabled: false,
        },
    )
    .await;
    let refused = request(
        &handler,
        &operator,
        ClientControlRequest::SupervisorSwap {
            module_id: module.module_id().into(),
            ready_timeout_ms: Some(1),
        },
    )
    .await;
    assert_eq!(refused[0].header.ty, FrameType::Error);
    flush(&handler).await;
    assert_eq!(
        handler
            .activity
            .as_ref()
            .unwrap()
            .query(query())
            .await
            .unwrap()
            .entries
            .iter()
            .filter(|entry| entry.kind == "subc.module_swapped")
            .count(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn lifecycle_supervision_never_waits_on_a_paused_lifecycle_writer() {
    let home = ScratchDir::new("lifecycle-nonblocking");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let pause = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
    let ledger = crate::activity::ActivityLedger::start(
        home.path().join("activity.jsonl"),
        "paused".into(),
        1,
        crate::activity::WriterHooks {
            pause: Some(pause.clone()),
            ..Default::default()
        },
    );
    handle.set_activity(Some(ledger.clone()));
    let supervisor = Supervisor::new_for_test(registry, RestartPolicy::new(0, Duration::ZERO))
        .with_handle(handle)
        .with_drain_timeout(Duration::ZERO);
    let module = supervisor
        .supervise_configured(spec(&home, subc_control::ModuleProtocol::None), true)
        .unwrap();
    let before = module.status().unwrap().spawn_generation;
    let began = std::time::Instant::now();
    module
        .restart_requested(Some(0), Some(Principal::Direct))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while module.status().unwrap().spawn_generation == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    module
        .stop_requested(Some(Principal::Direct))
        .await
        .unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "supervision waited for activity storage"
    );
    assert_eq!(
        module.state().unwrap(),
        crate::supervise::ModuleState::Stopped
    );
    assert_eq!(
        ledger.lifecycle_failures(),
        1,
        "second transition drops rather than waiting on a full queue"
    );
    *pause.0.lock().unwrap() = false;
    pause.1.notify_all();
}

#[cfg(unix)]
#[tokio::test]
async fn lifecycle_crash_restarts_and_unrequested_exits_record_nothing() {
    let home = ScratchDir::new("lifecycle-crashes");
    for code in [0, 1] {
        let registry = Arc::new(Registry::default());
        let handle = SupervisorHandle::new();
        let handler = ControlHandler::new(registry.clone())
            .with_supervisor(handle.clone())
            .with_activity_ledger(&home.path().join(format!("exit-{code}")), "exit".into());
        let supervisor =
            Supervisor::new_for_test(registry, RestartPolicy::new(2, Duration::ZERO)).with_handle(handle);
        let mut launch = spec(&home, subc_control::ModuleProtocol::None);
        launch.program = "/bin/sh".into();
        launch.args = vec!["-c".into(), format!("exit {code}")];
        let module = supervisor.supervise_configured(launch, true).unwrap();
        timeout(Duration::from_secs(5), async {
            while !matches!(
                module.state().unwrap(),
                crate::supervise::ModuleState::Stopped | crate::supervise::ModuleState::Failed
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if code == 1 {
            assert!(
                module.status().unwrap().spawn_generation > 1,
                "test must reach an actual crash restart"
            );
        }
        flush(&handler).await;
        assert!(!handler
            .activity
            .as_ref()
            .unwrap()
            .query(query())
            .await
            .unwrap()
            .entries
            .iter()
            .any(|entry| entry.kind.starts_with("subc.")));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn lifecycle_requested_enable_stamps_requester_on_registered_start() {
    let home = ScratchDir::new("lifecycle-requested-start");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
        .with_handle(handle.clone())
        .with_drain_timeout(Duration::ZERO);
    let handler = ControlHandler::new(registry.clone())
        .with_supervisor(handle)
        .with_activity_ledger(home.path(), "start".into());
    let module = supervisor
        .supervise_configured(spec(&home, subc_control::ModuleProtocol::Subc), false)
        .unwrap();
    let (caller, _caller_rx) = route_ctx(ConnectionId::new(31));
    registry
        .register_with_control_ops(
            manifest("caller", PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            caller.connection_id,
            vec![],
        )
        .unwrap();
    let mut feed = handler
        .activity
        .as_ref()
        .unwrap()
        .subscribe(None)
        .await
        .unwrap();
    request(
        &handler,
        &caller,
        ClientControlRequest::SupervisorSetEnabled {
            module_id: module.module_id().into(),
            enabled: true,
        },
    )
    .await;
    let (provider, mut provider_rx) = route_ctx(ConnectionId::new(32));
    hello_via_sink(
        &handler,
        &provider,
        &mut provider_rx,
        hello_frame(module.module_id(), PROTOCOL_VERSION, 1),
    )
    .await;
    let start = timeout(Duration::from_secs(5), feed.receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(start.kind, "subc.module_started");
    assert_eq!(
        start.actor.principal,
        Principal::Reserved {
            module_id: "caller".into()
        }
    );
    handler.cleanup_connection(provider.connection_id).unwrap();
    module.stop().await.unwrap();
}

#[cfg(target_os = "macos")]
async fn held_exec_registration(refuse: bool, immediate_exit: bool) -> Vec<subc_control::ActivityEntry> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let home = ScratchDir::new("held-exec-registration");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
        .with_handle(handle.clone())
        .with_drain_timeout(Duration::ZERO)
        .with_live_children_record(home.join("live-children.json"));
    let handler = ControlHandler::new(registry)
        .with_supervisor(handle)
        .with_activity_ledger(home.path(), "held-exec".into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut launch = spec(&home, subc_control::ModuleProtocol::Subc);
    if immediate_exit {
        launch.program = "/bin/sh".into();
        launch.args = vec!["-c".into(), "exit 0".into()];
    }
    launch.env.push(("SUBC_TEST_BEFORE_EXEC_CONFIRM".into(), listener.local_addr().unwrap().to_string()));
    let module = supervisor.spawn(launch).unwrap();
    let (mut pause, _) = timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
    let mut ready = [0];
    timeout(Duration::from_secs(5), pause.read_exact(&mut ready)).await.unwrap().unwrap();
    assert_eq!(&ready, b"R");
    let mut pid = [0; 4];
    pause.read_exact(&mut pid).await.unwrap();
    if immediate_exit {
        tokio::task::spawn_blocking(move || {
            subc_os::fork_exec_test::wait_for_child_exit_without_reaping(u32::from_ne_bytes(pid))
        }).await.unwrap().unwrap();
    }
    // Exercise accepted HELLO and the real writer queue while confirmation is
    // held, rather than constructing a lifecycle append directly.
    let (ctx, mut rx) = route_ctx(ConnectionId::new(901));
    hello_via_sink(&handler, &ctx, &mut rx, hello_frame(module.module_id(), PROTOCOL_VERSION, 1)).await;
    pause.write_all(if refuse { b"F" } else { b"X" }).await.unwrap();
    timeout(Duration::from_secs(5), flush(&handler)).await.unwrap();
    let starts = handler.activity.as_ref().unwrap().query(query()).await.unwrap().entries
        .into_iter().filter(|entry| entry.kind == "subc.module_started").collect();
    handler.cleanup_connection(ctx.connection_id).unwrap();
    module.stop().await.unwrap();
    starts
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn refused_exec_never_appends_module_started() {
    assert!(held_exec_registration(true, false).await.is_empty());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn confirmed_exec_registration_appends_start() {
    assert_eq!(held_exec_registration(false, false).await.len(), 1);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn immediate_successful_exit_is_not_refusal() {
    assert_eq!(held_exec_registration(false, true).await.len(), 1);
}
