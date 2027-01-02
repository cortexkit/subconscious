//! A stand-in for Backup and Restore, which answers from samples of the real one.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{json, Value};
use subc_client_rs::{serve_with_handle, HandlerOutcome, ModuleHandler, RequestCtx};
use subc_daemon::SupervisorHandle;
use subc_protocol::manifest::{
    Concurrency, ManagementOperation, ManagementOperationKind, ModuleManifest, ProviderRole,
};
use tokio::{
    runtime::Runtime,
    sync::{oneshot, watch},
};

use crate::common::{self, TestDaemon, TestDaemonImage};

/// The body of a recorded answer: `folder/file.json`, then the names on the way to it.
pub fn sample(file: &str, name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/backup-samples")
        .join(file);
    let samples: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let recorded = [&samples, &samples["replies"], &samples["samples"]]
        .into_iter()
        .find_map(|samples| samples.get(name))
        .unwrap_or_else(|| panic!("{file} has no {name}"));
    recorded["reply"].clone()
}

/// A recorded overview, as the watch sends it.
pub fn overview(file: &str, name: &str) -> Value {
    let mut reply = sample(file, name);
    match reply.get_mut("result") {
        Some(result) => result.take(),
        None => reply,
    }
}

pub const ENABLE: &str = "engram-backup-enable-v1/replies.json";
pub const GONE: &str = "engram-backup-enable-v1/account-gone.json";
pub const CHANGED: &str = "engram-backup-enable-v1/account-changed.json";
pub const INVITATION: &str = "engram-backup-enable-v1/invitation.json";
pub const ENABLE_BACK: &str = "engram-backup-enable-v1/way-back.json";
pub const JOIN: &str = "engram-backup-join-v1/app.json";
pub const JOIN_BACK: &str = "engram-backup-join-v1/way-back.json";
pub const COPIED: &str = "engram-backup-join-v1/copied.json";
pub const TOO_OFTEN: &str = "engram-backup-join-v1/asked-too-often.json";
pub const APP: &str = "engram-backup-app-v5/replies.json";
pub const CAUSES: &str = "engram-causes-v1/overview.json";

/// The module's state while backup is on. The recordings of the overview are older than
/// its `setup`, which the module adds since.
pub fn on(name: &str) -> Value {
    let mut recorded = overview(APP, name);
    recorded["setup"] = json!({"state": "on"});
    recorded
}

#[derive(Clone)]
pub enum Answer {
    /// The frame that was recorded: a result or a refusal.
    Recorded(Value),
    /// The module does it, and its connection ends before the answer goes out.
    Lost,
    /// It waits for this file first.
    After(PathBuf, Box<Answer>),
}

impl Answer {
    pub fn of(file: &str, name: &str) -> Self {
        Self::Recorded(sample(file, name))
    }
}

/// What follows once an operation was called.
type Then = Box<dyn Fn(&StandIn) + Send + Sync>;

pub struct StandIn {
    /// Every overview since the start. A watch begins with the newest one.
    overviews: watch::Sender<Vec<Value>>,
    /// What the next watch sees after its first item.
    later: Mutex<Vec<Value>>,
    answers: Mutex<HashMap<String, VecDeque<Answer>>>,
    then: Mutex<HashMap<String, Then>>,
    /// The calls that change something, in their order.
    calls: Mutex<Vec<(String, Value)>>,
    lose_connection: watch::Sender<u32>,
}

impl StandIn {
    pub fn show(&self, overview: Value) {
        self.overviews.send_modify(|all| all.push(overview));
    }

    /// Shows these one after the other once somebody watches. A watch that begins later
    /// would only see the last one.
    pub fn show_to_the_next_watch(&self, overviews: impl IntoIterator<Item = Value>) {
        self.later.lock().unwrap().extend(overviews);
    }

    pub fn answer(&self, method: &str, answers: impl IntoIterator<Item = Answer>) {
        let answers = answers.into_iter().collect();
        self.answers.lock().unwrap().insert(method.into(), answers);
    }

    pub fn then(&self, method: &str, then: impl Fn(&StandIn) + Send + Sync + 'static) {
        self.then
            .lock()
            .unwrap()
            .insert(method.into(), Box::new(then));
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    pub fn methods(&self) -> Vec<String> {
        self.calls().into_iter().map(|(method, _)| method).collect()
    }

    pub fn forget_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    fn next_answer(&self, method: &str) -> Option<Answer> {
        let mut answers = self.answers.lock().unwrap();
        let answers = answers.get_mut(method)?;
        // The last one counts for every call after it.
        if answers.len() > 1 {
            answers.pop_front()
        } else {
            answers.front().cloned()
        }
    }
}

struct Handler(Arc<StandIn>);

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[async_trait::async_trait]
impl ModuleHandler for Handler {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let method = request["method"].as_str().unwrap();
        let mut overviews = self.0.overviews.subscribe();
        match method {
            "backup.overview" if self.0.next_answer(method).is_none() => {
                let now = overviews.borrow().last().unwrap().clone();
                return HandlerOutcome::Response(bytes(&json!({"result": now})));
            }
            "backup.overview_watch" => {
                let mut sent = overviews.borrow().len() - 1;
                for later in std::mem::take(&mut *self.0.later.lock().unwrap()) {
                    self.0.show(later);
                }
                loop {
                    let new = overviews.borrow_and_update()[sent..].to_vec();
                    sent += new.len();
                    for item in new {
                        if ctx.emit(bytes(&item)).await.is_err() {
                            return HandlerOutcome::Streamed;
                        }
                    }
                    tokio::select! {
                        () = ctx.cancelled() => return HandlerOutcome::Streamed,
                        changed = overviews.changed() => changed.unwrap(),
                    }
                }
            }
            "backup.history" | "backup.overview" => {}
            _ => {
                let call = (method.to_owned(), request["params"].clone());
                self.0.calls.lock().unwrap().push(call);
            }
        }
        let mut answer = self.0.next_answer(method).unwrap_or_else(|| {
            Answer::Recorded(json!({"code": "unknown_method", "message": "unknown method"}))
        });
        while let Answer::After(file, then) = answer {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            answer = *then;
        }
        let Answer::Recorded(reply) = answer else {
            self.0.lose_connection.send_modify(|lost| *lost += 1);
            return std::future::pending().await;
        };
        if let Some(then) = self.0.then.lock().unwrap().get(method) {
            then(&self.0);
        }
        if reply.get("result").is_some() {
            return HandlerOutcome::Response(bytes(&reply));
        }
        let text = |member: &str| reply[member].as_str().unwrap().to_owned();
        match reply.get("detail") {
            Some(detail) => HandlerOutcome::ErrorWithDetail {
                code: text("code"),
                message: text("message"),
                detail: detail.clone(),
            },
            None => HandlerOutcome::Error {
                code: text("code"),
                message: text("message"),
            },
        }
    }
}

