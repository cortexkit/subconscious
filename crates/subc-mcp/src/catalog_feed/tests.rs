//! These tests run on tokio's paused clock. Everything they talk to lives in
//! this process, so an hour without work passes at once.

use super::*;
use rmcp::{
    model::{ClientConfig, TaskStatus, TASKS_EXTENSION_ID},
    service::{MaybeSendFuture, NotificationContext as HostContext, RunningService},
    ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient,
};
use settings::{compose_gateway_config, parse_managed_config};
use std::sync::atomic::AtomicUsize;
use tokio::io::DuplexStream;

mod host_tool_baseline;
mod restart_wait;

const HOUR: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
struct ServiceState {
    generation: u64,
    modules: Vec<CatalogEntry>,
    /// What the service says about whether all modules are listed.
    complete: Option<bool>,
    refuses_watch: bool,
    /// How many `route.open` requests get no answer.
    unanswered_opens: usize,
    /// How long a module takes to accept a route.
    slow_modules: HashMap<String, Duration>,
    /// Whether the module closes the next route as soon as it is open.
    closes_next_route: bool,
    /// Whether it leaves everything unread from the next frame on.
    reads_nothing: bool,
    lists: Vec<time::Instant>,
    watches: usize,
    opens: usize,
    cancels: usize,
    watchers: Vec<(u64, mpsc::UnboundedSender<SubcFrame>)>,
    next_channel: u16,
    /// Whether the modules want every conversation on a route of its own.
    binds_conversations: bool,
    /// The tool calls with their channels, and the routes the gateway closed.
    calls: Vec<(u16, serde_json::Value)>,
    closed: Vec<u16>,
    /// The kinds of answers that the modules' questions got.
    answers: Vec<FrameType>,
    /// The latest tool call, and what sends frames on its connection.
    last_call: Option<(SubcFrame, mpsc::UnboundedSender<SubcFrame>)>,
}

/// The service end of a relay connection. It keeps its catalog and its counts
/// when a connection ends, so a test can connect again.
#[derive(Clone, Default)]
struct FakeService(Arc<StdMutex<ServiceState>>);

