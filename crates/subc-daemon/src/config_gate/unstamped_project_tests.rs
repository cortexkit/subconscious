use super::*;
use crate::{control::control_flags, router::RouteCtx, ControlHandler, ForwardingTable, FrameSink};
use subc_protocol::{
    config::ConfigGetReply,
    manifest::{Concurrency, ModuleManifest},
    Frame, FrameType, PROTOCOL_VERSION,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

const CONNECTION: ConnectionId = ConnectionId::new(10);

fn unstamped() -> CaptureRig {
    CaptureRig::with_state(true, RootIoPool::new().unwrap(), false)
}

fn request(project: Option<&str>) -> ConfigGetRequest {
    let mut request = ConfigGetRequest::new();
    request.project_id = project.map(str::to_owned);
    request
}

#[tokio::test]
async fn declared_project_view_problem_matches_get_and_reuses_warm_project_capture() {
    let rig = unstamped();
    let project = root(&rig.project_scratch, "private");
    rig.set_projects(vec![member("P", None, &[&project])]);
    let file = write_layer(&project, 9);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(10)),
        )
        .unwrap();
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
        9
    );
    rig.owner.refresh_settings_projects(true).await.unwrap();
    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"]["limit"]["x-ck-bound"] = json!("lower_only");
    std::fs::write(&declaration.user_file, b"{}").unwrap();
    rig.owner.disconnected(CONNECTION);
    let mut wire = Wire::new(&rig);
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&declaration).unwrap(),
    )
    .unwrap();
    let reply = wire
        .handler
        .handle_control_frame(&wire.context, frame)
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let reply: subc_protocol::config::ConfigDeclareReply =
        serde_json::from_slice(&reply[0].body).unwrap();
    assert!(!reply.problems.project_scan_incomplete);
    let [problem] = reply.problems.view_problems.as_slice() else {
        panic!("{reply:?}")
    };
    assert_eq!(
        problem.scope,
        subc_protocol::config::ConfigViewScope::Project
    );
    assert_eq!(problem.project_id.as_deref(), Some("P"));
    assert_eq!(problem.code, "bound_violated");
    assert_eq!(problem.pointer.as_deref(), Some("/limit"));
    assert_eq!(problem.file.as_deref(), file.to_str());
    assert_eq!(problem.rule.as_deref(), Some("bound"));
    let refused = wire.get_frame(Some("P")).await;
    assert_eq!(refused.header.ty, FrameType::Error);
    let refused: subc_protocol::ErrorBody = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(refused.code, problem.code);
    assert!(refused.message.contains("/limit"));

    let counts = rig.owner.settings_project_poll_counts();
    assert_eq!(
        rig.owner
            .declared_view_problems("a".into(), declaration)
            .await,
        reply.problems
    );
    let after = rig.owner.settings_project_poll_counts();
    assert_eq!(
        (after.1, after.2),
        (counts.1, counts.2),
        "unchanged project files and validation must be reused"
    );
}

