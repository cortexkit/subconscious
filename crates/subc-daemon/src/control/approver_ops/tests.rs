use super::*;
use serde_json::{json, Value};

#[cfg(all(feature = "test-support", any(unix, windows)))]
mod client;

#[cfg(feature = "test-support")]
use crate::{
    config_gate::{
        capture::{ConfigCapturer, OfflineProjectRegistry},
        runtime::RuntimeOwner,
    },
    config_store::{approvers::WaitingKey, ConfigStore, StoreRoot},
    operator_confirm::{
        approver_questions, OperatorProvider, OperatorWithdraw, ProviderAnswer, ProviderResult,
    },
};

pub(in crate::control) fn register(
    handler: &ControlHandler,
    module: &str,
    connection: ConnectionId,
) {
    handler
        .registry
        .register_with_control_ops(
            ModuleManifest::builder(module, "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            connection,
            vec![],
        )
        .unwrap();
}

pub(in crate::control) async fn call(
    handler: &ControlHandler,
    connection: ConnectionId,
    body: Value,
) -> Result<Value, String> {
    let response = call_frame(handler, connection, 0, body).await;
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    if response.header.ty == FrameType::Error {
        Err(body["code"].as_str().unwrap().to_owned())
    } else {
        assert_eq!(response.header.ty, FrameType::Response);
        Ok(body)
    }
}

async fn call_frame(
    handler: &ControlHandler,
    connection: ConnectionId,
    channel: u16,
    body: Value,
) -> Frame {
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let ctx = RouteCtx {
        connection_id: connection,
        egress: crate::FrameSink::new(tx),
    };
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        channel,
        u32::from(channel != 0),
        7,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    let frames = handler
        .handle_control_frame_ingress(&ctx, request, None, false)
        .await
        .unwrap();
    let [response]: [Frame; 1] = frames.try_into().expect("one terminal response");
    response
}

#[tokio::test]
async fn approver_ops_refuse_clients_other_modules_and_unlaunched_bridge() {
    let handler = ControlHandler::default();
    register(&handler, "another-module", ConnectionId::new(2));
    register(&handler, ACCOUNT_BRIDGE, ConnectionId::new(3));
    for connection in 1..=3 {
        for &op in advertised_ops::APPROVER_MODULE_OPS {
            assert_eq!(
                call(&handler, ConnectionId::new(connection), json!({"op":op})).await,
                Err(SENDER_NOT_ALLOWED.into())
            );
        }
    }
    assert_eq!(
        call(
            &handler,
            ConnectionId::new(2),
            json!({"op":"approver.read"})
        )
        .await,
        Err(SENDER_NOT_ALLOWED.into())
    );
    for connection in 2..=3 {
        for (field, value) in [
            ("approver_key", json!("05".repeat(32))),
            ("approver_pairing", json!({"device_key": "05".repeat(32)})),
        ] {
            let mut request = json!({"op":"operator.confirm", "summary":"pair this device", "route_channel":7, "route_epoch":1});
            request[field] = value;
            assert_eq!(
                call(&handler, ConnectionId::new(connection), request).await,
                Err("invalid_control_body".into())
            );
        }
    }
}

#[cfg(feature = "test-support")]
pub(in crate::control) struct ReadFixture {
    pub(in crate::control) _root: cortexkit_test_support::ScratchDir,
    pub(in crate::control) owner: Arc<RuntimeOwner>,
    pub(in crate::control) handler: ControlHandler,
    pub(in crate::control) connection: ConnectionId,
    out: tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
}

#[cfg(feature = "test-support")]
impl ReadFixture {
    /// Connected Devices registers. With `notices`, it asks to hear about changes.
    pub(in crate::control) fn new(notices: bool) -> Self {
        let root = cortexkit_test_support::ScratchDir::new("approver-read");
        let owner = Arc::new(RuntimeOwner::new(
            "approver-read".into(),
            ConfigStore::open_digest_only_for_tests(
                StoreRoot::from_service_definition(root.to_path_buf()).unwrap(),
            ),
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: root.join("subc.jsonc"),
                config_home: root.to_path_buf(),
                projects: Arc::new(OfflineProjectRegistry),
            },
        ));
        let handler = ControlHandler::default().with_explicit_config_store(owner.clone());
        let connection = ConnectionId::new(1);
        let mut manifest = ModuleManifest::builder(ACCOUNT_BRIDGE, "1.0.0").build();
        manifest.ready = Some(true);
        let nonce = "approver-launch-nonce";
        handler
            .supervisor
            .set_spawn_nonce(ACCOUNT_BRIDGE, nonce.into());
        handler
            .supervisor
            .set_reserved_nonce(ACCOUNT_BRIDGE, nonce.into());
        // A real HELLO, because it refuses names that no module can declare.
        let hello = subc_protocol::ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            protocol_ver: manifest.protocol_ver,
            manifest,
            control_ops: Some(vec![if notices { CHANGED_V1 } else { KEYS_V1 }.into()]),
            launch_nonce: Some(nonce.into()),
        };
        let hello = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap();
        let (tx, mut out) = tokio::sync::mpsc::channel(8);
        let refused = handler
            .handle_hello_checked(
                connection,
                Some(crate::FrameSink::new(tx)),
                hello,
                false,
                None,
                None,
            )
            .unwrap();
        assert!(refused.is_empty(), "HELLO was refused");
        assert_eq!(out.try_recv().unwrap().frame.header.ty, FrameType::HelloAck);
        handler
            .forwarding
            .cutover_candidate(ACCOUNT_BRIDGE)
            .unwrap();
        Self {
            _root: root,
            owner,
            handler,
            connection,
            out,
        }
    }

    pub(in crate::control) async fn call(&self, body: Value) -> Result<Value, String> {
        call(&self.handler, self.connection, body).await
    }

    async fn take_over(&self) -> TakeOverReply {
        let reply = self
            .call(json!({"op": TAKE_OVER_OP, "computer": "01".repeat(32), "devices": []}))
            .await
            .unwrap();
        serde_json::from_value(reply).unwrap()
    }

    async fn read(&self) -> ReadReply {
        serde_json::from_value(self.call(json!({"op": "approver.read"})).await.unwrap()).unwrap()
    }

    async fn read_after(&self, previous: &ReadReply) -> ReadReply {
        let read = self.read().await;
        let take_over = self.take_over().await;
        assert_eq!(take_over.result, TakeOverResult::AlreadyTaken);
        assert_eq!(read.keys, take_over.keys);
        assert_eq!(read.open_devices, take_over.open_devices);
        assert_ne!(read.revision, previous.revision);
        assert_eq!(self.read().await, read);
        read
    }

    async fn notice(&mut self, current: &ReadReply) {
        let frame = tokio::time::timeout(Duration::from_secs(5), self.out.recv())
            .await
            .expect("the module must receive the change notice")
            .unwrap()
            .frame;
        assert_eq!(
            (
                frame.header.ty,
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr
            ),
            (FrameType::Push, 0, 0, 0)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap(),
            json!({"op":"approver.changed", "revision":current.revision})
        );
        self.quiet();
    }

    fn quiet(&mut self) {
        assert!(matches!(
            self.out.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
}

#[cfg(feature = "test-support")]
#[test]
fn approver_read_is_advertised_only_with_a_settings_store() {
    let fixture = ReadFixture::new(false);
    let hello = Frame::build(FrameType::Hello, control_flags(), 0, 0, 1, vec![]).unwrap();
    let ack = |handler: &ControlHandler| -> Vec<String> {
        let frame = handler
            .build_hello_ack(&hello, subc_protocol::PROTOCOL_VERSION, "probe")
            .unwrap();
        let ack: ModuleHelloAckBody = serde_json::from_slice(&frame.body).unwrap();
        assert!(!ack.subc_capabilities.iter().any(|cap| cap == CHANGED_V1));
        // The feature comes with the operations, so only with a settings store.
        assert_eq!(
            ack.subc_capabilities
                .iter()
                .any(|cap| cap == LIST_START_ANEW_V1),
            ack.subc_ops.iter().any(|op| op == TAKE_OVER_OP)
        );
        assert_eq!(
            ack.subc_capabilities
                .iter()
                .any(|cap| cap == LIST_PLACE_ADDER_V1),
            ack.subc_ops.iter().any(|op| op == PLACE_OP)
        );
        ack.subc_ops
            .into_iter()
            .filter(|op| op.starts_with("approver."))
            .collect()
    };
    assert!(ack(&ControlHandler::default()).is_empty());
    let recorded: Vec<String> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vectors/approver-v1/hello-ack-approver-ops.json"
    )))
    .unwrap();
    assert_eq!(ack(&fixture.handler), recorded);
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_read_requires_take_over_and_reports_an_unavailable_store() {
    let fixture = ReadFixture::new(false);
    for _ in 0..2 {
        assert_eq!(
            fixture.call(json!({"op":"approver.read"})).await,
            Err(TAKE_OVER_FIRST.into())
        );
    }
    assert_eq!(fixture.take_over().await.result, TakeOverResult::Taken);
    let handler = ControlHandler {
        config_runtime: None,
        ..fixture.handler.clone()
    };
    assert_eq!(
        call(&handler, fixture.connection, json!({"op":"approver.read"})).await,
        Err(STORE_UNAVAILABLE.into())
    );
}