impl FakeService {
    fn with_tools(tools: &[(&str, &str)]) -> Self {
        let service = Self::default();
        service.state().next_channel = 10;
        service.change(tools);
        service
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ServiceState> {
        self.0.lock().unwrap()
    }

    fn lists(&self) -> usize {
        self.state().lists.len()
    }

    /// Every request about the catalog, whether for the list or the watch.
    fn catalog_requests(&self) -> usize {
        let state = self.state();
        state.lists.len() + state.watches
    }

    /// Replaces the catalog with one tool per `(module, tool)`.
    fn change(&self, tools: &[(&str, &str)]) {
        self.change_with_offline(tools, None);
    }

    fn change_with_offline(
        &self,
        tools: &[(&str, &str)],
        offline: Option<(&str, subc_control::CatalogState)>,
    ) {
        let mut state = self.state();
        let provides = state
            .binds_conversations
            .then(|| MCP_CONVERSATION_BINDING_CAPABILITY.to_owned());
        state.modules = tools
            .iter()
            .map(|(module_id, tool)| {
                let mut entry = CatalogEntry::new(
                    *module_id,
                    vec![ProviderRole::ToolProvider {
                        tools: vec![ManifestTool {
                            name: (*tool).to_owned(),
                            description: None,
                            execution_mode: ExecutionMode::Pure,
                            schema: serde_json::json!({ "type": "object" }),
                        }],
                        identity_scope: vec![],
                        concurrency: subc_protocol::manifest::Concurrency::Serial,
                        emits_push: false,
                        sub_supervises: false,
                    }],
                    vec![],
                );
                entry.capabilities = Some(subc_protocol::manifest::CapabilityDeclarations {
                    provides: provides.iter().cloned().collect(),
                    requires: vec![],
                    must_never_reach: vec![],
                });
                entry
            })
            .collect();
        if let Some((id, phase)) = offline {
            let mut entry = CatalogEntry::new(id, vec![], vec![]);
            entry.state = Some(phase);
            state.modules.push(entry);
        }
        Self::publish_catalog_change(&mut state);
    }

    fn publish_catalog_change(state: &mut ServiceState) {
        state.generation += 1;
        let generation = state.generation;
        state
            .watchers
            .retain(|(corr, tx)| tx.send(watch_event(*corr, generation)).is_ok());
    }

    /// Serves a new connection and returns the gateway's end of it. Dropping
    /// the returned guard closes it.
    fn connect(&self) -> (DuplexStream, ConnectionGuard) {
        let (gateway, service) = tokio_io::duplex(1 << 20);
        let (mut read_half, mut write_half) = tokio_io::split(service);
        let (tx, mut rx) = mpsc::unbounded_channel::<SubcFrame>();
        let state = self.clone();
        let task = tokio::spawn(async move {
            let read = async {
                while let Ok(Some(frame)) = read_frame(&mut read_half).await {
                    if state.state().reads_nothing {
                        std::future::pending::<()>().await;
                    }
                    state.answer(frame, &tx);
                }
            };
            let write = async {
                while let Some(frame) = rx.recv().await {
                    write_frame(&mut write_half, &frame).await.unwrap();
                    write_half.flush().await.unwrap();
                }
            };
            tokio::join!(read, write);
        });
        (gateway, ConnectionGuard(task))
    }

    fn answer(&self, frame: SubcFrame, tx: &mpsc::UnboundedSender<SubcFrame>) {
        let corr = frame.header.corr;
        let mut state = self.state();
        if frame.header.ty == FrameType::Cancel && frame.header.channel == 0 {
            state.cancels += 1;
            state.watchers.retain(|(watcher, _)| *watcher != corr);
            return;
        }
        if frame.header.ty == FrameType::Ping {
            let _ = tx.send(control_frame(FrameType::Pong, corr, Vec::new()));
            return;
        }
        if frame.header.ty == FrameType::Goodbye {
            state.closed.push(frame.header.channel);
        }
        if frame.header.channel != 0
            && matches!(frame.header.ty, FrameType::Response | FrameType::Error)
        {
            state.answers.push(frame.header.ty);
        }
        if frame.header.ty != FrameType::Request {
            return;
        }
        let request: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
        if frame.header.channel != 0 {
            let reply = if request["method"] == "session.resolve" {
                serde_json::json!({ "session": request["params"]["tool_use_id"] })
            } else {
                let asks = request["arguments"]["asks"] == true;
                let stays_open = asks || request["arguments"]["stays_open"] == true;
                if asks {
                    let _ = tx.send(question(&frame, "approve"));
                    let ending = match request["arguments"]["and_then"].as_str() {
                        Some("answers") => {
                            let result = br#"{"content":[]}"#.to_vec();
                            Some(about_call(FrameType::Response, &frame, corr, result))
                        }
                        Some("leaves") => {
                            Some(about_call(FrameType::Goodbye, &frame, 0, Vec::new()))
                        }
                        _ => None,
                    };
                    if let Some(ending) = ending {
                        let _ = tx.send(ending);
                    }
                }
                state.last_call = Some((frame.clone(), tx.clone()));
                state.calls.push((frame.header.channel, request.clone()));
                if stays_open {
                    return;
                }
                serde_json::json!({ "content": [] })
            };
            let reply = build_frame(
                FrameType::Response,
                data_flags(),
                frame.header.channel,
                frame.header.epoch,
                corr,
                serde_json::to_vec(&reply).unwrap(),
            );
            let _ = tx.send(reply.unwrap());
            return;
        }
        let reply = match request["op"].as_str().unwrap() {
            "catalog.list" => {
                state.lists.push(time::Instant::now());
                let list = CatalogListReply::new(state.generation, state.modules.clone(), vec![])
                    .with_catalog_complete(state.complete);
                let body = serde_json::to_vec(&list).unwrap();
                control_frame(FrameType::Response, corr, body)
            }
            "catalog.watch" => {
                state.watches += 1;
                if state.refuses_watch {
                    let body = serde_json::to_vec(&ErrorBody {
                        code: "unknown_control_op".to_owned(),
                        message: "unknown control operation".to_owned(),
                        detail: None,
                    })
                    .unwrap();
                    control_frame(FrameType::Error, corr, body)
                } else {
                    state.watchers.push((corr, tx.clone()));
                    watch_event(corr, state.generation)
                }
            }
            "route.open" => {
                state.opens += 1;
                if state.unanswered_opens > 0 {
                    state.unanswered_opens -= 1;
                    return;
                }
                state.next_channel += 1;
                let body = serde_json::to_vec(&ClientControlResponse::RouteOpen {
                    request_window: None,
                    watch_window: None,
                    route_channel: state.next_channel,
                    route_epoch: 1,
                })
                .unwrap();
                let opened = control_frame(FrameType::Response, corr, body);
                let module_id = request["target"]["module_id"].as_str().unwrap();
                if let Some(delay) = state.slow_modules.get(module_id).copied() {
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        time::sleep(delay).await;
                        let _ = tx.send(opened);
                    });
                    return;
                }
                let _ = tx.send(opened);
                if std::mem::take(&mut state.closes_next_route) {
                    let channel = state.next_channel;
                    let goodbye =
                        build_frame(FrameType::Goodbye, data_flags(), channel, 1, 0, Vec::new());
                    let _ = tx.send(goodbye.unwrap());
                }
                return;
            }
            op => panic!("unexpected control request {op}"),
        };
        let _ = tx.send(reply);
    }
}

