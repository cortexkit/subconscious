use super::*;

const VERIFIED: &str = include_str!("../../../../../vectors/presence-request-v1/verified.json");
const DECLINED: &str = include_str!("../../../../../vectors/presence-request-v1/declined.json");

fn request_body() -> Value {
    serde_json::from_str::<Value>(VERIFIED).unwrap()["request"].clone()
}

struct Prompt<T = PresenceRequest> {
    request: T,
    cancel: CancellationToken,
    reply: oneshot::Sender<PresenceReply>,
}

struct PhoneHandler {
    device: mpsc::UnboundedSender<Prompt>,
    any_device: mpsc::UnboundedSender<Prompt<AnyDevicePresenceRequest>>,
}

async fn request_prompt<T>(
    sink: &mpsc::UnboundedSender<Prompt<T>>,
    request: T,
    cancel: CancellationToken,
) -> PresenceReply {
    let (reply, result) = oneshot::channel();
    assert!(sink
        .send(Prompt {
            request,
            cancel,
            reply
        })
        .is_ok());
    result.await.unwrap()
}

#[async_trait]
impl ModuleHandler for PhoneHandler {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        unreachable!("only channel-0 frames are sent in these tests")
    }

    async fn presence_request(
        &self,
        request: PresenceRequest,
        cancel: CancellationToken,
    ) -> PresenceReply {
        request_prompt(&self.device, request, cancel).await
    }

    async fn any_device_presence_request(
        &self,
        request: AnyDevicePresenceRequest,
        cancel: CancellationToken,
    ) -> PresenceReply {
        request_prompt(&self.any_device, request, cancel).await
    }
}

struct PresenceRig {
    handler: Arc<PhoneHandler>,
    prompts: mpsc::UnboundedReceiver<Prompt>,
    any_device_prompts: mpsc::UnboundedReceiver<Prompt<AnyDevicePresenceRequest>>,
    dispatcher: RequestDispatcher,
    handle: ModuleHandle,
    egress: mpsc::Sender<Frame>,
    replies: mpsc::Receiver<Frame>,
}

impl PresenceRig {
    fn new(slots: usize) -> Self {
        let (tx, prompts) = mpsc::unbounded_channel();
        let (any_device, any_device_prompts) = mpsc::unbounded_channel();
        let (egress, replies) = mpsc::channel(16);
        let handle = ModuleHandle::new(
            &ModuleHelloAckBody {
                resume_token: None,
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: vec![],
                subc_capabilities: vec![],
                storage: None,
                machine_id: None,
            },
            egress.clone(),
            1,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        );
        Self {
            handler: Arc::new(PhoneHandler {
                device: tx,
                any_device,
            }),
            prompts,
            any_device_prompts,
            dispatcher: RequestDispatcher {
                control_slots: Arc::new(tokio::sync::Semaphore::new(slots)),
                ..RequestDispatcher::new()
            },
            handle,
            egress,
            replies,
        }
    }

    async fn frame(&self, frame: Frame) {
        let serving = timeout(
            WAIT,
            handle_frame(
                frame,
                &self.egress,
                self.handler.clone(),
                self.dispatcher.clone(),
                self.handle.clone(),
            ),
        )
        .await
        .expect("the reader waited for a presence reply")
        .unwrap();
        assert!(serving);
    }

    async fn request(&self, corr: u64, body: &Value) {
        self.frame(control(
            FrameType::Request,
            corr,
            serde_json::to_vec(body).unwrap(),
        ))
        .await;
    }

    async fn prompt(&mut self) -> Prompt {
        timeout(WAIT, self.prompts.recv())
            .await
            .expect("presence handler did not start")
            .unwrap()
    }

    async fn reply(&mut self) -> Frame {
        timeout(WAIT, self.replies.recv())
            .await
            .expect("no reply from the module")
            .unwrap()
    }
}

fn any_device_body() -> Value {
    json!({
        "op":"presence.request", "request_id":"random", "any_device":true,
        "computer_name":"Fixture Computer", "summary":"Apply the workspace changes",
        "asked_by":"Workspace Tools", "expires_at_ms":1796688000000_u64,
    })
}

#[tokio::test]
async fn any_device_presence_request_uses_separate_hook_and_cancels_on_its_correlation() {
    let mut rig = PresenceRig::new(2);
    let request = any_device_body();
    rig.request(270, &request).await;
    let prompt = timeout(WAIT, rig.any_device_prompts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt.request.computer_name, "Fixture Computer");
    assert!(rig.prompts.try_recv().is_err());

    rig.frame(control(FrameType::Cancel, 270, vec![])).await;
    timeout(WAIT, prompt.cancel.cancelled()).await.unwrap();
    let mut reply = PresenceReply::new(PresenceOutcome::Verified, None);
    reply.device = Some("0123456789abcdef0123456789abcdef".into());
    prompt.reply.send(reply.clone()).unwrap();

    rig.request(271, &request).await;
    let next = timeout(WAIT, rig.any_device_prompts.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!next.cancel.is_cancelled());
    next.reply.send(reply).unwrap();
    let frame = rig.reply().await;
    assert_header(&frame, FrameType::Response, 271);
    assert_eq!(
        serde_json::from_slice::<Value>(&frame.body).unwrap(),
        json!({
            "op":"presence.request", "outcome":"verified", "device":"0123456789abcdef0123456789abcdef",
        })
    );
    rig.dispatcher.tasks.close();
    timeout(WAIT, rig.dispatcher.tasks.wait()).await.unwrap();
    assert!(rig.replies.try_recv().is_err());
}