/// A service with the stand-in, and the `ck` runs that talk to it.
pub struct Rig {
    pub module: Arc<StandIn>,
    daemon: TestDaemon,
    running: Arc<Running>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.running.stop();
    }
}

/// The module's own runtime. Ending it closes the module's connection without a word,
/// as when its process crashes.
#[derive(Default)]
struct Running(Mutex<Option<Runtime>>);

impl Running {
    async fn start(&self, connection: &Path, module: &Arc<StandIn>) {
        let runtime = Runtime::new().unwrap();
        let (registered, is_registered) = oneshot::channel();
        let (connection, module) = (connection.to_owned(), Arc::clone(module));
        runtime.spawn(async move {
            // The service may still be letting go of the connection before this one.
            let serving = loop {
                let handler = Handler(Arc::clone(&module));
                match serve_with_handle(&connection, manifest(), handler).await {
                    Ok((_, serving)) => break serving,
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            };
            let _ = registered.send(());
            let _ = serving.await;
        });
        *self.0.lock().unwrap() = Some(runtime);
        is_registered.await.unwrap();
    }

    fn stop(&self) {
        if let Some(runtime) = self.0.lock().unwrap().take() {
            runtime.shutdown_background();
        }
    }
}

fn manifest() -> ModuleManifest {
    let operations = [
        "backup.overview",
        "backup.overview_watch",
        "backup.history",
        "backup.pause",
        "backup.resume",
        "backup.run",
        "engram.backup_enable",
        "engram.backup_join",
    ];
    ModuleManifest::builder("engram", "0.1.13")
        .provides(vec![ProviderRole::ManagementSurface {
            operations: operations
                .into_iter()
                .map(|name| ManagementOperation {
                    name: name.into(),
                    kind: ManagementOperationKind::Query,
                    description: None,
                })
                .collect(),
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::StatelessParallel,
        }])
        .build()
}

impl Rig {
    pub async fn new(first: Value) -> Self {
        let rig = Self::without_the_module(first).await;
        rig.start_module().await;
        let (module, running) = (Arc::clone(&rig.module), Arc::clone(&rig.running));
        let connection = rig.connection();
        tokio::spawn(async move {
            let mut lost = module.lose_connection.subscribe();
            while lost.changed().await.is_ok() {
                running.stop();
                running.start(&connection, &module).await;
            }
        });
        rig
    }

    async fn start_module(&self) {
        self.running.start(&self.connection(), &self.module).await;
    }

    pub async fn without_the_module(first: Value) -> Self {
        let daemon = common::start_test_daemon_with_image(
            "ck-backup",
            Arc::new(subc_daemon::SupervisorProcessLiveness::new()),
            SupervisorHandle::new(),
            TestDaemonImage::Unavailable,
        )
        .await;
        Self {
            module: Arc::new(StandIn {
                overviews: watch::channel(vec![first]).0,
                later: Mutex::default(),
                answers: Mutex::default(),
                then: Mutex::default(),
                calls: Mutex::default(),
                lose_connection: watch::channel(0).0,
            }),
            daemon,
            running: Arc::default(),
        }
    }

    fn connection(&self) -> PathBuf {
        self.daemon.connection_file_path.clone()
    }

    pub fn folder(&self) -> &Path {
        self.daemon.temp_dir.path()
    }

    pub fn command(&self, arguments: &[&str]) -> Command {
        let mut command = common::ck_under_test_command();
        common::kit::isolate_client_fully(&mut command, &self.folder().join("client"));
        command
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .arg("--subc")
            .arg(self.connection())
            .args(arguments);
        command
    }

    /// `ck` with pipes, as a script runs it.
    pub async fn ck(&self, arguments: &[&str]) -> Output {
        let mut command = tokio::process::Command::from(self.command(arguments));
        let output = command.kill_on_drop(true).output();
        tokio::time::timeout(Duration::from_secs(60), output)
            .await
            .unwrap_or_else(|_| panic!("ck {arguments:?} did not end"))
            .unwrap()
    }
}
