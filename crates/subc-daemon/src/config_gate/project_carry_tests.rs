//! Settings protection goes on through the real control handler, and the
//! settings files of projects go on counting.

use super::*;
use crate::config_gate::runtime::{CarryReport, ProjectCarryTest};
use crate::config_gate::{InputKey, ReviewAdmission};
use crate::config_store::{CommitKind, HistoryEntry};
use crate::operator_confirm::{OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult};
use crate::{ControlHandler, FrameSink, RouteCtx, SupervisorHandle};
use serde_json::Value;
use subc_protocol::{Flags, Frame, FrameType, Priority};
use tokio::sync::{mpsc, oneshot};

const CLIENT: ConnectionId = ConnectionId::new(73);

struct SaysYes;

impl OperatorProvider for SaysYes {
    fn config_gate_ready(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        ProviderResult::Approved
    }

    fn prompt_gate(
        &self,
        text: &str,
        withdraw: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.prompt(text, withdraw)
    }
}

struct AnyReviewer;

impl ReviewAdmission for AnyReviewer {
    fn check(&self, _: &crate::registry::ModuleRegistration) -> Result<()> {
        Ok(())
    }
}

/// Two modules, `a` and `b`, that are connected with their settings. No module
/// checks settings before a test says so.
struct SwitchRig {
    capture: CaptureRig,
    handler: ControlHandler,
    registry: Arc<crate::Registry>,
    ctx: RouteCtx,
    ended: mpsc::UnboundedReceiver<CarryReport>,
    _rx: mpsc::Receiver<crate::router::OutboundFrame>,
}

impl SwitchRig {
    fn new() -> Self {
        let capture = CaptureRig::with_declaration_and_sibling(
            true,
            RootIoPool::new().unwrap(),
            false,
            true,
            |_| {},
        );
        // No launch entries, so that reconciling the supervisor does nothing.
        std::fs::write(
            capture.rig.path.join("subc.jsonc"),
            br#"{"version":1,"modules":{}}"#,
        )
        .unwrap();
        let registry = Arc::new(crate::Registry::default());
        let handle = SupervisorHandle::new();
        let supervisor = crate::supervise::Supervisor::new_for_test(
            registry.clone(),
            crate::supervise::RestartPolicy::default(),
        )
        .with_handle(handle.clone());
        let handler = ControlHandler::new(registry.clone())
            .with_supervisor(handle)
            .with_supervisor_rescan(supervisor, capture.rig.path.join("subc.jsonc"), None)
            .with_config_runtime(capture.owner.clone())
            .with_config_review_admission(Arc::new(AnyReviewer));
        handler.record_config_desktop_for_test(CLIENT, true);
        capture.owner.set_os_prompt_policy_for_tests();
        handler
            .forwarding()
            .operator_confirms()
            .configure(Arc::new(SaysYes), OperatorLimits::default());
        let (tx, rx) = mpsc::channel(64);
        let (send, ended) = mpsc::unbounded_channel();
        *capture.owner.project_carry_test.lock().unwrap() = ProjectCarryTest {
            pause: Some(Duration::from_millis(50)),
            // On a busy build server, one round can take seconds, and so can the
            // look before the switch. Without that look there is no job at all.
            limit: Some(Duration::from_secs(10)),
            look: Some(Duration::from_secs(30)),
            ended: Some(send),
            ..ProjectCarryTest::default()
        };
        Self {
            capture,
            handler,
            registry,
            ctx: RouteCtx {
                connection_id: CLIENT,
                egress: FrameSink::new(tx),
            },
            ended,
            _rx: rx,
        }
    }

    /// Every module that is named here accepts all settings.
    fn accepting(modules: &[&str]) -> Self {
        let mut rig = Self::new();
        for module in modules {
            rig.handler
                .config_review_test_replies
                .insert((*module).into(), ConfigReviewReply::new(vec![], vec![]));
        }
        rig
    }

    fn change(&self, change: impl FnOnce(&mut ProjectCarryTest)) {
        change(&mut self.capture.owner.project_carry_test.lock().unwrap());
    }

    /// Told when the job begins to wait: until when, and whether the start of a
    /// module can end the wait early.
    fn pauses(&self) -> mpsc::UnboundedReceiver<(tokio::time::Instant, bool)> {
        let (told, pauses) = mpsc::unbounded_channel();
        self.change(|test| test.waits = Some(told));
        pauses
    }

