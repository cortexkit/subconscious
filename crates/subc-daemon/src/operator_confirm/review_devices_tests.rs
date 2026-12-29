use super::*;

#[path = "service_review_tests.rs"]
mod service;
use crate::operator_confirm::{
    review::{ReviewEvent, ReviewPress, ReviewSurface},
    review_devices::ready_connection,
};
use serde_json::{json, Value};
use subc_protocol::{
    manifest::CapabilityDeclarations,
    operator_review::verify_canonical_review,
    session::{
        ANY_DEVICE_PRESENCE_CAPABILITY as ANY, PRESENCE_REQUEST_CAPABILITY as SINGLE,
        PRESENCE_REQUEST_REVIEW_CAPABILITY as REVIEW,
    },
};

const DEVICE: &str = "0123456789abcdef0123456789abcdef";
const OTHER_DEVICE: &str = "fedcba9876543210fedcba9876543210";
const SUMMARY: &str = "Apply fixture changes — café";
const RELAY: &str = "callosum";

fn manifest(caps: &[&str], ready: bool) -> ModuleManifest {
    let mut manifest = ModuleManifest::builder(RELAY, "0.1.0")
        .protocol_ver(PROTOCOL_VERSION)
        .capabilities(Some(CapabilityDeclarations {
            provides: caps.iter().map(|cap| (*cap).to_owned()).collect(),
            requires: vec![],
            must_never_reach: vec![],
        }))
        .build();
    manifest.ready = Some(ready);
    manifest
}

struct Relay {
    ctx: RouteCtx,
    rx: mpsc::Receiver<OutboundFrame>,
}

impl Relay {
    async fn register(f: &Fixture, caps: &[&str], ready: bool) -> Self {
        let (ctx, mut rx) = ctx(42, 8);
        f.supervisor
            .set_reserved_nonce(RELAY, "fixture-relay-nonce".into());
        let hello = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest: manifest(caps, ready),
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: Some("fixture-relay-nonce".into()),
        };
        send(f, &ctx, frame(FrameType::Hello, 1, json!(hello))).await;
        assert_eq!(receive(&mut rx).await.header.ty, FrameType::HelloAck);
        f.forwarding.cutover_candidate(RELAY).unwrap();
        Self { ctx, rx }
    }

    async fn offer(&mut self) -> Frame {
        let offer = receive(&mut self.rx).await;
        assert_eq!(offer.header.ty, FrameType::Request);
        assert_eq!((offer.header.channel, offer.header.epoch), (0, 0));
        offer
    }

    async fn reply(&self, f: &Fixture, corr: u64, reply: Value) {
        send(f, &self.ctx, frame(FrameType::Response, corr, reply)).await;
    }
}

fn fixture() -> Fixture {
    struct NoPrompt;
    impl OperatorProvider for NoPrompt {
        fn prompt(
            &self,
            _: &str,
            _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
        ) -> ProviderResult {
            panic!("a paired review must never start a summary or OS prompt");
        }
    }
    Fixture::new(Arc::new(NoPrompt), OperatorLimits::default())
}

fn device_route(f: &Fixture, asker: &Module, harness: &str) {
    f.forwarding
        .alter_operator_binding_for_test(asker.key, |binding| {
            binding.principal = Principal::Reserved {
                module_id: RELAY.into(),
            };
            binding.harness = format!("{harness}:{DEVICE}");
            binding.build_class = Some("production".into());
        });
}

async fn send(f: &Fixture, ctx: &RouteCtx, message: Frame) {
    assert!(f
        .handler
        .handle_control_frame(ctx, message)
        .await
        .unwrap()
        .is_empty());
}

async fn ask(f: &Fixture, asker: &Module, corr: u64) {
    send(
        f,
        &asker.ctx,
        frame(
            FrameType::Request,
            corr,
            json!({
                "op":"operator.confirm", "summary":SUMMARY,
                "route_channel":asker.key.channel, "route_epoch":asker.epoch,
                "review":{"format":"operator-review/v1", "title":SUMMARY, "sections":[
                    {"heading":"Changes", "entries":[{"label":"Fixture setting"}]}
                ]},
            }),
        ),
    )
    .await;
}

fn answer(offer: &Value, outcome: &str, device: &str) -> Value {
    json!({"op":"presence.review_answer", "outcome":outcome, "device":device,
        "request_id":offer["request_id"], "review_digest":offer["review_digest"]})
}

fn assert_unsupported(reply: &Frame, corr: u64) {
    assert_eq!(reply.header.corr, corr);
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(body(reply)["code"], "operator_presence_unavailable");
    assert_reason(reply, "review_unsupported");
}

