//! Turning Settings protection on while modules run. Every module here is a
//! real process that the real supervisor started, on a computer as `ck setup`
//! leaves it.

use super::*;
use crate::{
    control::claims::tests::Net,
    program_origin::unstamped::tests::release_test_sandbox,
    supervise::{ModuleState, RestartPolicy, SupervisedModule, Supervisor, SupervisorHandle},
};
use std::time::Duration;
use subc_protocol::{
    config::{ConfigAppliedRequest, ConfigApplyResult, ConfigGetRequest},
    manifest::{Concurrency, ExecutionMode, IdentityScope, ModuleManifest, ProviderRole, Tool},
    Flags, Frame, FrameType, Priority,
};

const AFT_ID: &str = "aft";
const CHAT: &str = "occipital";
/// Keeps its container across its own restarts.
const HARNESSES: &str = "thalamus-harness";
const RUNNING: [&str; 3] = [AFT_ID, CHAT, HARNESSES];

/// `folder` is read only at the start.
const AFT_SETTINGS: &str = r#"{
    "asks": {"type": "string", "description": "Asks", "default": "sometimes",
        "enum": ["never", "sometimes", "always"]},
    "lines": {"type": "integer", "description": "Lines", "default": 40},
    "folder": {"type": "string", "description": "Folder", "default": "here",
        "x-ck-apply": "module_restart", "x-ck-layers": ["user"]}
}"#;

macro_rules! service {
    ($test:ident) => {
        match release_test_sandbox(concat!(module_path!(), "::", stringify!($test))) {
            Some(root) => Service::new(root),
            None => return,
        }
    };
}

struct Running {
    module: SupervisedModule,
    primary: Net,
    connection: ConnectionId,
    pid: u32,
}

struct Service {
    computer: Computer,
    owner: Arc<RuntimeOwner>,
    handle: SupervisorHandle,
    supervisor: Supervisor,
    registry: Arc<crate::Registry>,
    handler: Arc<crate::ControlHandler>,
    router: Arc<crate::Router>,
    running: BTreeMap<&'static str, Running>,
}