/// A frame that a module sends on the route of `call`.
fn about_call(ty: FrameType, call: &SubcFrame, corr: u64, body: Vec<u8>) -> SubcFrame {
    let (channel, epoch) = (call.header.channel, call.header.epoch);
    build_frame(ty, data_flags(), channel, epoch, corr, body).unwrap()
}

struct ConnectionGuard(JoinHandle<()>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn control_frame(ty: FrameType, corr: u64, body: Vec<u8>) -> SubcFrame {
    build_frame(ty, control_flags(), 0, 0, corr, body).unwrap()
}

/// What a module asks the person about its `call`. All questions about one call
/// have the same number, as a module may use a number again once its question
/// is over.
fn question(call: &SubcFrame, message: &str) -> SubcFrame {
    let question = serde_json::json!({
        "method": "elicitation/create",
        "params": {
            "message": message,
            "requestedSchema": { "type": "object", "properties": {} },
        },
        "in_reply_to": call.header.corr,
    });
    let body = serde_json::to_vec(&question).unwrap();
    about_call(FrameType::Request, call, call.header.corr, body)
}

fn watch_event(corr: u64, generation: u64) -> SubcFrame {
    let body = serde_json::to_vec(&CatalogWatchResponse::new(generation)).unwrap();
    control_frame(FrameType::StreamData, corr, body)
}

fn start_connection(
    stream: DuplexStream,
    events: broadcast::Sender<SubcEvent>,
) -> Arc<SubcConnection> {
    let (read_half, write_half) = tokio_io::split(stream);
    SubcConnection::start_on(read_half, write_half, DaemonLink::default(), events, None).0
}

fn connect(service: &FakeService) -> (SubcClient, ConnectionGuard) {
    let (stream, guard) = service.connect();
    let (events, _) = broadcast::channel(SUBC_EVENT_BUFFER);
    let connection = start_connection(stream, events.clone());
    (SubcClient::with_connection(connection, events), guard)
}

/// What the relay's reconnect does once the service is back.
fn reconnect(subc: &SubcClient, service: &FakeService) -> ConnectionGuard {
    let (stream, guard) = service.connect();
    let connection = start_connection(stream, subc.events.clone());
    subc.current.send_replace(connection);
    guard
}

#[derive(Clone, Default)]
struct Host {
    tool_changes: Arc<AtomicUsize>,
    capabilities: ClientCapabilities,
}

impl ClientHandler for Host {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            self.capabilities.clone(),
            Implementation::new("test-host", "0"),
        )
    }

    fn on_tool_list_changed(
        &self,
        _context: HostContext<RoleClient>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.tool_changes.fetch_add(1, Ordering::SeqCst);
        std::future::ready(())
    }
}

/// An MCP host with its session, as `handle_shim_connection` serves it after
/// the handshake.
struct HostSession {
    host: Host,
    client: RunningService<RoleClient, Host>,
}

impl HostSession {
    async fn open(subc: &SubcClient, config: &str) -> Self {
        Self::open_for(subc, config, None).await
    }

    /// A session of the app that `launch`, an instance token, started.
    async fn open_for(subc: &SubcClient, config: &str, launch: Option<&str>) -> Self {
        let lifecycle = ClientLifecycleMode::Initialize;
        Self::open_as(subc, config, launch, Host::default(), lifecycle).await
    }

