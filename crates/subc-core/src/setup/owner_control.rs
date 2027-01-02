//! A single owner-local channel for an install run. Never reconnect inside an
//! RPC: the daemon's authorization belongs to the socket, not the client key.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::Value;
use subc_control::{
    operator_prompt::NOT_AUTHENTICATED, ClientControlRequest as Request,
    SupervisorAuthorizeModuleControlReply, SupervisorAuthorizeModuleControlRequest,
    SupervisorStopForUpdateReply, SupervisorStopForUpdateRequest, STOP_ENDS_HELPERS_CAPABILITY,
};
use subc_protocol::{error_codes, ErrorBody, Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_client, connection_file,
    frame_io::{read_frame, write_frame},
};
use tokio::{io::AsyncBufReadExt, time};

pub mod protection;

use super::install_journal::activation::StopAnswer;

const CONTROL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// For what an update asks before and while it changes parts. On a computer at its limit the
/// service can need longer than ten seconds for an answer, and a question without an answer
/// ends the update in the middle and brings parts back.
const PATIENT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A busy service can need several seconds for its first answer.
const AUTH_TIMEOUT: Duration = Duration::from_secs(20);

fn operator_budget() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var_os("CK_TEST_OPERATOR_RESPONSE_BUDGET_MS")
        .and_then(|value| value.to_str()?.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(290)
}

/// How long to try to reach the service, which may be starting or restarting.
fn service_wait() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) =
        std::env::var_os("CK_TEST_SERVICE_WAIT_MS").and_then(|value| value.to_str()?.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    CONTROL_RESPONSE_TIMEOUT
}

fn prompt_outcome(reply: &Result<Value, RpcError>) -> PromptEvent {
    let error = match reply {
        Ok(_) => return PromptEvent::Approved,
        Err(RpcError::Refusal(Some(error), _)) => error,
        Err(_) => return PromptEvent::CouldNotAsk,
    };
    let reason = error
        .detail
        .as_ref()
        .and_then(|detail| detail["reason"].as_str());
    match (error.code.as_str(), reason) {
        (error_codes::OPERATOR_DECLINED, None | Some("person" | NOT_AUTHENTICATED))
        | (error_codes::OPERATOR_PRESENCE_UNAVAILABLE, Some("timeout")) => PromptEvent::NotApproved,
        _ => PromptEvent::CouldNotAsk,
    }
}

struct Client {
    publication: connection_file::ConnectionInfoWithLocalEndpoint,
    stream: tokio::io::BufStream<Box<dyn subc_transport::LocalStream>>,
    corr: u64,
}

enum RpcError {
    Refusal(Option<Box<ErrorBody>>, String),
    Timeout(Duration),
    Other(String),
}

impl RpcError {
    fn text(self) -> String {
        match self {
            Self::Refusal(Some(error), _) => rejection(*error),
            Self::Refusal(None, text) | Self::Other(text) => text,
            Self::Timeout(timeout) => format!("timed out after {timeout:?} waiting for a frame"),
        }
    }
}

impl Client {
    async fn connect(path: &Path) -> Result<Self, String> {
        let publication = connection_file::read_for_client_with_local_endpoint(path)
            .map_err(|error| error.to_string())?;
        let endpoint = publication
            .local_endpoint
            .as_ref()
            .ok_or("the service published no local endpoint")?;
        let mut stream = time::timeout(CONNECT_TIMEOUT, subc_transport::connect_local(endpoint))
            .await
            .map_err(|_| {
                format!("local connect {endpoint:?}: timed out after {CONNECT_TIMEOUT:?}")
            })?
            .map_err(|error| format!("local connect {endpoint:?}: {error}"))?;
        authenticate_client(&mut stream, &publication.info, AUTH_TIMEOUT)
            .await
            .map_err(|error| format!("local authenticate: {error}"))?;
        Ok(Self {
            publication,
            stream: tokio::io::BufStream::new(stream),
            corr: 0,
        })
    }

    async fn current(&mut self, path: &Path) -> bool {
        let Ok(current) = connection_file::read_for_client_with_local_endpoint(path) else {
            return false;
        };
        if current.info.daemon_id != self.publication.info.daemon_id
            || current.info.pid != self.publication.info.pid
            || current.local_endpoint != self.publication.local_endpoint
        {
            return false;
        }
        // Check for an already-closed stream without consuming even a partial
        // incoming frame. A race after this check must fail, never replay a write.
        match time::timeout(Duration::ZERO, self.stream.fill_buf()).await {
            Ok(Ok(bytes)) => !bytes.is_empty(),
            Ok(Err(_)) => false,
            Err(_) => true,
        }
    }

    /// The service's own setting. `None` when it doesn't say.
    async fn confirms_module_control(&mut self) -> Option<bool> {
        self.daemon_settings().await?["confirm_module_control"].as_bool()
    }

    /// The settings of the service that are in effect. `None` when they can't
    /// be read, for example because the settings file has a mistake.
    async fn daemon_settings(&mut self) -> Option<Value> {
        self.daemon_settings_with_policy()
            .await
            .map(|(settings, _)| settings)
    }

    async fn daemon_settings_with_policy(&mut self) -> Option<(Value, Option<Value>)> {
        use subc_control::config::{ConfigControlRequest, ConfigControlResponse, ConfigThrough};
        let request = ConfigControlRequest::Show {
            module_id: "daemon".into(),
            project_id: None,
            through: Some(ConfigThrough::User),
        };
        let mut reply = self.request(request, CONTROL_RESPONSE_TIMEOUT).await.ok()?;
        let policy = reply
            .as_object_mut()?
            .remove(subc_protocol::update_consent::MAY_UPDATE_FROM_ELSEWHERE);
        match serde_json::from_value::<ConfigControlResponse>(reply).ok()? {
            ConfigControlResponse::Show {
                module_id,
                project_id: None,
                effective,
                file_error: None,
                ..
            } if module_id == "daemon" => Some((effective, policy)),
            _ => None,
        }
    }