fn control(ty: FrameType, corr: u64, body: &Value) -> Frame {
    let flags = Flags::new(false, Priority::Passive, false);
    Frame::build(ty, flags, 0, 0, corr, serde_json::to_vec(body).unwrap()).unwrap()
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

/// Put a new file with `bytes` in the place of `path`, as an update does.
fn put(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    let staged = path.with_extension("staged");
    std::fs::write(&staged, bytes).unwrap();
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(staged, path).unwrap();
}

/// A program that runs, and that no signed release list names.
fn another_program() -> Vec<u8> {
    let mut bytes = std::fs::read(crate::config_gate::program::native_fixture_for_test()).unwrap();
    if cfg!(target_os = "macos") {
        let scratch = cortexkit_test_support::ScratchDir::new("another-program");
        let path = scratch.join("program");
        put(&path, &bytes);
        assert!(std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "org.example.other"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success());
        return std::fs::read(path).unwrap();
    }
    bytes.extend_from_slice(b"another program");
    bytes
}

impl Service {
    fn new(root: PathBuf) -> Self {
        let computer = Computer::new(root);
        let fixture =
            std::fs::read(crate::config_gate::program::native_fixture_for_test()).unwrap();
        for id in RUNNING {
            put(&program(&computer, id), &fixture);
        }
        let list = computer.keep_list(2);
        let current = list.with_file_name("current");
        let _ = std::fs::remove_file(&current);
        std::os::unix::fs::symlink(list.file_name().unwrap(), current).unwrap();
        computer.edit(|service| {
            let modules = service["modules"].as_object_mut().unwrap();
            modules.retain(|id, _| RUNNING.contains(&id.as_str()));
        });
        std::fs::remove_file(computer.settings_path("cerebellum")).unwrap();
        computer.write_settings(AFT_ID, r#"{"asks": "sometimes"}"#);

        let owner = Arc::new(
            RuntimeOwner::new(
                "running-modules".into(),
                ConfigStore::open_digest_only_for_tests(
                    StoreRoot::from_service_definition(computer.root.join("store")).unwrap(),
                ),
                ConfigCapturer {
                    fleet: Default::default(),
                    daemon_path: computer.service_path(),
                    config_home: computer.root.join("config"),
                    projects: Arc::new(NoProjects),
                },
            )
            .with_installation(Some(computer.installation.clone())),
        );
        let handle = SupervisorHandle::new();
        handle.capture_registration_channels_for_test();
        let registry = Arc::new(crate::Registry::default());
        let forwarding = Arc::new(crate::ForwardingTable::default());
        let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
            .with_handle(handle.clone())
            .with_forwarding(forwarding.clone())
            .with_config_runtime(owner.clone())
            .with_drain_timeout(Duration::from_millis(20))
            .with_live_children_record(computer.root.join("children"));
        let handler = Arc::new(
            crate::ControlHandler::with_forwarding(registry.clone(), forwarding)
                .with_supervisor(handle.clone())
                .with_supervisor_rescan(supervisor.clone(), computer.service_path(), None)
                .with_config_runtime(owner.clone()),
        );
        Self {
            router: Arc::new(crate::Router::with_control_handler(handler.clone())),
            computer,
            owner,
            handle,
            supervisor,
            registry,
            handler,
            running: BTreeMap::new(),
        }
    }

    async fn start_all(mut self) -> Self {
        for id in RUNNING {
            self.start(id).await;
            self.wait_for_proof(id).await;
        }
        self
    }

    /// Start a module as the service does, and let it register and take its
    /// settings.
    async fn start(&mut self, id: &'static str) {
        let path = self.computer.service_path();
        let text = std::fs::read_to_string(&path).unwrap();
        let entry = crate::daemon_config::parse_with_activity(&text, &path)
            .unwrap()
            .0
            .modules
            .into_iter()
            .find(|entry| entry.module_id == id)
            .unwrap();
        let module = self
            .supervisor
            .supervise_configured_requested_async(
                entry.module_spec(),
                true,
                entry.health.clone(),
                entry.drain_timeout_ms,
                entry.restart,
                entry.register_timeout,
                None,
            )
            .await
            .unwrap();
        let running = self.register(id, module).await;
        self.running.insert(id, running);
        if id == AFT_ID {
            self.take_settings();
        }
    }

    /// Let the process that replaced the first one register, too.
    async fn register_again(&mut self, id: &'static str) {
        let module = self.running[id].module.clone();
        let running = self.register(id, module).await;
        assert_ne!(running.pid, self.running[id].pid);
        self.running.insert(id, running);
        if id == AFT_ID {
            self.take_settings();
        }
    }

    async fn register(&self, id: &str, module: SupervisedModule) -> Running {
        let pid = pid_of(&module).await;
        let spawn = self.handle.registration_for_test(id).unwrap();
        tokio::time::timeout(Duration::from_secs(10), spawn.wait_launch())
            .await
            .unwrap();
        let mut primary = Net::new(self.router.clone()).await;
        let flags = Flags::new(false, Priority::Passive, false);
        let ping = Frame::build(FrameType::Ping, flags, 0, 0, 2, Vec::new()).unwrap();
        primary.call(ping).await;
        let connection = primary.connection_id(&self.handler);
        spawn.bind(connection);
        let hello = subc_protocol::ModuleHelloBody {
            module_capabilities: Some(vec![
                subc_protocol::session::LIVE_UPGRADE_CAPABILITY.to_owned()
            ]),
            resume_token: None,
            manifest: ModuleManifest::builder(id, "1.0.0")
                .hosts_third_party_code(false)
                .provides(vec![ProviderRole::ToolProvider {
                    tools: vec![Tool {
                        name: "read".into(),
                        description: None,
                        execution_mode: ExecutionMode::Pure,
                        schema: json!({"type": "object"}),
                    }],
                    identity_scope: vec![IdentityScope::Session],
                    concurrency: Concurrency::ModuleManaged,
                    emits_push: false,
                    sub_supervises: false,
                }])
                .build(),
            protocol_ver: subc_protocol::PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: None,
        };
        let hello = serde_json::to_value(&hello).unwrap();
        let reply = primary.call(control(FrameType::Hello, 3, &hello)).await;
        assert_eq!(reply.header.ty, FrameType::HelloAck, "{}", body(&reply));
        Running {
            module,
            primary,
            connection,
            pid,
        }
    }

    /// The module says which settings it has and reads them, as at every start.
    fn take_settings(&self) {
        let connection = self.running[AFT_ID].connection;
        let declaration = self.computer.declaration(AFT_ID, AFT_SETTINGS);
        self.owner
            .declare(connection, AFT_ID, declaration, true)
            .unwrap();
        self.read_settings();
    }

    fn read_settings(&self) -> subc_protocol::config::ConfigGetReply {
        let connection = self.running[AFT_ID].connection;
        let reply = self
            .owner
            .module_get(connection, AFT_ID, ConfigGetRequest::new())
            .unwrap();
        let now = tokio::time::Instant::now();
        self.owner
            .module_view_delivered(connection, AFT_ID, &reply, now, true)
            .unwrap();
        reply
    }

    /// The service has looked at the running program, and knows the connection.
    async fn wait_for_proof(&self, id: &str) {
        let connection = self.running[id].connection;
        until(|| {
            let state = self.owner.lock().unwrap();
            state.delivery.proven_program_of(connection).is_some()
        })
        .await;
    }

    /// Turn Settings protection on or off: without a question where that is
    /// allowed, and otherwise with the approval of a person in the desktop app.
    /// `before` runs right before the approval is applied.
    async fn apply(&self, kind: PlanKind, before: impl FnOnce()) -> bool {
        let (standard, generation) = self.approve(kind, before).await;
        self.reconcile(generation).await;
        standard
    }

    /// The first half of [`Self::apply`]: the running modules don't know yet.
    async fn approve(&self, kind: PlanKind, before: impl FnOnce()) -> (bool, u64) {
        let prepared = self.owner.prepare_capture(kind).await.unwrap();
        let prepared = if kind == PlanKind::Stamp {
            self.owner
                .judge_installation(prepared, self.registry.ready_connections().unwrap())
                .await
                .unwrap()
        } else {
            prepared
        };
        let view = self.owner.finish_plan(prepared, daemon_review).unwrap();
        let standard = view.standard == Some(true);
        let facts = if standard {
            person(false)
        } else {
            self.owner
                .desktop_view_delivered(ConnectionId::new(7), &view)
                .unwrap();
            ApprovalFacts {
                desktop_app: true,
                attested_operator_app: true,
                ..person(true)
            }
        };
        let challenge = begin(&self.owner, &view, &facts).unwrap();
        let attempt = challenge.attempt();
        self.owner
            .recheck_standard(attempt, self.registry.ready_connections().unwrap())
            .await
            .unwrap();
        before();
        let reply = match challenge {
            ApplyChallenge::WithoutPresence { .. } => ApplyReply::WithoutPresence,
            ApplyChallenge::Interactive(_) | ApplyChallenge::SettingsPresence { .. } => {
                ApprovalReply::Presence(PresenceDecision::InteractiveApproval).into()
            }
        };
        let request = ApprovalRequest::for_attempt(attempt);
        let generation = self
            .owner
            .finish_approval_with_commit_window(attempt, &facts, reply, 5, None, request, None)
            .unwrap();
        (standard, generation)
    }

    async fn reconcile(&self, generation: u64) {
        self.handler
            .reconcile_cutover_for_test(self.owner.clone(), generation)
            .await
            .unwrap();
        assert!(!self.owner.stamp_channel_cutover_pending());
    }

    /// The service refuses an upgrade while it still works on a registration.
    async fn begin_upgrade(&self) -> crate::supervise::live_upgrade::UpgradeAttempt {
        let mut upgrade = None;
        until(|| {
            upgrade = self.handle.begin_upgrade().ok();
            upgrade.is_some()
        })
        .await;
        upgrade.unwrap()
    }

    async fn turn_on(&self) -> bool {
        self.apply(PlanKind::Stamp, || {}).await
    }

    /// `replaced` runs as a new process, and every other module as before.
    #[track_caller]
    fn assert_replaced(&self, replaced: &[&str]) {
        for (id, running) in &self.running {
            let status = running.module.status().unwrap();
            assert!(!status.legacy_registration_spawn, "{id}");
            if replaced.contains(id) {
                assert_ne!(
                    status.pid,
                    Some(running.pid),
                    "{id} must be another process"
                );
            } else {
                assert_eq!(status.pid, Some(running.pid), "{id} must keep running");
                assert!(status.process_alive);
                assert_eq!(status.state, ModuleState::Running);
                self.assert_like_a_start(id, running);
            }
        }
    }

    /// The process has what a start under the approval would have given it.
    #[track_caller]
    fn assert_like_a_start(&self, id: &str, running: &Running) {
        let spawn = self.handle.registration_spawn(running.connection).unwrap();
        assert!(spawn.has_program_binding(), "{id}");
        assert!(self.handle.has_live_verified_channel_binding(&spawn));
        assert!(self.handle.registration_is_current_live(
            &self.registry,
            id,
            running.connection,
            None
        ));
        assert_eq!(spawn.check(), Ok(()));
        assert!(!self.handle.legacy_nonce_present_for_test(id));
        let authority = spawn.authority.capture().unwrap();
        assert_eq!(authority.origin, subc_protocol::peer::CallerOrigin::Release);
        let state = self.owner.lock().unwrap();
        let now = admission::AdmissionCache::from_state(&state).admitted_program(id);
        assert!(now.is_some());
        assert_eq!(state.delivery.program_of(running.connection), now.as_ref());
    }

    async fn stop(self) {
        for (_, running) in self.running {
            drop(running.primary);
            running.module.stop().await.unwrap();
        }
    }
}

fn program(computer: &Computer, id: &str) -> PathBuf {
    standard::module(id)
        .unwrap()
        .program_path(&computer.installation)
}

async fn pid_of(module: &SupervisedModule) -> u32 {
    // macOS names the process only after its launcher has become the module.
    let mut pid = None;
    until(|| {
        pid = module.status().unwrap().pid;
        pid.is_some()
    })
    .await;
    pid.unwrap()
}

#[track_caller]
fn until(mut condition: impl FnMut() -> bool) -> impl std::future::Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        let waiting = async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), waiting)
            .await
            .unwrap_or_else(|_| panic!("nothing happened for {caller}"));
    }
}