#[tokio::test]
async fn unstamped_projects_workspace_layer_requires_approval_on_each_pass() {
    use cortexkit_project_identity::{Approval, ApprovalState};

    let rig = unstamped();
    let local = root(&rig.workspace, "private");
    let mut denied = member("P", Some("W"), &[&local]);
    denied["rootRecords"][0]["approval"] = json!({"state":"unapproved","journalSeq":null});
    let mut reply = enumerate(
        &rig.workspace,
        vec![denied, member("Q", Some("W"), &[&local])],
    );
    let publish = |reply: &EnumerateReply| {
        *rig.registry.reply.lock().unwrap() = Some(reply.clone());
    };
    let workspace_file = write_layer(&rig.workspace, 5);
    write_layer(&local, 9);

    reply.workspaces[0].approval = Some(Approval::new(ApprovalState::Unapproved, None));
    publish(&reply);
    let fallback = get(&rig, CONNECTION, "P").await.unwrap();
    assert_eq!(fallback.effective["limit"], 1, "unapproved workspace");
    assert_eq!(fallback.layers.len(), 1);

    reply.workspaces[0].approval = Some(Approval::new(ApprovalState::Approved, Some(2)));
    publish(&reply);
    assert_eq!(poll(&rig).await, ["P"]);
    let view = get(&rig, CONNECTION, "P").await.unwrap();
    assert_eq!(view.effective["limit"], 5);
    assert_eq!(view.layers.len(), 2);
    assert_eq!(view.layers[1].layer, ConfigLayer::Workspace);
    let view = get(&rig, CONNECTION, "Q").await.unwrap();
    assert_eq!(view.effective["limit"], 9);
    assert_eq!(view.layers[2].layer, ConfigLayer::Project);

    std::fs::write(&workspace_file, b"not jsonc").unwrap();
    assert!(poll(&rig).await.is_empty());
    let observation =
        || rig.owner.unstamped_project_observations().unwrap()[&("a".into(), "P".into())].clone();
    assert!(observation().file_error.is_some());

    reply.workspaces[0].approval = Some(Approval::new(ApprovalState::Unapproved, None));
    publish(&reply);
    assert_eq!(poll(&rig).await, ["P", "Q"]);
    assert!(observation().file_error.is_none());
    assert!(!observation().present);
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
        1
    );
    assert_eq!(
        get(&rig, CONNECTION, "Q").await.unwrap().effective["limit"],
        9
    );

    std::fs::write(&workspace_file, b"{\"limit\":5}").unwrap();
    for approval in [
        None,
        Some(Approval::new(ApprovalState::new("unknown"), None)),
    ] {
        reply.workspaces[0].approval = approval;
        publish(&reply);
        assert_eq!(
            get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
            1
        );
    }

    reply.workspaces[0].root = None;
    reply.workspaces[0].file_id = None;
    reply.workspaces[0].approval = None;
    publish(&reply);
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
        1
    );
}

async fn get(rig: &CaptureRig, connection: ConnectionId, id: &str) -> Result<ConfigView> {
    let read = rig
        .owner
        .prepare_unstamped_project_get(connection, "a".into(), request(Some(id)))?
        .unwrap();
    let reply = rig.owner.read_unstamped_project(read, None).await?;
    assert!(reply.pending.is_none());
    let view = reply.active.unwrap();
    assert_eq!(view.project_id.as_deref(), Some(id));
    assert_eq!(view.generation, 0);
    assert_eq!(view.status, ConfigStatus::Unstamped);
    assert!(view.attempt.is_none());
    Ok(view)
}

async fn poll(rig: &CaptureRig) -> Vec<String> {
    let (sender, mut hints) = mpsc::unbounded_channel();
    rig.owner.poll_unstamped_projects(sender).await.unwrap();
    let mut ids = Vec::new();
    while let Ok(hint) = hints.try_recv() {
        assert_eq!(hint.hint.generation, 0);
        assert_eq!(hint.connection, CONNECTION);
        assert!(rig.owner.unstamped_project_hint_current(&hint).unwrap());
        ids.push(hint.hint.project_id.unwrap());
    }
    ids.sort();
    ids
}

#[tokio::test]
async fn unstamped_polls_share_the_declared_schema() {
    let rig = unstamped();
    let project = root(&rig.project_scratch, "private");
    rig.set_projects(vec![
        member("P", None, &[&project]),
        member("Q", Some("W"), &[]),
    ]);
    let other = ConnectionId::new(11);
    rig.owner
        .declare(other, "a", rig.rig.declaration.clone(), false)
        .unwrap();
    for connection in [CONNECTION, other] {
        for id in ["P", "Q"] {
            get(&rig, connection, id).await.unwrap();
        }
    }
    assert_eq!(rig.owner.polled_declaration_copies(), 1);

    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"]["limit"]["maximum"] = json!(9);
    rig.owner
        .declare(ConnectionId::new(12), "a", declaration, false)
        .unwrap();
    assert_eq!(rig.owner.polled_declaration_copies(), 2);
}