    async fn request(
        &mut self,
        request: impl Serialize,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        use tokio::io::AsyncWriteExt;
        self.corr += 1;
        let corr = self.corr;
        let body = serde_json::to_vec(&request)
            .map_err(|error| RpcError::Other(format!("json: {error}")))?;
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            corr,
            body,
        )
        .map_err(|error| RpcError::Other(error.to_string()))?;
        write_frame(&mut self.stream, &frame)
            .await
            .map_err(|error| RpcError::Other(error.to_string()))?;
        self.stream
            .flush()
            .await
            .map_err(|error| RpcError::Other(error.to_string()))?;
        time::timeout(timeout, async {
            loop {
                let reply = read_frame(&mut self.stream)
                    .await
                    .map_err(|error| RpcError::Other(format!("read frame: {error}")))?
                    .ok_or_else(|| RpcError::Other("subc closed the connection".into()))?;
                if reply.header.channel != 0 || reply.header.corr != corr {
                    continue;
                }
                match reply.header.ty {
                    FrameType::Response => {
                        return serde_json::from_slice(&reply.body)
                            .map_err(|error| RpcError::Other(format!("json: {error}")))
                    }
                    FrameType::Error => {
                        return Err(RpcError::Refusal(
                            serde_json::from_slice(&reply.body).ok().map(Box::new),
                            String::from_utf8_lossy(&reply.body).into_owned(),
                        ))
                    }
                    _ => continue,
                }
            }
        })
        .await
        .map_err(|_| RpcError::Timeout(timeout))?
    }
}

#[derive(Clone, Copy)]
enum Grant {
    Unchecked,
    NotRequired,
    Approved {
        received: Instant,
        lifetime: Duration,
    },
}

/// What happens with "Verify it's you", for whoever shows the person where an
/// update is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptEvent {
    /// The service asks now. `again` tells that it has restarted since the
    /// person approved this run.
    Asking {
        again: bool,
    },
    Approved,
    /// The person said no or didn't answer in time.
    NotApproved,
    /// The service couldn't ask, so nobody has answered.
    CouldNotAsk,
}

pub type PromptWatcher = Arc<dyn Fn(PromptEvent, Option<cortexkit_causes::Causes>) + Send + Sync>;

struct Session {
    update_run: Option<super::update_run::UpdateRun>,
    path: Option<PathBuf>,
    client: Option<Client>,
    grant: Grant,
    now: fn() -> Instant,
    stopped: Option<String>,
    watcher: Option<PromptWatcher>,
    approved_before: bool,
    keeper: bool,
}

struct Runtime(Option<tokio::runtime::Runtime>);

impl Drop for Runtime {
    fn drop(&mut self) {
        self.0.take().expect("owned runtime").shutdown_background();
    }
}

/// Clones used by the installer, its journal and the message bus share the
/// same connection and grant, not just the same connection file.
#[derive(Clone)]
pub struct ModuleControl {
    runtime: Arc<Runtime>,
    session: Arc<Mutex<Session>>,
    rerun: &'static str,
}