fn kill(pid: u32) {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
}

async fn next(net: &mut Net, wanted: impl Fn(&Frame) -> bool) -> Frame {
    loop {
        let frame = net.recv().await.expect("the connection stays open");
        if wanted(&frame) {
            return frame;
        }
    }
}

/// A chat waits for its answer while a program turns the protection on. No
/// process changes, and the answer arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_standard_computer_keeps_its_processes_and_answers_open_requests() {
    let service = service!(a_standard_computer_keeps_its_processes_and_answers_open_requests);
    let mut service = service.start_all().await;
    let mut person = Net::new(service.router.clone()).await;
    let open = subc_control::ClientControlRequest::RouteOpen {
        busy_refusals: None,
        target: subc_protocol::RouteTarget::ToolProvider {
            module_id: CHAT.into(),
        },
        identity: subc_protocol::BindIdentity::new("test".to_owned(), "chat".to_owned()),
        consumer_identity: None,
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: None,
    };
    let open = serde_json::to_value(open).unwrap();
    person.send(control(FrameType::Request, 41, &open)).await;
    let chat = &mut service.running.get_mut(CHAT).unwrap().primary;
    let bind = next(chat, |frame| {
        frame.header.ty == FrameType::Request && body(frame)["op"] == "route.bind"
    })
    .await;
    chat.send(control(
        FrameType::Response,
        bind.header.corr,
        &serde_json::to_value(subc_protocol::session::ModuleControlResponse::RouteBindAck {})
            .unwrap(),
    ))
    .await;
    let opened = next(&mut person, |frame| frame.header.corr == 41).await;
    let opened = body(&opened);
    let flags = Flags::new(false, Priority::Interactive, false);
    let number = |member: &str| {
        opened[member]
            .as_u64()
            .unwrap_or_else(|| panic!("{opened}"))
    };
    let (channel, epoch) = (number("route_channel") as u16, number("route_epoch") as u32);
    let ask = Frame::build(
        FrameType::Request,
        flags,
        channel,
        epoch,
        9,
        b"question".to_vec(),
    );
    person.send(ask.unwrap()).await;
    let asked = next(chat, |frame| frame.body == b"question").await;

    assert!(service.turn_on().await, "this is a standard installation");
    service.assert_replaced(&[]);

    let header = asked.header;
    let answer = Frame::build(
        FrameType::Response,
        flags,
        header.channel,
        header.epoch,
        header.corr,
        b"answer".to_vec(),
    );
    let chat = &mut service.running.get_mut(CHAT).unwrap().primary;
    chat.send(answer.unwrap()).await;
    let answered = next(&mut person, |frame| frame.header.channel == channel).await;
    assert_eq!(answered.body, b"answer");
    assert_eq!(answered.header.ty, FrameType::Response);
    service.stop().await;
}