    /// Hold the job back until the sender is used.
    fn hold(&self) -> oneshot::Sender<()> {
        let (go, begins) = oneshot::channel();
        self.change(|test| test.begins = Some(begins));
        go
    }

    /// Projects `P`, `Q` and so on in workspace `W`, each with a folder.
    fn projects(&self, names: &[&str]) -> Vec<PathBuf> {
        let roots: Vec<_> = names
            .iter()
            .map(|name| root(&self.capture.project_scratch, &format!("project-{name}")))
            .collect();
        let members = names
            .iter()
            .zip(&roots)
            .map(|(name, root)| member(name, Some("W"), &[root]))
            .collect();
        self.capture.set_projects(members);
        roots
    }

    async fn response(&self, body: Value) -> Value {
        self.ask(&self.handler, body).await
    }

    async fn ask(&self, handler: &ControlHandler, body: Value) -> Value {
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            91,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let frames = Box::pin(handler.handle_control_frame(&self.ctx, frame))
            .await
            .unwrap();
        assert_eq!(frames.len(), 1);
        let reply: Value = serde_json::from_slice(&frames[0].body).unwrap();
        assert_eq!(frames[0].header.ty, FrameType::Response, "{reply}");
        reply
    }

    /// Plan with `op` and approve it. Both modules accept this plan, so that a
    /// test decides only what they say to the job.
    async fn approve(&self, op: &str) -> u64 {
        let mut planner = self.handler.clone();
        for module in ["a", "b"] {
            let accepts = ConfigReviewReply::new(vec![], vec![]);
            planner
                .config_review_test_replies
                .insert(module.into(), accepts);
        }
        let reply = self.ask(&planner, json!({"op": op})).await;
        let view = serde_json::from_value(reply["view"].clone()).unwrap();
        self.capture
            .owner
            .desktop_view_delivered(CLIENT, &view)
            .unwrap();
        let applied = self
            .response(json!({"op":"config.apply","digest":view.digest}))
            .await;
        let generation = applied["generation"].as_u64().unwrap();
        // The modules take their own settings, as after a real approval.
        let users = self.entry(generation).tuples.into_iter();
        for user in users.filter(|tuple| tuple.project.is_none()) {
            let mut state = self.capture.owner.lock().unwrap();
            state
                .store
                .record_delivery(&user, generation, true)
                .unwrap();
        }
        generation
    }

    /// Turn protection on and wait for the end of the job.
    async fn switch(&mut self) -> (u64, CarryReport) {
        let generation = self.approve("config.stamp").await;
        (generation, self.report().await)
    }

    async fn report(&mut self) -> CarryReport {
        tokio::time::timeout(Duration::from_secs(60), self.ended.recv())
            .await
            .expect("a job began with the switch, and it ends")
            .unwrap()
    }

    async fn is_not_started(&mut self) {
        let ended = tokio::time::timeout(Duration::from_secs(1), self.ended.recv()).await;
        assert!(ended.is_err(), "no job was to run: {ended:?}");
    }

    fn connection(module: &str) -> ConnectionId {
        ConnectionId::new(if module == "a" { 10 } else { 11 })
    }

    /// The module's settings in `project`, as its `config.get` answers.
    async fn effective(&self, module: &str, project: &str) -> Value {
        let mut request = ConfigGetRequest::new();
        request.project_id = Some(project.into());
        let connection = Self::connection(module);
        let owner = &self.capture.owner;
        let reply = match owner
            .prepare_unstamped_project_get(connection, module.into(), request.clone())
            .unwrap()
        {
            Some(read) => owner.read_unstamped_project(read, None).await.unwrap(),
            None => owner.module_get(connection, module, request).unwrap(),
        };
        let view = reply.pending.or(reply.active).unwrap();
        json!({"effective": view.effective, "sources": view.sources})
    }

    async fn limit(&self, module: &str, project: &str) -> u64 {
        self.effective(module, project).await["effective"]["limit"]
            .as_u64()
            .unwrap()
    }

