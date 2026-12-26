//! The program that an AI app starts to get CortexKit's tools. It passes MCP
//! messages between the app and the gateway, and it outlives the gateway: when
//! the service or the gateway restarts, the app keeps its connection, and this
//! program opens a new one to the gateway.
//!
//! The gateway keeps a session for each connection, so a new connection is a
//! new session. This is what comes along:
//!
//! - The app's own `initialize`, and that it was initialized, are sent again. So
//!   the MCP version, the app's name and its capabilities are the same. A
//!   gateway that chooses another version now can't go on for the app, and this
//!   program ends.
//! - The folder, the harness and the launch's instance token are told again. With
//!   an instance token the modules see the same session as before.
//! - An open `subscriptions/listen` is sent again under its old id. The app sees
//!   one stream without an end.
//! - Requests that change nothing, such as `tools/list`, are sent again.
//! - A request that wasn't sent yet waits for the new connection, up to a minute.
//!
//! And this ends with the old connection:
//!
//! - A tool call that was sent, or any other request that may have changed
//!   something. It gets an error that says so, and is never sent again. Its
//!   progress token ends with it.
//! - A question to the person (elicitation), and the other requests of the
//!   gateway to the app. The app is told that they are cancelled, and a late
//!   answer is dropped. The gateway counts its requests from the beginning on
//!   every connection, so from the second connection on, the app sees them under
//!   ids of our own. Otherwise an old answer could count for a new question.
//! - The gateway's own session id. It names tasks, calls that wait for an answer
//!   of the app, and the notes that must not be written twice. The app's next
//!   request about such a task or call gets the gateway's answer that it doesn't
//!   know it. Without an instance token, modules see a new session as well.
//!
//! The app is told that its lists have changed, because modules may have come,
//! gone or been updated.
//!
//! When there is no connection after a minute, this program rests until the app
//! asks for something, and then tries again.

use super::*;
use restart_wait::{SERVICE_WAIT, SHIM_WAIT_META_KEY};
use serde_json::{json, Value};
use std::collections::VecDeque;
use tokio::io::{AsyncBufReadExt, BufReader, ReadHalf};

const RETRY_PAUSE_INITIAL: Duration = Duration::from_millis(50);
/// Short, so that a call goes out soon after the gateway is back.
const RETRY_PAUSE_MAX: Duration = Duration::from_millis(750);
/// Messages that may wait to be written in one direction. While there are more,
/// no further message is read from the other side.
const LINES_AHEAD: usize = 16;
const CALL_LOST_MESSAGE: &str = "CortexKit restarted during this call, so its answer is lost. The call may have run. Check what it did before you make it again.";
const CANCELLED: &str = "notifications/cancelled";
const INITIALIZED: &str = "notifications/initialized";
const SUBSCRIBED: &str = "notifications/subscriptions/acknowledged";

/// Where the gateway is found and what it is told about the app.
struct Gateway {
    connection_file: PathBuf,
    project_root: PathBuf,
    harness: String,
}

impl Gateway {
    async fn connect(&self, service: ConnectionService) -> Result<TcpStream> {
        let mut stream = connect_authenticated(&self.connection_file, service).await?;
        let hello = ShimHello {
            schema: SHIM_SCHEMA_VERSION,
            operation: ShimOperation::SettingsGet,
            project_root: self.project_root.clone(),
            harness: self.harness.clone(),
            // Never the same twice: the gateway takes it for the name of one
            // connection.
            shim_session_id: generated_id("shim")?,
            instance_token: instance_token_from_env(),
        };
        write_json_message(&mut stream, &hello, MAX_SHIM_CONTROL_MESSAGE_LEN).await?;

        let ack: ShimHelloAck =
            read_json_message(&mut stream, MAX_SHIM_CONTROL_MESSAGE_LEN).await?;
        if ack.schema != SHIM_SCHEMA_VERSION {
            return Err(other_error(format!(
                "module replied with unsupported ShimHelloAck schema {} (expected {SHIM_SCHEMA_VERSION})",
                ack.schema
            )));
        }
        if ack.settings_status == Some(ShimSettingsStatus::Unavailable) {
            return Err(other_error(
                ack.message
                    .unwrap_or_else(|| "MCP settings unavailable".into()),
            ));
        }
        Ok(stream)
    }
}

