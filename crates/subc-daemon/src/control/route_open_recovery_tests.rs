fn recovery_module(
    registry: &Arc<Registry>,
    module_id: &str,
    env: Vec<(String, String)>,
    max_restarts: u32,
) -> (SupervisorHandle, crate::supervise::SupervisedModule) {
    let handle = SupervisorHandle::new();
    // These tests check refusal details, not graceful teardown. A child
    // parked without a connection would otherwise spend the budget on Windows.
    let supervisor = Supervisor::new_for_test(
        Arc::clone(registry),
        RestartPolicy::new(max_restarts, Duration::ZERO),
    )
    .with_drain_timeout(Duration::ZERO)
    .with_handle(handle.clone());
    let module = supervisor
        .supervise_configured(
            ModuleSpec {
                script: None,
                module_id: module_id.into(),
                program: fake_aft_stub_path(),
                args: vec![],
                env,
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::Subc,
                overlap: Default::default(),
                carry_containment: false,
            },
            true,
        )
        .unwrap();
    (handle, module)
}

#[tokio::test]
async fn route_open_disabled_module_is_not_expected_back() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "disabled-recovery",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        1,
    );
    module.set_enabled(false).await.unwrap();
    assert_eq!(module.state().unwrap(), ModuleState::Disabled);
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    let (ctx, _rx) = route_ctx(ConnectionId::new(2001));
    let response = handler
        .handle_control_frame(
            &ctx,
            route_open_frame(
                1,
                module.module_id(),
                unique_project_root("disabled-recovery"),
            ),
        )
        .await
        .unwrap();
    let error = parse_error(&response[0]);
    assert_eq!(error["code"], "target_unavailable");
    assert_eq!(error["detail"]["state"], "disabled");
    assert_eq!(error["detail"]["expected_back"], false);
    crate::causes::tests::pin_route("part_switched_off", &error);
}

#[tokio::test]
async fn route_open_exhausted_restart_budget_is_not_expected_back() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "exhausted-recovery",
        vec![("FAKE_AFT_EXIT_CODE".into(), "23".into())],
        1,
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while module.state().unwrap() != ModuleState::Failed {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(module.status().unwrap().restart_count, 1);
    assert_eq!(module.terminal_history().entries.len(), 2);
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    let (ctx, _rx) = route_ctx(ConnectionId::new(2002));
    let response = handler
        .handle_control_frame(
            &ctx,
            route_open_frame(
                1,
                module.module_id(),
                unique_project_root("exhausted-recovery"),
            ),
        )
        .await
        .unwrap();
    let error = parse_error(&response[0]);
    assert_eq!(error["code"], "target_unavailable");
    assert_eq!(error["detail"]["state"], "failed");
    assert_eq!(error["detail"]["expected_back"], false);
}

#[tokio::test]
async fn route_open_stopped_without_restart_budget_is_not_expected_back() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "stopped-recovery",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        0,
    );
    module.stop().await.unwrap();
    assert_eq!(module.state().unwrap(), ModuleState::Stopped);
    assert!(module.status().unwrap().enabled);
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    let (ctx, _rx) = route_ctx(ConnectionId::new(2008));
    let response = handler
        .handle_control_frame(
            &ctx,
            route_open_frame(
                1,
                module.module_id(),
                unique_project_root("stopped-recovery"),
            ),
        )
        .await
        .unwrap();
    let error = parse_error(&response[0]);
    assert_eq!(error["code"], "target_unavailable");
    assert_eq!(error["detail"]["state"], "stopped");
    assert_eq!(error["detail"]["expected_back"], false);
    crate::causes::tests::pin_route("part_stopped", &error);
}

#[tokio::test]
async fn route_open_declared_not_ready_preserves_reason_and_is_expected_back() {
    for supervised in [false, true] {
        let registry = Arc::new(Registry::default());
        let (supervisor, module) = recovery_module(
            &registry,
            "not-ready-recovery",
            vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
            0,
        );
        let mut handler = ControlHandler::new(registry);
        if supervised {
            handler = handler.with_supervisor(supervisor);
        }
        let (module_ctx, mut module_rx) = route_ctx(ConnectionId::new(2003));
        let mut hello = hello_frame("not-ready-recovery", PROTOCOL_VERSION, 1);
        let mut body: Value = serde_json::from_slice(&hello.body).unwrap();
        body["manifest"]["ready"] = json!(false);
        hello.body = serde_json::to_vec(&body).unwrap();
        hello_via_sink(&handler, &module_ctx, &mut module_rx, hello).await;
        let (ctx, _rx) = route_ctx(ConnectionId::new(2004));
        let response = handler
            .handle_control_frame(
                &ctx,
                route_open_frame(
                    2,
                    module.module_id(),
                    unique_project_root("not-ready-recovery"),
                ),
            )
            .await
            .unwrap();
        let error = parse_error(&response[0]);
        handler
            .cleanup_connection(module_ctx.connection_id)
            .unwrap();
        module.stop().await.unwrap();
        assert_eq!(error["code"], "module_warming");
        assert_eq!(error["detail"]["reason"], "declared_not_ready");
        if supervised {
            assert_eq!(error["detail"]["state"], "running");
            assert_eq!(error["detail"]["expected_back"], true);
        } else {
            assert!(error["detail"].get("state").is_none());
            assert!(error["detail"].get("expected_back").is_none());
            crate::causes::tests::pin_route("part_starting", &error);
        }
    }
}

