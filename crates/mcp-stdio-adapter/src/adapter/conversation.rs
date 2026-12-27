//! The conversation with one child. Many calls share its two pipes, and an
//! answer finds its call by the id the adapter gave the request.

use std::{
    collections::BTreeMap,
    future::{poll_fn, Future},
    process::ExitStatus,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::{mpsc, oneshot, watch, Notify, OwnedSemaphorePermit},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::room::Room;

/// Replies to the child's own requests that may wait to be written. A child
/// that asks more without reading its input isn't read any further.
const WAITING_REPLIES: usize = 64;

/// How a call ended without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CallEnd {
    /// Not one byte of the request was written, so it can go to another child.
    NotSent,
    /// The child ended after the request was written, or while it was.
    OutcomeUnknown,
    /// The child sent something that can't be read.
    Framing { observed_bytes: u64 },
    /// The caller stopped waiting.
    GivenUp { sent: bool },
}

/// Why reading a child's output stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputEnd {
    Framing { observed_bytes: u64 },
    Closed,
}

pub(super) struct Conversation {
    process: Mutex<Child>,
    talk: Mutex<Talk>,
    lines: mpsc::UnboundedSender<Line>,
    /// Tells the task that looks after this child to look at it again.
    pub(super) changed: Notify,
    /// Set once the process has ended: its exit code, if it has one.
    exit: watch::Sender<Option<Option<i32>>>,
    /// Cancelled when the child is gone and its place was given up.
    pub(super) ended: CancellationToken,
    room: Arc<Room>,
    ping_answer_budget: Duration,
    ceiling_bytes: u64,
}

struct Talk {
    next_id: u64,
    running: BTreeMap<u64, Running>,
    /// Until then the child gets nothing but `initialize`.
    initialized_at: Option<Instant>,
    /// When the last running call ended.
    idle_since: Instant,
    /// Set by a ping until the child sends anything. After this moment the
    /// child counts as stuck.
    answer_due: Option<Instant>,
    /// The process ended or its output closed.
    gone: bool,
    /// Gets no new calls. The running ones may finish.
    retired: bool,
    /// Retired, and no call is left.
    ending: bool,
    /// Who takes over the place of this child.
    heir: Option<oneshot::Sender<OwnedSemaphorePermit>>,
}

struct Running {
    /// The request until its first byte is about to be written. It waits here
    /// and not in the queue, so a call that is given up lets go of it even
    /// while the child reads nothing.
    unsent: Option<Arc<Value>>,
    end: oneshot::Sender<Result<Value, CallEnd>>,
}

impl Running {
    fn sent(&self) -> bool {
        self.unsent.is_none()
    }
}

enum Line {
    Request { id: u64 },
    Notice(Value),
}

/// The ends of the two queues that the reading and the writing task need.
pub(super) struct Queues {
    lines: mpsc::UnboundedReceiver<Line>,
    replies: (mpsc::Sender<Value>, mpsc::Receiver<Value>),
}

impl Conversation {
    pub(super) fn new(
        process: Child,
        room: Arc<Room>,
        ping_answer_budget: Duration,
        ceiling_bytes: u64,
    ) -> (Arc<Self>, Queues) {
        let (lines, written) = mpsc::unbounded_channel();
        let conversation = Arc::new(Self {
            process: Mutex::new(process),
            talk: Mutex::new(Talk {
                next_id: 0,
                running: BTreeMap::new(),
                initialized_at: None,
                idle_since: Instant::now(),
                answer_due: None,
                gone: false,
                retired: false,
                ending: false,
                heir: None,
            }),
            lines,
            changed: Notify::new(),
            exit: watch::Sender::new(None),
            ended: CancellationToken::new(),
            room,
            ping_answer_budget,
            ceiling_bytes,
        });
        let queues = Queues {
            lines: written,
            replies: mpsc::channel(WAITING_REPLIES),
        };
        (conversation, queues)
    }

    fn talk(&self) -> MutexGuard<'_, Talk> {
        self.talk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn process(&self) -> MutexGuard<'_, Child> {
        self.process
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- Calls ----