fn assert_offer(offer: &Value, opened_by: &str, device: Option<&str>) {
    let header = verify_canonical_review(
        offer["review"].as_str().unwrap(),
        offer["review_digest"].as_str().unwrap(),
        offer["request_id"].as_str().unwrap(),
        offer["expires_at_ms"].as_u64().unwrap(),
        SUMMARY,
    )
    .unwrap();
    let computer = any_device::computer_name().unwrap_or_else(|| "Unnamed computer".into());
    assert_eq!(header.opened_by, opened_by);
    assert_eq!(header.computer_name, computer);
    assert_eq!(header.asked_by, "Fixture Tools");
    assert_eq!(
        header.review.sections[0].entries[0].label,
        "Fixture setting"
    );
    let mut expected = json!({
        "op":"presence.request", "summary":SUMMARY, "asked_by":"Fixture Tools",
        "computer_name":computer,"opened_by":opened_by,
        "request_id":offer["request_id"], "expires_at_ms":offer["expires_at_ms"],
        "review":offer["review"], "review_digest":offer["review_digest"],
    });
    if let Some(device) = device {
        expected["device"] = json!(device);
    } else {
        expected["any_device"] = json!(true);
    }
    assert_eq!(*offer, expected);
}

#[tokio::test]
async fn legacy_registration_never_receives_review_or_summary() {
    for (caps, ready) in [
        (&[ANY, SINGLE][..], true),
        (&[REVIEW][..], true),
        (&[ANY, SINGLE, REVIEW][..], false),
    ] {
        let f = fixture();
        let mut relay = Relay::register(&f, caps, ready).await;
        let mut asker = f.module("fixture-tools", 51, "fixture-nonce").await;
        ask(&f, &asker, 3).await;
        assert_unsupported(&receive(&mut asker.rx).await, 3);
        device_route(&f, &asker, "fed-phone");
        ask(&f, &asker, 4).await;
        assert_unsupported(&receive(&mut asker.rx).await, 4);
        tokio::join!(expect_quiet(&mut relay.rx), expect_quiet(&mut asker.rx));
    }
}

#[test]
fn ready_registration_without_nonce_proof_is_ineligible() {
    let registry = Registry::default();
    registry
        .register_with_control_ops(
            manifest(&[ANY, SINGLE, REVIEW], true),
            PROTOCOL_VERSION,
            ConnectionId::new(42),
            Vec::new(),
        )
        .unwrap();
    assert!(ready_connection(&registry, ANY).is_none());
    assert!(ready_connection(&registry, SINGLE).is_none());
}

#[tokio::test]
async fn presence_result_follows_both_paired_review_routes() {
    use subc_protocol::session::PRESENCE_RESULT_CAPABILITY;
    for (capability, targeted) in [(SINGLE, true), (ANY, false)] {
        let f = fixture();
        let mut relay =
            Relay::register(&f, &[capability, REVIEW, PRESENCE_RESULT_CAPABILITY], true).await;
        let mut asker = f.module("fixture-tools", 51, "fixture-nonce").await;
        if targeted {
            device_route(&f, &asker, "fed-phone");
        }
        ask(&f, &asker, 3).await;
        let offer = relay.offer().await;
        let who = if targeted { DEVICE } else { OTHER_DEVICE };
        relay
            .reply(
                &f,
                offer.header.corr,
                answer(&body(&offer), "declined", who),
            )
            .await;
        assert_reason(&receive(&mut asker.rx).await, "person");
        let result = super::phone_tests::result(&mut relay.rx).await;
        assert_eq!(result.request_id, body(&offer)["request_id"]);
        assert_eq!(result.device, who);
        assert!(result.counted);
    }
}

#[tokio::test]
async fn local_review_binds_answer_to_original_relay_and_correlation() {
    let f = fixture();
    let mut relay = Relay::register(&f, &[ANY, REVIEW], true).await;
    let mut asker = f
        .module_with_manifest_fields(
            "fixture-tools",
            51,
            "fixture-nonce",
            Some("Fixture Tools"),
            None,
        )
        .await;
    let mut other = f.module("fixture-other", 52, "other-nonce").await;
    f.forwarding
        .inject_operator_principal(asker.key, Principal::Direct);
    ask(&f, &asker, 3).await;
    let request = relay.offer().await;
    let offer = body(&request);
    let computer = any_device::computer_name().unwrap_or_else(|| "Unnamed computer".into());
    assert_offer(&offer, &format!("a program on {computer}"), None);

    let decline = answer(&offer, "declined", DEVICE);
    send(
        &f,
        &other.ctx,
        frame(FrameType::Response, request.header.corr, decline.clone()),
    )
    .await;
    relay.reply(&f, request.header.corr + 1, decline).await;
    relay
        .reply(&f, request.header.corr, answer(&offer, "verified", DEVICE))
        .await;
    let reply = receive(&mut asker.rx).await;
    assert_eq!(reply.header.corr, 3);
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(
        body(&reply),
        json!({
            "op":"operator.confirm", "outcome":"confirmed", "answered_on":"paired_device",
            "request_id":offer["request_id"], "review_digest":offer["review_digest"], "device":DEVICE,
        })
    );
    assert!(other.rx.try_recv().is_err());

    device_route(&f, &asker, "fed-phone");
    ask(&f, &asker, 4).await;
    assert_unsupported(&receive(&mut asker.rx).await, 4);
    assert!(
        relay.rx.try_recv().is_err(),
        "any-device capability must not enable a device route"
    );
}