    /// A session of an app on MCP 2026-07-28 that `launch` started. It can be
    /// asked questions and, if it `takes_tasks`, gets long calls as tasks.
    async fn open_2026(subc: &SubcClient, launch: &str, takes_tasks: bool) -> Self {
        let mut host = Host::default();
        host.capabilities.elicitation = Some(Default::default());
        if takes_tasks {
            let tasks = serde_json::json!({ TASKS_EXTENSION_ID: {} });
            host.capabilities.extensions = Some(serde_json::from_value(tasks).unwrap());
        }
        let lifecycle = ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        };
        Self::open_as(subc, "{}", Some(launch), host, lifecycle).await
    }

    async fn open_as(
        subc: &SubcClient,
        config: &str,
        launch: Option<&str>,
        host: Host,
        lifecycle: ClientLifecycleMode,
    ) -> Self {
        let config = parse_managed_config(config, Path::new("test.jsonc")).unwrap();
        let (effective, _) = compose_gateway_config(Some(config), None, DEFAULT_HARNESS);
        Self::open_configured(subc, effective, DEFAULT_HARNESS, launch, host, lifecycle).await
    }

    async fn open_configured(
        subc: &SubcClient,
        effective: GatewayConfig,
        harness: &str,
        launch: Option<&str>,
        host: Host,
        lifecycle: ClientLifecycleMode,
    ) -> Self {
        let hello = ShimHello {
            schema: SHIM_SCHEMA_VERSION,
            operation: ShimOperation::SettingsGet,
            project_root: env::temp_dir(),
            harness: harness.to_owned(),
            shim_session_id: generated_id("shim").unwrap(),
            instance_token: launch.map(str::to_owned),
        };
        let config = ConfigSnapshot {
            project_id: None,
            effective,
        };
        let attached = attach_session(subc, &hello, config).await.unwrap();
        let identity = attached.state.identity.clone();
        let relay_session = attached.relay_session;
        let routes: Arc<dyn PromptRouteClient> = Arc::new(SubcPromptRouteClient::new(
            subc.clone(),
            identity.clone(),
            Arc::clone(&relay_session),
        ));
        let conversation = Arc::new(ConversationRouter::new(
            subc.clone(),
            identity,
            Arc::clone(&relay_session),
            hello.instance_token,
            Arc::clone(&routes),
        ));
        let (shutdown_tx, shutdown) = watch::channel(false);
        let handler = SubcMcpServer::new(
            subc.clone(),
            attached.state,
            relay_session,
            Arc::new(AtomicBool::new(false)),
            shutdown,
            Arc::new(Mutex::new(())),
            None,
            Arc::new(RouteBackend::new(routes)),
            conversation,
        );
        let (gateway_end, host_end) = tokio_io::duplex(1 << 20);
        let (read_half, write_half) = tokio_io::split(gateway_end);
        tokio::spawn(async move {
            let transport = AsyncRwTransport::<RoleServer, _, _>::new_server(read_half, write_half);
            let _ = serve_mcp_server(handler, transport).await;
            let _ = shutdown_tx.send(true);
        });
        let client = host
            .clone()
            .serve_with_lifecycle(host_end, lifecycle)
            .await
            .unwrap();
        settle().await;
        Self { host, client }
    }

    async fn tools(&self) -> Vec<String> {
        let mut names = self
            .client
            .peer()
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    /// Calls `tool` as the tool use `tool_use_id`, and waits for the answer
    /// unless the call `stays_open`.
    async fn call(&self, tool: &'static str, tool_use_id: &str, stays_open: bool) {
        let object =
            |value: serde_json::Value| serde_json::from_value::<JsonObject>(value).unwrap();
        let mut call = CallToolRequestParams::new(tool)
            .with_arguments(object(serde_json::json!({ "stays_open": stays_open })));
        call.meta = Some(
            object(serde_json::json!({ CLAUDE_CODE_TOOL_USE_ID_META_KEY: tool_use_id })).into(),
        );
        let peer = self.client.peer().clone();
        let answer = tokio::spawn(async move { peer.call_tool_once(call).await });
        if stays_open {
            settle().await;
            assert!(!answer.is_finished());
        } else {
            answer.await.unwrap().unwrap();
        }
    }

    /// Calls `tool`, whose module asks the person something before it answers.
    async fn call_that_asks(&self, tool: &'static str) -> CallToolResponse {
        self.call_that_asks_and(tool, "waits").await.unwrap()
    }

    /// Calls `tool`, whose module asks the person something `and_then` at once
    /// "answers" the call or "leaves".
    async fn call_that_asks_and(
        &self,
        tool: &'static str,
        and_then: &str,
    ) -> std::result::Result<CallToolResponse, ServiceError> {
        let arguments = serde_json::json!({ "asks": true, "and_then": and_then });
        let arguments = serde_json::from_value(arguments).unwrap();
        let call = CallToolRequestParams::new(tool).with_arguments(arguments);
        self.client.peer().call_tool_once(call).await
    }

    /// What the app sends once the person has answered: the call of `tool`
    /// again, with the answer to what `asked` holds.
    async fn answer(
        &self,
        tool: &'static str,
        asked: &InputRequiredResult,
    ) -> std::result::Result<CallToolResponse, ServiceError> {
        let mut call = CallToolRequestParams::new(tool);
        call.request_state = asked.request_state.clone();
        call.input_responses = asked.input_requests.as_ref().map(|requests| {
            let accept = serde_json::json!({ "action": "accept", "content": {} });
            let answers = requests.keys().map(|key| (key.clone(), accept.clone()));
            answers.collect()
        });
        let answered = self.client.peer().call_tool_once(call);
        time::timeout(HOUR, answered)
            .await
            .expect("the gateway says what became of the answer")
    }

    fn tool_changes(&self) -> usize {
        self.host.tool_changes.load(Ordering::SeqCst)
    }

    async fn close(self) {
        self.client.cancel().await.unwrap();
        settle().await;
    }
}

/// Time for work that is under way, well below every interval of the feed.
async fn settle() {
    time::sleep(Duration::from_millis(50)).await;
}