    /// Queues a request. `None` if this child can't take one any more.
    pub(super) fn begin(self: &Arc<Self>, payload: &Arc<Value>) -> Option<RunningCall> {
        let mut talk = self.talk();
        if talk.retired || talk.gone {
            return None;
        }
        let id = talk.take_id();
        self.lines.send(Line::Request { id }).ok()?;
        let (end, ended) = oneshot::channel();
        let unsent = Some(Arc::clone(payload));
        talk.running.insert(id, Running { unsent, end });
        Some(RunningCall {
            child: Arc::clone(self),
            id,
            ended,
        })
    }

    /// The caller of `id` stopped waiting. Returns whether the request was sent,
    /// or `None` if the call had already ended.
    fn give_up(&self, id: u64) -> Option<bool> {
        let mut talk = self.talk();
        let call = talk.running.remove(&id)?;
        // A child must not be asked to cancel `initialize`.
        if call.sent() && talk.initialized_at.is_some() && !talk.gone {
            let _ = self.lines.send(Line::Notice(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": "the caller stopped waiting"},
            })));
            if !talk.retired {
                let ping = json!({"jsonrpc": "2.0", "id": talk.take_id(), "method": "ping"});
                let _ = self.lines.send(Line::Notice(ping));
                let due = Instant::now() + self.ping_answer_budget;
                talk.answer_due.get_or_insert(due);
                self.changed.notify_one();
            }
        }
        self.after_a_call(&mut talk);
        Some(call.sent())
    }

    /// Hands an answer to the call that waits for it.
    fn answer(&self, id: u64, response: Value) {
        let mut talk = self.talk();
        if let Some(call) = talk.running.remove(&id) {
            let _ = call.end.send(Ok(response));
            self.after_a_call(&mut talk);
        }
    }

    /// Whether an answer with this id can be one. A child may still answer a
    /// call that was given up, and could name an id it was never sent.
    fn waits_for(&self, id: u64) -> bool {
        self.talk().running.get(&id).is_some_and(Running::sent)
    }

    /// The child is gone: ends every call that still runs on it.
    pub(super) fn end_calls(&self, end: CallEnd) {
        let mut talk = self.talk();
        talk.gone = true;
        for (_, call) in std::mem::take(&mut talk.running) {
            let end = if call.sent() { end } else { CallEnd::NotSent };
            let _ = call.end.send(Err(end));
        }
        self.after_a_call(&mut talk);
    }

    /// Ends one call whose request could not be written completely.
    pub(super) fn end_call(&self, id: u64, end: CallEnd) {
        let mut talk = self.talk();
        if let Some(call) = talk.running.remove(&id) {
            let _ = call.end.send(Err(end));
            self.after_a_call(&mut talk);
        }
    }

    fn after_a_call(&self, talk: &mut Talk) {
        if talk.running.is_empty() {
            talk.idle_since = Instant::now();
            self.end_if_unused(talk);
            self.changed.notify_one();
        }
    }

    fn end_if_unused(&self, talk: &mut Talk) {
        if talk.retired && talk.running.is_empty() && !talk.ending {
            talk.ending = true;
            self.room.begin_ending();
        }
    }

    /// Writes a message that expects no answer.
    pub(super) fn notify(&self, message: Value) {
        let _ = self.lines.send(Line::Notice(message));
    }

    // ---- The child's life ----

    /// From now on the child may get calls. Returns false if it is already gone.
    pub(super) fn set_initialized(&self) -> bool {
        let mut talk = self.talk();
        let now = Instant::now();
        talk.initialized_at = Some(now);
        talk.idle_since = now;
        !talk.gone
    }

    pub(super) fn initialized_at(&self) -> Option<Instant> {
        self.talk().initialized_at
    }

    /// Gives the child no more calls. It is ended when the running ones have
    /// ended. Requests it was not sent yet go to another child.
    pub(super) fn retire(&self) {
        let mut talk = self.talk();
        talk.retired = true;
        let (sent, unsent): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut talk.running)
            .into_iter()
            .partition(|(_, call)| call.sent());
        talk.running = sent;
        for (_, call) in unsent {
            let _ = call.end.send(Err(CallEnd::NotSent));
        }
        self.end_if_unused(&mut talk);
        self.changed.notify_one();
    }

    /// Like [`Self::retire`]. The child's place then goes to `heir`.
    pub(super) fn retire_for(&self, heir: oneshot::Sender<OwnedSemaphorePermit>) {
        self.talk().heir = Some(heir);
        self.retire();
    }

    pub(super) fn take_heir(&self) -> Option<oneshot::Sender<OwnedSemaphorePermit>> {
        self.talk().heir.take()
    }

    pub(super) fn is_ending(&self) -> bool {
        self.talk().ending
    }

    /// Since when no call has run, or `None` while one does.
    pub(super) fn idle_since(&self) -> Option<Instant> {
        let talk = self.talk();
        talk.running.is_empty().then_some(talk.idle_since)
    }

    /// Starts the idle time again, for a caller that left before its call began.
    pub(super) fn touch(&self) {
        self.talk().idle_since = Instant::now();
        self.changed.notify_one();
    }

    /// When the child counts as stuck unless something comes from it.
    pub(super) fn answer_due(&self) -> Option<Instant> {
        let talk = self.talk();
        talk.answer_due.filter(|_| !talk.retired)
    }

    // ---- The process ----

    /// Whether the process has ended. A process that can't be asked counts too.
    pub(super) fn has_exited(&self) -> bool {
        !matches!(self.process().try_wait(), Ok(None))
    }

    /// Completes when the process has ended.
    ///
    /// Each poll makes a new wait and drops it, so the process stays behind its
    /// lock while the task sleeps. The process itself remembers which task to
    /// wake, so only the task that looks after the child may call this.
    pub(super) async fn exited(&self) -> std::io::Result<ExitStatus> {
        poll_fn(|context| {
            let mut process = self.process();
            let wait = std::pin::pin!(process.wait());
            wait.poll(context)
        })
        .await
    }

    pub(super) fn note_exit(&self, status: std::io::Result<ExitStatus>) {
        self.talk().gone = true;
        let code = status.ok().and_then(|status| status.code());
        self.exit.send_replace(Some(code));
    }

    /// Whether a child that closed its output also exited with `code`. The two
    /// happen together, so the wait only covers the gap between them.
    pub(super) async fn ended_with(&self, code: i32) -> bool {
        let mut exit = self.exit.subscribe();
        let ended = timeout(
            Duration::from_millis(500),
            exit.wait_for(|exit| exit.is_some()),
        )
        .await;
        matches!(ended, Ok(Ok(exit)) if *exit == Some(Some(code)))
    }

    pub(super) fn kill(&self) {
        let _ = self.process().start_kill();
    }

    // ---- The pipes ----

    /// Reads the child's output until it ends or can't be read.
    async fn read_lines(
        self: Arc<Self>,
        stdout: ChildStdout,
        replies: mpsc::Sender<Value>,
        tools_changed: impl Fn(&Arc<Self>),
    ) -> OutputEnd {
        let mut stdout = BufReader::new(stdout);
        loop {
            let frame = match read_frame(&mut stdout, self.ceiling_bytes).await {
                Ok(frame) => frame,
                Err(end) => return end,
            };
            // Whatever it says, the child isn't stuck.
            self.talk().answer_due = None;
            let Ok(message) = serde_json::from_slice::<Value>(&frame) else {
                return OutputEnd::Framing {
                    observed_bytes: frame.len() as u64,
                };
            };
            // JSON-RPC requests and responses have independent id spaces. A server's
            // ping can reuse our call id without becoming the call's terminal reply.
            if let Some(method) = message.get("method") {
                if let Some(id) = message.get("id") {
                    let reply = if method.as_str() == Some("ping") {
                        json!({"jsonrpc":"2.0", "id":id, "result":{}})
                    } else {
                        json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601, "message":"client method not supported"}})
                    };
                    let _ = replies.send(reply).await;
                } else if method.as_str() == Some("notifications/tools/list_changed") {
                    // Process this in stdout order, before releasing any later
                    // reply that might otherwise put the stale list back.
                    tools_changed(&self);
                }
                continue;
            }
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if !self.waits_for(id) {
                continue;
            }
            if message.get("result").is_none() && message.get("error").is_none() {
                return OutputEnd::Framing { observed_bytes: 0 };
            }
            self.answer(id, message);
        }
    }

    /// Writes one whole line after the other. Ends only if the child can't be
    /// written to, and then names the request it was writing.
    async fn write_lines(
        self: Arc<Self>,
        mut stdin: ChildStdin,
        mut lines: mpsc::UnboundedReceiver<Line>,
        mut replies: mpsc::Receiver<Value>,
    ) -> Option<u64> {
        loop {
            let line = tokio::select! {
                Some(line) = lines.recv() => line,
                Some(reply) = replies.recv() => Line::Notice(reply),
                else => return None,
            };
            let (id, json) = match line {
                Line::Notice(message) => (None, serde_json::to_vec(&message)),
                Line::Request { id } => {
                    let unsent = self
                        .talk()
                        .running
                        .get_mut(&id)
                        .and_then(|call| call.unsent.take());
                    // Without one, its caller stopped waiting before it was sent.
                    let Some(payload) = unsent else { continue };
                    let request = ChildRequest {
                        payload: &payload,
                        id,
                    };
                    (Some(id), serde_json::to_vec(&request))
                }
            };
            if write_json_line(&mut stdin, json).await.is_err() {
                return id;
            }
        }
    }
}