#[tokio::test]
async fn device_reviews_are_single_target_with_no_desktop_offer() {
    let f = fixture();
    let mut relay = Relay::register(&f, &[SINGLE, REVIEW], true).await;
    let mut asker = f
        .module_with_manifest_fields(
            "fixture-tools",
            51,
            "fixture-nonce",
            Some("Fixture Tools"),
            None,
        )
        .await;
    ask(&f, &asker, 3).await;
    assert_unsupported(&receive(&mut asker.rx).await, 3);
    assert!(
        relay.rx.try_recv().is_err(),
        "single-device capability must not enable fan-out"
    );
    let confirms = f.forwarding.operator_confirms();
    let desktop = ReviewSurface::Desktop {
        connection: ConnectionId::new(76),
        watch: 1,
    };
    let (tx, mut events) = mpsc::unbounded_channel::<ReviewEvent>();
    assert!(confirms
        .register_review_surface(desktop, tx)
        .unwrap()
        .is_empty());
    for (corr, harness, label) in [
        (4, "fed-phone", "your paired phone"),
        (5, "fed-app", "your paired Desktop"),
    ] {
        device_route(&f, &asker, harness);
        ask(&f, &asker, corr).await;
        let request = relay.offer().await;
        let offer = body(&request);
        assert_offer(&offer, label, Some(DEVICE));
        assert!(events.try_recv().is_err());
        assert_eq!(
            confirms.decline_desktop_review(
                desktop,
                offer["request_id"].as_str().unwrap(),
                offer["review_digest"].as_str().unwrap(),
            ),
            Err(ReviewPress::NotOpen)
        );
        relay
            .reply(&f, request.header.corr, answer(&offer, "verified", DEVICE))
            .await;
        let reply = receive(&mut asker.rx).await;
        assert_eq!(reply.header.corr, corr);
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(
            body(&reply),
            json!({
                "op":"operator.confirm", "outcome":"confirmed", "answered_on":"this_device",
                "request_id":offer["request_id"], "review_digest":offer["review_digest"], "device":DEVICE,
            })
        );
    }
}

#[tokio::test]
async fn invalid_review_answers_only_fail_the_leg() {
    let f = fixture();
    let mut relay = Relay::register(&f, &[SINGLE, REVIEW], true).await;
    let mut asker = f.module("fixture-tools", 51, "fixture-nonce").await;
    device_route(&f, &asker, "fed-phone");
    for (case, field, value) in [
        (3, "op", json!("presence.request")),
        (4, "request_id", json!("00000000000000000000000000000000")),
        (5, "review_digest", json!("0".repeat(64))),
        (6, "device", json!(OTHER_DEVICE)),
        (7, "device", json!("not-a-fingerprint")),
        (8, "device", Value::Null),
        (9, "unknown", json!(true)),
        (10, "outcome", json!("unavailable")),
    ] {
        ask(&f, &asker, case).await;
        let request = relay.offer().await;
        let offer = body(&request);
        let mut reply = answer(&offer, "declined", DEVICE);
        if value.is_null() || value == "unavailable" {
            reply.as_object_mut().unwrap().remove("device");
        }
        if value == "unavailable" {
            reply["reason"] = json!("any opaque reason");
        }
        if !value.is_null() {
            reply[field] = value;
        }
        relay.reply(&f, request.header.corr, reply).await;
        assert_unsupported(&receive(&mut asker.rx).await, case);
    }
}

#[tokio::test]
async fn valid_device_decline_has_its_device_in_the_ledger() {
    let mut f = fixture();
    let dir = cortexkit_test_support::ScratchDir::new("review-relay-ledger");
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_activity_ledger(dir.path(), "review".into()),
    );
    let (reader, mut activity) = ctx(53, 8);
    send(
        &f,
        &reader,
        frame(FrameType::Request, 1, json!({"op":"activity.subscribe"})),
    )
    .await;
    let mut relay = Relay::register(&f, &[SINGLE, REVIEW], true).await;
    let mut asker = f.module("fixture-tools", 51, "fixture-nonce").await;
    device_route(&f, &asker, "fed-phone");
    ask(&f, &asker, 3).await;
    let request = relay.offer().await;
    let offer = body(&request);
    relay
        .reply(&f, request.header.corr, answer(&offer, "declined", DEVICE))
        .await;
    let reply = receive(&mut asker.rx).await;
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(body(&reply)["code"], "operator_declined");
    assert_reason(&reply, "person");
    let record = body(&receive(&mut activity).await);
    assert_eq!(
        record["entry"]["details"],
        json!({
            "request_id":offer["request_id"], "asked_by":"fixture-tools", "outcome":"declined",
            "answered_on":"this_device", "device":DEVICE, "review_digest":offer["review_digest"],
            "sections":1, "entries":1,
        })
    );
    assert!(!record.to_string().contains(SUMMARY));
}