#[tokio::test]
async fn any_device_presence_request_refuses_both_or_neither_routing_fields() {
    let mut rig = PresenceRig::new(1);
    let mut both = any_device_body();
    both["device"] = json!("0123456789abcdef0123456789abcdef");
    let mut neither = any_device_body();
    neither.as_object_mut().unwrap().remove("any_device");
    for (corr, malformed) in [(272, both), (273, neither)] {
        rig.request(corr, &malformed).await;
        let refusal = rig.reply().await;
        assert_header(&refusal, FrameType::Error, corr);
        assert_eq!(
            serde_json::from_slice::<ErrorBody>(&refusal.body)
                .unwrap()
                .code,
            "bad_request"
        );
    }
    assert!(rig.prompts.try_recv().is_err());
    assert!(rig.any_device_prompts.try_recv().is_err());
}

fn assert_header(frame: &Frame, ty: FrameType, corr: u64) {
    assert_eq!(frame.header.ty, ty);
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.epoch, 0);
    assert_eq!(frame.header.corr, corr);
}

#[tokio::test]
async fn default_presence_request_reply_is_unavailable() {
    let mut rig = Rig::new().await;
    rig.request(250, request_body()).await;
    let frame = recv(&mut rig.wire).await;
    assert_header(&frame, FrameType::Response, 250);
    assert_eq!(
        serde_json::from_slice::<Value>(&frame.body).unwrap(),
        json!({"op":"presence.request","outcome":"unavailable","reason":"not_supported"})
    );
    rig.finish().await;
}

#[tokio::test]
async fn presence_request_verified_and_declined_match_wire_vectors() {
    let mut rig = PresenceRig::new(2);
    for (corr, vector, outcome) in [
        (251, VERIFIED, PresenceOutcome::Verified),
        (252, DECLINED, PresenceOutcome::Declined),
    ] {
        let vector: Value = serde_json::from_str(vector).unwrap();
        rig.request(corr, &vector["request"]).await;
        let prompt = rig.prompt().await;
        assert_eq!(
            prompt.request.request_id,
            "abcdef0123456789abcdef0123456789"
        );
        assert_eq!(prompt.request.device, "0123456789abcdef0123456789abcdef");
        assert_eq!(prompt.request.summary, "Apply the workspace changes");
        assert_eq!(prompt.request.asked_by, "Workspace Tools");
        assert_eq!(prompt.request.expires_at_ms, 1796688000000);
        prompt
            .reply
            .send(PresenceReply::new(outcome, None))
            .unwrap();
        let frame = rig.reply().await;
        assert_header(&frame, FrameType::Response, corr);
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap(),
            vector["reply"]
        );
    }
}

#[tokio::test]
async fn presence_request_cancel_signals_handler_releases_slot_and_suppresses_reply() {
    let mut rig = PresenceRig::new(1);
    rig.request(253, &request_body()).await;
    let prompt = rig.prompt().await;

    rig.frame(control(FrameType::Cancel, 254, vec![])).await;
    assert!(!prompt.cancel.is_cancelled());
    rig.frame(control(FrameType::Ping, 255, vec![])).await;
    assert_header(&rig.reply().await, FrameType::Pong, 255);

    rig.frame(control(FrameType::Cancel, 253, vec![])).await;
    timeout(WAIT, prompt.cancel.cancelled())
        .await
        .expect("CANCEL did not signal the presence handler");
    let slot = timeout(WAIT, rig.dispatcher.control_slots.acquire())
        .await
        .expect("withdrawal did not release the control slot")
        .unwrap();
    prompt
        .reply
        .send(PresenceReply::new(PresenceOutcome::Verified, None))
        .unwrap();
    rig.dispatcher.tasks.close();
    timeout(WAIT, rig.dispatcher.tasks.wait())
        .await
        .expect("cancelled handler did not finish");
    assert!(matches!(
        rig.replies.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(lock_in_flight(&rig.dispatcher.in_flight)
        .unwrap()
        .is_empty());
    drop(slot);
}

#[tokio::test]
async fn malformed_presence_request_is_refused_before_control_slot_admission() {
    let mut rig = PresenceRig::new(1);
    let slot = rig
        .dispatcher
        .control_slots
        .clone()
        .try_acquire_owned()
        .unwrap();
    let mut malformed = request_body();
    malformed["expires_at_ms"] = json!("not a deadline");
    rig.request(256, &malformed).await;
    let refusal = rig.reply().await;
    assert_header(&refusal, FrameType::Error, 256);
    let error = serde_json::from_slice::<ErrorBody>(&refusal.body).unwrap();
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.message, "invalid presence.request body");

    rig.request(257, &request_body()).await;
    let refusal = rig.reply().await;
    assert_header(&refusal, FrameType::Error, 257);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&refusal.body)
            .unwrap()
            .code,
        "resource_exhausted"
    );
    assert!(matches!(
        rig.prompts.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    drop(slot);

    rig.frame(control(FrameType::Ping, 258, vec![])).await;
    assert_header(&rig.reply().await, FrameType::Pong, 258);
}
