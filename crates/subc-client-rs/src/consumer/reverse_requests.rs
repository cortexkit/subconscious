//! Answering the questions that a module asks on a route, and withdrawing them.

use std::{collections::HashMap, sync::Arc};

use subc_protocol::{ErrorBody, Flags, Frame, FrameType, Priority};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    reverse_request_registries, ReverseRequestContext, ReverseRequestHandler,
    ReverseRequestRegistry, Shared, WriteCommand, REVERSE_REQUEST_UNHANDLED,
};
use crate::RouteHandle;

/// What this consumer keeps for a route's questions, from its opening to its end.
pub(super) struct RouteQuestions {
    pub(super) registry: ReverseRequestRegistry,
    /// The questions that are being answered, by the module's own numbers. An
    /// equal number of this consumer's requests names something else. Whoever
    /// takes a question out decides how it ends: its answer or its withdrawal.
    pub(super) open: HashMap<u64, Arc<CancellationToken>>,
}

impl RouteQuestions {
    pub(super) fn new(registry: ReverseRequestRegistry) -> Self {
        Self {
            registry,
            open: HashMap::new(),
        }
    }
}

/// Take up a question if the route has a handler for it. The token ends when the
/// module takes the question back or the route ends.
fn open_question(
    handle: RouteHandle,
    family: &str,
    corr: u64,
) -> Option<(ReverseRequestHandler, Arc<CancellationToken>)> {
    let mut routes = reverse_request_registries()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let questions = routes.get_mut(&handle.reverse_request_registry_id())?;
    let handler = questions.registry.handler(family)?;
    let withdrawn = Arc::clone(questions.open.entry(corr).or_default());
    Some((handler, withdrawn))
}

/// Take a question out to answer it. False if it was withdrawn or its route has
/// ended. The number alone doesn't show that, because the module can use it again.
fn claim_question(handle: RouteHandle, corr: u64, withdrawn: &Arc<CancellationToken>) -> bool {
    let mut routes = reverse_request_registries()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(questions) = routes.get_mut(&handle.reverse_request_registry_id()) else {
        return false;
    };
    let is_open = questions
        .open
        .get(&corr)
        .is_some_and(|open| Arc::ptr_eq(open, withdrawn));
    if is_open {
        questions.open.remove(&corr);
    }
    is_open
}

/// The module no longer waits for its question. The task that runs the handler
/// answers with an error.
pub(super) fn withdraw_reverse_request(handle: RouteHandle, corr: u64) {
    let withdrawn = reverse_request_registries()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_mut(&handle.reverse_request_registry_id())
        .and_then(|questions| questions.open.remove(&corr));
    if let Some(withdrawn) = withdrawn {
        withdrawn.cancel();
    }
}

/// The writer of the connection that a question came on, while its route is open.
/// One lock covers both, or a reconnect in between would put the answer on the new
/// connection, where the same channel can belong to another module.
fn answer_writer(shared: &Shared, handle: RouteHandle) -> Option<mpsc::Sender<WriteCommand>> {
    let inner = shared.lock_inner();
    if inner.route_epochs.get(&handle.channel) != Some(&handle) {
        return None;
    }
    inner.writer.clone()
}

pub(super) fn dispatch_reverse_request(shared: &Arc<Shared>, frame: Frame, handle: RouteHandle) {
    let corr = frame.header.corr;
    let method = serde_json::from_slice::<serde_json::Value>(&frame.body)
        .ok()
        .and_then(|body| body.get("method")?.as_str().map(str::to_string));
    let method_family = method
        .as_deref()
        .and_then(|method| method.split('/').next())
        .filter(|family| !family.is_empty())
        .map(str::to_string);
    // Before the reader goes on, because the next frame can be the question's Cancel.
    let question = method_family
        .as_deref()
        .and_then(|family| open_question(handle, family, corr));
    let shared = Arc::clone(shared);

    tokio::spawn(async move {
        let (frame_type, body) =
            if let (Some((handler, withdrawn)), Some(method)) = (question, method) {
                let request_body = frame.body.clone();
                let handler_withdrawn = withdrawn.as_ref().clone();
                let answer = tokio::spawn(async move {
                    let context = ReverseRequestContext { corr, method };
                    handler(request_body, context, handler_withdrawn).await
                });
                // A handler that doesn't watch the token runs on, and its answer is dropped.
                let answer = tokio::select! {
                    biased;
                    () = withdrawn.cancelled() => None,
                    answer = answer => Some(answer),
                };
                #[cfg(test)]
                test_hook::run(test_hook::Step::Answered);
                // The withdrawal can come between the handler's end and this line.
                let answer = answer.filter(|_| claim_question(handle, corr, &withdrawn));
                match answer {
                    Some(Ok(Ok(body))) => (FrameType::Response, body),
                    Some(Ok(Err(err))) => refusal(REVERSE_REQUEST_UNHANDLED, err.to_string()),
                    Some(Err(err)) => refusal(REVERSE_REQUEST_UNHANDLED, join_error_message(err)),
                    None => refusal("cancelled", "the question was withdrawn".to_string()),
                }
            } else {
                let message = method_family.map_or_else(
                    || "reverse request has no valid method".to_string(),
                    |family| format!("no reverse-request handler is registered for {family}"),
                );
                refusal(REVERSE_REQUEST_UNHANDLED, message)
            };

        let Some(writer) = answer_writer(&shared, handle) else {
            return;
        };
        #[cfg(test)]
        test_hook::run(test_hook::Step::RouteChecked);
        let reply = match Frame::build_with_version(
            frame.header.ver,
            frame_type,
            Flags::new(false, Priority::Interactive, false),
            handle.channel,
            handle.epoch,
            corr,
            body,
        ) {
            Ok(reply) => reply,
            Err(_) => return,
        };
        let _ = writer
            .send(WriteCommand {
                frame: reply,
                pending: None,
            })
            .await;
    });
}

fn refusal(code: &str, message: String) -> (FrameType, Vec<u8>) {
    (
        FrameType::Error,
        serde_json::to_vec(&ErrorBody::new(code, message)).unwrap_or_default(),
    )
}

fn join_error_message(error: tokio::task::JoinError) -> String {
    if !error.is_panic() {
        return error.to_string();
    }
    let payload = error.into_panic();
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    "reverse-request handler panicked".to_string()
}

/// Lets a test do something at a step of the answer where another thread could.
#[cfg(test)]
pub(super) mod test_hook {
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::consumer) enum Step {
        /// The handler's answer is there, but the question still counts as open.
        Answered,
        /// The route was found open, but the answer isn't sent yet.
        RouteChecked,
    }

    type Hook = (Step, Box<dyn FnOnce()>);
    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(in crate::consumer) fn set(step: Step, action: impl FnOnce() + 'static) {
        HOOK.with(|hook| assert!(hook.replace(Some((step, Box::new(action)))).is_none()));
    }

    pub(super) fn run(step: Step) {
        let hook = HOOK.with(|hook| hook.borrow_mut().take_if(|(expected, _)| *expected == step));
        if let Some((_, action)) = hook {
            action();
        }
    }
}