#[tokio::test]
async fn withdrawal_cancels_original_rpc_and_discards_late_answer() {
    let f = fixture();
    let mut relay = Relay::register(&f, &[ANY, REVIEW], true).await;
    let mut asker = f.module("fixture-tools", 51, "fixture-nonce").await;
    ask(&f, &asker, 3).await;
    let request = relay.offer().await;
    let offer = body(&request);
    assert!(f
        .forwarding
        .operator_confirms()
        .cancel(asker.ctx.connection_id, 3));
    let cancel = receive(&mut relay.rx).await;
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    assert_eq!(
        (
            cancel.header.channel,
            cancel.header.epoch,
            cancel.header.corr
        ),
        (0, 0, request.header.corr)
    );
    assert!(cancel.body.is_empty());
    assert_reason(&receive(&mut asker.rx).await, "caller_cancelled");
    relay
        .reply(&f, request.header.corr, answer(&offer, "verified", DEVICE))
        .await;
    assert!(asker.rx.try_recv().is_err());
}

const SAMPLES: &str = include_str!("../../../../vectors/operator-review-v1/samples.json");
const ASKER: &str = "fixture-tools";
const MODULE_CORR: u64 = 101;

struct LedgerProbe {
    _dir: cortexkit_test_support::ScratchDir,
    _reader: RouteCtx,
    rx: mpsc::Receiver<OutboundFrame>,
}

impl LedgerProbe {
    async fn subscribe(f: &mut Fixture) -> Self {
        let dir = cortexkit_test_support::ScratchDir::new("review-device-outcomes");
        f.handler = Arc::new(
            (*f.handler)
                .clone()
                .with_activity_ledger(dir.path(), "review".into()),
        );
        let (reader, rx) = ctx(53, 8);
        send(
            f,
            &reader,
            frame(FrameType::Request, 1, json!({"op":"activity.subscribe"})),
        )
        .await;
        Self {
            _dir: dir,
            _reader: reader,
            rx,
        }
    }

    async fn expect(&mut self, details: Value, private_text: &[&str]) {
        let entry = body(&receive(&mut self.rx).await)["entry"].clone();
        assert_eq!(entry["kind"], "operator_confirm_outcome");
        assert_eq!(entry["summary"], "Operator review ended");
        assert_eq!(entry["details"], details);
        let record = entry.to_string();
        for secret in private_text {
            assert!(!record.contains(secret), "review text leaked into activity");
        }
    }
}

fn ledger_details(review: &Value, outcome: &str, sections: u64) -> Value {
    json!({"request_id": review["request_id"], "asked_by": ASKER, "outcome": outcome,
        "review_digest": review["review_digest"], "sections": sections, "entries": 1})
}

fn marked_desktop(f: &Fixture, id: u64) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
    let (desktop, rx) = ctx(id, 8);
    f.handler.operator_apps.lock().unwrap().insert(
        desktop.connection_id,
        crate::operator_apps::OperatorAppStamp::fixture("alfonso-desktop", 4242),
    );
    (desktop, rx)
}