pub(super) async fn run_shim(args: ShimArgs) -> Result<()> {
    let gateway = Arc::new(Gateway {
        project_root: resolve_project_root()?,
        connection_file: args
            .module_connection_file
            .unwrap_or_else(default_module_connection_file_path),
        harness: args.harness,
    });
    let first = gateway.connect(ConnectionService::Gateway).await?;
    let connect = || {
        let gateway = Arc::clone(&gateway);
        async move { gateway.connect(ConnectionService::GatewayAgain).await }
    };
    run(tokio_io::stdin(), tokio_io::stdout(), first, connect).await
}

/// Passes messages until the app closes its side.
async fn run<R, W, S, C, F>(app: R, app_out: W, first: S, connect: C) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
    S: AsyncRead + AsyncWrite + Send + 'static,
    C: Fn() -> F,
    F: Future<Output = Result<S>>,
{
    let mut app = Lines::new(app);
    let (to_app, app_writer) = write_lines(app_out, |line| line);
    let mut session = Session::default();
    let mut link = Link::new(first);
    while pass(&mut session, &mut app, &to_app, &mut link).await? == Ended::Gateway {
        if !session.heard {
            // It refused this app, and would do so again.
            break;
        }
        drop(link);
        tracing::info!(target: "shim", "the connection to the gateway ended; opening another one");
        for line in session.connection_ended() {
            let _ = to_app.send(line).await;
        }
        match reconnect(&mut session, &mut app, &to_app, &connect).await? {
            Some(next) => link = next,
            None => break,
        }
        tracing::info!(target: "shim", "connected to the gateway again");
    }
    drop(to_app);
    let _ = app_writer.await;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Ended {
    App,
    Gateway,
}

/// Passes messages in both directions until one side ends.
async fn pass<R: AsyncRead + Unpin, S: AsyncRead + AsyncWrite + Send + 'static>(
    session: &mut Session,
    app: &mut Lines<R>,
    to_app: &mpsc::Sender<Vec<u8>>,
    link: &mut Link<S>,
) -> Result<Ended> {
    enum Got<'a> {
        FromGateway(mpsc::Permit<'a, Vec<u8>>, Option<Vec<u8>>),
        /// One of the first messages, which are ready to go out.
        First(mpsc::Permit<'a, GatewayLine>, Vec<u8>),
        FromApp(
            mpsc::Permit<'a, GatewayLine>,
            Option<(Vec<u8>, time::Instant)>,
        ),
        AppTakesNothing,
    }
    let Some(to_gateway) = link.to_gateway.take() else {
        return Ok(Ended::Gateway);
    };
    let (lines, first) = (&mut link.lines, &mut link.first);
    loop {
        let got = tokio::select! {
            // The place comes first: a message that was read has to be passed on.
            got = async {
                match to_app.reserve().await {
                    Ok(place) => Got::FromGateway(place, lines.next_whole().await),
                    Err(_) => Got::AppTakesNothing,
                }
            } => got,
            got = async {
                let Ok(place) = to_gateway.reserve().await else {
                    // Reading finds out that the connection has ended.
                    return std::future::pending().await;
                };
                if let Some(line) = first.pop_front() {
                    return Ok(Got::First(place, line));
                }
                if let Some(waiting) = session.waiting.pop_front() {
                    return Ok(Got::FromApp(place, Some((waiting.line, waiting.until))));
                }
                let line = app.next().await?.map(|line| (line, time::Instant::now() + SERVICE_WAIT));
                Ok::<_, stdio::Error>(Got::FromApp(place, line))
            } => got?,
        };
        match got {
            Got::AppTakesNothing => return Ok(Ended::App),
            Got::FromGateway(_, None) => return Ok(Ended::Gateway),
            Got::FromGateway(place, Some(line)) => {
                let mut lines = session.pass_to_app(line).into_iter();
                if let Some(line) = lines.next() {
                    place.send(line);
                }
                for line in lines {
                    let _ = to_app.send(line).await;
                }
            }
            Got::First(place, line) => place.send(GatewayLine {
                line,
                tool_until: None,
            }),
            Got::FromApp(place, Some((line, until))) => {
                if let Some(line) = session.pass_to_gateway(line, until) {
                    place.send(line);
                }
            }
            Got::FromApp(_, None) => break,
        }
    }
    // The app sends nothing more. The gateway hears that, too, and closes the
    // connection once it has answered what is open.
    drop(to_gateway);
    while let Some(line) = lines.next_whole().await {
        for line in session.pass_to_app(line) {
            let _ = to_app.send(line).await;
        }
    }
    Ok(Ended::App)
}

/// Opens a connection for the next messages. Meanwhile the app is heard: its
/// requests wait, and each gets an error once it has waited for a minute.
/// Returns `None` when the app closes its side.
async fn reconnect<R, S, C, F>(
    session: &mut Session,
    app: &mut Lines<R>,
    to_app: &mpsc::Sender<Vec<u8>>,
    connect: &C,
) -> Result<Option<Link<S>>>
where
    R: AsyncRead + Unpin,
    S: AsyncRead + AsyncWrite + Send + 'static,
    C: Fn() -> F,
    F: Future<Output = Result<S>>,
{
    let try_after = |pause: Duration, greeting: (Value, Vec<u8>)| {
        Box::pin(async move {
            time::sleep(pause).await;
            time::timeout(SERVICE_WAIT, async {
                greet(connect().await?, greeting).await
            })
            .await
            .unwrap_or_else(|_| Err(other_error("the gateway didn't answer in time")))
        })
    };
    let mut pause = RETRY_PAUSE_INITIAL;
    let mut until = time::Instant::now() + SERVICE_WAIT;
    let mut attempt = Some(try_after(Duration::ZERO, session.greeting()));
    loop {
        let expiry = session.waiting.iter().map(|waiting| waiting.until).min();
        tokio::select! {
            connected = async {
                match attempt.as_mut() {
                    Some(attempt) => attempt.await,
                    None => std::future::pending().await,
                }
            } => match connected {
                Ok((mut link, answer)) => {
                    let resumed = session.resume(answer)?;
                    link.first = resumed.to_gateway;
                    for line in resumed.to_app {
                        let _ = to_app.send(line).await;
                    }
                    return Ok(Some(link));
                }
                Err(error) => {
                    tracing::debug!(target: "shim", "can't connect to the gateway yet: {error}");
                    attempt = if time::Instant::now() < until || !session.waiting.is_empty() {
                        let after = try_after(pause, session.greeting());
                        pause = (pause * 2).min(RETRY_PAUSE_MAX);
                        Some(after)
                    } else {
                        tracing::warn!(target: "shim", "the gateway doesn't answer; trying again with the app's next request: {error}");
                        None
                    };
                }
            },
            line = app.next() => {
                let Some(line) = line? else {
                    return Ok(None);
                };
                if let Some(answer) = session.hold(line, time::Instant::now()) {
                    let _ = to_app.send(answer).await;
                }
                if attempt.is_none() && !session.waiting.is_empty() {
                    pause = RETRY_PAUSE_INITIAL;
                    until = time::Instant::now() + SERVICE_WAIT;
                    attempt = Some(try_after(Duration::ZERO, session.greeting()));
                }
            }
            () = time::sleep_until(expiry.unwrap_or(until)), if expiry.is_some() => {
                for line in session.expired(time::Instant::now()) {
                    let _ = to_app.send(line).await;
                }
            }
        }
    }
}

/// Sends the first request on a new connection and waits for its answer. That
/// also proves that the gateway has accepted this program, before anything
/// goes out that can't be repeated.
async fn greet<S: AsyncRead + AsyncWrite + Send + 'static>(
    stream: S,
    (id, line): (Value, Vec<u8>),
) -> Result<(Link<S>, Value)> {
    let mut link = Link::new(stream);
    if let Some(to_gateway) = &link.to_gateway {
        let _ = to_gateway
            .send(GatewayLine {
                line,
                tool_until: None,
            })
            .await;
    }
    loop {
        let line = link.lines.next_whole().await.ok_or_else(|| {
            other_error("the gateway closed the connection before it answered the greeting")
        })?;
        let answer: Value = serde_json::from_slice(&line)?;
        // Nothing else that matters can come before this answer.
        if answer.get("method").is_some() || answer["id"] != id {
            continue;
        }
        return match answer.get("error") {
            Some(error) => Err(other_error(format!(
                "the gateway refused the greeting: {error}"
            ))),
            None => Ok((link, answer)),
        };
    }
}