impl ModuleControl {
    pub(super) fn new(path: Option<&Path>, rerun: &'static str) -> Result<Self, String> {
        Ok(Self {
            runtime: Arc::new(Runtime(Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?,
            ))),
            session: Arc::new(Mutex::new(Session {
                update_run: None,
                path: path.map(Path::to_owned),
                client: None,
                grant: Grant::Unchecked,
                now: Instant::now,
                stopped: None,
                watcher: None,
                approved_before: false,
                keeper: false,
            })),
            rerun,
        })
    }

    pub(super) fn for_keeper(path: Option<&Path>) -> Result<Self, String> {
        let control = Self::new(path, "ck upgrade")?;
        control.session.lock().expect("module control state").keeper = true;
        Ok(control)
    }

    pub(super) fn check_keeper(&self) -> Result<(), String> {
        let mut session = self.session.lock().expect("module control state");
        self.block(session.ensure_current(self.rerun))
            .map_err(|error| error.text)
    }

    /// Tell `watcher` about every prompt from now on.
    pub(super) fn watch_prompts(&self, watcher: Option<PromptWatcher>) {
        self.session.lock().expect("module control state").watcher = watcher;
    }

    pub(super) fn watch_update(&self, run: Option<&super::update_run::UpdateRun>) {
        self.session
            .lock()
            .expect("module control state")
            .update_run = run.cloned();
        self.watch_prompts(run.map(super::update_run::UpdateRun::prompt_watcher));
    }

    pub(super) fn update_run(&self) -> Option<super::update_run::UpdateRun> {
        self.session
            .lock()
            .expect("module control state")
            .update_run
            .clone()
    }

    fn block<T: Send>(&self, future: impl std::future::Future<Output = T> + Send) -> T {
        let run = || {
            self.runtime
                .0
                .as_ref()
                .expect("owned runtime")
                .block_on(future)
        };
        // The synchronous installer is also called by CLI code already inside
        // Tokio. A scoped thread avoids nesting the two executors there.
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| scope.spawn(run).join().expect("module control thread"))
        } else {
            run()
        }
    }

    pub(super) fn connection(&self) -> Option<PathBuf> {
        self.session
            .lock()
            .expect("module control state")
            .path
            .clone()
    }

    /// Whether the next step could ask the person, for example because their
    /// approval has run out. `true` also when that isn't certain.
    pub(super) fn next_step_may_ask(&self) -> bool {
        let mut session = self.session.lock().expect("module control state");
        self.block(session.may_ask())
    }

    pub(super) fn stopped(&self) -> bool {
        self.session
            .lock()
            .expect("module control state")
            .stopped
            .is_some()
    }

    pub(super) fn preflight(
        &self,
        paths: &super::runtime::RuntimePaths,
        platform: super::runtime::RuntimePlatform,
        decision: super::protected::Decision,
    ) -> Result<(), String> {
        let run = self.update_run();
        self.preflight_with(
            &paths.daemon,
            &paths.config_store_root,
            &subc_daemon::daemon_config::default_config_home().join("cortexkit/daemon.jsonc"),
            || {
                decision.start_for_preflight(
                    platform,
                    paths,
                    &mut super::runtime::SystemCommandRunner,
                    run.as_ref(),
                )
            },
        )?;
        run.as_ref()
            .map_or(Ok(()), super::update_run::UpdateRun::check_stop)
    }

    pub(super) fn preflight_with(
        &self,
        daemon: &Path,
        store_root: &Path,
        settings: &Path,
        start: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let connected = self
            .session
            .lock()
            .expect("module control state")
            .client
            .is_some();
        if connected {
            return Ok(());
        }
        if self.try_connect(None).is_ok() {
            return self.authorize();
        }
        if !daemon.is_file() || matches!(module_control_from_disk(store_root, settings), Ok(false))
        {
            return Ok(());
        }
        if let Err(error) = start() {
            tracing::debug!(%error, "could not start the installed service before authorization");
            return Ok(());
        }
        if self.try_connect(Some(service_wait())).is_err() {
            return Ok(());
        }
        self.authorize().map_err(|error| format!("Only the CortexKit service and its configured modules were started; nothing else was done.\n{error}"))
    }

    /// Run `ask`, in which the service may ask the person over another
    /// connection than this one, and tell whoever follows the run.
    pub(super) fn asking<T>(
        &self,
        ask: impl FnOnce() -> T,
        ended: impl FnOnce(&T) -> PromptEvent,
    ) -> T {
        let (watcher, path) = {
            let session = self.session.lock().expect("module control state");
            (session.watcher.clone(), session.path.clone())
        };
        // The person's yes to the update itself isn't enough here: the service
        // asks for each of its own replacements on such a computer.
        let asks = service_setting(path.as_deref(), "confirm_module_control") == Some(true);
        let watcher = watcher.filter(|_| asks);
        let _asking = asks.then(super::presentation::terminal_for_question);
        if let Some(watcher) = &watcher {
            watcher(PromptEvent::Asking { again: false }, None);
        }
        let answer = ask();
        if let Some(watcher) = &watcher {
            watcher(ended(&answer), None);
        }
        answer
    }

    fn try_connect(&self, wait: Option<Duration>) -> Result<(), String> {
        let mut session = self.session.lock().expect("module control state");
        let session = &mut *session;
        let run = session.update_run.clone();
        self.block(async {
            tokio::select! {
                biased;
                () = super::update_run::UpdateRun::until_stopped(run.as_ref()) => Err(super::update_run::STOPPED_SENTENCE.into()),
                result = session.connect(wait) => result,
            }
        })
    }

    fn authorize(&self) -> Result<(), String> {
        let mut session = self.session.lock().expect("module control state");
        self.block(session.authorize(self.rerun))
    }

    pub(super) fn authorize_after_first_start(&self) -> Result<(), String> {
        let mut session = self.session.lock().expect("module control state");
        if session.client.is_some() {
            return Ok(());
        }
        self.block(session.ensure_current(self.rerun))
            .map_err(|error| error.text)
    }

    /// Make the service read its settings file again. With settings protection
    /// on it refuses that, and planning and approving the files takes its place.
    pub(super) fn rescan(&self) -> Result<Value, StepError> {
        self.rescan_for(&[])
    }

    /// The same for a caller that wrote only the entries of `modules`. What
    /// else waits in the files is then no reason to ask anybody.
    pub(super) fn rescan_for(&self, modules: &[&str]) -> Result<Value, StepError> {
        self.step(Request::SupervisorRescan { preview: false }, "rescan", None)
            .or_else(|error| self.approve_instead(error, modules))
    }

    pub(super) fn preview_rescan(&self) -> Result<Value, String> {
        let mut session = self.session.lock().expect("module control state");
        self.block(session.preview_rescan(self.rerun))
    }

    pub(super) fn restart(
        &self,
        module: &str,
        drain_timeout_ms: Option<u64>,
    ) -> Result<(), StepError> {
        self.step(
            Request::SupervisorRestart {
                module_id: module.into(),
                drain_timeout_ms,
            },
            "restart",
            Some(module),
        )
        .map(|_| ())
    }

    pub(super) fn set_enabled(&self, module: &str, enabled: bool) -> Result<(), StepError> {
        self.step(
            Request::SupervisorSetEnabled {
                module_id: module.into(),
                enabled,
            },
            if enabled { "start" } else { "stop" },
            Some(module),
        )
        .map(|_| ())
    }

    /// Stop `module` because its program is about to be replaced. The service
    /// answers when the module has ended, which can take longer than this waits,
    /// so the caller has to look whether it runs. Only the answer says who has
    /// stopped it: the person can have done it just before.
    pub(super) fn stop_for_update(
        &self,
        module: &str,
        end_helpers: bool,
    ) -> Result<StopAnswer, StepError> {
        let mut session = self.session.lock().expect("module control state");
        self.block(session.stop_for_update(module, self.rerun, end_helpers))
            .or_else(|error| {
                if error.exit == TIMED_OUT && !end_helpers {
                    Ok(StopAnswer::Unknown)
                } else {
                    Err(error)
                }
            })
    }

    fn step(&self, request: Request, verb: &str, module: Option<&str>) -> Result<Value, StepError> {
        let mut session = self.session.lock().expect("module control state");
        self.block(session.step(request, verb, module, self.rerun))
    }
}