#[tokio::test]
async fn route_open_failing_health_is_terminal_only_while_not_ready() {
    const ID: &str = "failing-recovery";
    const SUMMARY: &str = "The database could not be read.";
    const DEFAULT_MESSAGE: &str =
        "module_id 'failing-recovery' is registered and has declared itself not ready; retry";

    fn not_ready_hello() -> Frame {
        let mut hello = hello_frame_with_control_ops(
            ID,
            PROTOCOL_VERSION,
            1,
            Some(vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()]),
        );
        let mut body: Value = serde_json::from_slice(&hello.body).unwrap();
        body["manifest"]["ready"] = json!(false);
        hello.body = serde_json::to_vec(&body).unwrap();
        hello
    }

    async fn probe(
        handler: &ControlHandler,
        module_rx: &mut mpsc::Receiver<crate::router::OutboundFrame>,
        client_id: u64,
    ) -> (u64, tokio::task::JoinHandle<Vec<Frame>>) {
        let handler = handler.clone();
        let (ctx, _rx) = route_ctx(ConnectionId::new(client_id));
        let task = tokio::spawn(async move {
            handler
                .handle_control_frame(&ctx, supervisor_health_probe_frame(1, ID))
                .await
                .unwrap()
        });
        let request = tokio::time::timeout(Duration::from_secs(5), module_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["op"], "health.check");
        (request.header.corr, task)
    }

    async fn answer(
        handler: &ControlHandler,
        module_ctx: &RouteCtx,
        (corr, request): (u64, tokio::task::JoinHandle<Vec<Frame>>),
        status: HealthStatus,
        summary: Option<&str>,
    ) {
        let body = serde_json::to_vec(&ModuleControlResponse::HealthCheck {
            status,
            detail: Some("For the operator only.".into()),
            metrics: None,
            summary: summary.map(str::to_owned),
        })
        .unwrap();
        let frame = Frame::build(FrameType::Response, control_flags(), 0, 0, corr, body).unwrap();
        handler.handle_control_frame(module_ctx, frame).await.unwrap();
        assert_eq!(request.await.unwrap()[0].header.ty, FrameType::Response);
    }

    async fn warming(
        handler: &ControlHandler,
        ctx: &RouteCtx,
        expected_back: bool,
        message: &str,
    ) -> Value {
        let reply = handler
            .handle_control_frame(ctx, route_open_frame(1, ID, unique_project_root(ID)))
            .await
            .unwrap();
        let error = parse_error(&reply[0]);
        assert_eq!(error["code"], "module_warming");
        assert_eq!(error["detail"]["reason"], "declared_not_ready");
        assert_eq!(error["detail"]["expected_back"], expected_back, "{error}");
        assert_eq!(error["message"], message);
        error
    }

    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        ID,
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        0,
    );
    let handler = ControlHandler::new(registry.clone()).with_supervisor(supervisor);
    let (module_ctx, mut module_rx) = route_ctx(ConnectionId::new(2010));
    let (client_ctx, mut client_rx) = route_ctx(ConnectionId::new(2011));
    hello_via_sink(&handler, &module_ctx, &mut module_rx, not_ready_hello()).await;
    warming(&handler, &client_ctx, true, DEFAULT_MESSAGE).await;

    let check = probe(&handler, &mut module_rx, 2012).await;
    answer(&handler, &module_ctx, check, HealthStatus::Failing, Some(SUMMARY)).await;
    let error = warming(&handler, &client_ctx, false, SUMMARY).await;
    crate::causes::tests::pin_route("part_not_working", &error);

    let check = probe(&handler, &mut module_rx, 2012).await;
    answer(&handler, &module_ctx, check, HealthStatus::Degraded, Some(SUMMARY)).await;
    warming(&handler, &client_ctx, true, DEFAULT_MESSAGE).await;

    let oversized = "é".repeat(subc_protocol::session::HEALTH_SUMMARY_MAX_CHARS + 1);
    for rejected in [Some(oversized.as_str()), Some("Two\nlines."), None] {
        let check = probe(&handler, &mut module_rx, 2012).await;
        answer(&handler, &module_ctx, check, HealthStatus::Failing, rejected).await;
        warming(&handler, &client_ctx, false, DEFAULT_MESSAGE).await;
    }

    let older = probe(&handler, &mut module_rx, 2012).await;
    let newer = probe(&handler, &mut module_rx, 2013).await;
    answer(&handler, &module_ctx, newer, HealthStatus::Ok, None).await;
    warming(&handler, &client_ctx, true, DEFAULT_MESSAGE).await;
    answer(&handler, &module_ctx, older, HealthStatus::Failing, Some(SUMMARY)).await;
    warming(&handler, &client_ctx, true, DEFAULT_MESSAGE).await;

    let check = probe(&handler, &mut module_rx, 2012).await;
    answer(&handler, &module_ctx, check, HealthStatus::Failing, Some(SUMMARY)).await;
    let connection_id = module_ctx.connection_id;
    let provides = registry.get_module(ID).unwrap().unwrap().manifest.provides;
    registry
        .replace_catalog_for_connection(connection_id, provides, None, Some(true))
        .unwrap()
        .unwrap();
    let open = handler.handle_control_frame(
        &client_ctx,
        route_open_frame(2, ID, unique_project_root(ID)),
    );
    let bind = async {
        let request = tokio::time::timeout(Duration::from_secs(5), module_rx.recv())
            .await
            .expect("a ready module should receive route.bind even when failing")
            .unwrap();
        handler
            .handle_control_frame(&module_ctx, route_bind_ack(request.header.corr))
            .await
            .unwrap();
    };
    let (reply, ()) = tokio::join!(open, bind);
    assert!(reply.unwrap().is_empty());
    let published = client_rx.recv().await.unwrap();
    assert!(matches!(
        serde_json::from_slice::<ClientControlResponse>(&published.body).unwrap(),
        ClientControlResponse::RouteOpen { .. }
    ));

    handler.cleanup_connection(connection_id).unwrap();
    let previous_generation = module.status().unwrap().spawn_generation;
    module.restart(Some(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        // Restart acknowledges the command before the replacement is spawned.
        while module.status().unwrap().spawn_generation <= previous_generation {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the supervisor should spawn a replacement");
    let (replacement_ctx, mut replacement_rx) = route_ctx(ConnectionId::new(2014));
    hello_via_sink(&handler, &replacement_ctx, &mut replacement_rx, not_ready_hello()).await;
    warming(&handler, &client_ctx, true, DEFAULT_MESSAGE).await;
    handler.cleanup_connection(replacement_ctx.connection_id).unwrap();
    module.stop().await.unwrap();
}

/// Between a planned restart's new process and its registration, what is known of the
/// module is still the old process's closed connection. With no crash restart left, the
/// refusal used to say that the module isn't coming back, and callers gave up.
#[tokio::test]
async fn route_open_expects_back_a_started_process_that_has_yet_to_register() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "yet-to-register",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        0,
    );
    let id = module.module_id().to_owned();
    let handler = ControlHandler::new(Arc::clone(&registry)).with_supervisor(supervisor);
    let verdict = || {
        let detail = handler
            .route_open_recovery_detail(&id, 1, None, None)
            .unwrap()
            .unwrap();
        (detail["state"].clone(), detail["expected_back"].clone())
    };
    let (module_ctx, mut module_rx) = route_ctx(ConnectionId::new(2050));
    hello_via_sink(
        &handler,
        &module_ctx,
        &mut module_rx,
        hello_frame(&id, PROTOCOL_VERSION, 1),
    )
    .await;
    // It has registered, so only the restart budget could bring it back.
    assert_eq!(verdict(), (json!("running"), json!(false)));

    handler.cleanup_connection(module_ctx.connection_id).unwrap();
    let previous = module.status().unwrap().spawn_generation;
    module.restart(Some(0)).await.unwrap();
    let started = tokio::time::timeout(Duration::from_secs(20), async {
        while module.status().unwrap().spawn_generation <= previous
            || module.status().unwrap().state != ModuleState::Running
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        started.is_ok(),
        "the supervisor should start a replacement: {:?}",
        module.status()
    );
    assert_eq!(verdict(), (json!("running"), json!(true)));
    module.stop().await.unwrap();
}

#[tokio::test]
async fn route_open_registered_availability_refusals_report_supervised_recovery_only() {
    struct ReplacingLiveness(bool);
    impl crate::supervise::ModuleProcessLiveness for ReplacingLiveness {
        fn process_live(&self, _module_id: &str) -> Option<bool> {
            Some(false)
        }
        fn process_replacing(&self, _module_id: &str) -> bool {
            self.0
        }
    }

    for supervised in [false, true] {
        for reason in [
            "registration_not_active",
            "supervisor_not_live",
            "no_forwarding_connection",
            "forwarding_draining",
            "process_replacing",
        ] {
            let reloading = matches!(reason, "forwarding_draining" | "process_replacing");
            let registry = Arc::new(Registry::default());
            let (supervisor, module) = recovery_module(
                &registry,
                "registered-recovery",
                vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
                if reloading { 0 } else { 1 },
            );
            let mut handler = ControlHandler::new(Arc::clone(&registry));
            if supervised {
                handler = handler.with_supervisor(supervisor);
            }
            let (module_ctx, mut module_rx) = route_ctx(ConnectionId::new(2006));
            hello_via_sink(
                &handler,
                &module_ctx,
                &mut module_rx,
                hello_frame(module.module_id(), PROTOCOL_VERSION, 1),
            )
            .await;
            match reason {
                "registration_not_active" => {
                    registry
                        .set_module_state_for_test(module.module_id(), ChannelState::Closed)
                        .unwrap();
                }
                "supervisor_not_live" | "process_replacing" => {
                    handler = handler.with_process_liveness(Arc::new(ReplacingLiveness(reloading)));
                }
                "no_forwarding_connection" => {
                    handler
                        .forwarding
                        .cleanup_connection(module_ctx.connection_id)
                        .unwrap();
                }
                "forwarding_draining" => {
                    handler
                        .forwarding
                        .begin_module_drain(module.module_id(), RouteCloseReason::Reload)
                        .unwrap()
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let (ctx, _rx) = route_ctx(ConnectionId::new(2007));
            let response = handler
                .handle_control_frame(
                    &ctx,
                    route_open_frame(2, module.module_id(), unique_project_root(reason)),
                )
                .await
                .unwrap();
            let error = parse_error(&response[0]);
            handler
                .cleanup_connection(module_ctx.connection_id)
                .unwrap();
            module.stop().await.unwrap();
            assert_eq!(
                error["code"],
                if reloading {
                    "module_reloading"
                } else {
                    "target_unavailable"
                },
                "{reason}"
            );
            if supervised {
                assert_eq!(error["detail"]["state"], "running", "{reason}");
                assert_eq!(error["detail"]["expected_back"], true, "{reason}");
            } else {
                assert!(error["detail"].get("state").is_none(), "{reason}: {error}");
                assert!(error["detail"].get("expected_back").is_none(), "{reason}: {error}");
            }
        }
    }
}

#[tokio::test]
async fn service_causes_route_not_installed_uses_known_titles_only() {
    let handler = ControlHandler::default();
    let (ctx, _rx) = route_ctx(ConnectionId::new(2040));
    for (id, name) in [("ckbus", Some("Message Bus")), ("unknown-part", None)] {
        let response = handler.handle_control_frame(
            &ctx, route_open_frame(1, id, unique_project_root("causes-missing")),
        ).await.unwrap();
        let error = parse_error(&response[0]);
        assert_eq!(error["code"], "unknown_module");
        let cause = &error["detail"]["causes"][0];
        assert_eq!(cause["values"]["module"]["id"], id);
        assert_eq!(cause["values"]["module"]["name"].as_str(), name);
        if name.is_some() {
            crate::causes::tests::pin_route("part_not_installed", &error);
        }
    }
}

#[test]
fn service_causes_route_wait_follows_the_body_verdict() {
    let frame = route_open_frame(1, "example", unique_project_root("body-verdict"));
    for (code, expected_back, group) in [
        ("target_unavailable", false, "other"),
        ("target_unavailable", true, "wait"),
        ("unknown_module", true, "other"),
    ] {
        let error = ErrorBody::new(code, "refused").with_detail(json!({"expected_back": expected_back}));
        let refusal = super::route_open::part_refusal_frame(
            &frame, "example", error, Some(crate::causes::PART_STARTING),
        ).unwrap();
        let body = parse_error(&refusal);
        assert_eq!(body["detail"]["expected_back"], expected_back);
        assert_eq!(body["detail"]["causes"][0]["group"], group, "{body}");
    }
}