/// Reads one message at a time.
struct Lines<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            line: Vec::new(),
        }
    }

    /// The next line with its line break, and at the end what is left without
    /// one. When this is dropped before it is done, the next call goes on where
    /// it stopped.
    async fn next(&mut self) -> stdio::Result<Option<Vec<u8>>> {
        self.reader.read_until(b'\n', &mut self.line).await?;
        Ok((!self.line.is_empty()).then(|| std::mem::take(&mut self.line)))
    }

    /// Like `next`, but half a message counts as none: its sender died while it
    /// wrote, and the app could not read what follows it.
    async fn next_whole(&mut self) -> Option<Vec<u8>> {
        let line = self.next().await.ok().flatten()?;
        line.ends_with(b"\n").then_some(line)
    }
}

/// Writes messages on a task of its own, so that writing in one direction never
/// waits for the other. Closes `writer` when the sender is dropped.
fn write_lines<W, L>(
    mut writer: W,
    encode: impl Fn(L) -> Vec<u8> + Send + 'static,
) -> (mpsc::Sender<L>, JoinHandle<()>)
where
    W: AsyncWrite + Send + Unpin + 'static,
    L: Send + 'static,
{
    let (sender, mut lines) = mpsc::channel(LINES_AHEAD);
    let task = tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            let line = encode(line);
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                return;
            }
        }
        let _ = writer.shutdown().await;
    });
    (sender, task)
}