impl Talk {
    /// Ids are never used twice for one child, so a late answer can't be taken
    /// for the answer to another call.
    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

/// The two tasks that serve a child's pipes.
pub(super) struct Pipes {
    pub(super) reading: tokio::task::JoinHandle<OutputEnd>,
    pub(super) writing: tokio::task::JoinHandle<Option<u64>>,
}

impl Queues {
    pub(super) fn serve(
        self,
        child: &Arc<Conversation>,
        stdin: ChildStdin,
        stdout: ChildStdout,
        tools_changed: impl Fn(&Arc<Conversation>) + Send + 'static,
    ) -> Pipes {
        let (reply, replies) = self.replies;
        Pipes {
            reading: tokio::spawn(Arc::clone(child).read_lines(stdout, reply, tools_changed)),
            writing: tokio::spawn(Arc::clone(child).write_lines(stdin, self.lines, replies)),
        }
    }
}

/// A call that runs on a child. Dropping it gives the call up.
pub(super) struct RunningCall {
    child: Arc<Conversation>,
    id: u64,
    ended: oneshot::Receiver<Result<Value, CallEnd>>,
}

impl RunningCall {
    pub(super) async fn ended(&mut self) -> Result<Value, CallEnd> {
        (&mut self.ended)
            .await
            .unwrap_or(Err(CallEnd::OutcomeUnknown))
    }