#[cfg(feature = "test-support")]
struct AnswerKey {
    result: ProviderResult,
    asked: tokio::sync::mpsc::UnboundedSender<()>,
}

#[cfg(feature = "test-support")]
impl OperatorProvider for AnswerKey {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        ProviderResult::Unavailable
    }

    fn ask(
        &self,
        _: &str,
        _: Option<&crate::operator_confirm::LocalProgram>,
        _: bool,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.asked.send(()).unwrap();
        ProviderAnswer {
            result: self.result.clone(),
            interactive: true,
        }
    }
}

#[cfg(feature = "test-support")]
fn key(seed: u8) -> (ApproverKey, String) {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use p256::ecdsa::SigningKey;

    let signer = SigningKey::from_slice(&[seed; 32]).unwrap();
    let bytes = signer.verifying_key().to_encoded_point(false);
    let fingerprint = cortexkit_approval_statement::ApprovalKey::parse(bytes.as_bytes())
        .unwrap()
        .fingerprint();
    (
        ApproverKey::own(
            ApproverKind::Local,
            ApproverAlg::P256,
            URL_SAFE_NO_PAD.encode(bytes.as_bytes()),
        ),
        fingerprint,
    )
}

#[cfg(feature = "test-support")]
async fn settle_waiting(fixture: &ReadFixture, fingerprint: &str, allow: bool) {
    let (asked, mut questions) = tokio::sync::mpsc::unbounded_channel();
    let confirms = fixture.handler.forwarding.operator_confirms();
    confirms.configure(
        Arc::new(AnswerKey {
            result: if allow {
                ProviderResult::Approved
            } else {
                ProviderResult::Declined
            },
            asked,
        }),
        Default::default(),
    );
    let unchanged = fixture.read().await;
    assert!(unchanged
        .keys
        .iter()
        .any(|key| key.key == fingerprint && key.state == ListedState::Waits));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), questions.recv())
            .await
            .is_err(),
        "reading a waiting key must not ask about it"
    );
    let list = fixture.owner.read_approvers().unwrap();
    let waiting = WaitingKey::new(&list, fingerprint).unwrap();
    let answer = confirms.ask_about_waiting_key(
        waiting,
        &fixture.handler.forwarding,
        &fixture.handler.registry,
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), approver_questions::allowed(answer))
            .await
            .unwrap(),
        allow
    );
    assert_eq!(questions.try_recv(), Ok(()));
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_read_matches_take_over_and_notices_follow_waiting_key_decisions() {
    for notices in [true, false] {
        let mut fixture = ReadFixture::new(notices);
        assert_eq!(fixture.take_over().await.result, TakeOverResult::Taken);
        let empty = fixture.read().await;
        assert!(empty.keys.is_empty());
        let (yes_key, yes) = key(11);
        let (no_key, no) = key(12);
        let mut read = empty.clone();
        for key in [yes_key, no_key] {
            assert_eq!(
                fixture.call(json!(OfferRequest::new(key))).await.unwrap()["result"],
                "waits"
            );
            read = fixture.read_after(&read).await;
            fixture.quiet();
        }
        assert_eq!(read.keys.len(), 2);
        assert!(read.keys.iter().all(|key| key.state == ListedState::Waits));
        settle_waiting(&fixture, &yes, true).await;
        let taken = fixture.read_after(&read).await;
        assert_eq!(taken.keys.len(), 2);
        assert!(taken
            .keys
            .iter()
            .any(|key| key.key == yes && key.state == ListedState::Taken));
        if notices {
            fixture.notice(&taken).await;
        } else {
            fixture.quiet();
        }

        settle_waiting(&fixture, &no, false).await;
        let only_yes = fixture.read_after(&taken).await;
        let mut refused = ListedKey::new(no.clone(), ApproverKind::Local, ListedState::Waits);
        refused.removed = true;
        let mut listed = vec![
            ListedKey::new(yes.clone(), ApproverKind::Local, ListedState::Taken),
            refused,
        ];
        listed.sort_by(|a, b| a.key.cmp(&b.key));
        assert_eq!(only_yes.keys, listed);
        if notices {
            fixture.notice(&only_yes).await;
        } else {
            fixture.quiet();
        }

        for key in [yes, no] {
            assert_eq!(
                fixture
                    .call(json!(EndRequest::new(EndWhat::Key(key))))
                    .await
                    .unwrap()["removed"],
                1
            );
        }
        assert_eq!(fixture.read_after(&only_yes).await, empty);
        fixture.quiet();
    }
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_changed_reports_an_open_place_but_not_an_unchanged_view() {
    let mut fixture = ReadFixture::new(true);
    fixture.take_over().await;
    let empty = fixture.read().await;
    let device = "02".repeat(32);
    let pairing = fixture
        .handler
        .approver_confirmation(Question::Pairing(ApproverPairing::new(
            device.clone(),
            vec![],
        )));
    pairing.record(fixture.connection).await.unwrap();
    let opened = fixture.read_after(&empty).await;
    assert_eq!(opened.open_devices, std::slice::from_ref(&device));
    fixture.notice(&opened).await;

    pairing.record(fixture.connection).await.unwrap();
    fixture
        .handler
        .approver_confirmation(Question::OwnKey("03".repeat(32)))
        .record(fixture.connection)
        .await
        .unwrap();
    assert_eq!(fixture.read().await, opened);
    fixture.quiet();

    assert_eq!(
        fixture
            .call(json!(EndRequest::new(EndWhat::DeviceKey(device))))
            .await
            .unwrap()["removed"],
        0
    );
    assert_eq!(fixture.read_after(&opened).await, empty);
    fixture.quiet();
}

#[cfg(feature = "test-support")]
impl ReadFixture {
    /// The person has said yes to a new identity of this computer.
    async fn say_yes_to_start_anew(&self) {
        self.handler
            .approver_confirmation(Question::StartAnew)
            .record(self.connection)
            .await
            .unwrap();
    }

    async fn take_over_as(&self, computer: &str) -> Result<Value, String> {
        self.call(json!({"op": TAKE_OVER_OP, "computer": computer, "devices": []}))
            .await
    }

    fn computer(&self) -> String {
        self.owner.read_approvers().unwrap().computer.clone()
    }
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_start_anew_yes_counts_for_ten_minutes_and_only_for_its_list() {
    let (first, second, third) = ("01".repeat(32), "02".repeat(32), "03".repeat(32));

    let fixture = ReadFixture::new(false);
    fixture.take_over().await;
    fixture.say_yes_to_start_anew().await;
    let now = crate::clock::monotonic_now();
    let yes = &fixture.handler.approver_start_anew;
    let left = yes.lock().as_ref().unwrap().1 - now;
    assert!(left <= Duration::from_secs(600) && left > Duration::from_secs(500));
    yes.lock().as_mut().unwrap().1 = now;
    assert_eq!(
        fixture.take_over_as(&second).await,
        Err(COMPUTER_CHANGED.into())
    );
    assert_eq!(fixture.computer(), first);

    // The list changed its owner after the yes, in some other way.
    let fixture = ReadFixture::new(false);
    fixture.take_over().await;
    fixture.say_yes_to_start_anew().await;
    fixture
        .owner
        .update_approvers(|store| store.reset_approvers(&first, second.clone(), 1))
        .unwrap();
    assert_eq!(
        fixture.take_over_as(&third).await,
        Err(COMPUTER_CHANGED.into())
    );
    assert_eq!(fixture.computer(), second);

    // Without a list, the yes stands for nothing.
    let fixture = ReadFixture::new(false);
    fixture.say_yes_to_start_anew().await;
    assert!(fixture.handler.approver_start_anew.computer().is_none());
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_start_anew_yes_serves_only_the_genuine_connected_devices() {
    let mut fixture = ReadFixture::new(true);
    let first = TakeOverRequest::new("01".repeat(32), vec![key(11).0]);
    fixture.call(json!(first)).await.unwrap();
    fixture.say_yes_to_start_anew().await;
    let another = ConnectionId::new(2);
    register(&fixture.handler, "another-module", another);
    let take_over = json!({"op": TAKE_OVER_OP, "computer": "02".repeat(32), "devices": []});
    for connection in [another, ConnectionId::new(3)] {
        assert_eq!(
            call(&fixture.handler, connection, take_over.clone()).await,
            Err(SENDER_NOT_ALLOWED.into())
        );
        assert_eq!(fixture.computer(), "01".repeat(32));
    }
    let reply = fixture.call(take_over).await.unwrap();
    assert_eq!(reply["result"], "already_taken");
    assert_eq!(fixture.computer(), "02".repeat(32));
    let empty = fixture.read().await;
    assert!(empty.keys.is_empty());
    fixture.notice(&empty).await;
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_start_anew_yes_survives_a_list_that_cannot_be_saved() {
    use crate::config_store::testing::PausePoint;

    let fixture = ReadFixture::new(false);
    fixture.take_over().await;
    fixture.say_yes_to_start_anew().await;
    let second = "02".repeat(32);
    fixture
        .owner
        .update_approvers(|store| {
            store.set_test_publication_failure(PausePoint::BeforeRename);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fixture.take_over_as(&second).await,
        Err(STORE_UNAVAILABLE.into())
    );
    fixture
        .owner
        .update_approvers(|store| {
            store.clear_test_publication_failure();
            Ok(())
        })
        .unwrap();
    assert_eq!(fixture.computer(), "01".repeat(32));

    // The change goes to the audit like one after the service's own question. A key of an
    // app here that was confirmed for the old list doesn't count for the new one.
    fixture.handler.approver_own_keys.remember("05".repeat(32));
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    let body = serde_json::to_vec(&TakeOverRequest::new(second.clone(), vec![key(11).0])).unwrap();
    let taken_over = fixture
        .owner
        .update_approvers(|store| {
            fixture
                .handler
                .start_anew_with_yes(store, &body, &second, 7)
                .unwrap()
        })
        .unwrap();
    assert!(taken_over.started_anew);
    assert!(taken_over.reply.keys.is_empty());
    assert_eq!(fixture.computer(), second);
    assert!(!fixture
        .handler
        .approver_own_keys
        .confirmed(&"05".repeat(32)));
    assert!(fixture.handler.approver_start_anew.computer().is_none());
    let logs = crate::router::test_log::captured_logs(&logs);
    assert!(logs.contains("change=\"started_anew\""), "{logs}");
}

#[cfg(feature = "test-support")]
impl ReadFixture {
    /// A computer that isn't new: its list began with a key that may approve.
    async fn with_a_key(notices: bool) -> Self {
        let fixture = Self::new(notices);
        let request = TakeOverRequest::new("01".repeat(32), vec![key(11).0]);
        fixture.call(json!(request)).await.unwrap();
        fixture
    }

    /// The person has said yes before this computer shows a code.
    async fn say_yes_to_place_adder(&self) {
        self.handler
            .approver_confirmation(Question::PlaceAdder)
            .record(self.connection)
            .await
            .unwrap();
    }

    async fn place(&self, device: u8) -> Result<Value, String> {
        self.call(place(device)).await
    }
}

#[cfg(feature = "test-support")]
fn place(device: u8) -> Value {
    let device = format!("{device:02x}").repeat(32);
    json!(PlaceRequest::new(device, vec![MAY_ADD_APP.into()]))
}

#[cfg(feature = "test-support")]
fn paired(kind: ApproverKind, seed: u8) -> ApproverKey {
    let device = format!("{seed:02x}").repeat(32);
    ApproverKey::paired(
        kind,
        ApproverAlg::P256,
        key(seed).0.public_key,
        device,
        "example-pairing".into(),
        None,
    )
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_place_yes_counts_once_for_half_an_hour_and_only_for_its_list() {
    let refused = Err(NOT_CONFIRMED.to_owned());

    let fixture = ReadFixture::with_a_key(false).await;
    assert_eq!(fixture.place(2).await, refused);
    fixture.say_yes_to_place_adder().await;
    let now = crate::clock::monotonic_now();
    let yes = &fixture.handler.approver_place_adder;
    let left = yes.lock().as_ref().unwrap().1 - now;
    assert!(left <= Duration::from_secs(1800) && left > Duration::from_secs(1700));
    yes.lock().as_mut().unwrap().1 = now;
    assert_eq!(fixture.place(2).await, refused);

    // One yes opens one place, whichever device comes first.
    fixture.say_yes_to_place_adder().await;
    assert_eq!(fixture.place(2).await, Ok(place(2)));
    assert_eq!(fixture.place(3).await, refused);
    assert_eq!(fixture.place(2).await, refused);
    let first = OfferRequest::new(paired(ApproverKind::Phone, 2));
    assert_eq!(fixture.call(json!(first)).await.unwrap()["result"], "taken");
    let app = OfferRequest::new(paired(ApproverKind::PairedDesktop, 4));
    let app = app.with_added_by("02".repeat(32));
    assert_eq!(fixture.call(json!(app)).await.unwrap()["result"], "taken");
    // A place for a device that can approve already leaves the yes for the next one.
    fixture.say_yes_to_place_adder().await;
    assert_eq!(fixture.place(2).await, Ok(place(2)));
    assert_eq!(fixture.place(3).await, Ok(place(3)));

    // The list changed its owner after the yes, in some other way.
    let fixture = ReadFixture::with_a_key(false).await;
    fixture.say_yes_to_place_adder().await;
    fixture
        .owner
        .update_approvers(|store| {
            store.reset_approvers(&"01".repeat(32), "02".repeat(32), wall_time_ms())
        })
        .unwrap();
    assert_eq!(fixture.place(2).await, refused);

    // Starting the list anew ends the yes, and the empty list isn't a new computer's.
    let fixture = ReadFixture::with_a_key(false).await;
    fixture.say_yes_to_place_adder().await;
    fixture.say_yes_to_start_anew().await;
    fixture.take_over_as(&"02".repeat(32)).await.unwrap();
    assert!(fixture.handler.approver_place_adder.computer().is_none());
    assert_eq!(fixture.place(2).await, refused);

    // Without a list, the yes stands for nothing.
    let fixture = ReadFixture::new(false);
    fixture.say_yes_to_place_adder().await;
    assert!(fixture.handler.approver_place_adder.computer().is_none());
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_place_serves_only_the_genuine_connected_devices_after_a_take_over() {
    let fixture = ReadFixture::new(false);
    assert_eq!(fixture.place(2).await, Err(TAKE_OVER_FIRST.into()));
    fixture.take_over().await;
    fixture.say_yes_to_place_adder().await;
    let another = ConnectionId::new(2);
    register(&fixture.handler, "another-module", another);
    for connection in [another, ConnectionId::new(3)] {
        assert_eq!(
            call(&fixture.handler, connection, place(2)).await,
            Err(SENDER_NOT_ALLOWED.into())
        );
    }
    assert!(fixture.read().await.open_devices.is_empty());
    assert!(fixture.handler.approver_place_adder.computer().is_some());
    // Connected Devices starts again, and the connection of its earlier start remains.
    fixture
        .handler
        .supervisor
        .set_spawn_nonce(ACCOUNT_BRIDGE, "replacement".into());
    assert_eq!(fixture.place(2).await, Err(SENDER_NOT_ALLOWED.into()));
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_place_takes_a_waiting_key_with_the_yes_or_changes_neither() {
    use crate::config_store::testing::PausePoint;

    let mut fixture = ReadFixture::with_a_key(true).await;
    let offer = OfferRequest::new(paired(ApproverKind::Phone, 2));
    assert_eq!(fixture.call(json!(offer)).await.unwrap()["result"], "waits");
    let before = fixture.read().await;
    fixture.say_yes_to_place_adder().await;
    fixture
        .owner
        .update_approvers(|store| {
            store.set_test_publication_failure(PausePoint::BeforeRename);
            Ok(())
        })
        .unwrap();
    assert_eq!(fixture.place(2).await, Err(STORE_UNAVAILABLE.into()));
    fixture
        .owner
        .update_approvers(|store| {
            store.clear_test_publication_failure();
            Ok(())
        })
        .unwrap();
    assert_eq!(fixture.read().await, before);
    fixture.quiet();
    assert!(fixture.handler.approver_place_adder.computer().is_some());

    assert_eq!(fixture.place(2).await, Ok(place(2)));
    let taken = fixture.read_after(&before).await;
    assert!(taken.keys.iter().all(|key| key.state == ListedState::Taken));
    fixture.notice(&taken).await;
    assert!(fixture.handler.approver_place_adder.computer().is_none());
}

/// Nobody is asked on a new computer, so the log has to tell who got the place.
#[cfg(feature = "test-support")]
#[test]
fn approver_place_is_in_the_audit() {
    let fixture = ReadFixture::new(false);
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    fixture
        .owner
        .update_approvers(|store| {
            let request = TakeOverRequest::new("01".repeat(32), vec![]);
            store.take_over_approvers(&serde_json::to_vec(&request).unwrap(), 7)?;
            let request = PlaceRequest::new("a1".repeat(32), vec![]);
            store.place_approver(request, None, 8)
        })
        .unwrap();
    let logs = crate::router::test_log::captured_logs(&logs);
    assert!(
        logs.contains("change=\"place_opened\"") && logs.contains("a1a1a1a1"),
        "{logs}"
    );
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_place_refusals_are_the_recorded_ones() {
    let fixture = ReadFixture::with_a_key(false).await;
    let recorded = |name: &str| -> Value {
        let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../vectors/approver-v1/");
        serde_json::from_slice(&std::fs::read(format!("{directory}{name}")).unwrap()).unwrap()
    };
    let bad = json!({"op": PLACE_OP, "device_key": "a phone"});
    for (name, request) in [
        ("place-refused-not-confirmed.json", recorded("place.json")),
        ("place-refused-key-invalid.json", bad),
    ] {
        let reply = call_frame(&fixture.handler, fixture.connection, 0, request).await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body, recorded(name));
    }
}

#[test]
fn approver_own_key_confirmation_matches_only_that_key_until_expiry() {
    let keys = OwnKeys::default();
    let wanted = "01".repeat(32);
    let unrelated = "02".repeat(32);
    assert!(!keys.confirmed(&wanted));
    keys.remember(wanted.clone());
    assert!(keys.confirmed(&wanted));
    assert!(!keys.confirmed(&unrelated));
    keys.0
        .lock()
        .unwrap()
        .insert(wanted.clone(), StdInstant::now());
    assert!(!keys.confirmed(&wanted));
    keys.remember(unrelated.clone());
    assert!(!keys.0.lock().unwrap().contains_key(&wanted));
    assert!(keys.confirmed(&unrelated));
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_take_over_reply_waits_for_the_disk_cut() {
    use crate::{
        config_gate::{
            capture::{ConfigCapturer, OfflineProjectRegistry},
            runtime::RuntimeOwner,
        },
        config_store::{testing::PausePoint, ConfigStore, StoreRoot, STORE_FILE},
    };
    use std::fs;
    let root = cortexkit_test_support::ScratchDir::new("approver-publication");
    let store_file = root.join(STORE_FILE);
    let cut = root.join("publication");
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(root.to_path_buf()).unwrap(),
    );
    store.set_test_publication_pause(PausePoint::BeforeRename, cut.clone());
    let owner = Arc::new(RuntimeOwner::new(
        "approver-publication".into(),
        store,
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path: root.join("subc.jsonc"),
            config_home: root.to_path_buf(),
            projects: Arc::new(OfflineProjectRegistry),
        },
    ));
    let handler = ControlHandler::default().with_explicit_config_store(owner);
    let connection = ConnectionId::new(1);
    let nonce = "approver-launch-nonce";
    register(&handler, ACCOUNT_BRIDGE, connection);
    handler
        .supervisor
        .set_spawn_nonce(ACCOUNT_BRIDGE, nonce.into());
    handler
        .supervisor
        .set_reserved_nonce(ACCOUNT_BRIDGE, nonce.into());
    handler
        .hello_launch_nonces
        .lock()
        .unwrap()
        .record(connection, Some(nonce));
    assert_eq!(
        call(
            &handler,
            connection,
            json!({"op":END_OP, "what":{"device_key":"02".repeat(32)}})
        )
        .await,
        Err(TAKE_OVER_FIRST.into())
    );
    let take_over = tokio::spawn({
        let handler = handler.clone();
        async move {
            call(
                &handler,
                connection,
                json!({"op": TAKE_OVER_OP, "computer": "01".repeat(32), "devices": []}),
            )
            .await
        }
    });
    let reached = tokio::time::timeout(Duration::from_secs(5), async {
        while !cut.with_extension("reached").exists() && !take_over.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cut.with_extension("reached").exists()
    })
    .await;
    let existed_before_rename = store_file.exists();
    let answered_before_rename = take_over.is_finished();
    fs::write(cut.with_extension("release"), b"release").unwrap();
    let reply = take_over.await.unwrap().unwrap();
    assert!(reached.unwrap(), "request did not reach publication");
    assert!(!existed_before_rename);
    assert!(!answered_before_rename);
    assert_eq!(reply["result"], "taken");
    let envelope: Value = serde_json::from_slice(&fs::read(store_file).unwrap()).unwrap();
    assert_eq!(envelope["body"]["approvers"]["computer"], "01".repeat(32));
}