/// The exit status of a step whose outcome is unknown.
const TIMED_OUT: i32 = 4;

pub(super) struct StepError {
    pub exit: i32,
    pub text: String,
    pub code: Option<String>,
}

impl From<RpcError> for StepError {
    fn from(error: RpcError) -> Self {
        let code = match &error {
            RpcError::Refusal(Some(body), _) => Some(body.code.clone()),
            _ => None,
        };
        Self {
            exit: 1,
            text: error.text(),
            code,
        }
    }
}

fn status_text(exit: i32) -> String {
    if cfg!(windows) {
        format!("exit code: {exit}")
    } else {
        format!("exit status: {exit}")
    }
}

impl StepError {
    pub fn failed(self, args: &str) -> String {
        format!("ck {args} failed: {}", self.text)
    }

    pub fn exited(self, args: &str) -> String {
        format!("ck {args} exited {}: {}", status_text(self.exit), self.text)
    }
}

impl Session {
    async fn connect(&mut self, wait: Option<Duration>) -> Result<(), String> {
        let attempt = async {
            loop {
                let named = std::env::var_os("SUBC_CONNECTION_FILE");
                let mut last_error = String::new();
                for path in
                    connection_file::discovery_candidates(self.path.as_deref(), named.as_deref())
                {
                    match Client::connect(&path).await {
                        Ok(client) => return Ok((path, client)),
                        Err(error) => {
                            last_error = format!(
                                "CortexKit service at {} did not answer: {error}",
                                path.display()
                            )
                        }
                    }
                }
                if wait.is_none() {
                    return Err(last_error);
                }
                time::sleep(Duration::from_millis(100)).await;
            }
        };
        let (path, client) = if let Some(wait) = wait {
            time::timeout(wait, attempt)
                .await
                .map_err(|_| format!("no owner-local service answered within {wait:?}"))??
        } else {
            attempt.await?
        };
        self.path = Some(path);
        self.client = Some(client);
        self.grant = Grant::Unchecked;
        Ok(())
    }

    async fn authorize(&mut self, rerun: &str) -> Result<(), String> {
        if let Some(error) = &self.stopped {
            return Err(error.clone());
        }
        let asking = super::presentation::terminal_for_question();
        let run = self.update_run.as_ref();
        let client = self.client.as_mut().expect("connected");
        // The reply comes only after the prompt, so whoever shows the prompt
        // has to know before whether there is one.
        let watcher = self.watcher.clone();
        let asks = if watcher.is_some() {
            tokio::select! {
                biased;
                () = super::update_run::UpdateRun::until_stopped(run) => {
                    self.client.take();
                    return Err(super::update_run::STOPPED_SENTENCE.into());
                }
                confirms = client.confirms_module_control() => confirms == Some(true),
            }
        } else {
            false
        };
        if let Some(watcher) = watcher.as_ref().filter(|_| asks) {
            watcher(
                PromptEvent::Asking {
                    again: self.approved_before,
                },
                None,
            );
        }
        let reply = tokio::select! {
            biased;
            () = super::update_run::UpdateRun::until_stopped(run) => None,
            reply = client.request(
                SupervisorAuthorizeModuleControlRequest::Authorize {},
                CONTROL_RESPONSE_TIMEOUT + operator_budget(),
            ) => Some(reply),
        };
        drop(asking);
        let Some(reply) = reply else {
            // The grant is connection-local. Disconnecting withdraws the prompt
            // and drops even a grant that arrived at the same time as the stop.
            self.client.take();
            if let Some(watcher) = watcher.filter(|_| asks) {
                watcher(PromptEvent::NotApproved, None);
            }
            return Err(super::update_run::STOPPED_SENTENCE.into());
        };
        let received = (self.now)();
        self.approved_before |= reply.is_ok();
        // A "no" is told also when the service didn't say beforehand that it asks.
        let outcome = prompt_outcome(&reply);
        let told = asks || matches!(outcome, PromptEvent::NotApproved);
        if let Some(watcher) = watcher.filter(|_| told) {
            let causes = match &reply {
                Err(RpcError::Refusal(Some(error), _)) => error
                    .detail
                    .as_ref()
                    .and_then(cortexkit_causes::Causes::from_detail),
                _ => None,
            };
            watcher(outcome, causes);
        }
        let result = match reply {
            Ok(value) => serde_json::from_value::<SupervisorAuthorizeModuleControlReply>(value)
                .map_err(|error| format!("invalid module-control authorization: {error}"))
                .and_then(|reply| {
                    if !reply.required {
                        Ok(Grant::NotRequired)
                    } else {
                        reply
                            .expires_in_ms
                            .map(|ms| Grant::Approved {
                                received,
                                lifetime: Duration::from_millis(ms),
                            })
                            .ok_or_else(|| "module-control authorization omitted its expiry".into())
                    }
                }),
            Err(RpcError::Refusal(Some(error), _)) if error.code == "unknown_control_op" => {
                Ok(Grant::NotRequired)
            }
            Err(RpcError::Refusal(Some(error), _))
                if error.code == error_codes::OPERATOR_DECLINED =>
            {
                Err(format!(
                    "Nothing was changed: {}. Rerun `{rerun}` to try again.",
                    subc_control::operator_prompt::NOT_CONFIRMED
                ))
            }
            Err(RpcError::Refusal(Some(error), _))
                if error.code == error_codes::OPERATOR_PRESENCE_UNAVAILABLE =>
            {
                Err(match subc_control::operator_prompt::refusal_sentence_in(error.detail.as_ref()) {
                    // Trying again helps only after the reason is gone.
                    Some(why) => format!("Nothing was changed: {why}. Rerun `{rerun}` when you can verify it's you on this computer."),
                    None => format!("Nothing was changed. Verifying it's you didn't complete. Rerun `{rerun}` to try again."),
                })
            }
            Err(error) => Err(format!(
                "Could not authorize module control: {}",
                error.text()
            )),
        };
        match result {
            Ok(grant) => {
                self.grant = grant;
                Ok(())
            }
            Err(error) => {
                self.grant = Grant::Unchecked;
                self.stopped = Some(error.clone());
                Err(error)
            }
        }
    }