/// The registry and the health check together say that the chat works, and it
/// never said which settings it has.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_of_a_running_module_without_settings_keeps_nothing_from_going_on() {
    let service = service!(a_file_of_a_running_module_without_settings_keeps_nothing_from_going_on);
    service
        .computer
        .write_settings(CHAT, r#"{"plugin": "its own"}"#);
    let service = service.start_all().await;
    let connection = service.running[CHAT].connection;
    let spawn = service.handle.registration_spawn(connection).unwrap();
    spawn.authority.note_ready();
    let says_ready = |ready| {
        let registration = service.registry.get_module(CHAT).unwrap().unwrap();
        let provides = registration.manifest.provides;
        service
            .registry
            .replace_catalog_for_connection(connection, provides, None, Some(ready))
            .unwrap()
            .unwrap();
        service.registry.ready_connections().unwrap().get(CHAT) == Some(&connection)
    };
    assert!(!says_ready(false));
    assert!(says_ready(true));
    assert!(service.turn_on().await, "this is a standard installation");
    service.assert_replaced(&[]);
    service.stop().await;
}

/// Each test turns the protection on after one thing was changed that a start
/// would do differently. Only that module gets a new process.
macro_rules! replaced_after {
    ($($(#[$note:meta])* $test:ident($service:ident) $change:block)*) => {$(
        $(#[$note])*
        #[tokio::test(flavor = "multi_thread")]
        async fn $test() {
            let $service = service!($test).start_all().await;
            $change
            $service.turn_on().await;
            $service.assert_replaced(&[AFT_ID]);
            $service.stop().await;
        }
    )*};
}

fn aft_entry(service: &Service, member: &str, value: Value) {
    service
        .computer
        .edit(|document| document["modules"][AFT_ID][member] = value);
}

replaced_after! {
    other_arguments_need_a_start(service) {
        aft_entry(&service, "args", json!(["sleep"]));
    }

    another_variable_needs_a_start(service) {
        aft_entry(&service, "env", json!({"EXAMPLE": "1"}));
    }

    another_container_needs_a_start(service) {
        aft_entry(&service, "carry_containment", json!(true));
    }

    another_protocol_needs_a_start(service) {
        service.computer.edit(|document| {
            let entry = document["modules"][AFT_ID].as_object_mut().unwrap();
            // A module that never registers can't have these.
            entry.retain(|member, _| member == "program");
            entry.insert("protocol".into(), json!("none"));
        });
    }

    /// The same release at another place.
    another_place_of_the_program_needs_a_start(service) {
        let elsewhere = service.computer.root.join("ck-aft");
        std::fs::copy(program(&service.computer, AFT_ID), &elsewhere).unwrap();
        aft_entry(&service, "program", json!(elsewhere));
    }

    /// The same bytes, but another file than the process runs.
    a_replaced_program_file_needs_a_start(service) {
        let path = program(&service.computer, AFT_ID);
        put(&path, &std::fs::read(&path).unwrap());
    }

    /// A start under the approval gets no launch nonce, so this module would
    /// lose something it uses.
    a_module_that_uses_its_launch_nonce_needs_a_start(service) {
        let nonce = service.handle.spawn_launch_nonce_for(AFT_ID).unwrap();
        assert!(matches!(
            service.handle.attest_spawned_consumer(AFT_ID, &nonce),
            crate::supervise::NonceAttestation::Spawn(_)
        ));
    }

    /// The process still has the old value and reads the new one only at its
    /// next start.
    a_setting_that_is_read_at_the_start_needs_a_start(service) {
        service
            .computer
            .write_settings(AFT_ID, r#"{"asks": "sometimes", "folder": "there"}"#);
    }

    /// Also when the process was told the new value in the meantime.
    a_setting_that_waits_for_a_start_needs_one(service) {
        service
            .computer
            .write_settings(AFT_ID, r#"{"asks": "sometimes", "folder": "there"}"#);
        service.read_settings();
    }
}

fn write_proxy(service: &Service, address: &str) {
    let path = service.computer.settings_path("daemon");
    std::fs::write(path, json!({"proxy": {"address": address}}).to_string()).unwrap();
}

/// Setup can fill in the company's proxy and turn the protection on in one
/// step. No running process has that proxy, so none keeps running.
#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_that_comes_with_the_approval_needs_a_start_of_every_module() {
    let service = service!(a_proxy_that_comes_with_the_approval_needs_a_start_of_every_module)
        .start_all()
        .await;
    write_proxy(&service, "http://proxy.example:8080");
    service.turn_on().await;
    service.assert_replaced(&RUNNING);
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_got_the_same_proxy_at_its_start_keeps_running() {
    let service = service!(a_process_that_got_the_same_proxy_at_its_start_keeps_running);
    write_proxy(&service, "http://proxy.example:8080");
    let service = service.start_all().await;
    service.turn_on().await;
    service.assert_replaced(&[]);
    service.stop().await;
}

/// The service can't say how this process was started: its predecessor didn't
/// hand that over.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_start_needs_a_start() {
    let service = service!(an_unknown_start_needs_a_start).start_all().await;
    let spawn = service.handle.registration_for_test(AFT_ID).unwrap();
    spawn.forget_start_for_test();
    assert!(service.turn_on().await);
    service.assert_replaced(&[AFT_ID]);
    service.stop().await;
}

/// After an in-place upgrade the module reads its settings again. What it was
/// given at its start is what its first service says.
#[tokio::test(flavor = "multi_thread")]
async fn a_setting_changed_before_an_upgrade_needs_a_start() {
    let service = service!(a_setting_changed_before_an_upgrade_needs_a_start)
        .start_all()
        .await;
    // The other module never had settings.
    for (id, first) in [(AFT_ID, Some([7; 32])), (CHAT, None)] {
        let spawn = service.handle.registration_for_test(id).unwrap();
        spawn.hand_over_settings_for_test(first);
    }
    assert!(service.turn_on().await);
    service.assert_replaced(&[AFT_ID]);
    service.stop().await;
}

/// Somebody starts another program in the module's place and puts the genuine
/// file back before the approval, so that everything on the disk is right.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_was_swapped_in_and_put_back_is_replaced() {
    let mut service = service!(a_program_that_was_swapped_in_and_put_back_is_replaced);
    let path = program(&service.computer, AFT_ID);
    let genuine = path.with_file_name("genuine");
    std::fs::rename(&path, &genuine).unwrap();
    put(&path, &another_program());
    for id in RUNNING {
        service.start(id).await;
    }
    for id in [CHAT, HARNESSES] {
        service.wait_for_proof(id).await;
    }
    std::fs::rename(&genuine, &path).unwrap();
    assert!(
        !service.turn_on().await,
        "nobody turns it on without a question then"
    );
    service.assert_replaced(&[AFT_ID]);
    service.stop().await;
}

/// The program is replaced between the look at the plan and its approval.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_is_replaced_right_after_the_approval_is_not_kept() {
    let service = service!(a_program_that_is_replaced_right_after_the_approval_is_not_kept)
        .start_all()
        .await;
    let path = program(&service.computer, AFT_ID);
    let owner = service.owner.clone();
    service
        .apply(PlanKind::Stamp, move || {
            owner.set_publication_hook(move || put(&path, &another_program()));
        })
        .await;
    let status = service.running[AFT_ID].module.status().unwrap();
    assert!(!status.process_alive, "the new file isn't approved");
    for id in [CHAT, HARNESSES] {
        let status = service.running[id].module.status().unwrap();
        assert_eq!(status.pid, Some(service.running[id].pid));
    }
    service.stop().await;
}

/// The process that was proven at its start becomes another program without a
/// new process number. Everything on the disk stays right.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_became_another_program_is_replaced() {
    let service = service!(a_process_that_became_another_program_is_replaced);
    let go = service.computer.root.join("go");
    aft_entry(&service, "args", json!(["wait-exec", go]));
    let service = service.start_all().await;
    let pid = service.running[AFT_ID].pid;
    let runs = || {
        let process = subc_os::Process::open(pid).unwrap().unwrap();
        process.observe().and_then(|seen| seen.executable)
    };
    let before = runs();
    assert!(before.is_some());
    std::fs::write(&go, []).unwrap();
    until(|| runs().is_some_and(|now| Some(now) != before)).await;
    // The next start waits again, and so runs the approved program.
    std::fs::remove_file(go).unwrap();

    service.turn_on().await;
    service.assert_replaced(&[AFT_ID]);
    service.stop().await;
}

