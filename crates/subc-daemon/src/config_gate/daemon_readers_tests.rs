use super::*;
use crate::supervise::{RestartPolicy, Supervisor, SupervisorHandle};
use std::sync::Arc;

fn commit(owner: &RuntimeOwner, kind: PlanKind) -> u64 {
    let view = owner
        .finish_plan(owner.prepare(kind).unwrap(), daemon_review)
        .unwrap();
    owner
        .desktop_view_delivered(ConnectionId::new(7), &view)
        .unwrap();
    let challenge = owner.begin_approval(&view.digest, &Rig::facts()).unwrap();
    owner
        .finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(super::super::super::PresenceDecision::InteractiveApproval),
            2,
        )
        .unwrap()
}

async fn request(handler: &crate::ControlHandler, body: serde_json::Value) -> serde_json::Value {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
    let ctx = crate::RouteCtx {
        connection_id: ConnectionId::new(50),
        egress: crate::FrameSink::new(sender),
    };
    let frame = subc_protocol::Frame::build(
        subc_protocol::FrameType::Request,
        subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false),
        0,
        0,
        1,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    let mut replies = handler.handle_control_frame(&ctx, frame).await.unwrap();
    if replies.is_empty() {
        let mut outbound = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        if let Some(flushed) = outbound.flushed.take() {
            let _ = flushed.send(());
        }
        replies.push(outbound.frame);
    }
    serde_json::from_slice(&replies[0].body).unwrap()
}

async fn handler(
    rig: &Rig,
    owner: Arc<RuntimeOwner>,
) -> (
    crate::ControlHandler,
    crate::supervise::SupervisedModule,
    SupervisorHandle,
) {
    let registry = Arc::new(crate::Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor =
        Supervisor::new(registry.clone(), RestartPolicy::default()).with_handle(handle.clone());
    let config = crate::daemon_config::load(rig.path.join("subc.jsonc"))
        .unwrap()
        .unwrap();
    let module = &config.modules[0];
    let module = supervisor
        .supervise_configured_requested_async(
            module.module_spec(),
            false,
            module.health.clone(),
            module.drain_timeout_ms,
            module.restart,
            module.register_timeout,
            None,
        )
        .await
        .unwrap();
    let handler = crate::ControlHandler::new(registry)
        .with_supervisor(handle.clone())
        .with_supervisor_rescan(supervisor, rig.path.join("subc.jsonc"), config.port)
        .with_config_runtime(owner);
    #[cfg(feature = "test-support")]
    let handler = handler.with_config_os_prompt_policy_for_tests();
    let connection = ConnectionId::new(50);
    handler.record_local_connection(connection);
    handler.record_captured_peer(
        connection,
        subc_os::local_peer::CapturedPeer::from(subc_os::local_peer::ObservedPeer::Unobserved),
    );
    #[cfg(unix)]
    let user = subc_os::local_peer::PeerUser::Uid(subc_os::effective_uid());
    #[cfg(windows)]
    let user =
        subc_os::local_peer::PeerUser::Sid(subc_os::named_pipe::current_user_sid_string().unwrap());
    handler.record_observed_peer(
        connection,
        subc_os::local_peer::ObservedPeer::Observed(subc_os::local_peer::PeerObservation {
            user,
            pid: std::process::id(),
            exe: None,
            signing_id: None,
        }),
    );
    (handler, module, handle)
}

#[tokio::test]
async fn config_readers_registration_channel_pending_depends_on_stamp() {
    for stamped in [false, true] {
        let rig = Rig::new();
        let owner = Arc::new(rig.owner("reader-registration-pending"));
        if stamped {
            rig.stamp(&owner);
        }
        let (handler, module, _) = handler(&rig, owner).await;
        let path = rig.path.join("subc.jsonc");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["modules"]["a"]["registration_channel"] = json!(false);
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let reply = request(&handler, json!({"op":"supervisor.rescan","preview":true})).await;
        if stamped {
            assert_eq!(
                reply["changed_pending"],
                json!([{
                    "module_id":"a",
                    "fields":[{"field":"registration_channel","applies":"config_gate"}]
                }]),
                "{reply}"
            );
        } else {
            assert!(reply.get("changed_pending").is_none(), "{reply}");
        }
        module.stop().await.unwrap();
    }
}

#[tokio::test]
async fn config_readers_unstamped_rescan_preview_does_not_open_program() {
    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-unstamped-preview"));
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    std::fs::remove_file(rig.path.join("program")).unwrap();

    let reply = request(&handler, json!({"op":"supervisor.rescan","preview":true})).await;
    assert_eq!(reply["preview"], true, "{reply}");
    {
        let state = owner.lock().unwrap();
        assert!(state.store.loaded_admission_state().1.observed.is_none());
        assert!(state.observed_snapshot.is_none());
    }
    module.stop().await.unwrap();
}

#[cfg(unix)]
#[test]
fn config_readers_rescan_preview_does_not_block_module_get() {
    use std::{sync::mpsc, time::Duration};

    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-slow-preview"));
    std::fs::write(
        rig.path.join("cortexkit/a.jsonc"),
        br#"{"limit":2,"credential":{"vault_ref":"approved"}}"#,
    )
    .unwrap();
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    owner
        .lock()
        .unwrap()
        .store
        .record_delivery(
            &crate::config_store::Tuple {
                module: "a".into(),
                project: None,
            },
            1,
            true,
        )
        .unwrap();

    let (entered, hashing) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let worker = std::thread::spawn({
        let owner = owner.clone();
        move || {
            crate::config_gate::program::before_capture_for_test(move || {
                entered.send(()).unwrap();
                released.recv().unwrap();
            });
            owner.preview_file_proposal_checked(&|| Ok(()), || {})
        }
    });
    hashing.recv_timeout(Duration::from_secs(5)).unwrap();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let _ = send.send(owner.module_get(ConnectionId::new(10), "a", ConfigGetRequest::new()));
    });
    let reply = receive.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    worker.join().unwrap().unwrap();
    reader.join().unwrap();
    assert_eq!(
        reply
            .expect("config.get waited for the preview's program read")
            .unwrap()
            .active
            .unwrap()
            .effective["limit"],
        2
    );
}