#[tokio::test]
async fn unstamped_poll_shares_observation_between_equal_declarations() {
    let rig = unstamped();
    let project = root(&rig.project_scratch, "private");
    rig.set_projects(vec![member("P", None, &[&project])]);
    let other = ConnectionId::new(11);
    rig.owner
        .declare(other, "a", rig.rig.declaration.clone(), false)
        .unwrap();
    for connection in [CONNECTION, other] {
        get(&rig, connection, "P").await.unwrap();
    }

    write_layer(&project, 9);
    let (before, rebuilds) = rig.owner.live_project_counts();
    let (sender, mut hints) = mpsc::unbounded_channel();
    rig.owner.poll_unstamped_projects(sender).await.unwrap();
    let (after, after_rebuilds) = rig.owner.live_project_counts();
    assert_eq!(after - before, 1, "one observation for two connections");
    assert_eq!(after_rebuilds - rebuilds, 1);
    let mut recipients = std::collections::HashSet::new();
    while let Ok(hint) = hints.try_recv() {
        assert_eq!(hint.hint.project_id.as_deref(), Some("P"));
        assert!(rig.owner.unstamped_project_hint_current(&hint).unwrap());
        assert!(recipients.insert(hint.connection));
    }
    assert_eq!(
        recipients,
        std::collections::HashSet::from([CONNECTION, other])
    );

    let different = ConnectionId::new(12);
    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"]["limit"]["maximum"] = json!(9);
    rig.owner
        .declare(different, "a", declaration, false)
        .unwrap();
    get(&rig, different, "P").await.unwrap();
    write_layer(&project, 10);
    let (sender, mut hints) = mpsc::unbounded_channel();
    rig.owner.poll_unstamped_projects(sender).await.unwrap();
    let mut recipients = std::collections::HashSet::new();
    while let Ok(hint) = hints.try_recv() {
        assert!(recipients.insert(hint.connection));
    }
    // Each declaration has a view of its own of the changed file. The one that
    // allows no more than 9 doesn't use the new value.
    assert_eq!(
        recipients,
        std::collections::HashSet::from([CONNECTION, other, different])
    );
    let view = get(&rig, different, "P").await.unwrap();
    assert_eq!(view.effective["limit"], 1);
    assert_eq!(view.left_out[0].path, "/limit");
}

#[tokio::test]
async fn unstamped_poll_skips_unchanged_view_and_records_layer_edits() {
    let rig = unstamped();
    let project = root(&rig.project_scratch, "private");
    rig.set_projects(vec![member("P", None, &[&project])]);
    let layer = write_layer(&project, 9);
    get(&rig, CONNECTION, "P").await.unwrap();
    let rebuilds = || rig.owner.live_project_counts().1;
    let before = rebuilds();
    let row = || {
        rig.owner
            .unstamped_project_observations()
            .unwrap()
            .remove(&("a".into(), "P".into()))
            .unwrap()
    };
    let changes = rig.owner.subscribe_settings();

    assert!(poll(&rig).await.is_empty());
    assert_eq!(rebuilds() - before, 0, "unchanged view was rebuilt");
    assert!(!changes.has_changed().unwrap());

    std::fs::write(&layer, b"{\"limit\":10}").unwrap();
    assert_eq!(poll(&rig).await, ["P"]);
    assert_eq!(rebuilds() - before, 1);

    std::fs::write(&layer, b"not jsonc").unwrap();
    assert!(poll(&rig).await.is_empty());
    assert_eq!(rebuilds() - before, 2);
    assert!(row().file_error.is_some());

    std::fs::write(&layer, b"{\"limit\":10}").unwrap();
    assert_eq!(poll(&rig).await, ["P"]);
    assert_eq!(rebuilds() - before, 3);
    assert!(row().file_error.is_none());

    let daemon = rig.rig.path.join("subc.jsonc");
    let mut bytes = std::fs::read(&daemon).unwrap();
    bytes.extend_from_slice(b"\n// daemon-only edit\n");
    std::fs::write(&daemon, bytes).unwrap();
    assert!(poll(&rig).await.is_empty());
    assert_eq!(rebuilds() - before, 4);

    std::fs::write(&daemon, b"not jsonc").unwrap();
    assert!(poll(&rig).await.is_empty());
    assert_eq!(row().file_error.unwrap().code, "invalid_daemon_config");
}