fn watch_request(corr: u64, body: Value) -> Frame {
    Frame::build(
        FrameType::Request,
        Flags(subc_protocol::FLAG_SUBSCRIPTION | crate::control::control_flags().0),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

fn check_control_frame(frame: &Frame, ty: FrameType, corr: u64) {
    assert_eq!(
        (
            frame.header.ty,
            frame.header.corr,
            frame.header.channel,
            frame.header.epoch
        ),
        (ty, corr, 0, 0),
    );
}

async fn expect_quiet(rx: &mut mpsc::Receiver<OutboundFrame>) {
    match tokio::time::timeout(Duration::from_millis(25), rx.recv()).await {
        Err(_) | Ok(None) => (),
        Ok(Some(unexpected)) => panic!("unexpected frame: {:?}", unexpected.frame.header),
    }
}

#[tokio::test]
async fn daemon_replays_paired_review_samples_13_through_15() {
    let vectors: Value = serde_json::from_str(SAMPLES).unwrap();
    let mut ran = Vec::new();
    for sample in vectors["samples"].as_array().unwrap() {
        let number = sample["number"].as_u64().unwrap();
        if !(13..=15).contains(&number) {
            continue;
        }
        for case in sample["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            replay_paired_case(name, case["steps"].as_array().unwrap()).await;
            ran.push((number, name));
        }
    }
    assert_eq!(
        ran,
        [
            (13, "paired-device"),
            (14, "this-device"),
            (14, "device-cannot-show-review"),
            (15, "legacy-connected-devices-no-watch"),
        ]
    );
}

async fn replay_paired_case(name: &str, steps: &[Value]) {
    let mut f = fixture();
    let mut ledger = LedgerProbe::subscribe(&mut f).await;
    let canonical = steps
        .iter()
        .find(|step| step["kind"] == "canonicalize")
        .unwrap();
    let fields = &canonical["fields"];
    let text = |key| fields[key].as_str().unwrap();
    let generation = steps.iter().find_map(|step| step["body"]["watch"].as_u64());
    f.forwarding
        .operator_confirms()
        .set_review_fixture_inputs_for_test(
            text("request_id").to_owned(),
            text("computer_name").to_owned(),
            fields["expires_at_ms"].as_u64().unwrap(),
            generation,
        );
    let mut module = f
        .module_with_manifest_fields(ASKER, 51, "fixture-nonce", Some(text("asked_by")), None)
        .await;
    f.forwarding
        .alter_operator_binding_for_test(module.key, |binding| {
            binding.principal = Principal::Direct;
            if fields["opened_by"] == "Alfonso Desktop" {
                binding.operator_app = Some(crate::operator_apps::OperatorAppStamp::fixture(
                    "alfonso-desktop",
                    4242,
                ));
            }
        });
    let mut relay = None;
    let mut desktop = None;
    let mut relay_corr = None;
    let mut expected_details = json!({"request_id": fields["request_id"], "asked_by": ASKER,
        "outcome":"unavailable", "review_digest":canonical["review_digest"], "sections":2, "entries":1});

    for step in steps {
        match step["kind"].as_str().unwrap() {
            "canonicalize" => (), // The exact canonical bytes and digest are in the recorded offer.
            "context" => match step["event"].as_str().unwrap() {
                "connected_devices_ready" => {
                    let caps: Vec<_> = step["capabilities"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|cap| cap.as_str().unwrap())
                        .collect();
                    relay = Some(Relay::register(&f, &caps, true).await);
                }
                "route_binding" => {
                    assert_eq!(step["principal"], "reserved:callosum");
                    f.forwarding
                        .alter_operator_binding_for_test(module.key, |binding| {
                            binding.principal = Principal::Reserved {
                                module_id: RELAY.into(),
                            };
                            binding.harness = step["harness"].as_str().unwrap().into();
                            binding.build_class =
                                Some(step["build_class"].as_str().unwrap().into());
                        });
                }
                "mark" => {
                    assert_eq!(step["peer"], "desktop");
                    assert_eq!(step["mark"], "alfonso-desktop");
                    desktop = Some(marked_desktop(&f, 76));
                }
                "slot_free" => (), // A new fixture has no active prompt.
                event => panic!("{name}: unsupported context {event}"),
            },
            "frame" => {
                let info = |key| step[key].as_str().unwrap();
                let corr = step["correlation"].as_u64().unwrap();
                let expected = &step["body"];
                match (info("direction"), info("peer"), info("type")) {
                    ("to_daemon", "desktop", "REQUEST") => {
                        assert_eq!(step["subscription"], true);
                        send(
                            &f,
                            &desktop.as_ref().unwrap().0,
                            watch_request(corr, expected.clone()),
                        )
                        .await;
                    }
                    ("to_daemon", "module", "REQUEST") => {
                        let mut request = expected.clone();
                        // The route allocator owns the channel and epoch, not the sample.
                        request["route_channel"] = json!(module.key.channel);
                        request["route_epoch"] = json!(module.epoch);
                        send(&f, &module.ctx, frame(FrameType::Request, corr, request)).await;
                    }
                    ("from_daemon", "connected_devices", "REQUEST") => {
                        let offer = relay.as_mut().unwrap().offer().await;
                        assert!(relay_corr.replace((corr, offer.header.corr)).is_none());
                        assert_eq!(&body(&offer), expected, "{name}: paired offer");
                    }
                    ("to_daemon", "connected_devices", "RESPONSE") => {
                        let (sample_corr, actual_corr) = relay_corr.take().unwrap();
                        assert_eq!(corr, sample_corr);
                        relay
                            .as_ref()
                            .unwrap()
                            .reply(&f, actual_corr, expected.clone())
                            .await;
                    }
                    ("from_daemon", "desktop", "PUSH") => {
                        let push = receive(&mut desktop.as_mut().unwrap().1).await;
                        check_control_frame(&push, FrameType::Push, corr);
                        assert_eq!(&body(&push), expected, "{name}: Desktop push");
                    }
                    ("from_daemon", "module", "RESPONSE" | "ERROR") => {
                        let reply = receive(&mut module.rx).await;
                        let ty = if info("type") == "RESPONSE" {
                            expected_details["outcome"] = json!("approved");
                            expected_details["answered_on"] = expected["answered_on"].clone();
                            expected_details["device"] = expected["device"].clone();
                            FrameType::Response
                        } else {
                            FrameType::Error
                        };
                        check_control_frame(&reply, ty, corr);
                        assert_eq!(&body(&reply), expected, "{name}: module reply");
                    }
                    shape => panic!("{name}: unsupported frame {shape:?}"),
                }
            }
            kind => panic!("{name}: unsupported step {kind}"),
        }
    }
    assert!(relay_corr.is_none());
    ledger
        .expect(
            expected_details,
            &["Apply sample changes", "Access", "Büro / Cal"],
        )
        .await;
    let mut relay = relay.unwrap();
    tokio::join!(
        expect_quiet(&mut module.rx),
        expect_quiet(&mut relay.rx),
        expect_quiet(&mut ledger.rx)
    );
    if let Some((_, mut watch)) = desktop {
        expect_quiet(&mut watch).await;
    }
}

const WATCH_CORR: u64 = 201;
const ANSWER_CORR: u64 = 202;

struct Desktop {
    ctx: RouteCtx,
    rx: mpsc::Receiver<OutboundFrame>,
    generation: u64,
}

impl Desktop {
    async fn watch(f: &Fixture, id: u64) -> Self {
        let (ctx, mut rx) = marked_desktop(f, id);
        send(
            f,
            &ctx,
            watch_request(WATCH_CORR, json!({"op":"operator.review_watch"})),
        )
        .await;
        let begin = Self::push(&mut rx).await;
        let generation = begin["watch"].as_u64().unwrap();
        assert_eq!(
            begin,
            json!({"event":"snapshot_begin", "watch": generation, "count":0})
        );
        assert_eq!(
            Self::push(&mut rx).await,
            json!({"event":"snapshot_end", "watch":generation})
        );
        Self {
            ctx,
            rx,
            generation,
        }
    }

    async fn push(rx: &mut mpsc::Receiver<OutboundFrame>) -> Value {
        let frame = receive(rx).await;
        check_control_frame(&frame, FrameType::Push, WATCH_CORR);
        body(&frame)
    }

    async fn open(&mut self, offer: &Value) {
        assert_eq!(
            Self::push(&mut self.rx).await,
            json!({
                "event":"open", "watch":self.generation, "request_id":offer["request_id"],
                "review_digest":offer["review_digest"], "summary":offer["summary"],
                "canonical":offer["review"], "expires_at_ms":offer["expires_at_ms"],
            })
        );
    }

    fn answer(&self, offer: &Value, decision: &str) -> Frame {
        frame(
            FrameType::Request,
            ANSWER_CORR,
            json!({"op":"operator.review_answer",
            "request_id":offer["request_id"], "review_digest":offer["review_digest"],
            "decision":decision, "watch":self.generation}),
        )
    }

    async fn stale_decline(&self, f: &Fixture, offer: &Value) {
        let [reply]: [Frame; 1] = f
            .handler
            .handle_control_frame(&self.ctx, self.answer(offer, "decline"))
            .await
            .unwrap()
            .try_into()
            .expect("one Desktop answer reply");
        assert_not_open(&reply);
    }

    fn ended(&self, offer: &Value, reason: &str) -> Value {
        json!({"event":"ended", "watch":self.generation, "request_id":offer["request_id"], "reason":reason})
    }

    async fn expect_ended(&mut self, offer: &Value, reason: &str) {
        assert_eq!(Self::push(&mut self.rx).await, self.ended(offer, reason));
    }

    async fn expect_withdrawn_with_pending_answer(&mut self, offer: &Value) {
        let first = receive(&mut self.rx).await;
        let second = receive(&mut self.rx).await;
        // The watch and pending answer have independent correlations.
        let (push, reply) = if first.header.corr == WATCH_CORR {
            (first, second)
        } else {
            (second, first)
        };
        check_control_frame(&push, FrameType::Push, WATCH_CORR);
        assert_eq!(body(&push), self.ended(offer, "withdrawn"));
        assert_not_open(&reply);
    }
}

fn assert_not_open(reply: &Frame) {
    check_control_frame(reply, FrameType::Response, ANSWER_CORR);
    assert_eq!(
        body(reply),
        json!({"op":"operator.review_answer", "outcome":"not_open"})
    );
}

async fn expect_paired_cancel(relay: &mut Relay, corr: u64) {
    let cancel = receive(&mut relay.rx).await;
    check_control_frame(&cancel, FrameType::Cancel, corr);
    assert!(cancel.body.is_empty());
}

#[derive(Clone, Copy)]
enum WithdrawBy {
    RouteClose,
    ReuseBinding,
    ModuleCancel,
    ModuleDisconnect,
}

#[tokio::test]
async fn route_close_beats_a_queued_paired_decision() {
    withdrawal_race(WithdrawBy::RouteClose).await;
}

#[tokio::test]
async fn a_reused_route_cannot_inherit_the_old_review() {
    withdrawal_race(WithdrawBy::ReuseBinding).await;
}

#[tokio::test]
async fn module_cancel_beats_a_queued_paired_decision() {
    withdrawal_race(WithdrawBy::ModuleCancel).await;
}

#[tokio::test]
async fn module_disconnect_beats_a_queued_paired_decision() {
    withdrawal_race(WithdrawBy::ModuleDisconnect).await;
}

async fn withdrawal_race(by: WithdrawBy) {
    let (provider, mut prompts) =
        Controlled::new(ProviderResult::Approved, false, true, Duration::ZERO);
    let mut f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    let mut ledger = LedgerProbe::subscribe(&mut f).await;
    let mut relay = Relay::register(&f, &[ANY, REVIEW], true).await;
    let mut module = f.module(ASKER, 51, "fixture-nonce").await;
    let replacement = if matches!(by, WithdrawBy::ReuseBinding) {
        Some(
            f.module("fixture-replacement", 52, "replacement-nonce")
                .await,
        )
    } else {
        None
    };
    let mut desktop = Desktop::watch(&f, 76).await;
    let mut observer = Desktop::watch(&f, 77).await;
    ask(&f, &module, MODULE_CORR).await;
    let request = relay.offer().await;
    let offer = body(&request);
    desktop.open(&offer).await;
    observer.open(&offer).await;
    send(&f, &desktop.ctx, desktop.answer(&offer, "approve")).await;
    assert!(matches!(event(&mut prompts).await, Event::Shown(_)));

    let paired_answer = answer(&offer, "verified", DEVICE);
    if let Some(replacement) = &replacement {
        let flow = f
            .forwarding
            .with_operator_route(
                replacement.ctx.connection_id,
                replacement.key.channel,
                replacement.epoch,
                |binding| Arc::clone(&binding.unwrap().flow),
            )
            .unwrap();
        // Preserve the key and epoch but change the route's identity. No close notice
        // is delivered, so the arriving decision must detect the stale binding itself.
        f.forwarding
            .alter_operator_binding_for_test(module.key, |binding| binding.flow = flow);
        observer.stale_decline(&f, &offer).await;
    } else {
        // The response handler queues the paired decision for a separate task.
        // Withdraw on the same runtime turn, before that task can commit it.
        relay
            .reply(&f, request.header.corr, paired_answer.clone())
            .await;
        match by {
            WithdrawBy::RouteClose => f.close(&module),
            WithdrawBy::ModuleCancel => {
                send(
                    &f,
                    &module.ctx,
                    Frame::build(
                        FrameType::Cancel,
                        crate::control::control_flags(),
                        0,
                        0,
                        MODULE_CORR,
                        Vec::new(),
                    )
                    .unwrap(),
                )
                .await;
            }
            WithdrawBy::ModuleDisconnect => {
                f.handler
                    .cleanup_connection(module.ctx.connection_id)
                    .unwrap();
            }
            WithdrawBy::ReuseBinding => unreachable!(),
        }
    }

    expect_paired_cancel(&mut relay, request.header.corr).await;
    desktop.expect_withdrawn_with_pending_answer(&offer).await;
    observer.expect_ended(&offer, "withdrawn").await;
    if matches!(by, WithdrawBy::ModuleCancel) {
        let reply = receive(&mut module.rx).await;
        check_control_frame(&reply, FrameType::Error, MODULE_CORR);
        assert_eq!(
            crate::causes::tests::without_cause(body(&reply), "verify_withdrawn"),
            json!({"code":"operator_declined",
            "message":"operator confirmation refused", "detail":{"reason":"caller_cancelled"}})
        );
    }
    ledger
        .expect(
            ledger_details(&offer, "withdrawn", 1),
            &[SUMMARY, "Fixture setting"],
        )
        .await;
    assert_eq!(
        event(&mut prompts).await,
        Event::Withdraw("review_closed".into())
    );
    provider.release();
    assert_eq!(event(&mut prompts).await, Event::Returned);
    relay
        .reply(&f, request.header.corr, paired_answer.clone())
        .await;
    observer.stale_decline(&f, &offer).await;
    tokio::join!(
        expect_quiet(&mut module.rx),
        expect_quiet(&mut relay.rx),
        expect_quiet(&mut ledger.rx),
        expect_quiet(&mut desktop.rx),
        expect_quiet(&mut observer.rx),
    );

    if matches!(by, WithdrawBy::ReuseBinding) {
        // A fresh request on exactly the same route key and correlation has its own review.
        ask(&f, &module, MODULE_CORR).await;
        let fresh_request = relay.offer().await;
        let fresh = body(&fresh_request);
        assert_ne!(fresh_request.header.corr, request.header.corr);
        assert_ne!(fresh["request_id"], offer["request_id"]);
        assert_ne!(fresh["review_digest"], offer["review_digest"]);
        desktop.open(&fresh).await;
        observer.open(&fresh).await;
        relay.reply(&f, request.header.corr, paired_answer).await;
        desktop.stale_decline(&f, &offer).await;
        relay
            .reply(
                &f,
                fresh_request.header.corr,
                answer(&fresh, "verified", DEVICE),
            )
            .await;
        let reply = receive(&mut module.rx).await;
        check_control_frame(&reply, FrameType::Response, MODULE_CORR);
        assert_eq!(
            body(&reply),
            json!({"op":"operator.confirm", "outcome":"confirmed",
            "request_id":fresh["request_id"], "review_digest":fresh["review_digest"],
            "answered_on":"paired_device", "device":DEVICE})
        );
        desktop.expect_ended(&fresh, "answered").await;
        observer.expect_ended(&fresh, "answered").await;
        let mut details = ledger_details(&fresh, "approved", 1);
        details["answered_on"] = json!("paired_device");
        details["device"] = json!(DEVICE);
        ledger.expect(details, &[SUMMARY, "Fixture setting"]).await;
        tokio::join!(expect_quiet(&mut module.rx), expect_quiet(&mut ledger.rx));
    }
}

#[tokio::test]
async fn invalid_paired_replies_record_unavailability_not_a_decision() {
    let mut f = fixture();
    let mut ledger = LedgerProbe::subscribe(&mut f).await;
    let mut relay = Relay::register(&f, &[ANY, SINGLE, REVIEW], true).await;
    let mut module = f.module(ASKER, 51, "fixture-nonce").await;
    for (n, case) in [
        "different-digest",
        "different-id",
        "legacy-verified",
        "no-device",
        "wrong-device",
    ]
    .into_iter()
    .enumerate()
    {
        let corr = MODULE_CORR + n as u64;
        if case == "wrong-device" {
            device_route(&f, &module, "fed-phone");
        }
        ask(&f, &module, corr).await;
        let request = relay.offer().await;
        let offer = body(&request);
        let mut reply = answer(&offer, "verified", DEVICE);
        match case {
            "different-digest" => reply["review_digest"] = json!("0".repeat(64)),
            "different-id" => reply["request_id"] = json!("0".repeat(32)),
            "legacy-verified" => {
                reply = json!({"op":"presence.request", "outcome":"verified", "device":DEVICE})
            }
            "no-device" => {
                reply.as_object_mut().unwrap().remove("device");
            }
            "wrong-device" => reply["device"] = json!(OTHER_DEVICE),
            _ => unreachable!(),
        }
        relay.reply(&f, request.header.corr, reply).await;
        assert_unsupported(&receive(&mut module.rx).await, corr);
        ledger
            .expect(
                ledger_details(&offer, "unavailable", 1),
                &[SUMMARY, "Fixture setting"],
            )
            .await;
    }
    tokio::join!(
        expect_quiet(&mut module.rx),
        expect_quiet(&mut relay.rx),
        expect_quiet(&mut ledger.rx)
    );
}

#[tokio::test]
async fn expiry_ends_both_surface_legs_and_records_only_binding_metadata() {
    let mut f = fixture();
    let mut ledger = LedgerProbe::subscribe(&mut f).await;
    let mut relay = Relay::register(&f, &[ANY, REVIEW], true).await;
    let mut module = f.module(ASKER, 51, "fixture-nonce").await;
    let mut desktop = Desktop::watch(&f, 76).await;
    ask(&f, &module, MODULE_CORR).await;
    let request = relay.offer().await;
    let offer = body(&request);
    desktop.open(&offer).await;
    f.forwarding
        .operator_confirms()
        .set_review_wall_ms_for_test(offer["expires_at_ms"].as_u64().unwrap());

    desktop.expect_ended(&offer, "expired").await;
    expect_paired_cancel(&mut relay, request.header.corr).await;
    let reply = receive(&mut module.rx).await;
    check_control_frame(&reply, FrameType::Error, MODULE_CORR);
    assert_eq!(
        crate::causes::tests::without_cause(body(&reply), "verify_timed_out"),
        json!({"code":"operator_presence_unavailable",
        "message":"operator confirmation refused", "detail":{"reason":"timeout"}})
    );
    ledger
        .expect(
            ledger_details(&offer, "expired", 1),
            &[SUMMARY, "Fixture setting"],
        )
        .await;
    relay
        .reply(&f, request.header.corr, answer(&offer, "verified", DEVICE))
        .await;
    desktop.stale_decline(&f, &offer).await;
    tokio::join!(
        expect_quiet(&mut module.rx),
        expect_quiet(&mut relay.rx),
        expect_quiet(&mut desktop.rx),
        expect_quiet(&mut ledger.rx)
    );
}