#[cfg(unix)]
#[tokio::test]
async fn config_readers_rescan_preview_sees_change_with_size_and_mtime_restored() {
    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-preview-ctime"));
    let program = rig.path.join("program");
    let handle = std::fs::OpenOptions::new()
        .write(true)
        .open(&program)
        .unwrap();
    let original_time =
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    handle
        .set_times(std::fs::FileTimes::new().set_modified(original_time))
        .unwrap();
    drop(handle);
    rig.stamp(&owner);
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    let args = json!({"op":"supervisor.rescan","preview":true});
    assert_eq!(request(&handler, args.clone()).await["preview"], true);
    assert_eq!(owner.polled_status().unwrap().pending_proposals, 0);

    let before = std::fs::metadata(&program).unwrap();
    std::fs::write(&program, b"different program bytes!!").unwrap();
    let handle = std::fs::OpenOptions::new()
        .write(true)
        .open(&program)
        .unwrap();
    handle
        .set_times(std::fs::FileTimes::new().set_modified(original_time))
        .unwrap();
    let after = handle.metadata().unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    drop(handle);

    let reply = request(&handler, args).await;
    assert_eq!(reply["preview"], true, "{reply}");
    assert_eq!(owner.polled_status().unwrap().pending_proposals, 1);
    module.stop().await.unwrap();
}