struct GatewayLine {
    line: Vec<u8>,
    tool_until: Option<time::Instant>,
}

impl GatewayLine {
    /// Stamp the tool call as it leaves the writer queue so time spent in the
    /// queue, as well as time spent reconnecting, counts against the minute.
    fn encode(self) -> Vec<u8> {
        let Some(until) = self.tool_until else {
            return self.line;
        };
        let Ok(mut message) = serde_json::from_slice::<Value>(&self.line) else {
            return self.line;
        };
        let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) else {
            return self.line;
        };
        let meta = params.entry("_meta").or_insert(Value::Null);
        if meta.is_null() {
            *meta = json!({});
        }
        let Some(meta) = meta.as_object_mut() else {
            return self.line;
        };
        let left = until.saturating_duration_since(time::Instant::now());
        meta.insert(SHIM_WAIT_META_KEY.into(), json!(left.as_millis() as u64));
        line_of(&message)
    }
}

/// One connection to the gateway.
struct Link<S> {
    lines: Lines<ReadHalf<S>>,
    to_gateway: Option<mpsc::Sender<GatewayLine>>,
    /// What goes out before anything from the app.
    first: VecDeque<Vec<u8>>,
    writer: JoinHandle<()>,
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> Link<S> {
    fn new(stream: S) -> Self {
        let (read_half, write_half) = tokio_io::split(stream);
        let (to_gateway, writer) = write_lines(write_half, GatewayLine::encode);
        Self {
            lines: Lines::new(read_half),
            to_gateway: Some(to_gateway),
            first: VecDeque::new(),
            writer,
        }
    }
}

impl<S> Drop for Link<S> {
    fn drop(&mut self) {
        // It can hang in a write to a gateway that takes nothing any more.
        self.writer.abort();
    }
}

/// The parts of a message that matter here. Everything else is passed on unread.
#[derive(Deserialize)]
struct Message {
    id: Option<Value>,
    method: Option<String>,
    params: Option<Params>,
}

#[derive(Deserialize)]
struct Params {
    #[serde(rename = "requestId")]
    request_id: Option<Value>,
    #[serde(rename = "_meta")]
    meta: Option<Value>,
}

/// What happens to an open request of the app when the connection ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Initialize,
    /// Goes on under its id on the next connection.
    Listen {
        acknowledged: bool,
    },
    Ping,
    /// Changes nothing, so it can be sent again.
    Repeatable,
    /// May have changed something, so it is never sent again.
    Once,
}