    async fn ensure_current(&mut self, rerun: &str) -> Result<(), StepError> {
        if let Some(error) = &self.stopped {
            return Err(StepError {
                exit: 1,
                text: error.clone(),
                code: None,
            });
        }
        if let (Some(client), Some(path)) = (&mut self.client, &self.path) {
            if !client.current(path).await {
                self.client = None;
            }
        }
        if self.client.is_none() {
            if let Err(text) = self.connect(Some(service_wait())).await {
                self.stopped = Some(text.clone());
                return Err(StepError {
                    exit: 3,
                    text,
                    code: None,
                });
            }
        }
        self.renew_if_expired(rerun).await
    }

    async fn may_ask(&mut self) -> bool {
        let (Some(client), Some(path)) = (&mut self.client, &self.path) else {
            return true;
        };
        // Over a new connection the service would ask again.
        if self.stopped.is_some() || !client.current(path).await {
            return true;
        }
        match self.grant {
            Grant::Unchecked => true,
            Grant::NotRequired => false,
            Grant::Approved { received, lifetime } => {
                // A step reads the list of modules before it looks at the approval.
                let step = 2 * CONTROL_RESPONSE_TIMEOUT;
                (self.now)().saturating_duration_since(received) + step >= lifetime
            }
        }
    }

    async fn renew_if_expired(&mut self, rerun: &str) -> Result<(), StepError> {
        if self.keeper {
            use subc_daemon::daemon_config::{self, PrivilegedOperatorPrompt};
            // Check again on the connection that will do the work. If someone
            // changes the policy between the check and the request, they are
            // at the computer and the service can still ask them.
            let client = self.client.as_mut().expect("connected");
            let no_confirmation = client.confirms_module_control().await == Some(false);
            let config_allows = daemon_config::load(daemon_config::default_config_path())
                .is_ok_and(|config| {
                    config.is_none_or(|config| {
                        config.privileged_operator_prompt == PrivilegedOperatorPrompt::Log
                    })
                });
            return if no_confirmation && config_allows {
                self.grant = Grant::NotRequired;
                Ok(())
            } else {
                Err(StepError {
                    exit: 1,
                    text: "Run ck upgrade to recover the part that may need approval.".into(),
                    code: None,
                })
            };
        }
        if match self.grant {
            Grant::Unchecked => true,
            Grant::NotRequired => false,
            Grant::Approved { received, lifetime } => {
                (self.now)().saturating_duration_since(received) >= lifetime
            }
        } {
            self.authorize(rerun).await.map_err(|text| StepError {
                exit: 1,
                text,
                code: None,
            })?;
        }
        Ok(())
    }

    async fn list(&mut self) -> Result<Value, RpcError> {
        self.client
            .as_mut()
            .expect("connected")
            .request(Request::SupervisorList {}, PATIENT_RESPONSE_TIMEOUT)
            .await
    }

    async fn preview_rescan(&mut self, rerun: &str) -> Result<Value, String> {
        self.ensure_current(rerun)
            .await
            .map_err(|error| error.text)?;
        let client = self.client.as_mut().expect("connected");
        let description = client
            .request(Request::ServerDescribe {}, PATIENT_RESPONSE_TIMEOUT)
            .await
            .map_err(RpcError::text)?;
        // Older daemons can ignore `preview: true` and apply the rescan. The
        // candidate-preview capability only exists on daemons that also honor
        // plain rescan previews. Check and preview on the same connection.
        if !description["capabilities"].as_array().is_some_and(|caps| {
            caps.iter()
                .any(|cap| cap.as_str() == Some(subc_control::RESCAN_CANDIDATE_PREVIEW_CAPABILITY))
        }) {
            return Err(
                "The CortexKit service cannot safely preview module changes. Upgrade it, then try again."
                    .into(),
            );
        }
        client
            .request(
                Request::SupervisorRescan { preview: true },
                PATIENT_RESPONSE_TIMEOUT,
            )
            .await
            .map_err(RpcError::text)
    }