#[test]
fn config_readers_rescan_preview_reuses_files_completed_before_timeout() {
    use crate::config_gate::capture::PROGRAM_READ_PROBE;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    let rig = Rig::new();
    let owner = rig.owner("reader-preview-continues");
    let program = rig.path.join("program");
    let second = rig.path.join("second");
    std::fs::copy(&program, &second).unwrap();
    let path = rig.path.join("subc.jsonc");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["modules"]["a"]["program_files"] = json!([second]);
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    rig.stamp(&owner);
    // The approval read both already. New times make them unknown again, and
    // only a program that didn't change for a while is remembered.
    for file in [&program, &second] {
        let handle = std::fs::OpenOptions::new().write(true).open(file).unwrap();
        handle.set_modified(std::time::SystemTime::now()).unwrap();
    }
    crate::program_digests::tests::settle(&second);

    let timed_out = Rc::new(Cell::new(false));
    let reads = Rc::new(RefCell::new(Vec::new()));
    PROGRAM_READ_PROBE.with(|probe| {
        *probe.borrow_mut() = Some(Box::new({
            let timed_out = timed_out.clone();
            let reads = reads.clone();
            let second = second.clone();
            move |path| {
                reads.borrow_mut().push(path.to_owned());
                if path == second {
                    timed_out.set(true);
                }
            }
        }))
    });
    let error = owner
        .preview_file_proposal_checked(
            &|| {
                if timed_out.get() {
                    Err(GateError::new(
                        "rescan_program_observation_timeout",
                        "program observation timed out",
                    ))
                } else {
                    Ok(())
                }
            },
            || {},
        )
        .unwrap_err();
    assert_eq!(error.code, "rescan_program_observation_timeout");
    assert_eq!(*reads.borrow(), [program, second.clone()]);
    reads.borrow_mut().clear();

    let result = owner.preview_file_proposal_checked(&|| Ok(()), || {});
    PROGRAM_READ_PROBE.with(|probe| probe.borrow_mut().take());
    assert!(result.unwrap().is_some());
    assert_eq!(*reads.borrow(), [second]);
}

#[test]
fn config_readers_rescan_preview_refuses_file_changed_before_recording() {
    let rig = Rig::new();
    let owner = rig.owner("reader-changing-preview");
    rig.stamp(&owner);
    let path = rig.path.join("program");
    let mut changes = 0;
    let error = owner
        .preview_file_proposal_checked(&|| Ok(()), || {
            changes += 1;
            std::fs::write(&path, format!("program changed {changes} times")).unwrap();
        })
        .unwrap_err();
    assert_eq!(error.code, "rescan_proposal_changed");
    assert_eq!(changes, 2);
    assert!(owner
        .lock()
        .unwrap()
        .store
        .loaded_admission_state()
        .1
        .proposal
        .is_none());
    owner
        .preview_file_proposal_checked(&|| Ok(()), || {})
        .unwrap();
    assert!(owner
        .lock()
        .unwrap()
        .store
        .loaded_admission_state()
        .1
        .proposal
        .is_some());
}

#[test]
fn config_readers_rescan_preview_refuses_settings_changed_before_recording() {
    let rig = Rig::new();
    let owner = rig.owner("reader-changing-settings");
    rig.stamp(&owner);
    let path = rig.path.join("subc.jsonc");
    let original = std::fs::read_to_string(&path).unwrap();
    let mut changes = 0;
    let error = owner
        .preview_file_proposal_checked(&|| Ok(()), || {
            changes += 1;
            // Same settings, other bytes: only the file's version tells.
            std::fs::write(&path, format!("{original}{}", "\n".repeat(changes))).unwrap();
        })
        .unwrap_err();
    assert_eq!(error.code, "rescan_proposal_changed");
    assert_eq!(changes, 2);
}

#[test]
fn config_readers_rescan_preview_starts_over_when_the_store_changed_meanwhile() {
    let rig = Rig::new();
    let owner = rig.owner("reader-changing-store");
    rig.stamp(&owner);
    std::fs::write(rig.path.join("program"), b"another program").unwrap();
    let mut passes = 0;
    owner
        .preview_file_proposal_checked(&|| Ok(()), || {
            passes += 1;
            if passes == 1 {
                // Another reader records the same proposal first. No file changes.
                let mut state = owner.lock().unwrap();
                let before = store_witness(&state.store);
                owner.observe_proposal(&mut state).unwrap();
                assert_ne!(before, store_witness(&state.store));
            }
        })
        .unwrap();
    assert_eq!(passes, 2);
}

#[tokio::test]
async fn config_readers_preview_records_files_candidate_records_nothing() {
    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-preview"));
    rig.stamp(&owner);
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    let before =
        std::fs::read(rig.path.join("store").join(crate::config_store::STORE_FILE)).unwrap();
    let candidate = json!({"version":1,"modules":{},"port":4321}).to_string();
    let reply = request(
        &handler,
        json!({"op":"supervisor.rescan_checked","preview":true,"candidate":candidate}),
    )
    .await;
    assert!(reply.get("code").is_none(), "{reply}");
    assert_eq!(
        std::fs::read(rig.path.join("store").join(crate::config_store::STORE_FILE)).unwrap(),
        before
    );
    std::fs::write(rig.path.join("subc.jsonc"), candidate).unwrap();
    let reply = request(&handler, json!({"op":"supervisor.rescan","preview":true})).await;
    assert!(reply.get("code").is_none(), "{reply}");
    let after =
        std::fs::read(rig.path.join("store").join(crate::config_store::STORE_FILE)).unwrap();
    assert_ne!(
        after, before,
        "file Preview must record a proposal before any status call"
    );
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    request(&handler, json!({"op":"supervisor.rescan","preview":true})).await;
    assert_eq!(
        std::fs::read(rig.path.join("store").join(crate::config_store::STORE_FILE)).unwrap(),
        after
    );
    module.stop().await.unwrap();
}