impl Kind {
    fn of(method: &str) -> Self {
        match method {
            "initialize" => Self::Initialize,
            "subscriptions/listen" => Self::Listen {
                acknowledged: false,
            },
            "ping" => Self::Ping,
            "server/discover" | "tools/list" | "prompts/list" => Self::Repeatable,
            _ => Self::Once,
        }
    }
}

/// A request of the app that went out and has no answer yet.
struct OpenRequest {
    id: Value,
    kind: Kind,
    /// Kept only if the request can be sent again.
    line: Vec<u8>,
}

/// A request of the app that wasn't sent yet.
struct Waiting {
    id: Value,
    line: Vec<u8>,
    until: time::Instant,
}

/// The app's `initialize`, to greet the next connection with it.
struct Initialize {
    id: Value,
    line: Vec<u8>,
    /// The MCP version of the answer, which the app goes by.
    version: Option<Value>,
}

/// What the next connection begins with.
struct Resumed {
    to_gateway: VecDeque<Vec<u8>>,
    to_app: Vec<Vec<u8>>,
}

/// What this program remembers of the messages it passes.
#[derive(Default)]
struct Session {
    /// How many connections to the gateway have ended.
    ended: u64,
    /// Whether the first connection brought any message.
    heard: bool,
    initialize: Option<Initialize>,
    /// The app's notification that it is initialized.
    initialized: Option<Vec<u8>>,
    open: Vec<OpenRequest>,
    waiting: VecDeque<Waiting>,
    /// The open requests of the gateway to the app: the id the app knows, and
    /// the gateway's own.
    questions: Vec<(Value, Value)>,
}

impl Session {
    /// What of a message from the app goes to the gateway.
    fn pass_to_gateway(&mut self, line: Vec<u8>, until: time::Instant) -> Option<GatewayLine> {
        let Ok(message) = serde_json::from_slice::<Message>(&line) else {
            return Some(GatewayLine {
                line,
                tool_until: None,
            });
        };
        let tool_until = (message.method.as_deref() == Some("tools/call") && message.id.is_some())
            .then_some(until);
        match (message.method.as_deref(), message.id) {
            (Some(method), Some(id)) => {
                let kind = Kind::of(method);
                if kind == Kind::Initialize {
                    self.initialize = Some(Initialize {
                        id: id.clone(),
                        line: line.clone(),
                        version: None,
                    });
                }
                let again = matches!(kind, Kind::Listen { .. } | Kind::Repeatable);
                self.open.push(OpenRequest {
                    id,
                    kind,
                    line: if again { line.clone() } else { Vec::new() },
                });
                Some(line)
            }
            (Some(CANCELLED), None) => {
                let request = message.params.and_then(|params| params.request_id);
                let is_open = self.forget_request(request.as_ref()).is_some();
                // Its request may have ended with an earlier connection.
                (is_open || self.ended == 0).then_some(line)
            }
            (Some(INITIALIZED), None) => {
                self.initialized = Some(line.clone());
                Some(line)
            }
            // A gateway ends a session that begins with a notification, and
            // without `initialize` this can be the first message.
            (Some(_), None) => (self.ended == 0 || self.initialize.is_some()).then_some(line),
            (None, Some(id)) => match self.questions.iter().position(|(shown, _)| *shown == id) {
                Some(at) => {
                    let (_, asked) = self.questions.swap_remove(at);
                    self.with_id(line, "/id", asked)
                }
                None => (self.ended == 0).then_some(line),
            },
            (None, None) => Some(line),
        }
        .map(|line| GatewayLine { line, tool_until })
    }