    /// How many changes `config.status` counts as waiting, and the module and
    /// project of each project's file among them.
    async fn waiting(&self) -> (u64, Vec<(String, String)>) {
        // Two scans within one poll interval count as one.
        self.capture.owner.reset_settings_project_poll().await;
        let status = self.response(json!({"op":"config.status"})).await["status"].clone();
        let status: subc_control::config::ConfigStatus = serde_json::from_value(status).unwrap();
        let files = status.waiting_project_files.into_iter();
        (
            status.pending_proposals,
            files
                .map(|file| (file.module_id, file.project_id))
                .collect(),
        )
    }

    fn entry(&self, generation: u64) -> HistoryEntry {
        let state = self.capture.owner.lock().unwrap();
        state.store.loaded_admission_state().1.generations[&generation]
            .as_ref()
            .clone()
    }

    fn last_generation(&self) -> u64 {
        let state = self.capture.owner.lock().unwrap();
        state.store.loaded_admission_state().1.last_generation
    }

    /// Register `module` like a running one. It checks every request with
    /// `refuses`, which gets the settings files, lowest layer first, and names
    /// what it refuses.
    fn run_module(
        &self,
        module: &str,
        refuses: impl Fn(&[Value]) -> Option<Vec<String>> + Send + 'static,
    ) -> mpsc::UnboundedReceiver<()> {
        let connection = Self::connection(module);
        self.registry
            .register_unpublished_verified_with_control_ops(
                subc_protocol::manifest::ModuleManifest::builder(module, "1.0.0").build(),
                subc_protocol::PROTOCOL_VERSION,
                connection,
                vec!["config.review".into()],
                true,
            )
            .unwrap();
        let (tx, mut frames) = mpsc::channel(64);
        let egress = FrameSink::new(tx);
        self.handler
            .forwarding()
            .register_module_connection(
                connection,
                module.into(),
                subc_protocol::PROTOCOL_VERSION,
                subc_protocol::manifest::Concurrency::ModuleManaged,
                egress.clone(),
            )
            .unwrap();
        self.registry.publish_registration(connection).unwrap();
        let handler = self.handler.clone();
        let ctx = RouteCtx {
            connection_id: connection,
            egress,
        };
        let (asked, seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let frame = frame.frame;
                let Ok(request) = serde_json::from_slice::<ConfigReviewRequest>(&frame.body) else {
                    continue;
                };
                let _ = asked.send(());
                let files: Vec<_> = request
                    .layers
                    .iter()
                    .filter_map(|layer| layer.bytes.as_deref())
                    .map(|bytes| serde_json::from_slice(bytes).unwrap())
                    .collect();
                let refusals = refuses(&files)
                    .map(|paths| {
                        subc_protocol::config::ConfigReviewRefusal::new("refused", paths, vec![])
                    })
                    .into_iter()
                    .collect();
                let reply = Frame::build(
                    FrameType::Response,
                    crate::control::control_flags(),
                    0,
                    0,
                    frame.header.corr,
                    serde_json::to_vec(&ConfigReviewReply::new(vec![], refusals)).unwrap(),
                )
                .unwrap();
                handler.handle_control_frame(&ctx, reply).await.unwrap();
            }
        });
        seen
    }
}

/// The next message, with time enough for a busy computer.
async fn next<T>(messages: &mut mpsc::UnboundedReceiver<T>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(60), messages.recv())
        .await
        .expect(what)
        .expect(what)
}