async fn assert_stamped_rescan_reports_live_field(field: &str, value: serde_json::Value) {
    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-preview-live"));
    rig.stamp(&owner);
    assert!(owner.approved_daemon_configuration().unwrap().is_some());
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    let configuration = module.configuration().unwrap();
    let drain_timeout = module.status().unwrap().drain_timeout;
    let path = rig.path.join("subc.jsonc");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["modules"]["a"][field] = value;
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();

    let reply = request(&handler, json!({"op":"supervisor.rescan","preview":true})).await;
    assert_eq!(reply["op"], "supervisor.rescan", "{reply}");
    assert_eq!(reply["preview"], true, "{reply}");
    assert_eq!(
        reply["changed_live"],
        json!([{"module_id":"a","fields":[field]}]),
        "{reply}"
    );
    assert_eq!(reply["changed_pending_reload"], json!([]), "{reply}");
    assert!(reply.get("changed_pending").is_none(), "{reply}");
    assert_eq!(reply["unchanged"], 0, "{reply}");
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    assert_eq!(module.configuration().unwrap(), configuration);
    assert_eq!(module.status().unwrap().drain_timeout, drain_timeout);
    module.stop().await.unwrap();
}

#[tokio::test]
async fn config_readers_stamped_preview_reports_live_drain_only() {
    assert_stamped_rescan_reports_live_field("drain_timeout_ms", json!(12_000)).await;
}

#[tokio::test]
async fn config_readers_stamped_preview_reports_live_health_only() {
    assert_stamped_rescan_reports_live_field("health", json!({"cadence_ms":60_000})).await;
}

#[tokio::test]
async fn config_readers_execute_and_checked_refuse_before_legacy_prompt() {
    struct NoPrompt;
    impl crate::operator_confirm::OperatorProvider for NoPrompt {
        fn prompt(
            &self,
            _: &str,
            _: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
        ) -> crate::operator_confirm::ProviderResult {
            panic!("stamped rescan must not reach the legacy prompt");
        }
    }
    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-refusals"));
    rig.stamp(&owner);
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    let handler = handler
        .with_privileged_operator_prompt(crate::daemon_config::PrivilegedOperatorPrompt::Enforce);
    handler.forwarding().operator_confirms().configure(
        Arc::new(NoPrompt),
        crate::operator_confirm::OperatorLimits::default(),
    );
    let configuration = module.configuration().unwrap();
    let status = module.status().unwrap();
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"modules":{}}).to_string(),
    )
    .unwrap();
    for op in ["supervisor.rescan", "supervisor.rescan_checked"] {
        let reply = request(&handler, json!({"op":op,"preview":false})).await;
        assert_eq!(reply["code"], "config_gated", "{op}: {reply}");
        assert_eq!(module.configuration().unwrap(), configuration);
        assert_eq!(
            module.status().unwrap().spawn_generation,
            status.spawn_generation
        );
        assert_eq!(module.status().unwrap().enabled, status.enabled);
    }
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    module.stop().await.unwrap();
}

#[test]
fn config_readers_unstamped_proposal_is_informational_without_a_store_file() {
    let rig = Rig::new();
    let owner = rig.owner("reader-unstamped");
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"modules":{},"port":4321}).to_string(),
    )
    .unwrap();
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    assert!(!rig
        .path
        .join("store")
        .join(crate::config_store::STORE_FILE)
        .exists());
    let prepared = owner.prepare(PlanKind::Change).unwrap();
    assert!(owner.finish_plan(prepared, daemon_review).is_err());
    rig.stamp(&owner);
    assert_eq!(owner.status().unwrap().pending_proposals, 0);
}

