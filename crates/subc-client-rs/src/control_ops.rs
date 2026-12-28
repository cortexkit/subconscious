use super::*;

pub(crate) fn validate(ops: Vec<String>) -> Result<Vec<String>, SubcModuleError> {
    let mut seen = std::collections::HashSet::new();
    for op in &ops {
        let valid = !op.is_empty()
            && op
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
            && op.split(['.', '/']).all(|segment| !segment.is_empty());
        if !valid
            || matches!(
                op.as_str(),
                "health.check" | "config.review" | PRESENCE_REQUEST_OP | "route.bind"
            )
            || !seen.insert(op)
        {
            return Err(SubcModuleError::InvalidControlOp(op.clone()));
        }
    }
    Ok(ops)
}

enum ControlRequest {
    Presence(PresenceRequestForm),
    Custom(String, serde_json::Value),
}

impl ControlRequest {
    /// Whether this is a card that stands until a person answers it.
    fn waits_for_a_person(&self) -> bool {
        matches!(self, Self::Custom(op, body)
            if op == subc_protocol::consent::CONSENT_V1 && body.get("waits") == Some(&true.into()))
    }
}

enum PresenceRequestForm {
    Device(PresenceRequest),
    AnyDevice(AnyDevicePresenceRequest),
    Review(PresenceReviewRequest),
}

impl PresenceRequestForm {
    fn decode(
        body: &serde_json::Value,
        bytes: &[u8],
        handle: &ModuleHandle,
    ) -> Result<Self, ErrorBody> {
        if PresenceReviewRequest::has_review_fields(body) {
            return PresenceReviewRequest::decode(body, bytes, handle).map(Self::Review);
        }
        let bad_request = || ErrorBody::new("bad_request", "invalid presence.request body");
        if body.get("any_device").is_some() {
            serde_json::from_slice(bytes)
                .map(Self::AnyDevice)
                .map_err(|_| bad_request())
        } else if body.get("device").is_none() {
            Err(bad_request())
        } else {
            serde_json::from_slice(bytes)
                .map(Self::Device)
                .map_err(|_| ErrorBody::new("invalid_request", "invalid presence.request body"))
        }
    }

    async fn serve<H: ModuleHandler>(self, handler: &H, cancel: CancellationToken) -> ControlReply {
        match self {
            Self::Device(request) => {
                ControlReply::Presence(handler.presence_request(request, cancel).await)
            }
            Self::AnyDevice(request) => {
                ControlReply::Presence(handler.any_device_presence_request(request, cancel).await)
            }
            Self::Review(request) => {
                ControlReply::PresenceReview(request.serve(handler, cancel).await)
            }
        }
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum ControlReply {
    Presence(PresenceReply),
    PresenceReview(subc_protocol::session::PresenceReviewAnswer),
    Custom(serde_json::Value),
}

pub(crate) async fn request<H: ModuleHandler>(
    frame: &Frame,
    egress: &mpsc::Sender<Frame>,
    handler: Arc<H>,
    dispatcher: &RequestDispatcher,
    handle: &ModuleHandle,
) -> Result<bool, SubcModuleError> {
    let Some(body) = request_body(&frame.body) else {
        return Ok(false);
    };
    let Some(op) = body
        .get("op")
        .or_else(|| body.get("protocol"))
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(false);
    };
    let request = if op == PRESENCE_REQUEST_OP {
        match PresenceRequestForm::decode(&body, &frame.body, handle) {
            Ok(request) => ControlRequest::Presence(request),
            Err(error) => {
                let refusal = reply(frame, Err(error))?;
                send_outbound(egress, refusal).await?;
                return Ok(true);
            }
        }
    } else if handle
        .shared()
        .served_control_ops
        .get()
        .is_some_and(|ops| ops.iter().any(|declared| declared == op))
    {
        ControlRequest::Custom(op.to_owned(), body)
    } else {
        return Ok(false);
    };
    let slots = if request.waits_for_a_person() {
        &dispatcher.waiting_card_slots
    } else {
        &dispatcher.control_slots
    };
    let permit = match slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let reply = reply(
                frame,
                Err(ErrorBody::new(
                    "resource_exhausted",
                    "control handler slots are full",
                )),
            )?;
            send_outbound(egress, reply).await?;
            return Ok(true);
        }
    };
    let key = (frame.header.channel, frame.header.epoch, frame.header.corr);
    let cancellation = CancellationToken::new();
    {
        let mut pending = lock_in_flight(&dispatcher.in_flight)?;
        if pending.contains_key(&key) {
            return Err(SubcModuleError::DuplicateControlCorrelation(
                frame.header.corr,
            ));
        }
        pending.insert(key, cancellation.clone());
    }
    let frame = frame.clone();
    let egress = egress.clone();
    let state = dispatcher.clone();
    dispatcher.spawn(async move {
        let mut permit = Some(permit);
        let result = async {
            let outcome = catch_handler_panic(async {
                match request {
                    ControlRequest::Presence(request) => {
                        let presence = request.serve(handler.as_ref(), cancellation.clone());
                        tokio::pin!(presence);
                        let reply = tokio::select! {
                            biased;
                            () = cancellation.cancelled() => {
                                // Cancellation frees the slot without dropping the
                                // handler's future before it can close the prompt.
                                drop(permit.take());
                                presence.await
                            }
                            reply = &mut presence => reply,
                        };
                        Ok(reply)
                    }
                    ControlRequest::Custom(op, body) => handler
                        .on_control_request(&op, body, cancellation.clone())
                        .await
                        .map(ControlReply::Custom),
                }
            })
            .await;
            let panicked = outcome.is_err();
            let outcome = outcome
                .unwrap_or_else(|()| Err(ErrorBody::new("internal", "module handler panicked")));
            if !cancellation.is_cancelled() {
                let reply = reply(&frame, outcome)?;
                // Reserve outside the registry lock: a full writer queue must
                // not prevent the reader from delivering CANCEL. Commit under
                // the same lock as CANCEL so a cancelled reply cannot slip in.
                let slot = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Ok(()),
                    slot = egress.reserve() => slot.map_err(|_| SubcModuleError::WriterClosed)?,
                };
                let _pending = lock_in_flight(&state.in_flight)?;
                if !cancellation.is_cancelled() {
                    slot.send(reply);
                }
            }
            if panicked {
                return Err(SubcModuleError::HandlerPanic);
            }
            Ok(())
        }
        .await;
        if let Ok(mut pending) = state.in_flight.lock() {
            pending.remove(&key);
        }
        if let Err(error) = result {
            state.fail(error);
        }
    });
    Ok(true)
}