/// Linux doesn't show the program of a process that hides its memory, as the
/// credential vault does. Its proven start is compared with the approved file,
/// and nothing else can tell the two apart.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_process_is_kept_only_for_the_file_that_it_was_started_from() {
    let service = service!(a_hidden_process_is_kept_only_for_the_file_that_it_was_started_from);
    let path = |name: &str| service.computer.root.join(name);
    let go = path("go");
    let modules = [AFT_ID, CHAT];
    service.computer.edit(|document| {
        for id in modules {
            let args = json!(["hide-sleep", go, path(id)]);
            document["modules"][id]["args"] = args;
        }
    });
    let service = service.start_all().await;
    std::fs::write(&go, []).unwrap();
    until(|| {
        modules
            .iter()
            .all(|id| service.computer.root.join(id).is_file())
    })
    .await;
    for id in modules {
        let pid = service.running[id].pid;
        // Depending on the system, reading it is refused or it isn't listed.
        assert!(
            std::fs::File::open(format!("/proc/{pid}/exe")).is_err(),
            "{id} must be hidden"
        );
    }
    // The next start waits before it hides, so the service can look at it.
    std::fs::remove_file(service.computer.root.join("go")).unwrap();
    let genuine = program(&service.computer, AFT_ID);
    put(&genuine, &another_program());

    service.turn_on().await;
    for (id, kept) in [(AFT_ID, false), (CHAT, true)] {
        let running = &service.running[id];
        let status = running.module.status().unwrap();
        assert_eq!(status.pid == Some(running.pid), kept, "{id}");
    }
    service.stop().await;
}