    /// What a message from the gateway becomes for the app.
    fn pass_to_app(&mut self, line: Vec<u8>) -> Vec<Vec<u8>> {
        self.heard = true;
        let Ok(message) = serde_json::from_slice::<Message>(&line) else {
            return vec![line];
        };
        let line = match (message.method.as_deref(), message.id) {
            (Some(_), Some(asked)) => {
                let shown = if self.ended == 0 {
                    asked.clone()
                } else {
                    Value::from(format!("ck-{}-{asked}", self.ended))
                };
                self.questions.push((shown.clone(), asked));
                self.with_id(line, "/id", shown)
            }
            (Some(CANCELLED), None) => {
                let request = message.params.and_then(|params| params.request_id);
                match self
                    .questions
                    .iter()
                    .position(|(_, asked)| Some(asked) == request.as_ref())
                {
                    Some(at) => {
                        let (shown, _) = self.questions.swap_remove(at);
                        self.with_id(line, "/params/requestId", shown)
                    }
                    None => {
                        self.forget_request(request.as_ref());
                        Some(line)
                    }
                }
            }
            (Some(SUBSCRIBED), None) => {
                let meta = message.params.and_then(|params| params.meta);
                let id = meta
                    .as_ref()
                    .map(|meta| &meta["io.modelcontextprotocol/subscriptionId"]);
                let listen = self
                    .open
                    .iter_mut()
                    .find(|request| Some(&request.id) == id)
                    .map(|request| &mut request.kind);
                match listen {
                    // The app has seen this stream begin already.
                    Some(Kind::Listen { acknowledged: true }) => {
                        return changes_of_stream(&line, meta.as_ref())
                    }
                    Some(kind) => *kind = Kind::Listen { acknowledged: true },
                    None => {}
                }
                Some(line)
            }
            (None, Some(id)) => {
                let kind = self.forget_request(Some(&id)).map(|request| request.kind);
                if kind == Some(Kind::Initialize) {
                    self.set_version(&line);
                }
                Some(line)
            }
            _ => Some(line),
        };
        line.into_iter().collect()
    }

    /// Settles what can't go on without the connection that ended.
    fn connection_ended(&mut self) -> Vec<Vec<u8>> {
        self.ended += 1;
        let mut to_app = Vec::new();
        for (shown, _) in std::mem::take(&mut self.questions) {
            to_app.push(line_of(&json!({
                "jsonrpc": "2.0",
                "method": CANCELLED,
                "params": { "requestId": shown, "reason": "CortexKit restarted" },
            })));
        }
        let until = time::Instant::now() + SERVICE_WAIT;
        let mut waiting = VecDeque::new();
        for request in std::mem::take(&mut self.open) {
            match request.kind {
                Kind::Initialize | Kind::Listen { .. } => self.open.push(request),
                Kind::Ping => to_app.push(pong(&request.id)),
                Kind::Repeatable => waiting.push_back(Waiting {
                    id: request.id,
                    line: request.line,
                    until,
                }),
                Kind::Once => to_app.push(error_line(&request.id, call_lost_error())),
            }
        }
        waiting.append(&mut self.waiting);
        self.waiting = waiting;
        to_app
    }

    /// Takes a message of the app while there is no connection. Returns what to
    /// answer at once.
    fn hold(&mut self, line: Vec<u8>, now: time::Instant) -> Option<Vec<u8>> {
        let message = serde_json::from_slice::<Message>(&line).ok()?;
        match (message.method.as_deref(), message.id) {
            // The app may take a missing answer for the end of this program.
            (Some("ping"), Some(id)) => return Some(pong(&id)),
            (Some(_), Some(id)) => self.waiting.push_back(Waiting {
                id,
                line,
                until: now + SERVICE_WAIT,
            }),
            (Some(CANCELLED), None) => {
                let request = message.params?.request_id?;
                self.waiting.retain(|waiting| waiting.id != request);
                self.forget_request(Some(&request));
            }
            (Some(INITIALIZED), None) => self.initialized = Some(line),
            // Answers and notifications belong to the connection that ended.
            _ => {}
        }
        None
    }

    /// Answers the requests that have waited long enough.
    fn expired(&mut self, now: time::Instant) -> Vec<Vec<u8>> {
        let mut answers = Vec::new();
        self.waiting.retain(|waiting| {
            let expired = waiting.until <= now;
            if expired {
                let error = RelayNotSent::Unavailable {
                    waited_a_minute: true,
                };
                answers.push(error_line(&waiting.id, relay_error_to_mcp(error.into())));
            }
            !expired
        });
        answers
    }