fn write_module(root: &Path, module: &str, text: &str) -> PathBuf {
    let path = root.join(".cortexkit").join(format!("{module}.jsonc"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

fn out(rows: &[(&str, &str, &str)]) -> BTreeSet<(String, String, String)> {
    rows.iter()
        .map(|(module, project, code)| ((*module).into(), (*project).into(), (*code).into()))
        .collect()
}

/// What [`SwitchRig::waiting`] says when nothing but these files waits.
fn waits(files: &[(&str, &str)]) -> (u64, Vec<(String, String)>) {
    let files: Vec<_> = files
        .iter()
        .map(|(module, project)| ((*module).to_owned(), (*project).to_owned()))
        .collect();
    (u64::from(!files.is_empty()), files)
}

#[tokio::test]
async fn config_project_carry_keeps_every_value_of_projects_and_workspaces() {
    let mut rig = SwitchRig::accepting(&["a", "b"]);
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&rig.capture.workspace, 4);
    write_layer(&roots[0], 9);
    write_module(&roots[1], "b", r#"{"limit":6} // its own"#);
    std::fs::write(&rig.capture.rig.declaration.user_file, br#"{"limit":2}"#).unwrap();
    let everything = [("a", "P"), ("a", "Q"), ("b", "P"), ("b", "Q")];
    let mut before = Vec::new();
    for (module, project) in everything {
        before.push(rig.effective(module, project).await);
    }
    assert_eq!(before[0]["effective"]["limit"], 9);
    assert_eq!(before[1]["effective"]["limit"], 4);
    assert_eq!(before[3]["effective"]["limit"], 6);

    let (switch, report) = rig.switch().await;

    assert_eq!((report.files, report.projects), (3, 2));
    assert_eq!(report.out, out(&[]));
    for ((module, project), before) in everything.into_iter().zip(before) {
        assert_eq!(
            rig.effective(module, project).await,
            before,
            "{module} in {project}"
        );
    }
    assert_eq!(rig.waiting().await, waits(&[]));
    assert_eq!(rig.last_generation(), switch + 1);
    let plan = rig.response(json!({"op":"config.plan"})).await;
    assert_eq!(plan["view"]["plan"]["changeset"]["fields"], json!([]));
}

#[tokio::test]
async fn config_project_carry_is_recorded_under_the_approval_of_the_switch() {
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);

    let (switch, _) = rig.switch().await;

    let (switched, carried) = (rig.entry(switch), rig.entry(switch + 1));
    assert_eq!(switched.kind, CommitKind::Stamp);
    assert_eq!(carried.kind, CommitKind::Approved);
    assert_eq!(carried.approval_id, switched.approval_id);
    assert_ne!(
        carried.generation.plan_digest,
        switched.generation.plan_digest
    );
    assert_eq!(
        carried.generation.approval_channel,
        switched.generation.approval_channel
    );
    assert_eq!(
        carried.generation.presence_skipped,
        switched.generation.presence_skipped
    );
    assert!(carried.tuples.iter().all(|tuple| tuple.project.is_some()));
}

#[tokio::test]
async fn config_project_carry_asks_the_running_module_and_leaves_out_what_it_refuses() {
    let mut rig = SwitchRig::new();
    let roots = rig.projects(&["P", "Q", "R"]);
    write_layer(&rig.capture.workspace, 4);
    write_layer(&roots[0], 13);
    write_layer(&roots[1], 9);
    let mut asked = rig.run_module("a", |files| {
        // A refusal without a name is about the whole review.
        (files.last()?["limit"] == 13).then(Vec::new)
    });

    let (_, report) = rig.switch().await;

    assert!(asked.try_recv().is_ok(), "the module checks the files");
    assert_eq!((report.files, report.projects), (2, 3));
    assert_eq!(report.out, out(&[("a", "P", "module_review_refused")]));
    assert_eq!(rig.limit("a", "P").await, 4, "its workspace still counts");
    assert_eq!(rig.limit("a", "Q").await, 9);
    assert_eq!(rig.limit("a", "R").await, 4);
    assert_eq!(rig.waiting().await, waits(&[("a", "P")]));
}

#[tokio::test]
async fn config_project_carry_leaves_out_a_workspace_file_that_the_module_refuses() {
    let mut rig = SwitchRig::new();
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&rig.capture.workspace, 13);
    write_layer(&roots[0], 14);
    rig.run_module("a", |files| {
        let refused = files.iter().any(|file| file["limit"] == 13) && files.len() == 1;
        refused.then(|| vec!["/limit".into()])
    });

    let (_, report) = rig.switch().await;

    assert_eq!(report.files, 1);
    let code = "module_review_refused";
    assert_eq!(report.out, out(&[("a", "P", code), ("a", "Q", code)]));
    assert_eq!(rig.limit("a", "P").await, 14);
}

#[tokio::test]
async fn config_project_carry_never_takes_what_a_file_did_not_hold_at_the_switch() {
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P", "Q", "R"]);
    write_layer(&rig.capture.workspace, 4);
    write_layer(&roots[0], 9);
    write_layer(&roots[1], 8);
    let go = rig.hold();
    rig.approve("config.stamp").await;
    write_layer(&roots[0], 10);
    // This one wasn't there at the switch.
    write_layer(&roots[2], 12);
    go.send(()).unwrap();
    let report = rig.report().await;

    assert_eq!(report.files, 2);
    let code = "changed_since_switch";
    assert_eq!(report.out, out(&[("a", "P", code)]));
    assert_eq!(rig.limit("a", "P").await, 4);
    assert_eq!(rig.limit("a", "Q").await, 8);
    assert_eq!(rig.limit("a", "R").await, 4);
    assert_eq!(rig.waiting().await, waits(&[("a", "P"), ("a", "R")]));
}

/// The file is the recorded one when the plan is made, and another one when
/// the module has checked it.
#[tokio::test]
async fn config_project_carry_does_not_take_a_file_that_changes_during_the_check() {
    let mut rig = SwitchRig::new();
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&roots[0], 9);
    write_layer(&roots[1], 8);
    let changed = roots[0].clone();
    rig.run_module("a", move |_| {
        write_layer(&changed, 10);
        None
    });

    let (_, report) = rig.switch().await;

    assert_eq!(report.files, 1);
    assert_eq!(report.out, out(&[("a", "P", "changed_since_switch")]));
    assert_eq!(rig.limit("a", "P").await, 1);
    assert_eq!(rig.limit("a", "Q").await, 8);
}

#[tokio::test]
async fn config_project_carry_takes_the_files_of_a_module_that_starts_later() {
    let mut rig = SwitchRig::accepting(&["a"]);
    // A new try by the clock would come too late for this test.
    rig.change(|test| {
        test.pause = Some(Duration::from_secs(120));
        test.limit = Some(Duration::from_secs(300));
    });
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    write_module(&roots[0], "b", r#"{"limit":7}"#);
    let mut pauses = rig.pauses();
    let switch = rig.approve("config.stamp").await;
    // Started before the job waits, the module would be found without its start
    // having to end the wait.
    let (_, ends_early) = next(&mut pauses, "the job takes what it can and waits").await;
    assert!(ends_early);
    assert_eq!(rig.last_generation(), switch + 1);
    assert_eq!(rig.limit("a", "P").await, 9);
    assert_eq!(rig.limit("b", "P").await, 1);

    rig.run_module("b", |_| None);
    let report = rig.report().await;

    assert_eq!((report.files, report.projects), (2, 1));
    assert_eq!(report.out, out(&[]));
    assert_eq!(rig.limit("b", "P").await, 7);
    assert_eq!(rig.last_generation(), switch + 2);
    assert_eq!(rig.waiting().await, waits(&[]));
}

/// The start of a module ends a wait early, but only one after a look that knew
/// the files.
#[tokio::test]
async fn config_project_carry_waits_after_a_try_that_failed() {
    let rig = SwitchRig::accepting(&["a"]);
    rig.change(|test| {
        test.pause = Some(Duration::from_secs(300));
        test.limit = Some(Duration::from_secs(900));
    });
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    write_module(&roots[0], "b", r#"{"limit":7}"#);
    let mut pauses = rig.pauses();
    rig.approve("config.stamp").await;
    let (_, ends_early) = next(&mut pauses, "the job takes what it can and waits").await;
    assert!(ends_early);

    let (failed, mut tries) = mpsc::unbounded_channel();
    rig.change(|test| test.fails = Some(failed));
    rig.run_module("b", |_| None);
    next(&mut tries, "the job tries again when the module starts").await;
    let (until, ends_early) = next(&mut pauses, "the job waits after the try").await;
    assert!(!ends_early, "the running module must not end this wait");

    tokio::time::pause();
    let left = until.duration_since(tokio::time::Instant::now());
    tokio::time::advance(left.saturating_sub(Duration::from_secs(1))).await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(
        tries.try_recv().is_err(),
        "a failed try must wait for the pause before the next one"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    next(&mut tries, "the job tries again after the pause").await;
}

#[tokio::test]
async fn config_project_carry_names_a_module_that_never_starts() {
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P"]);
    write_module(&roots[0], "b", r#"{"limit":7}"#);

    let (switch, report) = rig.switch().await;

    assert_eq!(report.files, 0);
    assert_eq!(report.out, out(&[("b", "P", "module_not_running")]));
    assert_eq!(rig.last_generation(), switch);
    assert_eq!(rig.waiting().await, waits(&[("b", "P")]));
}

/// The person's own files and the service's own file go on waiting, whatever
/// the job does.
#[tokio::test]
async fn config_project_carry_takes_nothing_of_the_persons_own_files() {
    let mut rig = SwitchRig::accepting(&["a", "b"]);
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    let user = rig.capture.rig.declaration.user_file.clone();
    std::fs::write(&user, br#"{"limit":2}"#).unwrap();
    let go = rig.hold();
    let switch = rig.approve("config.stamp").await;
    std::fs::write(&user, br#"{"limit":3}"#).unwrap();
    std::fs::write(rig.capture.rig.path.join("cortexkit/b.jsonc"), "broken {").unwrap();
    std::fs::write(
        rig.capture.rig.path.join("subc.jsonc"),
        br#"{"version":1,"modules":{},"log_level":"debug"}"#,
    )
    .unwrap();
    go.send(()).unwrap();
    let report = rig.report().await;

    assert_eq!(report.files, 1, "{report:?}");
    assert_eq!(rig.limit("a", "P").await, 9);
    let (before, after) = (rig.entry(switch), rig.entry(switch + 1));
    let inputs = |entry: &HistoryEntry| {
        let mut inputs = crate::config_gate::GateSnapshot::from_store(&entry.configuration)
            .unwrap()
            .inputs;
        inputs.retain(|key, _| {
            !matches!(
                key,
                InputKey::ProjectFile { .. } | InputKey::ProjectTuple { .. }
            )
        });
        serde_json::to_value(inputs.into_iter().collect::<Vec<_>>()).unwrap()
    };
    assert_eq!(inputs(&before), inputs(&after));
    let views = |entry: &HistoryEntry| {
        serde_json::to_value(&entry.delivery.as_ref().unwrap().modules).unwrap()
    };
    assert_eq!(views(&before), views(&after));
    // The change of the person's own files waits.
    assert_eq!(rig.waiting().await, (1, vec![]));
}

#[tokio::test]
async fn config_project_carry_leaves_out_a_broken_file_and_takes_the_others() {
    let mut rig = SwitchRig::accepting(&["a", "b"]);
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&rig.capture.workspace, 4);
    write_module(&roots[0], "a", "not a settings file");
    write_layer(&roots[1], 9);
    write_module(
        &rig.capture.workspace,
        "b",
        r#"{"limit":false,"nobody":"knows this"}"#,
    );
    write_module(&roots[1], "b", r#"{"limit":6}"#);

    let (_, report) = rig.switch().await;

    assert_eq!(report.files, 3, "{report:?}");
    let left: BTreeSet<_> = report
        .out
        .iter()
        .map(|(module, project, _)| (module.as_str(), project.as_str()))
        .collect();
    assert_eq!(left, BTreeSet::from([("a", "P"), ("b", "P"), ("b", "Q")]));
    assert_eq!(rig.limit("a", "P").await, 4);
    assert_eq!(rig.limit("a", "Q").await, 9);
    assert_eq!(rig.limit("b", "Q").await, 6);
}

/// Whatever projects do, protection goes on in time.
#[tokio::test]
async fn config_project_carry_never_holds_up_the_switch() {
    // The list of projects doesn't come.
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    rig.change(|test| test.look = Some(Duration::from_millis(200)));
    rig.capture.registry.silent.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let switch = rig.approve("config.stamp").await;
    assert!(started.elapsed() < Duration::from_secs(5));
    rig.is_not_started().await;
    assert_eq!(rig.last_generation(), switch);

    // The list of projects is refused at once.
    let mut rig = SwitchRig::accepting(&["a"]);
    rig.approve("config.stamp").await;
    rig.is_not_started().await;

    // One folder hangs. The others count.
    let mut rig = SwitchRig::accepting(&["a", "b"]);
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&roots[0], 9);
    write_layer(&roots[1], 8);
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let blocked = Mutex::new(blocked);
    let hangs = roots[0].clone();
    *rig.capture.registry.pool.before_work.lock().unwrap() = Some(Arc::new(move |path| {
        if path == hangs {
            let _ = blocked.lock().unwrap().recv();
        }
    }));
    let started = Instant::now();
    let switch = rig.approve("config.stamp").await;
    assert!(started.elapsed() < Duration::from_secs(10));
    let report = rig.report().await;
    assert_eq!(report.files, 1, "{report:?}");
    let code = "config_unavailable";
    assert_eq!(report.out, out(&[("a", "P", code), ("b", "P", code)]));
    assert_eq!(rig.limit("a", "Q").await, 8);
    assert_eq!(rig.last_generation(), switch + 1);
    drop(release);
}

#[tokio::test]
async fn config_project_carry_runs_only_when_protection_goes_on() {
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&roots[0], 9);
    rig.switch().await;
    write_layer(&roots[1], 8);
    let again = rig.approve("config.stamp").await;
    rig.is_not_started().await;
    assert_eq!(rig.last_generation(), again);
    assert_eq!(rig.limit("a", "Q").await, 1);
}

#[tokio::test]
async fn config_project_carry_ends_when_protection_goes_off_again() {
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    let go = rig.hold();
    rig.approve("config.stamp").await;
    let off = rig.approve("config.unstamp").await;
    go.send(()).unwrap();
    assert_eq!(rig.report().await, CarryReport::default());
    assert_eq!(rig.last_generation(), off);

    // The job of one switch does nothing after the next one.
    let go = rig.hold();
    rig.approve("config.stamp").await;
    rig.approve("config.unstamp").await;
    let last = rig.hold();
    let on = rig.approve("config.stamp").await;
    go.send(()).unwrap();
    assert_eq!(rig.report().await, CarryReport::default());
    assert_eq!(rig.last_generation(), on);
    last.send(()).unwrap();
    assert_eq!(rig.report().await.files, 1);
    assert_eq!(rig.limit("a", "P").await, 9);
}

/// The job has nothing to do any more, also when all that is left is a file
/// that couldn't be taken anyway. So it ends and names none.
#[tokio::test]
async fn config_project_carry_ends_with_files_left_when_protection_goes_off_or_on_again() {
    for on_again in [false, true] {
        let mut rig = SwitchRig::accepting(&["a"]);
        let roots = rig.projects(&["P"]);
        write_module(&roots[0], "b", r#"{"limit":7}"#);
        let go = rig.hold();
        rig.approve("config.stamp").await;
        let mut last = rig.approve("config.unstamp").await;
        if on_again {
            // Without a job of its own, so that the only report is the first one's.
            rig.change(|test| test.off = true);
            last = rig.approve("config.stamp").await;
        }
        go.send(()).unwrap();
        assert_eq!(
            rig.report().await,
            CarryReport::default(),
            "on again: {on_again}"
        );
        assert_eq!(rig.last_generation(), last);
    }
}

/// Nothing tells the service that a module would answer differently now. Only
/// the clock brings the next try.
#[tokio::test]
async fn config_project_carry_tries_again_what_a_module_refused_at_first() {
    let mut rig = SwitchRig::new();
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    let refusals = AtomicUsize::new(0);
    rig.run_module("a", move |_| {
        (refusals.fetch_add(1, Ordering::Relaxed) < 2).then(|| vec!["/limit".into()])
    });

    let (switch, report) = rig.switch().await;

    assert_eq!(report.files, 1, "{report:?}");
    assert_eq!(report.out, out(&[]));
    assert_eq!(rig.limit("a", "P").await, 9);
    assert_eq!(rig.last_generation(), switch + 1);
}

/// What was approved for a project before protection went off is old. The files
/// counted since, also one that was deleted.
#[tokio::test]
async fn config_project_carry_replaces_what_was_approved_before_protection_went_off() {
    let mut rig = SwitchRig::accepting(&["a"]);
    let roots = rig.projects(&["P", "Q"]);
    write_layer(&roots[0], 9);
    let deleted = write_layer(&roots[1], 8);
    rig.switch().await;
    rig.approve("config.unstamp").await;
    write_layer(&roots[0], 7);
    std::fs::remove_file(deleted).unwrap();
    assert_eq!(rig.limit("a", "P").await, 7);
    assert_eq!(rig.limit("a", "Q").await, 1);

    let (_, report) = rig.switch().await;

    assert_eq!(report.out, out(&[]));
    assert_eq!(rig.limit("a", "P").await, 7);
    assert_eq!(rig.limit("a", "Q").await, 1);
    assert_eq!(rig.waiting().await, waits(&[]));
}

/// Another approval in between changes what the plan is based on.
#[tokio::test]
async fn config_project_carry_goes_on_after_another_approval() {
    let mut rig = SwitchRig::accepting(&["a", "b"]);
    let roots = rig.projects(&["P"]);
    write_layer(&roots[0], 9);
    let go = rig.hold();
    let switch = rig.approve("config.stamp").await;
    std::fs::write(&rig.capture.rig.declaration.user_file, br#"{"limit":3}"#).unwrap();
    let removed = root(&rig.capture.project_scratch, "elsewhere").join("a.jsonc");
    let own = roots[0].join(".cortexkit/a.jsonc");
    std::fs::rename(&own, &removed).unwrap();
    rig.approve("config.plan").await;
    std::fs::rename(&removed, &own).unwrap();
    go.send(()).unwrap();

    assert_eq!(rig.report().await.files, 1);
    assert_eq!(rig.limit("a", "P").await, 9);
    assert_eq!(rig.last_generation(), switch + 2);
}

/// Only a plan of nothing but project files is covered by the switch.
#[tokio::test]
async fn config_project_carry_approves_no_other_plan() {
    let rig = SwitchRig::accepting(&["a", "b"]);
    let roots = rig.projects(&["P"]);
    rig.change(|test| test.off = true);
    let switch = rig.approve("config.stamp").await;
    write_layer(&roots[0], 9);
    std::fs::write(&rig.capture.rig.declaration.user_file, br#"{"limit":3}"#).unwrap();
    let plan = rig.response(json!({"op":"config.plan"})).await;
    let digest = serde_json::from_value(plan["view"]["digest"].clone()).unwrap();
    let error = rig
        .capture
        .owner
        .begin_project_carry(
            &digest,
            switch,
            &Rig::facts(),
            &ApprovalRequest::for_attempt(0),
        )
        .err()
        .unwrap();
    assert_eq!(error.code, "plan_refused");
}

/// What counts is what the plan would approve, not what its rows say. Here an
/// input beside the files of projects changes, and no row names it.
#[tokio::test]
async fn config_project_carry_refuses_a_plan_with_an_input_that_no_row_names() {
    let rig = SwitchRig::accepting(&["a", "b"]);
    rig.projects(&["P"]);
    rig.change(|test| test.off = true);
    let switch = rig.approve("config.stamp").await;
    write_layer(&rig.capture.workspace, 4);
    let owner = &rig.capture.owner;
    let begin = |mut prepared: PreparedPlan| {
        let replies: Vec<_> = prepared
            .project_reviews()
            .map(|(tuple, review)| (tuple.clone(), reply(review)))
            .collect();
        let mut fields = Vec::new();
        for (tuple, reply) in replies {
            fields.extend(prepared.accept_project_review(&tuple, reply).unwrap());
        }
        let view = owner
            .finish_plan(prepared, |_, _| {
                let mut changeset = Changeset::new();
                changeset.fields = fields;
                Ok(changeset)
            })
            .unwrap();
        assert_eq!(view.plan.changeset.policy_changes, [] as [Value; 0]);
        assert!(view.plan.changeset.launch_manifests.is_empty());
        owner
            .begin_project_carry(
                &view.digest,
                switch,
                &Rig::facts(),
                &ApprovalRequest::for_attempt(0),
            )
            .map(|challenge| owner.cancel_approval(challenge.attempt()))
            .map_err(|error| error.code)
    };

    // The same plan passes as long as it holds the workspace's file alone.
    let plan = owner.prepare_pending_settings().await.unwrap().unwrap();
    assert_eq!(begin(plan), Ok(()));

    let mut plan = owner.prepare_pending_settings().await.unwrap().unwrap();
    let service = plan
        .candidate
        .diagnostic
        .inputs
        .get_mut(&InputKey::Daemon)
        .unwrap();
    let other = json!({"version":1,"modules":{},"log_level":"debug"});
    service.state = subc_config::InputState::Present {
        digest: subc_config::raw_digest(other.to_string().as_bytes()),
    };
    service.value = subc_config::RecordedValue::new(other);
    assert_eq!(begin(plan), Err("plan_refused".to_owned()));
}