/// The first approval also named another file of the program. The process was
/// checked against that approval, and the next one is a different one.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_from_another_approval_is_replaced() {
    let service = service!(a_process_from_another_approval_is_replaced);
    let extra = service.computer.root.join("extra");
    std::fs::write(&extra, "more code").unwrap();
    aft_entry(&service, "program_files", json!([extra]));
    let mut service = service.start_all().await;
    service.turn_on().await;
    service.assert_replaced(&[AFT_ID]);
    service.register_again(AFT_ID).await;

    service.apply(PlanKind::Unstamp, || {}).await;
    service.computer.edit(|document| {
        let entry = document["modules"][AFT_ID].as_object_mut().unwrap();
        entry.remove("program_files").unwrap();
    });
    service.turn_on().await;
    service.assert_replaced(&[AFT_ID]);
    service.stop().await;
}

/// The store was damaged while the modules ran, and protection goes off and on
/// again before the service has finished leaving that state. It admits no start
/// then, and so keeps no process, as with an approval that ends the recovery
/// directly.
#[tokio::test(flavor = "multi_thread")]
async fn no_process_is_kept_while_the_store_recovers() {
    let service = service!(no_process_is_kept_while_the_store_recovers)
        .start_all()
        .await;
    service.turn_on().await;
    service.assert_replaced(&[]);
    let store = service.computer.root.join("store");
    std::fs::write(store.join(crate::config_store::STORE_FILE), b"damaged").unwrap();
    assert!(service.owner.check_recovery().unwrap());

    service.approve(PlanKind::Unstamp, || {}).await;
    {
        let state = service.owner.lock().unwrap();
        assert_eq!(state.store.loaded_status().state, StoreState::Unstamped);
        assert!(state.recovery_exit_hold);
    }
    let (_, generation) = service.approve(PlanKind::Stamp, || {}).await;
    service.reconcile(generation).await;
    service.assert_replaced(&RUNNING);
    service.stop().await;
}