    /// Stops waiting. The call may have ended just before.
    pub(super) async fn give_up(mut self) -> Result<Value, CallEnd> {
        match self.child.give_up(self.id) {
            Some(sent) => Err(CallEnd::GivenUp { sent }),
            None => self.ended().await,
        }
    }
}

impl Drop for RunningCall {
    fn drop(&mut self) {
        self.child.give_up(self.id);
    }
}

async fn write_json_line(
    stdin: &mut ChildStdin,
    json: serde_json::Result<Vec<u8>>,
) -> std::io::Result<()> {
    let mut bytes = json.map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    stdin.write_all(&bytes).await?;
    stdin.flush().await
}

/// Reads one line without its end, and nothing of the next one.
async fn read_frame(
    stdout: &mut (impl AsyncBufRead + Unpin),
    ceiling_bytes: u64,
) -> Result<Vec<u8>, OutputEnd> {
    let mut frame = Vec::new();
    loop {
        let read = match stdout.fill_buf().await {
            Ok([]) | Err(_) => return Err(OutputEnd::Closed),
            Ok(read) => read,
        };
        let end = read.iter().position(|byte| *byte == b'\n');
        let part = &read[..end.unwrap_or(read.len())];
        if (frame.len() + part.len()) as u64 > ceiling_bytes {
            // The first byte too many ends the line, however many came with it.
            return Err(OutputEnd::Framing {
                observed_bytes: ceiling_bytes + 1,
            });
        }
        frame.extend_from_slice(part);
        let used = part.len() + usize::from(end.is_some());
        stdout.consume(used);
        if end.is_some() {
            return Ok(frame);
        }
    }
}

/// A call's `payload` as the JSON-RPC request `id` of a child. The payload is
/// only borrowed: it can be large, and may have to go to another child.
struct ChildRequest<'a> {
    payload: &'a Value,
    id: u64,
}

impl Serialize for ChildRequest<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let payload = self
            .payload
            .as_object()
            .expect("validated route payload is an object");
        let mut request = serializer.serialize_map(None)?;
        request.serialize_entry("jsonrpc", "2.0")?;
        request.serialize_entry("id", &self.id)?;
        for (name, value) in payload {
            if name != "jsonrpc" && name != "id" {
                request.serialize_entry(name, value)?;
            }
        }
        request.end()
    }
}

#[cfg(test)]
mod tests;