#[tokio::test]
async fn unstamped_projects_poll_first_file_user_change_drop_and_registration() {
    let rig = unstamped();
    let project = root(&rig.project_scratch, "private");
    let registered = member("P", Some("W"), &[&project]);
    rig.set_projects(vec![registered.clone()]);
    let fallback = get(&rig, CONNECTION, "P").await.unwrap();
    assert_eq!(fallback.effective["limit"], 1);
    assert_eq!(fallback.layers.len(), 1);
    assert!(fallback.layers[0].project_id.is_none());
    let mut changes = rig.owner.subscribe_settings();

    let file = write_layer(&project, 9);
    assert_eq!(poll(&rig).await, ["P"]);
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    let view = get(&rig, CONNECTION, "P").await.unwrap();
    assert_eq!(view.effective["limit"], 9);
    assert_eq!(view.layers[1].layer, ConfigLayer::Project);
    std::fs::write(&file, b"{\"limit\":10}").unwrap();
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
        10,
        "get does not wait for a poll"
    );
    std::fs::remove_file(&file).unwrap();
    assert_eq!(poll(&rig).await, ["P"]);
    assert!(
        !rig.owner.unstamped_project_observations().unwrap()[&("a".into(), "P".into())].present
    );

    std::fs::write(&rig.rig.declaration.user_file, b"{\"limit\":3}").unwrap();
    assert_eq!(poll(&rig).await, ["P"]);
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
        3
    );

    changes.borrow_and_update();
    *rig.registry.reply.lock().unwrap() = None;
    let (sender, mut hints) = mpsc::unbounded_channel();
    assert_eq!(
        rig.owner
            .poll_unstamped_projects(sender)
            .await
            .unwrap_err()
            .code,
        "project_registry_unavailable"
    );
    assert!(hints.try_recv().is_err());
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap_err().code,
        "project_registry_unavailable"
    );
    assert!(!changes.has_changed().unwrap());
    rig.set_projects(Vec::new());
    assert!(poll(&rig).await.is_empty());
    assert!(changes.has_changed().unwrap());
    assert!(rig
        .owner
        .unstamped_project_observations()
        .unwrap()
        .is_empty());
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap_err().code,
        "unknown_project"
    );
    rig.set_projects(vec![registered]);
    assert_eq!(poll(&rig).await, ["P"]);
}

#[tokio::test]
async fn unstamped_project_views_never_read_the_module_program() {
    // The poll re-reads every requested project every two seconds. A view
    // needs only settings files, so it must not open the module's program:
    // hashing the program on every poll kept the daemon at about two cores.
    let rig = unstamped();
    let project = root(&rig.project_scratch, "private");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    get(&rig, CONNECTION, "P").await.unwrap();
    std::fs::remove_file(rig.rig.path.join("program")).unwrap();

    write_layer(&project, 9);
    assert_eq!(poll(&rig).await, ["P"]);
    assert_eq!(
        get(&rig, CONNECTION, "P").await.unwrap().effective["limit"],
        9
    );
}