/// What an approval found out about the running processes ends with it, also
/// when protection goes off before the modules were looked at.
#[tokio::test(flavor = "multi_thread")]
async fn turning_it_off_ends_what_the_approval_found_out() {
    let service = service!(turning_it_off_ends_what_the_approval_found_out)
        .start_all()
        .await;
    let vouched = || {
        RUNNING.map(|id| {
            let connection = service.running[id].connection;
            let spawn = service.handle.registration_spawn(connection).unwrap();
            let process = crate::config_gate::runtime::take_over::RunningProcess {
                module: id.to_owned(),
                connection,
                authority: spawn.authority.clone(),
                checked_before: false,
                handed_over: None,
            };
            service.owner.judged_running(&process).unwrap()
        })
    };
    service.approve(PlanKind::Stamp, || {}).await;
    assert_eq!(vouched(), [true; 3]);
    let (_, generation) = service.approve(PlanKind::Unstamp, || {}).await;
    assert_eq!(vouched(), [false; 3]);
    service.reconcile(generation).await;
    for running in service.running.values() {
        assert_eq!(running.module.status().unwrap().pid, Some(running.pid));
    }
    service.stop().await;
}

/// A nonce that an earlier service handed over names its module only until
/// protection goes on. A process that is kept doesn't keep it.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_process_loses_the_nonce_from_an_earlier_service() {
    let service = service!(a_kept_process_loses_the_nonce_from_an_earlier_service)
        .start_all()
        .await;
    let names = |id: &str| {
        let answer = service.handle.attest_spawned_consumer(id, id);
        matches!(answer, crate::supervise::NonceAttestation::Spawn(_))
    };
    for id in [AFT_ID, CHAT] {
        let spawn = service.handle.registration_for_test(id).unwrap();
        // Each module's own id serves as its nonce here.
        spawn.hand_over_nonce_for_test(id);
    }
    assert!(names(CHAT), "the nonce counts while protection is off");

    service.turn_on().await;
    service.assert_replaced(&[CHAT]);
    assert!(!names(AFT_ID));
    service.stop().await;
}

/// A difference in a setting that a running module can take is delivered to
/// it, like any change while the protection is on.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_setting_reaches_the_process_that_keeps_running() {
    let service = service!(a_live_setting_reaches_the_process_that_keeps_running)
        .start_all()
        .await;
    service
        .computer
        .write_settings(AFT_ID, r#"{"asks": "sometimes", "lines": 50}"#);
    service.turn_on().await;
    service.assert_replaced(&[]);

    let connection = service.running[AFT_ID].connection;
    let pending = service.read_settings().pending.unwrap();
    assert_eq!(pending.effective["lines"], 50);
    let taken = ConfigAppliedRequest::new(
        pending.generation,
        pending.attempt.unwrap(),
        ConfigApplyResult::Ack,
        vec![],
    );
    let disposition = service.owner.module_applied(connection, AFT_ID, taken);
    assert_eq!(disposition.unwrap(), delivery::AppliedDisposition::Active);
    service.stop().await;
}

/// The exit of a process that hadn't taken its settings yet is recorded before
/// the module starts again. The running service does that beside the supervisor.
async fn record_exits(service: &Service) {
    for exited in service.owner.delivery_exits().unwrap() {
        assert!(service.handler.record_config_exit_for_test(exited).await);
    }
}