fn request_body(bytes: &[u8]) -> Option<serde_json::Value> {
    use serde_json::{value::RawValue, Value};

    if let Ok(body) = serde_json::from_slice(bytes) {
        return Some(body);
    }
    // A JSON number or nested value inside the optional words can be valid JSON
    // but too large for Value. Classify presence without that field; its typed
    // reader will then handle the original bytes and ignore unreadable words.
    let fields: std::collections::BTreeMap<String, &RawValue> =
        serde_json::from_slice(bytes).ok()?;
    let op = fields.get("op").or_else(|| fields.get("protocol"))?;
    if serde_json::from_str::<&str>(op.get()).ok()? != PRESENCE_REQUEST_OP {
        return None;
    }
    let fields = fields
        .into_iter()
        .filter(|(key, _)| key != "words")
        .map(|(key, value)| serde_json::from_str::<Value>(value.get()).map(|value| (key, value)))
        .collect::<Result<_, _>>()
        .ok()?;
    Some(Value::Object(fields))
}

#[test]
fn prompt_words_presence_samples_ignore_unreadable_words() {
    let valid = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vectors/operator-confirm-words-v1/presence.json"
    ));
    let malformed = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vectors/operator-confirm-words-v1/presence-malformed.json"
    ));
    let valid: PresenceRequest = serde_json::from_str(valid).unwrap();
    assert_eq!(
        valid.words.unwrap(),
        serde_json::json!({"code":"ask_reset_cache", "module":"fixture"})
    );
    let overflow = malformed.replace("\"code\":1", "\"code\":1e9999");
    for sample in [malformed, &overflow] {
        assert_eq!(
            request_body(sample.as_bytes()).unwrap()["op"],
            "presence.request"
        );
        let request: PresenceRequest = serde_json::from_str(sample).unwrap();
        assert!(request.words.is_none());
        assert_eq!(request.summary, "reset the cache");
    }
}

fn reply(
    request: &Frame,
    outcome: Result<ControlReply, ErrorBody>,
) -> Result<Frame, SubcModuleError> {
    let (ty, body) = match outcome {
        Ok(body) => (FrameType::Response, serde_json::to_vec(&body)?),
        Err(error) => (FrameType::Error, serde_json::to_vec(&error)?),
    };
    let (ty, flags, body) = bounded_terminal(ty, control_flags(), body)?;
    Frame::build_with_version(
        request.header.ver,
        ty,
        flags,
        0,
        0,
        request.header.corr,
        body,
    )
    .map_err(SubcModuleError::FrameBuild)
}

#[cfg(test)]
mod tests;