#[tokio::test]
async fn unstamped_projects_poll_isolates_shared_file_refusal_and_settings_wakes() {
    let rig = unstamped();
    let b = root(&rig.project_scratch, "b");
    rig.set_projects(vec![
        member("A", Some("W"), &[]),
        member("B", Some("W"), &[&b]),
    ]);
    let workspace = write_layer(&rig.workspace, 4);
    write_layer(&b, 6);
    assert_eq!(
        get(&rig, CONNECTION, "A").await.unwrap().effective["limit"],
        4
    );
    assert_eq!(
        get(&rig, CONNECTION, "B").await.unwrap().effective["limit"],
        6
    );
    let enumerations = rig.registry.enumerations.load(Ordering::Relaxed);
    let mut changes = rig.owner.subscribe_settings();
    std::fs::write(&workspace, b"{\"limit\":7}").unwrap();
    assert_eq!(poll(&rig).await, ["A"]);
    assert_eq!(
        rig.registry.enumerations.load(Ordering::Relaxed) - enumerations,
        1
    );
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();
    let observations = || rig.owner.unstamped_project_observations().unwrap();
    let key = |p: &str| ("a".to_owned(), p.into());
    let rows = observations();
    assert_eq!(rows[&key("A")].workspace_id.as_deref(), Some("W"));
    assert!(rows[&key("A")].file_error.is_none());
    assert!(rows[&key("B")].file_error.is_some());
    assert!(get(&rig, CONNECTION, "B").await.is_err());
    assert_eq!(
        get(&rig, CONNECTION, "A").await.unwrap().effective["limit"],
        7
    );
    let user = rig
        .owner
        .module_get(CONNECTION, "a", request(None))
        .unwrap()
        .active
        .unwrap();
    assert_eq!(user.effective["limit"], 1);
    assert!(!changes.has_changed().unwrap());
    std::fs::write(workspace, b"not jsonc").unwrap();
    assert!(poll(&rig).await.is_empty());
    assert!(changes.has_changed().unwrap());
    assert!(observations().values().all(|row| row.file_error.is_some()));
}

struct Wire {
    handler: Arc<ControlHandler>,
    context: RouteCtx,
    outbound: mpsc::Receiver<crate::router::OutboundFrame>,
}

impl Wire {
    fn new(rig: &CaptureRig) -> Self {
        let registry = Arc::new(crate::Registry::default());
        let forwarding = Arc::new(ForwardingTable::default());
        registry
            .register_with_control_ops(
                ModuleManifest::builder("a", "0.1.0").build(),
                PROTOCOL_VERSION,
                CONNECTION,
                vec![],
            )
            .unwrap();
        let (sender, outbound) = mpsc::channel(8);
        let egress = FrameSink::new(sender);
        forwarding
            .register_module_connection(
                CONNECTION,
                "a".into(),
                PROTOCOL_VERSION,
                Concurrency::ModuleManaged,
                egress.clone(),
            )
            .unwrap();
        Self {
            handler: Arc::new(
                ControlHandler::with_forwarding(registry, forwarding)
                    .with_config_runtime(rig.owner.clone()),
            ),
            context: RouteCtx {
                connection_id: CONNECTION,
                egress,
            },
            outbound,
        }
    }

    async fn get(&mut self, project: Option<&str>) -> ConfigGetReply {
        let frame = self.get_frame(project).await;
        assert_eq!(
            frame.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&frame.body)
        );
        serde_json::from_slice(&frame.body).unwrap()
    }

    async fn get_frame(&mut self, project: Option<&str>) -> Frame {
        let request = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&request(project)).unwrap(),
        )
        .unwrap();
        let handler = self.handler.clone();
        let ctx = &self.context;
        let run = handler.handle_control_frame(ctx, request);
        let reply = async {
            let mut frame = self.outbound.recv().await.unwrap();
            frame.flushed.take().unwrap().send(()).unwrap();
            frame.frame
        };
        // A refusal returns a frame directly, rather than waiting for a flush.
        tokio::pin!(run, reply);
        tokio::select! {
            response = &mut run => {
                let [response] = <[Frame; 1]>::try_from(response.unwrap()).unwrap();
                response
            }
            response = &mut reply => {
                assert!(run.await.unwrap().is_empty());
                response
            }
        }
    }
}