    async fn stop_for_update(
        &mut self,
        module: &str,
        rerun: &str,
        end_helpers: bool,
    ) -> Result<StopAnswer, StepError> {
        let read = |answer: Value| match answer["applied"].as_bool() {
            Some(true) => StopAnswer::Stopped,
            Some(false) => StopAnswer::WasOff,
            None => StopAnswer::Unknown,
        };
        self.ensure_current(rerun).await?;
        let client = self.client.as_mut().expect("connected");
        let service = client
            .request(Request::ServerDescribe {}, PATIENT_RESPONSE_TIMEOUT)
            .await?;
        let offered = service["subc_ops"].as_array().is_some_and(|ops| {
            ops.iter()
                .any(|op| op == SupervisorStopForUpdateRequest::OP)
        });
        let timeout = if end_helpers {
            if !offered
                || !service["capabilities"]
                    .as_array()
                    .is_some_and(|caps| caps.iter().any(|cap| cap == STOP_ENDS_HELPERS_CAPABILITY))
            {
                return Ok(StopAnswer::HelpersUnsupported);
            }
            let list = client
                .request(Request::SupervisorList {}, PATIENT_RESPONSE_TIMEOUT)
                .await?;
            module_rows(&list)
                .iter()
                .find(|row| row["module_id"].as_str() == Some(module))
                .and_then(|row| row["drain_timeout_ms"].as_u64())
                .map(Duration::from_millis)
                .unwrap_or(subc_daemon::DEFAULT_ACCEPTING_DRAIN_TIMEOUT)
                .saturating_add(Duration::from_secs(5))
        } else {
            PATIENT_RESPONSE_TIMEOUT
        };
        if !offered {
            let request = Request::SupervisorSetEnabled {
                module_id: module.into(),
                enabled: false,
            };
            return self
                .step(request, "stop", Some(module), rerun)
                .await
                .map(read);
        }
        // The longest time that the service grants. Until then, whoever asks for
        // the module hears that it comes back.
        let within = Some(subc_control::STOP_FOR_UPDATE_MAX_WITHIN_MS);
        let answer = client
            .request(
                SupervisorStopForUpdateRequest::new(module, within).with_end_helpers(end_helpers),
                timeout,
            )
            .await;
        match answer {
            Ok(answer) if end_helpers => Ok(
                match serde_json::from_value::<SupervisorStopForUpdateReply>(answer) {
                    Ok(reply) if reply.proves_helpers_ended(module) => {
                        if reply.applied {
                            StopAnswer::Stopped
                        } else {
                            StopAnswer::WasOff
                        }
                    }
                    _ => StopAnswer::HelpersNotEnded,
                },
            ),
            Ok(answer) => Ok(read(answer)),
            Err(RpcError::Refusal(Some(body), _))
                if end_helpers && body.code == "helpers_not_ended" =>
            {
                Ok(StopAnswer::HelpersNotEnded)
            }
            Err(RpcError::Timeout(_)) if end_helpers => Ok(StopAnswer::HelpersNotEnded),
            Err(RpcError::Timeout(_)) => Ok(StopAnswer::Unknown),
            Err(error) => Err(error.into()),
        }
    }

    async fn step(
        &mut self,
        request: Request,
        verb: &str,
        module: Option<&str>,
        rerun: &str,
    ) -> Result<Value, StepError> {
        self.ensure_current(rerun).await?;
        let timeout = match &request {
            Request::SupervisorRescan { .. } => {
                let list = self.list().await?;
                let modules: Vec<subc_control::SupervisorEntry> = serde_json::from_value(
                    Value::Array(module_rows(&list).to_vec()),
                )
                .map_err(|error| RpcError::Other(format!("invalid supervisor list: {error}")))?;
                ck_ui::live::settings::fleet_drain_response_timeout(&modules)
            }
            Request::SupervisorSetEnabled { module_id, .. } => {
                let list = self.list().await?;
                module_rows(&list)
                    .iter()
                    .find(|row| row["module_id"].as_str() == Some(module_id))
                    .and_then(|row| row["drain_timeout_ms"].as_u64())
                    .map(Duration::from_millis)
                    .unwrap_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT)
                    .saturating_add(Duration::from_secs(2))
            }
            _ => CONTROL_RESPONSE_TIMEOUT,
        };
        // A roster read can cross the deadline, but its drain policy only
        // applies to the daemon that answered. Never reconnect mid-step.
        if !matches!(request, Request::SupervisorRestart { .. }) {
            self.renew_if_expired(rerun).await?;
        }
        let value = self.client.as_mut().expect("connected").request(request, timeout.saturating_add(operator_budget())).await
            .map_err(|error| match error {
                RpcError::Timeout(timeout) => {
                    let (operation, verify) = module.map_or_else(|| ("ck module rescan".into(), "ck module list".into()), |id| (format!("ck module {verb} {id}"), format!("ck module status {id}")));
                    StepError { exit: TIMED_OUT, text: format!("outcome unknown: `{operation}` timed out after {timeout:?} waiting for the service reply; it may have completed\nverify with: {verify}"), code: None }
                }
                other => other.into(),
            })?;
        if module.is_some() {
            self.list().await?;
            if !value["applied"].is_boolean() {
                return Err(RpcError::Other(format!("unexpected {verb} ack: {value}")).into());
            }
        }
        Ok(value)
    }
}

fn module_rows(list: &Value) -> &[Value] {
    list["modules"].as_array().map_or(&[], Vec::as_slice)
}

fn rejection(error: ErrorBody) -> String {
    format!("{} — {}", error.code, crate::refusal_text(&error))
}