/// The longest a host waited for a change when the catalog was polled.
async fn former_poll_interval() {
    time::sleep(Duration::from_millis(500)).await;
}

#[tokio::test(start_paused = true)]
async fn a_follow_up_as_the_first_inline_call_does_not_send_a_new_call() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open_2026(&subc, "launch", false).await;
    let mut call = CallToolRequestParams::new("notes_read");
    call.request_state = Some("a-held-call-on-a-different-session".into());
    assert!(session.client.peer().call_tool_once(call).await.is_err());
    assert!(service.state().calls.is_empty());
}

#[tokio::test(start_paused = true)]
async fn zero_shim_time_admits_a_ready_call_but_does_not_wait_for_a_connection() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    let mut call = CallToolRequestParams::new("aft_read");
    call.meta = Some(
        JsonObject::from_iter([(crate::restart_wait::SHIM_WAIT_META_KEY.into(), 0.into())]).into(),
    );
    let peer = session.client.peer();
    peer.call_tool_once(call.clone()).await.unwrap();
    assert_eq!(service.state().calls.len(), 1);

    drop(connection);
    settle().await;
    let result = time::timeout(Duration::from_millis(50), peer.call_tool_once(call)).await;
    let Ok(Err(ServiceError::McpError(error))) = result else {
        panic!("a zero budget must not wait to reconnect, got {result:?}");
    };
    assert_eq!(error.data.unwrap()["send_outcome"], "not_sent");
    assert_eq!(service.state().calls.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_quiet_session_asks_for_nothing_and_still_hears_of_a_change() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    assert_eq!(session.tools().await, ["aft_read"]);

    let before = service.catalog_requests();
    time::sleep(HOUR).await;
    assert_eq!(service.catalog_requests(), before);
    assert_eq!(service.state().watches, 1);

    service.change(&[("aft", "read"), ("mc", "note")]);
    settle().await;
    assert_eq!(session.tool_changes(), 1);
    assert_eq!(session.tools().await, ["aft_read", "mc_note"]);
    assert_eq!(service.catalog_requests(), before + 1);
}

#[tokio::test(start_paused = true)]
async fn without_a_session_nothing_is_asked_and_the_next_one_starts_fresh() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    time::sleep(HOUR).await;
    assert_eq!(service.catalog_requests(), 0);

    let first = HostSession::open(&subc, "{}").await;
    let second = HostSession::open(&subc, "{}").await;
    first.close().await;
    assert_eq!(service.state().cancels, 0, "one session still needs it");
    service.change(&[("aft", "write")]);
    former_poll_interval().await;
    assert_eq!(second.tool_changes(), 1);

    second.close().await;
    assert_eq!(service.state().cancels, 1);
    assert!(service.state().watchers.is_empty());
    assert!(subc.catalog_feed.latest.borrow().is_none());
    let before = service.catalog_requests();
    service.change(&[("mc", "note")]);
    time::sleep(HOUR).await;
    assert_eq!(service.catalog_requests(), before);

    let next = HostSession::open(&subc, "{}").await;
    assert_eq!(next.tools().await, ["mc_note"]);
    service.change(&[("mc", "memory")]);
    former_poll_interval().await;
    assert_eq!(next.tools().await, ["mc_memory"]);
}

#[tokio::test(start_paused = true)]
async fn ten_changes_in_quick_succession_lead_to_at_most_two_fetches() {
    let names = (0..10)
        .map(|index| format!("module{index}"))
        .collect::<Vec<_>>();
    for between in [Duration::ZERO, Duration::from_millis(40)] {
        let service = FakeService::with_tools(&[("aft", "read")]);
        let (subc, _connection) = connect(&service);
        let session = HostSession::open(&subc, "{}").await;
        time::sleep(HOUR).await;

        let before = service.lists();
        for count in 1..=names.len() {
            let tools = names[..count]
                .iter()
                .map(|name| (name.as_str(), "run"))
                .collect::<Vec<_>>();
            service.change(&tools);
            time::sleep(between).await;
        }
        former_poll_interval().await;
        settle().await;
        assert_eq!(session.tools().await.len(), 10);
        let fetches = service.lists() - before;
        assert!((1..=2).contains(&fetches), "{fetches} fetches");
        time::sleep(HOUR).await;
        assert_eq!(service.lists() - before, fetches);
    }
}

#[tokio::test(start_paused = true)]
async fn a_change_while_the_connection_is_away_is_noticed_once_it_is_back() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;

    drop(connection);
    settle().await;
    let before = service.catalog_requests();
    // A restarted service may well arrive at the generation known from before.
    service.state().generation -= 1;
    service.change(&[("aft", "write")]);
    time::sleep(HOUR).await;
    assert_eq!(service.catalog_requests(), before);

    let _connection = reconnect(&subc, &service);
    settle().await;
    assert_eq!(session.tool_changes(), 1);
    assert_eq!(session.tools().await, ["aft_write"]);
    assert_eq!(
        service.catalog_requests(),
        before + 2,
        "one watch, one list"
    );

    service.change(&[("aft", "edit")]);
    former_poll_interval().await;
    assert_eq!(session.tools().await, ["aft_edit"]);
}