#[tokio::test]
async fn unstamped_bare_get_ignores_missing_program_without_a_project_provider() {
    use crate::config_gate::project_registry::EntorhinalProjectRegistry;

    let mut rig = unstamped();
    Arc::get_mut(&mut rig.owner).unwrap().capturer.projects =
        Arc::new(EntorhinalProjectRegistry::new(
            Arc::new(crate::Registry::default()),
            Arc::new(ForwardingTable::default()),
        ));
    std::fs::write(rig.rig.path.join("cortexkit/a.jsonc"), b"{\"limit\":7}").unwrap();
    std::fs::remove_file(rig.rig.path.join("program")).unwrap();
    let mut wire = Wire::new(&rig);

    let reply = wire.get(None).await;
    assert!(reply.pending.is_none());
    let view = reply.active.unwrap();
    assert_eq!(view.effective["limit"], 7);
    assert_eq!(view.generation, 0);
    assert_eq!(view.status, ConfigStatus::Unstamped);
    assert!(view.attempt.is_none());
    assert!(view.project_id.is_none());

    let refused = wire.get_frame(Some("P")).await;
    assert_eq!(refused.header.ty, FrameType::Error);
    let error: subc_protocol::ErrorBody = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(error.code, "project_registry_unavailable");
}

/// Whether the problems that Settings shows for module `a` say that the scan of
/// the projects is incomplete, after a scan without an earlier result, as in a
/// service that has just started. The reply to the module's own
/// declaration has to say the same.
async fn scan_incomplete(rig: &CaptureRig) -> bool {
    rig.owner.reset_settings_project_poll().await;
    let _ = rig.owner.refresh_settings_projects_inner(true, false).await;
    let rows = rig
        .owner
        .observe_settings_rows(Default::default(), true, true)
        .unwrap()
        .unwrap();
    let subc_control::config::ConfigControlResponse::Modules { modules, .. } = rows.response else {
        panic!("expected modules")
    };
    let row = modules
        .iter()
        .find(|row| row.module_id == "a" && row.project_id.is_none())
        .unwrap();
    let declared = rig
        .owner
        .declared_view_problems("a".into(), rig.rig.declaration.clone())
        .await;
    assert_eq!(
        row.problems.project_scan_incomplete,
        declared.project_scan_incomplete
    );
    declared.project_scan_incomplete
}

/// The provider of projects is known by the operation it declares, so none of
/// the modules here has the name of CortexKit's own.
#[tokio::test]
async fn project_scan_is_complete_with_none_only_when_no_enabled_module_offers_projects() {
    use crate::{
        config_gate::project_registry::{EntorhinalProjectRegistry, ENUMERATE_OP},
        registry::CatalogLifecycle,
        supervise::ModuleState,
    };
    use subc_control::ModuleProtocol::Subc;

    for stamped in [false, true] {
        let mut rig = CaptureRig::with_state(true, RootIoPool::new().unwrap(), stamped);
        let registry = Arc::new(crate::Registry::default());
        Arc::get_mut(&mut rig.owner).unwrap().capturer.projects = Arc::new(
            EntorhinalProjectRegistry::new(registry.clone(), Arc::new(ForwardingTable::default())),
        );
        let configure = |modules: &[(&str, bool)]| {
            registry.catalog_configured(
                modules
                    .iter()
                    .map(|(id, enabled)| ((*id).to_owned(), Subc, *enabled)),
            );
        };
        let register = |id: &str, connection, ops: &[&str]| {
            registry
                .catalog_install(
                    id,
                    Subc,
                    CatalogLifecycle {
                        state: ModuleState::Running,
                        enabled: true,
                        draining_to_replace: false,
                    },
                )
                .unwrap();
            registry
                .register_with_control_ops(
                    ModuleManifest::builder(id, "0.1.0").build(),
                    PROTOCOL_VERSION,
                    ConnectionId::new(connection),
                    ops.iter().map(|op| (*op).to_owned()).collect(),
                )
                .unwrap();
        };
        assert!(scan_incomplete(&rig).await, "the settings aren't known yet");

        configure(&[("a", true), ("b", true)]);
        register("a", 20, &[]);
        assert!(scan_incomplete(&rig).await, "b hasn't declared itself yet");
        register("b", 21, &["config.review"]);
        assert!(!scan_incomplete(&rig).await, "nobody offers projects");
        registry
            .deregister_connection(ConnectionId::new(21))
            .unwrap();
        assert!(
            !scan_incomplete(&rig).await,
            "b is known although it stopped"
        );

        configure(&[("a", true), ("b", true), ("places", true)]);
        register("places", 22, &[ENUMERATE_OP]);
        assert!(scan_incomplete(&rig).await, "a provider that can't answer");
        registry
            .deregister_connection(ConnectionId::new(22))
            .unwrap();
        assert!(scan_incomplete(&rig).await, "a provider that isn't running");
        configure(&[("a", true), ("b", true), ("places", false)]);
        assert!(!scan_incomplete(&rig).await, "the provider is disabled");
    }
}