    /// The first request on a new connection, with its id.
    fn greeting(&self) -> (Value, Vec<u8>) {
        match &self.initialize {
            Some(initialize) => (initialize.id.clone(), initialize.line.clone()),
            // An app without `initialize` says everything in each request.
            None => {
                let id = Value::from("ck-hello");
                let ping = line_of(&json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }));
                (id, ping)
            }
        }
    }

    /// Goes on with the connection that gave `answer` to the greeting.
    fn resume(&mut self, answer: Value) -> Result<Resumed> {
        let mut to_gateway = VecDeque::new();
        let mut to_app = Vec::new();
        let first_answer = self
            .open
            .iter()
            .position(|request| request.kind == Kind::Initialize);
        if let Some(at) = first_answer {
            self.open.swap_remove(at);
            let line = line_of(&answer);
            self.set_version(&line);
            to_app.push(line);
        } else if let Some(initialize) = &self.initialize {
            let version = &answer["result"]["protocolVersion"];
            if initialize.version.as_ref() != Some(version) {
                return Err(other_error(format!(
                    "the gateway now chooses MCP {version} for this app, which was told {:?}",
                    initialize.version
                )));
            }
        }
        if let Some(initialized) = &self.initialized {
            to_gateway.push_back(initialized.clone());
            to_app.extend(["tools", "prompts"].map(|list| changed(list, None)));
        }
        for request in &self.open {
            to_gateway.push_back(request.line.clone());
        }
        Ok(Resumed { to_gateway, to_app })
    }

    fn forget_request(&mut self, id: Option<&Value>) -> Option<OpenRequest> {
        let at = self
            .open
            .iter()
            .position(|request| Some(&request.id) == id)?;
        Some(self.open.remove(at))
    }

    fn set_version(&mut self, answer: &[u8]) {
        if let (Some(initialize), Ok(answer)) = (
            &mut self.initialize,
            serde_json::from_slice::<Value>(answer),
        ) {
            initialize.version = answer.pointer("/result/protocolVersion").cloned();
        }
    }

    /// The message with another id at `place`. On the first connection the ids
    /// stay, and with them every byte.
    fn with_id(&self, line: Vec<u8>, place: &str, id: Value) -> Option<Vec<u8>> {
        if self.ended == 0 {
            return Some(line);
        }
        let mut message = serde_json::from_slice::<Value>(&line).ok()?;
        *message.pointer_mut(place)? = id;
        Some(line_of(&message))
    }
}

/// The lists that a `subscriptions/listen` stream asked for, as changed. The
/// stream was `acknowledged` again on a new connection.
fn changes_of_stream(acknowledged: &[u8], meta: Option<&Value>) -> Vec<Vec<u8>> {
    let accepted = serde_json::from_slice::<Value>(acknowledged).unwrap_or_default();
    let accepted = &accepted["params"]["notifications"];
    ["tools", "prompts"]
        .into_iter()
        .filter(|list| accepted[format!("{list}ListChanged")] == true)
        .map(|list| changed(list, meta))
        .collect()
}

fn changed(list: &str, meta: Option<&Value>) -> Vec<u8> {
    let mut message = json!({
        "jsonrpc": "2.0",
        "method": format!("notifications/{list}/list_changed"),
    });
    if let Some(meta) = meta {
        message["params"] = json!({ "_meta": meta });
    }
    line_of(&message)
}

fn call_lost_error() -> ErrorData {
    ErrorData::internal_error(
        CALL_LOST_MESSAGE,
        Some(json!({
            "subc_code": SUBC_CONNECTION_LOST_CODE,
            "send_outcome": "outcome_unknown",
            "request_dispatched": true,
        })),
    )
}

fn error_line(id: &Value, error: ErrorData) -> Vec<u8> {
    line_of(&json!({ "jsonrpc": "2.0", "id": id, "error": error }))
}

fn pong(id: &Value) -> Vec<u8> {
    line_of(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
}

fn line_of(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

#[cfg(test)]
mod tests;