#[tokio::test(start_paused = true)]
async fn a_watch_that_ends_is_opened_again_with_growing_pauses() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    time::sleep(HOUR).await;
    let end_watch = || {
        for (corr, tx) in service.state().watchers.drain(..) {
            tx.send(control_frame(FrameType::StreamEnd, corr, Vec::new()))
                .unwrap();
        }
    };

    end_watch();
    settle().await;
    service.change(&[("aft", "write")]);
    former_poll_interval().await;
    assert_eq!(session.tools().await, ["aft_write"]);

    let watches = service.state().watches;
    let lists = service.lists();
    let started = time::Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        end_watch();
        time::sleep(Duration::from_millis(10)).await;
    }
    let reopened = service.state().watches - watches;
    assert!((5..=11).contains(&reopened), "{reopened} watches");
    assert_eq!(service.lists(), lists, "the catalog didn't change");
}

#[tokio::test(start_paused = true)]
async fn a_service_without_the_watch_is_polled_every_two_seconds_during_a_session() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    service.state().refuses_watch = true;
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;

    let before = service.lists();
    time::sleep(Duration::from_secs(600)).await;
    let polled = service.state().lists[before..].to_vec();
    assert!((295..=300).contains(&polled.len()), "{}", polled.len());
    for pair in polled.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_secs(2));
    }
    assert!(service.state().watches <= 11);

    service.change(&[("aft", "write")]);
    time::sleep(Duration::from_secs(2)).await;
    settle().await;
    assert_eq!(session.tool_changes(), 1);
    assert_eq!(session.tools().await, ["aft_write"]);

    drop(connection);
    let _connection = reconnect(&subc, &service);
    service.change(&[("aft", "edit")]);
    settle().await;
    assert_eq!(session.tools().await, ["aft_edit"]);

    session.close().await;
    let before = service.catalog_requests();
    time::sleep(HOUR).await;
    assert_eq!(service.catalog_requests(), before);
}

#[tokio::test(start_paused = true)]
async fn sessions_with_different_rights_filter_the_same_fetched_catalog() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    let open = HostSession::open(&subc, "{}").await;
    let restricted = HostSession::open(
        &subc,
        r#"{"providers": {
            "mc": { "enabled": false },
            "bee": { "tools": { "overrides": { "sting": { "enabled": false } } } }
        }}"#,
    )
    .await;
    time::sleep(HOUR).await;

    let before = service.lists();
    service.change(&[("aft", "read"), ("aft2", "write"), ("mc", "note")]);
    settle().await;
    assert_eq!(service.lists(), before + 1);
    assert_eq!(open.tools().await, ["aft2_write", "aft_read", "mc_note"]);
    assert_eq!(restricted.tools().await, ["aft2_write", "aft_read"]);
    assert_eq!((open.tool_changes(), restricted.tool_changes()), (1, 1));

    time::sleep(HOUR).await;
    service.change(&[("aft", "read"), ("bee", "sting")]);
    settle().await;
    assert_eq!(service.lists(), before + 2);
    assert_eq!(open.tools().await, ["aft_read", "bee_sting"]);
    assert_eq!(restricted.tools().await, ["aft_read"]);
}

#[tokio::test(start_paused = true)]
async fn a_session_that_could_not_take_a_catalog_tries_again() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    time::sleep(HOUR).await;

    let before = service.lists();
    service.state().unanswered_opens = 1;
    service.change(&[("aft", "read"), ("mc", "note")]);
    time::sleep(PROVIDER_OPEN_WAIT + RETRY_PAUSE_INITIAL).await;
    settle().await;
    assert_eq!(session.tools().await, ["aft_read", "mc_note"]);
    // One for the change and one for the route that came late.
    assert_eq!(service.lists(), before + 2);
}