#[tokio::test]
async fn unstamped_project_get_waits_for_delivery_poll_on_the_same_root() {
    let rig = unstamped();
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("P", None, &[&project])]);
    let mut wire = Wire::new(&rig);
    let fallback = wire.get(Some("P")).await.active.unwrap();
    assert_eq!(fallback.layers.len(), 1);

    let (entered, polling_root) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let block = Mutex::new(Some((entered, blocked)));
    *rig.registry.pool.before_work.lock().unwrap() = Some(Arc::new(move |_| {
        if let Some((entered, blocked)) = block.lock().unwrap().take() {
            let _ = entered.send(());
            let _ = blocked.recv();
        }
    }));
    let (hints, _recv_hints) = mpsc::unbounded_channel();
    let poll = rig.owner.poll_unstamped_projects(hints);
    let get_during_poll = async {
        polling_root.await.unwrap();
        write_layer(&project, 9);
        let (signal, snapshot_polled) = oneshot::channel();
        *rig.registry.after_snapshot_poll.lock().unwrap() = Some(signal);
        let (reply, ()) = tokio::join!(wire.get(Some("P")), async {
            // The get must attempt the capture while the poll holds the root.
            snapshot_polled.await.unwrap();
            release.send(()).unwrap();
        });
        let view = reply.active.unwrap();
        assert_eq!(view.project_id.as_deref(), Some("P"));
        assert_eq!(view.status, ConfigStatus::Unstamped);
        assert_eq!(view.effective["limit"], 9);
    };
    timeout(std::time::Duration::from_secs(5), async {
        let (result, ()) = tokio::join!(poll, get_during_poll);
        result.unwrap();
    })
    .await
    .expect("the get should return after the poll releases the root");
}