#[cfg(all(feature = "dev-desktop-approval", feature = "test-support"))]
#[tokio::test]
async fn config_readers_apply_reports_approved_entries_separately_from_in_force_configuration() {
    struct Presence;
    impl crate::operator_confirm::OperatorProvider for Presence {
        fn config_gate_ready(&self) -> bool {
            true
        }
        fn prompt(
            &self,
            _: &str,
            _: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
        ) -> crate::operator_confirm::ProviderResult {
            panic!("config.apply must use gate approval, not the legacy provider");
        }
        fn prompt_gate(
            &self,
            _: &str,
            _: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
        ) -> crate::operator_confirm::ProviderResult {
            crate::operator_confirm::ProviderResult::Approved
        }
    }
    let rig = Rig::new();
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"port":1234,
        "modules":{"a":{"program":rig.path.join("program"),"enabled":false}}})
        .to_string(),
    )
    .unwrap();
    let owner = Arc::new(rig.owner("reader-reporting"));
    rig.stamp(&owner);
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    handler.forwarding().operator_confirms().configure(
        Arc::new(Presence),
        crate::operator_confirm::OperatorLimits::default(),
    );
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"port":4321,
        "modules":{"a":{"program":rig.path.join("program"),"args":["new-argument"],"enabled":false,
            "health":{"cadence_ms":100,"deadline_ms":20},
            "restart":{"max_restarts":9},"drain_timeout_ms":17,"register_timeout_s":25}}})
        .to_string(),
    )
    .unwrap();
    let view = owner
        .finish_plan(owner.prepare(PlanKind::Change).unwrap(), daemon_review)
        .unwrap();
    owner
        .desktop_view_delivered(ConnectionId::new(50), &view)
        .unwrap();
    let reply = request(&handler, json!({"op":"config.apply","digest":view.digest})).await;
    assert_eq!(reply["generation"], 2, "{reply}");
    assert_eq!(reply["restart_required"], true, "{reply}");
    let reply = request(&handler, json!({"op":"config.status"})).await;
    let inactive = reply["status"]["approved_but_inactive"].as_array().unwrap();
    let row = inactive
        .iter()
        .find(|row| row["entry"] == "port")
        .unwrap_or_else(|| panic!("missing port: {reply}"));
    assert_eq!(row["waiting_for"], "daemon_restart");
    assert_ne!(row["in_force"], row["approved"]);
    assert!(
        !inactive
            .iter()
            .any(|row| row.get("module_id").is_some_and(|id| id == "a")
                && row.get("entry").is_some()),
        "{reply}"
    );
    assert_eq!(module.configuration().unwrap().0.args, ["new-argument"]);
    let health = module.configuration().unwrap().1;
    assert_eq!(health.cadence, std::time::Duration::from_millis(100));
    assert_eq!(health.deadline, std::time::Duration::from_millis(20));
    assert_eq!(module.status().unwrap().max_restarts, 9);
    assert_eq!(
        module.status().unwrap().drain_timeout,
        std::time::Duration::from_millis(17)
    );
    assert_eq!(
        module.configured_register_timeout().unwrap(),
        std::time::Duration::from_secs(25)
    );
    assert!(!module.status().unwrap().enabled);
    let preview = request(&handler, json!({"op":"supervisor.rescan","preview":true})).await;
    assert_eq!(
        preview["unchanged"], 1,
        "Preview compares files with approval, not inactive supervisor settings: {preview}"
    );
    // A later file edit changes neither approved configured_enabled nor supervision.
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"modules":{}}).to_string(),
    )
    .unwrap();
    let reply = request(&handler, json!({"op":"supervisor.list"})).await;
    assert_eq!(reply["modules"][0]["configured_enabled"], false, "{reply}");
    assert_eq!(reply["modules"][0]["enabled"], false, "{reply}");
    module.stop().await.unwrap();
}