/// Both integrity modes store a plaintext body. These reads can only cause an
/// earlier service start or block a restore; they never grant authority.
pub(crate) fn read_store_body(root: &Path) -> Result<Option<Value>, String> {
    use std::io::Read;
    use subc_daemon::config_store::{STORE_BYTE_LIMIT, STORE_FILE};
    let path = root.join(STORE_FILE);
    let file = match subc_os::open_regular_nofollow(&path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(STORE_BYTE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > STORE_BYTE_LIMIT {
        return Err("settings store exceeds the size limit".into());
    }
    #[derive(serde::Deserialize)]
    struct Envelope {
        body: Value,
    }
    let Envelope { body } = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if !body.is_object() {
        return Err("settings store has no body".into());
    }
    Ok(Some(body))
}

fn module_control_from_disk(store_root: &Path, settings: &Path) -> Result<bool, String> {
    use subc_daemon::config_store::{CommitKind, StoreBody};
    use subc_protocol::config::ConfigLayer;
    if let Some(body) = read_store_body(store_root)? {
        let body: StoreBody = serde_json::from_value(body).map_err(|error| error.to_string())?;
        if body.stamped {
            let approved = body.generations.values().rev().find(|entry| {
                !matches!(
                    entry.kind,
                    CommitKind::Development | CommitKind::DeclarationApproval
                )
            });
            let bytes = approved
                .and_then(|entry| entry.delivery.as_ref())
                .and_then(|delivery| delivery.modules.get("daemon"))
                .and_then(|view| {
                    view.layers
                        .iter()
                        .find(|layer| layer.layer == ConfigLayer::User)
                })
                .and_then(|layer| layer.bytes.as_deref());
            return bytes.map_or(Ok(false), module_control_in_layer);
        }
    }
    match std::fs::read(settings) {
        Ok(bytes) => module_control_in_layer(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn module_control_in_layer(bytes: &[u8]) -> Result<bool, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let json = subc_jsonc::jsonc_to_json(text).map_err(|error| error.to_string())?;
    let layer: serde_json::Map<String, Value> =
        serde_json::from_str(&json).map_err(|error| error.to_string())?;
    for (key, value) in &layer {
        let valid = match key.as_str() {
            "confirm_module_control" | "confirm_update_undo" | "question_details" => {
                value.is_boolean()
            }
            "settings_changes" => matches!(
                value.as_str(),
                Some("no_prompt" | "prompt_loosening" | "prompt_always")
            ),
            "routine_actions" => {
                matches!(value.as_str(), Some("no_prompt" | "app_only" | "prompt"))
            }
            "screen_reader_actions" => matches!(
                value.as_str(),
                Some("one_check_per_window" | "check_each_action")
            ),
            "dangerous_from_terminal" => matches!(value.as_str(), Some("prompt" | "refuse")),
            _ => false,
        };
        if !valid {
            return Err(format!("invalid service setting {key}"));
        }
    }
    Ok(layer
        .get("confirm_module_control")
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

pub(crate) fn update_undo_needs_confirmation(connection: Option<&Path>) -> bool {
    service_setting(connection, "confirm_update_undo") != Some(false)
}

/// A service reply is better than a disk record: the service still owns the
/// container it is checking. A missing reply allows the caller to inspect the
/// durable roster; an explicit refusal is not an invitation to bypass it.
pub(crate) fn stop_helpers_for_undo(
    connection: Option<&Path>,
    modules: &std::collections::BTreeSet<String>,
) -> Result<bool, String> {
    let owner = ModuleControl::new(connection, "ck upgrade --undo")?;
    let enabled = {
        let answered = owner.block(async {
            let found = connection_file::discover(connection).ok()?;
            let mut client = Client::connect(&found.path).await.ok()?;
            client
                .request(Request::ServerDescribe {}, PATIENT_RESPONSE_TIMEOUT)
                .await
                .ok()?;
            let enabled = client
                .request(Request::SupervisorList {}, PATIENT_RESPONSE_TIMEOUT)
                .await
                .ok()?;
            Some((found.path, client, enabled))
        });
        let Some((path, client, enabled)) = answered else {
            return Ok(false);
        };
        let mut session = owner.session.lock().expect("module control state");
        session.path = Some(path);
        session.client = Some(client);
        enabled
    };
    let mut stopped = Vec::new();
    for module in modules {
        match owner.stop_for_update(module, true) {
            Ok(StopAnswer::Stopped) => stopped.push(module),
            Ok(StopAnswer::WasOff) => {}
            result => {
                if matches!(
                    result,
                    Ok(StopAnswer::Unknown | StopAnswer::HelpersNotEnded)
                ) && module_rows(&enabled).iter().any(|row| {
                    row["module_id"].as_str() == Some(module.as_str())
                        && row["enabled"].as_bool() == Some(true)
                }) {
                    stopped.push(module);
                }
                for previous in stopped {
                    let _ = owner.set_enabled(previous, true);
                }
                let mut reason = undo_helpers_unproven(module);
                if matches!(result, Ok(StopAnswer::HelpersUnsupported)) {
                    reason.push_str(" This version of CortexKit cannot check the programs itself.");
                }
                return Err(reason);
            }
        }
    }
    Ok(true)
}

pub(crate) fn undo_helpers_unproven(module: &str) -> String {
    let name = super::Component::module_name(None, module);
    format!("Nothing was undone: CortexKit could not confirm that the programs {name} had started have ended. Close those programs or restart this computer, then run ck upgrade --undo again.")
}

/// Whether the service asks the person before it stops or starts a module. A
/// service that doesn't answer is asked through its settings on disk.
pub(super) fn confirms_module_control(connection: Option<&Path>) -> bool {
    service_setting(connection, "confirm_module_control").unwrap_or_else(|| {
        let from_disk = || {
            let root = super::upgrade::load_current_inventory_root()?;
            let paths = super::runtime::session_runtime_paths(
                super::runtime::RuntimePlatform::current(),
                &root.join("bin"),
                &super::apply::user_home()?,
            )?;
            module_control_from_disk(
                &paths.config_store_root,
                &subc_daemon::daemon_config::default_config_home().join("cortexkit/daemon.jsonc"),
            )
        };
        from_disk().unwrap_or(false)
    })
}

/// A service-started worker needs a current answer, not the permissive
/// fallback used to describe a plan when the service isn't running.
pub(super) fn may_update_unattended(connection: Option<&Path>) -> Option<bool> {
    let owner = ModuleControl::new(connection, "ck upgrade").ok()?;
    let (settings, policy) = owner.block(async {
        let path = connection_file::discover(connection).ok()?.path;
        Client::connect(&path)
            .await
            .ok()?
            .daemon_settings_with_policy()
            .await
    })?;
    remote_update_policy(&settings, policy.as_ref(), || {
        let config =
            subc_daemon::daemon_config::load(subc_daemon::daemon_config::default_config_path())
                .ok()?;
        Some(config.is_none_or(|config| {
            config.privileged_operator_prompt
                == subc_daemon::daemon_config::PrivilegedOperatorPrompt::Log
        }))
    })
}

fn remote_update_policy(
    settings: &Value,
    policy: Option<&Value>,
    legacy_allows: impl FnOnce() -> Option<bool>,
) -> Option<bool> {
    if let Some(policy) = policy {
        return policy.as_bool();
    }
    // The new ck can be installed before the service that reports its verdict.
    let asks = settings["confirm_module_control"].as_bool()?;
    let routine = settings["routine_actions"].as_str()?;
    Some(!asks && matches!(routine, "no_prompt" | "app_only") && legacy_allows()?)
}

#[test]
fn ck_upgrade_remote_policy_is_authoritative_and_legacy_checks_routine_actions() {
    let mut settings =
        serde_json::json!({"confirm_module_control": false, "routine_actions":"no_prompt"});
    assert_eq!(
        remote_update_policy(&settings, Some(&Value::Bool(false)), || panic!()),
        Some(false)
    );
    assert_eq!(
        remote_update_policy(&settings, None, || Some(true)),
        Some(true)
    );
    assert_eq!(
        remote_update_policy(&settings, None, || Some(false)),
        Some(false)
    );
    settings["routine_actions"] = "prompt".into();
    assert_eq!(
        remote_update_policy(&settings, None, || Some(true)),
        Some(false)
    );
}

/// Why the service gave no answer to `config.program_check`.
#[derive(Debug)]
pub(super) enum ProgramCheckError {
    /// It is an older version that doesn't know the question.
    Unknown,
    /// It isn't there, or it couldn't say.
    Failed(String),
}

impl std::fmt::Display for ProgramCheckError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => formatter.write_str("the service doesn't know the question"),
            Self::Failed(error) => formatter.write_str(error),
        }
    }
}

/// Ask the running service whether each module could start with new program
/// files, and whether settings protection is on. This needs no approval.
pub(super) fn program_check(
    connection: Option<&Path>,
    modules: Vec<subc_control::config::ConfigProgramCheck>,
) -> Result<(bool, Vec<subc_control::config::ConfigProgramVerdict>), ProgramCheckError> {
    use subc_control::config::{ConfigControlRequest, ConfigControlResponse};
    /// The service reads every file completely.
    const TIMEOUT: Duration = Duration::from_secs(120);
    let failed = ProgramCheckError::Failed;
    let owner = ModuleControl::new(connection, "ck upgrade").map_err(failed)?;
    owner.block(async {
        let path = connection_file::discover(connection)
            .map_err(|error| failed(error.to_string()))?
            .path;
        let mut client = Client::connect(&path).await.map_err(failed)?;
        let request = ConfigControlRequest::ProgramCheck { modules };
        match client.request(request, TIMEOUT).await {
            Ok(reply) => match serde_json::from_value(reply) {
                Ok(ConfigControlResponse::ProgramCheck { stamped, modules }) => {
                    Ok((stamped, modules))
                }
                _ => Err(failed("unexpected config.program_check reply".into())),
            },
            Err(RpcError::Refusal(Some(error), _)) if error.code == "unknown_control_op" => {
                Err(ProgramCheckError::Unknown)
            }
            // A service without a store for approved settings starts everything.
            Err(RpcError::Refusal(Some(error), _)) if error.code == "config_gate_inactive" => {
                Ok((false, Vec::new()))
            }
            Err(error) => Err(failed(error.text())),
        }
    })
}

fn service_setting(connection: Option<&Path>, name: &str) -> Option<bool> {
    let owner = ModuleControl::new(connection, "ck upgrade").ok()?;
    owner.block(async {
        let path = connection_file::discover(connection).ok()?.path;
        let mut client = Client::connect(&path).await.ok()?;
        client.daemon_settings().await?[name].as_bool()
    })
}

pub(super) fn offers_drain_now(connection: Option<&Path>) -> bool {
    drain_control(connection, None).unwrap_or(false)
}

pub(super) fn end_drain_now(connection: Option<&Path>, module: &str) -> bool {
    drain_control(connection, Some(module)).unwrap_or(false)
}

fn drain_control(connection: Option<&Path>, module: Option<&str>) -> Option<bool> {
    use subc_control::{SupervisorDrainNowReply, SupervisorDrainNowRequest};
    let owner = ModuleControl::new(connection, "ck upgrade").ok()?;
    owner.block(async {
        let path = connection_file::discover(connection).ok()?.path;
        let mut client = Client::connect(&path).await.ok()?;
        let description = client
            .request(Request::ServerDescribe {}, CONTROL_RESPONSE_TIMEOUT)
            .await
            .ok()?;
        if !super::restart_wait::shows_restart_now(&description) {
            return Some(false);
        }
        let Some(module) = module else {
            return Some(true);
        };
        let reply = client
            .request(
                SupervisorDrainNowRequest::new(module),
                CONTROL_RESPONSE_TIMEOUT,
            )
            .await
            .ok()?;
        let reply: SupervisorDrainNowReply = serde_json::from_value(reply).ok()?;
        Some(reply.module_id == module && reply.ended)
    })
}

pub(crate) fn installed_image_daemon_version(path: &Path) -> Option<semver::Version> {
    let output = super::components::run_probe_tolerating_text_busy(
        path,
        "--build-info",
        super::components::ProbeSubject::PlacedBySetup,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let info: Value = serde_json::from_slice(&output.stdout).ok()?;
    semver::Version::parse(info["daemon_version"].as_str()?).ok()
}

#[cfg(all(test, unix))]
pub(super) mod tests;