#[tokio::test]
async fn unstamped_projects_stuck_root_does_not_delay_wire_push_or_bare_get() {
    use std::time::Duration;
    let rig = unstamped();
    let b = root(&rig.project_scratch, "b");
    rig.set_projects(vec![
        member("A", Some("W"), &[]),
        member("B", Some("W"), &[&b]),
    ]);
    let workspace = write_layer(&rig.workspace, 4);
    let mut wire = Wire::new(&rig);
    let root_reads = Arc::new(AtomicUsize::new(0));
    *rig.registry.pool.before_work.lock().unwrap() = Some(Arc::new({
        let root_reads = root_reads.clone();
        move |_| {
            root_reads.fetch_add(1, Ordering::Relaxed);
        }
    }));
    let bare = wire.get(None).await.active.unwrap();
    assert_eq!(bare.effective["limit"], 1);
    assert_eq!(root_reads.load(Ordering::Relaxed), 0);
    assert_eq!(rig.registry.enumerations.load(Ordering::Relaxed), 0);
    assert_eq!(
        wire.get(Some("A")).await.active.unwrap().effective["limit"],
        4
    );
    assert_eq!(
        wire.get(Some("B")).await.active.unwrap().effective["limit"],
        4
    );
    let (entered, stuck) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let block = Mutex::new(Some((entered, blocked)));
    *rig.registry.pool.before_work.lock().unwrap() = Some(Arc::new(move |path| {
        if path == b {
            if let Some((entered, blocked)) = block.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = blocked.recv();
            }
        }
    }));
    std::fs::write(workspace, b"{\"limit\":7}").unwrap();
    let before_tick = rig.registry.enumerations.load(Ordering::Relaxed);
    let worker = wire.handler.spawn_config_delivery_worker().unwrap();
    timeout(Duration::from_secs(2), async {
        stuck.await.unwrap();
        let mut frame = wire.outbound.recv().await.unwrap();
        assert_eq!(frame.frame.header.ty, FrameType::Push);
        let hint: serde_json::Value = serde_json::from_slice(&frame.frame.body).unwrap();
        assert_eq!(
            hint,
            json!({"op":"config.changed", "generation":0, "project_id":"A", "fields":[]})
        );
        frame.flushed.take().unwrap().send(()).unwrap();
        assert_eq!(
            rig.registry.enumerations.load(Ordering::Relaxed) - before_tick,
            1
        );
        assert_eq!(wire.get(None).await.active.unwrap().effective["limit"], 1);
        assert_eq!(
            wire.get(Some("A")).await.active.unwrap().effective["limit"],
            7
        );
    })
    .await
    .expect("the first tick must push A while B is still blocked");
    release.send(()).unwrap();
    worker.abort();
}

#[tokio::test]
async fn unstamped_projects_present_files_cannot_bypass_validation() {
    // A project's file can't set any of these. They have no effect, and the view
    // says so.
    let unused = |view: &ConfigView| -> Vec<(String, String)> {
        view.left_out
            .iter()
            .map(|row| (row.path.clone(), row.code.clone()))
            .collect()
    };
    let row = |path: &str, code: &str| vec![(path.to_owned(), code.to_owned())];
    let rig = unstamped();
    let p = root(&rig.project_scratch, "p");
    rig.set_projects(vec![member("P", None, &[&p])]);
    let path = write_layer(&p, 6);
    let alternate = ConnectionId::new(11);
    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"]["limit"]["x-ck-apply"] = json!("route_rebind");
    declaration.schema["properties"]["section"] = json!({
        "type":"object", "unevaluatedProperties":false, "properties": {
            "secret": {"type":"object", "description":"Vault reference", "x-ck-kind":"credential_ref", "x-ck-layers":["user"]},
            "enabled": {"type":"boolean", "description":"Enabled", "default":false}
        }
    });
    rig.owner
        .declare(alternate, "a", declaration, true)
        .unwrap();
    let view = get(&rig, alternate, "P").await.unwrap();
    assert_eq!(view.effective["limit"], 1);
    assert_eq!(unused(&view), row("/limit", "not_allowed"));
    std::fs::write(&path, br#"{"section":{"enabled":true}}"#).unwrap();
    let view = get(&rig, alternate, "P").await.unwrap();
    assert_eq!(view.effective["section"]["enabled"], false);
    assert_eq!(unused(&view), row("/section", "not_allowed"));
    std::fs::write(&path, br#"{"limit":"{env:sensitive-literal}"}"#).unwrap();
    let view = get(&rig, CONNECTION, "P").await.unwrap();
    assert_eq!(view.effective["limit"], 1);
    assert_eq!(unused(&view), row("/limit", "invalid"));
    assert!(!format!("{:?}", view.left_out).contains("sensitive-literal"));
}