#[tokio::test]
async fn config_readers_release_reserved_uses_approved_removal_not_proposed_readd() {
    let rig = Rig::new();
    let original = json!({"version":1,"modules":{"a":{"program":rig.path.join("program"),"reserved":true,"enabled":false}}}).to_string();
    std::fs::write(rig.path.join("subc.jsonc"), &original).unwrap();
    let owner = Arc::new(rig.owner("reader-release"));
    rig.stamp(&owner);
    let (handler, module, supervisor) = handler(&rig, owner.clone()).await;
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"modules":{}}).to_string(),
    )
    .unwrap();
    commit(&owner, PlanKind::Change);
    // Reservation release does not retire a supervised module; retire it first.
    module.retire_requested(None).await.unwrap();
    supervisor.retire("a");
    std::fs::write(rig.path.join("subc.jsonc"), original).unwrap();
    let reply = request(
        &handler,
        json!({"op":"supervisor.release_reserved","module_id":"a"}),
    )
    .await;
    assert_eq!(reply["applied"], true, "{reply}");
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
}

#[tokio::test]
async fn config_readers_list_does_not_wait_for_configuration_publication() {
    let rig = Rig::new();
    let owner = Arc::new(rig.owner("reader-nonblocking-list"));
    rig.stamp(&owner);
    let (handler, module, _) = handler(&rig, owner.clone()).await;
    let (locked, ready) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let held_owner = owner.clone();
    let publisher = std::thread::spawn(move || {
        let _state = held_owner.lock().unwrap();
        locked.send(()).unwrap();
        released.recv().unwrap();
    });
    ready.recv().unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        request(&handler, json!({"op":"supervisor.list"})),
    )
    .await;
    release.send(()).unwrap();
    publisher.join().unwrap();
    module.stop().await.unwrap();
    let response = response.expect("supervisor.list waited for configuration publication");
    assert_eq!(
        response["modules"][0]["configured_enabled"], true,
        "{response}"
    );
    assert_eq!(response["modules"][0]["enabled"], false, "{response}");
    std::fs::write(
        rig.path.join("store").join(crate::config_store::STORE_FILE),
        b"tampered",
    )
    .unwrap();
    assert_eq!(owner.status().unwrap().state, "store_unverified");
    let response = request(&handler, json!({"op":"supervisor.list"})).await;
    assert!(
        response["modules"][0].get("configured_enabled").is_none(),
        "{response}"
    );
}

#[test]
fn config_readers_cached_view_tracks_commits_boot_and_detected_tamper() {
    fn approved(
        owner: &RuntimeOwner,
        expected_generation: u64,
        enabled: bool,
    ) -> Arc<crate::daemon_config::DaemonConfig> {
        match owner.approved_daemon_view() {
            ApprovedDaemonView::Approved {
                generation, config, ..
            } => {
                assert_eq!(generation, expected_generation);
                assert_eq!(config.modules[0].enabled, enabled);
                config
            }
            _ => panic!("expected verified approved configuration"),
        }
    }
    let rig = Rig::new();
    let owner = rig.owner("reader-cache");
    assert!(matches!(
        owner.approved_daemon_view(),
        ApprovedDaemonView::NotStamped
    ));
    rig.stamp(&owner);
    let first = approved(&owner, 1, true);
    owner.status().unwrap();
    assert!(
        Arc::ptr_eq(&first, &approved(&owner, 1, true)),
        "unchanged generations retain the parsed view"
    );
    std::fs::write(
        rig.path.join("subc.jsonc"),
        json!({"version":1,"modules":{
            "a":{"program":rig.path.join("program"),"enabled":false}
        }})
        .to_string(),
    )
    .unwrap();
    assert_eq!(commit(&owner, PlanKind::Change), 2);
    approved(&owner, 2, false);
    drop(owner);
    let owner = rig.owner("reader-cache-restart");
    approved(&owner, 2, false);
    assert_eq!(commit(&owner, PlanKind::Rollback(1)), 3);
    approved(&owner, 3, true);
    assert_eq!(commit(&owner, PlanKind::Unstamp), 4);
    assert!(matches!(
        owner.approved_daemon_view(),
        ApprovedDaemonView::NotStamped
    ));
    assert_eq!(rig.stamp(&owner), 5);
    approved(&owner, 5, false);
    std::fs::write(
        rig.path.join("store").join(crate::config_store::STORE_FILE),
        b"tampered",
    )
    .unwrap();
    assert_eq!(owner.status().unwrap().state, "store_unverified");
    assert!(matches!(
        owner.approved_daemon_view(),
        ApprovedDaemonView::Unavailable
    ));
}