/// Afterwards the process is a normal child: its next start is compared with
/// the approval, whether it crashed or somebody replaced its program.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_kept_running_starts_again_only_as_approved() {
    let service = service!(a_process_that_kept_running_starts_again_only_as_approved)
        .start_all()
        .await;
    service.turn_on().await;
    service.assert_replaced(&[]);

    let chat = &service.running[CHAT];
    kill(chat.pid);
    let started_again = async {
        loop {
            record_exits(&service).await;
            let status = chat.module.status().unwrap();
            if status.process_alive && status.pid.is_some_and(|pid| pid != chat.pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(20), started_again).await;
    assert!(
        result.is_ok(),
        "the module didn't start again: {:?}; {:?}; put off: {:?}",
        chat.module.status(),
        chat.module.terminal_history(),
        service.owner.put_off_reasons_for_test()
    );
    let spawn = service.handle.registration_for_test(CHAT).unwrap();
    assert!(spawn.has_program_binding());
    assert!(!chat.module.status().unwrap().legacy_registration_spawn);

    let aft = &service.running[AFT_ID];
    let spawn = service.handle.registration_spawn(aft.connection).unwrap();
    put(&program(&service.computer, AFT_ID), &another_program());
    // The process still runs what was approved.
    assert_eq!(spawn.check(), Ok(()));
    kill(aft.pid);
    let stopped = async {
        loop {
            record_exits(&service).await;
            let status = aft.module.status().unwrap();
            if !status.process_alive && status.state == ModuleState::Stopped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(20), stopped).await;
    assert!(
        result.is_ok(),
        "the module didn't stop: {:?}; {:?}; put off: {:?}",
        aft.module.status(),
        aft.module.terminal_history(),
        service.owner.put_off_reasons_for_test()
    );
    assert!(!spawn.authority.alive());
    assert!(service.owner.exit_is_held(AFT_ID));
    service.stop().await;
}

/// Off keeps every process. On again keeps those that a start would repeat,
/// and only those.
#[tokio::test(flavor = "multi_thread")]
async fn turning_it_off_and_on_again_asks_the_same_question() {
    let service = service!(turning_it_off_and_on_again_asks_the_same_question)
        .start_all()
        .await;
    service.turn_on().await;
    service.apply(PlanKind::Unstamp, || {}).await;
    for running in service.running.values() {
        assert_eq!(running.module.status().unwrap().pid, Some(running.pid));
    }
    assert!(!service.turn_on().await, "only a person turns it on again");
    service.assert_replaced(&[]);

    service.apply(PlanKind::Unstamp, || {}).await;
    aft_entry(&service, "args", json!(["sleep"]));
    // The same bytes, but the running process was started from another file.
    let path = program(&service.computer, CHAT);
    put(&path, &std::fs::read(&path).unwrap());
    service.turn_on().await;
    service.assert_replaced(&[AFT_ID, CHAT]);
    service.stop().await;
}

/// What an in-place upgrade of the service hands over about such a process is
/// what it hands over about any process under an approval.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_carries_the_process_under_its_approval() {
    let service = service!(an_upgrade_carries_the_process_under_its_approval)
        .start_all()
        .await;
    service.turn_on().await;
    let upgrade = service.begin_upgrade().await;
    let selected = upgrade.select().await.unwrap();
    for id in RUNNING {
        let carried = &selected.carried[id];
        assert_eq!(carried.pid, service.running[id].pid);
        assert!(carried.store_gated && carried.admission_base_digest.is_some());
        assert!(carried.start_digest.is_some());
        // Only this module has settings.
        assert_eq!(carried.first_settings_digest.is_some(), id == AFT_ID);
        assert_eq!(carried.launch_nonce_sha256, None);
    }
    drop(upgrade);
    service.stop().await;
}

/// The next service can't know that the module uses its nonce, so it isn't told
/// how the process was started, and replaces it when protection goes on.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_does_not_vouch_for_a_module_that_uses_its_nonce() {
    let service = service!(an_upgrade_does_not_vouch_for_a_module_that_uses_its_nonce)
        .start_all()
        .await;
    let nonce = service.handle.spawn_launch_nonce_for(AFT_ID).unwrap();
    assert!(matches!(
        service.handle.attest_spawned_consumer(AFT_ID, &nonce),
        crate::supervise::NonceAttestation::Spawn(_)
    ));
    let upgrade = service.begin_upgrade().await;
    let selected = upgrade.select().await.unwrap();
    for id in RUNNING {
        let start = selected.carried[id].start_digest;
        assert_eq!(start.is_some(), id != AFT_ID, "{id}");
    }
    drop(upgrade);
    service.stop().await;
}