/// A module may take longer than the session waits for it, and still connect
/// within the service's own limit.
#[tokio::test(start_paused = true)]
async fn a_slow_module_costs_no_other_its_tools_and_brings_its_own_later() {
    for launch in [Some("launch"), None] {
        let service = FakeService::with_tools(&[("aft", "read"), ("mc", "note")]);
        let slow = ("mc".to_owned(), Duration::from_secs(11));
        service.state().slow_modules.extend([slow]);
        let (subc, _connection) = connect(&service);
        let started = time::Instant::now();
        let session = HostSession::open_for(&subc, "{}", launch).await;
        assert_eq!(session.tools().await, ["aft_read"]);
        assert!(started.elapsed() < Duration::from_secs(11));
        session.call("aft_read", "toolu", false).await;

        time::sleep(Duration::from_secs(2)).await;
        assert_eq!(session.tool_changes(), 1);
        assert_eq!(session.tools().await, ["aft_read", "mc_note"]);
        session.call("mc_note", "toolu", false).await;
        assert_eq!(service.state().opens, 2, "the open went on");
        assert!(service.state().closed.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_route_the_service_closed_is_opened_again_with_the_next_catalog() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    let opens = service.state().opens;

    // The relay knows that the route is gone, the session doesn't yet.
    let routes = subc.relay();
    let handle = subc.route_handle(service.state().next_channel, 1);
    assert!(routes.route_session(handle).await.is_some());
    routes.drop_route(handle).await;
    service.change(&[("aft", "read")]);
    former_poll_interval().await;
    assert_eq!(service.state().opens, opens + 1);
    let _ = subc.events.send(SubcEvent::RouteGoodbye { handle });
    settle().await;
    assert_eq!(session.tools().await, ["aft_read"]);
}

/// The routes of an app that a launcher started open before the session listens
/// for closed ones. The catalog doesn't change with a route.
#[tokio::test(start_paused = true)]
async fn a_route_that_closes_before_the_session_listens_is_opened_again() {
    let service = FakeService::with_tools(&[("aft", "read")]);
    let (subc, _connection) = connect(&service);
    service.state().closes_next_route = true;
    let session = HostSession::open_for(&subc, "{}", Some("launch")).await;
    settle().await;
    assert_eq!(service.state().opens, 2);
    assert_eq!(session.tools().await, ["aft_read"]);
    session.call("aft_read", "toolu", false).await;
}

/// Both connections of a launch are bound to its instance token and count
/// their requests from the beginning.
#[tokio::test(start_paused = true)]
async fn first_notes_of_two_connections_of_one_launch_are_two_notes() {
    let service = FakeService::with_tools(&[("mc", "ctx_note")]);
    let (subc, _connection) = connect(&service);
    for _ in 0..2 {
        let session = HostSession::open_for(&subc, "{}", Some("launch")).await;
        session.call("mc_ctx_note", "toolu", false).await;
        session.close().await;
    }
    let state = service.state();
    let ids = state
        .calls
        .iter()
        .map(|(_, call)| call["arguments"]["command_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test(start_paused = true)]
async fn a_task_of_an_earlier_connection_is_unknown_to_the_next_one() {
    let service = FakeService::with_tools(&[("mc", "note")]);
    let (subc, _connection) = connect(&service);
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = HostSession::open_2026(&subc, "launch", true).await;
        let CallToolResponse::Task(started) = session.call_that_asks("mc_note").await else {
            panic!("a call with a question becomes a task");
        };
        sessions.push((session, started.task.task_id));
    }
    let [(_, earlier), (session, task)] = &sessions[..] else {
        unreachable!()
    };

    let peer = session.client.peer();
    let answers = InputResponses::from([(
        "elicitation".to_owned(),
        serde_json::json!({ "action": "accept", "content": {} }),
    )]);
    assert!(peer.get_task(GetTaskParams::new(earlier)).await.is_err());
    let answer = UpdateTaskParams::new(earlier.clone(), answers);
    assert!(peer.update_task(answer).await.is_err());
    let cancel = CancelTaskParams::new(earlier.clone());
    assert!(peer.cancel_task(cancel).await.is_err());
    settle().await;
    let task = peer.get_task(GetTaskParams::new(task)).await.unwrap();
    assert_eq!(task.task.status(), TaskStatus::InputRequired);
    assert!(service.state().answers.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_answer_for_an_earlier_connection_counts_for_no_call_of_the_next_one() {
    let service = FakeService::with_tools(&[("mc", "note")]);
    let (subc, _connection) = connect(&service);
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = HostSession::open_2026(&subc, "launch", false).await;
        let CallToolResponse::InputRequired(asked) = session.call_that_asks("mc_note").await else {
            panic!("the call comes back with the question");
        };
        sessions.push((session, asked));
    }
    let [(_, earlier), (session, asked)] = &sessions[..] else {
        unreachable!()
    };

    assert!(session.answer("mc_note", earlier).await.is_err());
    settle().await;
    assert!(service.state().answers.is_empty());
    tokio::select! {
        answered = session.answer("mc_note", asked) => panic!("{answered:?}"),
        () = settle() => {}
    }
    assert_eq!(service.state().answers, [FrameType::Response]);
}

/// The app still shows the first question when the module has taken it back and
/// asks another one under the same number.
#[tokio::test(start_paused = true)]
async fn an_answer_to_a_withdrawn_question_never_counts_for_the_next_one() {
    let service = FakeService::with_tools(&[("mc", "note")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open_2026(&subc, "launch", false).await;
    let CallToolResponse::InputRequired(first) = session.call_that_asks("mc_note").await else {
        panic!("the call comes back with the question");
    };

    let (call, module) = service.state().last_call.clone().unwrap();
    let cancel = about_call(FrameType::Cancel, &call, call.header.corr, Vec::new());
    module.send(cancel).unwrap();
    settle().await;
    assert_eq!(service.state().answers, [FrameType::Error]);
    module.send(question(&call, "delete everything")).unwrap();
    settle().await;

    let answered = session.answer("mc_note", &first).await.unwrap();
    let CallToolResponse::InputRequired(second) = answered else {
        panic!("the second question is still open: {answered:?}");
    };
    let shown = serde_json::to_string(&second.input_requests).unwrap();
    assert!(shown.contains("delete everything"), "{shown}");
    assert_eq!(service.state().answers, [FrameType::Error]);

    tokio::select! {
        answered = session.answer("mc_note", &second) => panic!("{answered:?}"),
        () = settle() => {}
    }
    let answers = [FrameType::Error, FrameType::Response];
    assert_eq!(service.state().answers, answers);
}

/// The service has stopped reading, and nothing that waits for an answer is
/// there to find that out.
#[tokio::test(start_paused = true)]
async fn a_task_hears_of_a_cancel_and_an_answer_while_the_service_takes_nothing() {
    let service = FakeService::with_tools(&[("mc", "note")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open_2026(&subc, "launch", true).await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let CallToolResponse::Task(started) = session.call_that_asks("mc_note").await else {
            panic!("a call with a question becomes a task");
        };
        tasks.push(started.task.task_id);
    }
    service.state().reads_nothing = true;
    let route = test_support::install(&subc, 999).await;
    let _calls = test_support::fill_the_queue(&subc, route).await;

    let peer = session.client.peer();
    let cancel = CancelTaskParams::new(tasks[0].clone());
    peer.cancel_task(cancel).await.unwrap();
    let accept = serde_json::json!({ "action": "accept", "content": {} });
    let answers = InputResponses::from([("elicitation".to_owned(), accept)]);
    let answer = UpdateTaskParams::new(tasks[1].clone(), answers);
    peer.update_task(answer).await.unwrap();
    settle().await;
    for (task, status) in tasks
        .into_iter()
        .zip([TaskStatus::Cancelled, TaskStatus::Working])
    {
        let task = peer.get_task(GetTaskParams::new(task)).await.unwrap();
        assert_eq!(task.task.status(), status);
    }

    let silence = SUBC_RESPONSE_TIMEOUT + subc_client_rs::DEFAULT_LIVENESS_PROBE_WINDOW;
    time::sleep(silence).await;
    assert!(subc.connection().is_closed());
}

/// The gateway reads the question and the end of the call in one go. Which of
/// two things that are ready a call takes up is random, so there are many calls.
#[tokio::test(start_paused = true)]
async fn a_call_that_has_ended_asks_nothing_any_more() {
    let service = FakeService::with_tools(&[("mc", "note")]);
    let (subc, _connection) = connect(&service);
    for takes_tasks in [false, true] {
        let session = HostSession::open_2026(&subc, "launch", takes_tasks).await;
        for _ in 0..40 {
            let answer = session.call_that_asks_and("mc_note", "answers").await;
            let complete = matches!(answer, Ok(CallToolResponse::Complete(_)));
            assert!(complete, "{answer:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_call_whose_module_has_left_asks_nothing_any_more() {
    let service = FakeService::with_tools(&[("mc", "note")]);
    let (subc, _connection) = connect(&service);
    for _ in 0..40 {
        let session = HostSession::open_2026(&subc, "launch", false).await;
        let answer = session.call_that_asks_and("mc_note", "leaves").await;
        assert!(answer.is_err(), "{answer:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_conversation_with_a_running_call_keeps_its_route() {
    let service = FakeService::with_tools(&[]);
    service.state().binds_conversations = true;
    service.change(&[("mc", "reduce")]);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open_for(&subc, "{}", Some("launch")).await;

    session.call("mc_reduce", "first", true).await;
    for conversation in 0..MAX_CONVERSATION_ROUTES {
        let conversation = format!("other-{conversation}");
        session.call("mc_reduce", &conversation, false).await;
        // Which one is idle longest shows only if time passes.
        settle().await;
    }
    let state = service.state();
    assert_eq!(state.calls.len(), MAX_CONVERSATION_ROUTES + 1);
    let [running, idle_longest] = [state.calls[0].0, state.calls[1].0];
    assert!(!state.closed.contains(&running));
    assert!(state.closed.contains(&idle_longest), "one had to make room");
}
