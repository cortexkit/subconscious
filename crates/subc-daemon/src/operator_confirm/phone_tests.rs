use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use subc_protocol::{
    manifest::CapabilityDeclarations,
    session::{
        PresenceOutcome, PresenceReply, PresenceRequest, ANY_DEVICE_PRESENCE_CAPABILITY,
        PRESENCE_REQUEST_CAPABILITY,
    },
};

#[path = "answer_at_tests.rs"]
mod answer_at_tests;
#[path = "any_device_tests.rs"]
mod any_device_tests;
#[path = "approver_list_tests.rs"]
mod approver_list_tests;
#[path = "presence_result_tests.rs"]
mod presence_result_tests;
pub(super) use presence_result_tests::result;

const DEVICE: &str = "0123456789abcdef0123456789abcdef";
const SUMMARY: &str = "Apply the workspace changes";

#[tokio::test]
async fn prompt_words_reach_all_four_presence_forms_only_for_a_capable_relay() {
    use subc_protocol::session::{
        PRESENCE_REQUEST_REVIEW_CAPABILITY, PRESENCE_REQUEST_WORDS_CAPABILITY,
    };

    for targeted in [false, true] {
        for review in [false, true] {
            for capable in [false, true] {
                let f = Fixture::new(
                    Arc::new(Immediate(ProviderResult::NoPresence)),
                    OperatorLimits::default(),
                );
                f.forwarding.operator_confirms().lock().words =
                    Some(Arc::new(crate::prompt_words::tests::Catalog));
                let base = if targeted {
                    PRESENCE_REQUEST_CAPABILITY
                } else {
                    ANY_DEVICE_PRESENCE_CAPABILITY
                };
                let mut caps = vec![base];
                if review {
                    caps.push(PRESENCE_REQUEST_REVIEW_CAPABILITY);
                }
                if capable {
                    caps.push(PRESENCE_REQUEST_WORDS_CAPABILITY);
                }
                let mut relay = FakePhone::register_with(&f, caps, true).await;
                let asker = f.module("fixture", 1, "nonce").await;
                if targeted {
                    stamp_phone(&f, &asker);
                }
                let summary = "reset the cache";
                let mut request = json!({"op":"operator.confirm", "summary":summary,
                    "route_channel":asker.key.channel, "route_epoch":asker.epoch,
                    "words":{"code":"ask_reset_cache"}});
                if review {
                    request["review"] = json!({"format":"operator-review/v1", "title":summary,
                        "sections":[{"heading":"Changes", "entries":[{"label":"Clear entries"}]}]});
                }
                assert!(f
                    .handler
                    .handle_control_frame(&asker.ctx, frame(FrameType::Request, 7, request))
                    .await
                    .unwrap()
                    .is_empty());
                let outbound = body(&relay.request().await);
                assert_eq!(outbound["summary"], summary);
                assert_eq!(outbound.get("device").is_some(), targeted);
                assert_eq!(outbound.get("review").is_some(), review);
                assert_eq!(
                    outbound.get("words").cloned(),
                    capable.then(|| json!({"code":"ask_reset_cache", "module":"fixture"}))
                );
            }
        }
    }
}

struct CountPrompts(Arc<AtomicUsize>);

impl OperatorProvider for CountPrompts {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.fetch_add(1, Ordering::SeqCst);
        ProviderResult::Approved
    }
}

struct FakePhone {
    ctx: RouteCtx,
    rx: mpsc::Receiver<OutboundFrame>,
}

impl FakePhone {
    async fn register(f: &Fixture, capable: bool, ready: bool) -> Self {
        Self::register_with(f, capable.then_some(PRESENCE_REQUEST_CAPABILITY), ready).await
    }

    async fn register_with(
        f: &Fixture,
        capabilities: impl IntoIterator<Item = &'static str>,
        ready: bool,
    ) -> Self {
        Self::register_with_ops(f, capabilities, ready, None).await
    }

    async fn register_with_ops(
        f: &Fixture,
        capabilities: impl IntoIterator<Item = &'static str>,
        ready: bool,
        control_ops: Option<Vec<String>>,
    ) -> Self {
        let (ctx, mut rx) = ctx(42, 8);
        f.supervisor
            .set_reserved_nonce("callosum", "phone-nonce".into());
        let provides: Vec<String> = capabilities.into_iter().map(str::to_owned).collect();
        let mut manifest = ModuleManifest::builder("callosum", "0.1.0")
            .protocol_ver(PROTOCOL_VERSION)
            .capabilities((!provides.is_empty()).then_some(CapabilityDeclarations {
                provides,
                requires: vec![],
                must_never_reach: vec![],
            }))
            .build();
        manifest.ready = Some(ready);
        let hello = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops,
            launch_nonce: Some("phone-nonce".into()),
        };
        assert!(f
            .handler
            .handle_control_frame(
                &ctx,
                frame(FrameType::Hello, 1, serde_json::to_value(hello).unwrap()),
            )
            .await
            .unwrap()
            .is_empty());
        assert_eq!(receive(&mut rx).await.header.ty, FrameType::HelloAck);
        f.forwarding.cutover_candidate("callosum").unwrap();
        Self { ctx, rx }
    }

    async fn request(&mut self) -> Frame {
        let request = receive(&mut self.rx).await;
        assert_eq!(request.header.ty, FrameType::Request);
        assert_eq!((request.header.channel, request.header.epoch), (0, 0));
        request
    }

    async fn reply(&self, f: &Fixture, reply: Frame) {
        assert!(f
            .handler
            .handle_control_frame(&self.ctx, reply)
            .await
            .unwrap()
            .is_empty());
    }

    async fn assert_cancel(&mut self, corr: u64) {
        let cancel = receive(&mut self.rx).await;
        assert_eq!(cancel.header.ty, FrameType::Cancel);
        assert_eq!(
            (
                cancel.header.channel,
                cancel.header.epoch,
                cancel.header.corr
            ),
            (0, 0, corr)
        );
        assert!(cancel.body.is_empty());
    }
}

fn phone_fixture(limits: OperatorLimits) -> (Fixture, Arc<AtomicUsize>) {
    let prompts = Arc::new(AtomicUsize::new(0));
    let f = Fixture::new(Arc::new(CountPrompts(prompts.clone())), limits);
    assert!(!f.handler.operator_app_policy.phone_enabled);
    (f, prompts)
}

fn stamp_phone(f: &Fixture, requester: &Module) {
    stamp_device_route(f, requester, "fed-phone", Some("production"));
}

fn stamp_device_route(f: &Fixture, requester: &Module, harness: &str, build_class: Option<&str>) {
    f.forwarding
        .alter_operator_binding_for_test(requester.key, |binding| {
            binding.principal = Principal::Reserved {
                module_id: "callosum".into(),
            };
            binding.harness = format!("{harness}:{DEVICE}");
            binding.build_class = build_class.map(str::to_owned);
        });
}

fn assert_unavailable(reply: &Frame, reason: &str) {
    assert_eq!(reply.header.ty, FrameType::Error);
    assert!(reply.header.flags.is_daemon_origin());
    assert_eq!(body(reply)["code"], "operator_presence_unavailable");
    assert_reason(reply, reason);
}

#[tokio::test]
async fn phone_vectors_match_real_handler_exchange_with_shortcut_off() {
    use sha2::{Digest, Sha256};
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/presence-request-v1");
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let mut sums = String::new();
    let mut ids = std::collections::HashSet::new();
    for (name, outcome, reason) in [
        ("declined", PresenceOutcome::Declined, None),
        (
            "unavailable",
            PresenceOutcome::Unavailable,
            Some("not_connected"),
        ),
        ("verified", PresenceOutcome::Verified, None),
    ] {
        let limits = OperatorLimits::default();
        let (f, prompts) = phone_fixture(limits);
        let mut phone = FakePhone::register(&f, true, true).await;
        let display = (name != "unavailable").then_some("Workspace Tools");
        let mut asker = f
            .module_with_manifest_fields("workspace-tools", 43, "nonce", display, None)
            .await;
        stamp_phone(&f, &asker);
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        let before = now_ms();
        let request = json!({"op":"operator.confirm", "summary":SUMMARY,
            "route_channel":asker.key.channel, "route_epoch":asker.epoch,
            "device":"11111111111111111111111111111111"});
        assert!(f
            .handler
            .handle_control_frame(&asker.ctx, frame(FrameType::Request, 7, request))
            .await
            .unwrap()
            .is_empty());
        let outbound = phone.request().await;
        let sent: PresenceRequest = serde_json::from_slice(&outbound.body).unwrap();
        assert_eq!(sent.device, DEVICE);
        assert_eq!(sent.summary, SUMMARY);
        assert_eq!(sent.asked_by, display.unwrap_or("workspace-tools"));
        assert_eq!(sent.request_id.len(), 32);
        assert!(ids.insert(sent.request_id));
        let budget = limits.question_budget().as_millis() as u64;
        assert!(((before + budget - 1)..=(now_ms() + budget)).contains(&sent.expires_at_ms));

        let reply = frame(
            FrameType::Response,
            outbound.header.corr,
            serde_json::to_value(PresenceReply::new(outcome, reason.map(str::to_owned))).unwrap(),
        );
        phone.reply(&f, reply.clone()).await;
        let mapped = receive(&mut asker.rx).await;
        assert_eq!(mapped.header.corr, 7);
        assert_eq!(prompts.load(Ordering::SeqCst), 0);
        match outcome {
            PresenceOutcome::Verified => {
                assert_eq!(mapped.header.ty, FrameType::Response);
                assert_eq!(
                    body(&mapped),
                    json!({"op":"operator.confirm","outcome":"confirmed"})
                );
            }
            PresenceOutcome::Declined => {
                assert_eq!(mapped.header.ty, FrameType::Error);
                assert_eq!(body(&mapped)["code"], "operator_declined");
                assert_reason(&mapped, "person");
                let retry = f.request(&asker, 8, SUMMARY).await;
                assert_reason(&retry[0], "backoff");
            }
            PresenceOutcome::Unavailable => assert_unavailable(&mapped, reason.unwrap()),
        }

        // Keep real handler bodies, substituting only the random ID and wall clock.
        let mut sample_request = body(&outbound);
        sample_request["request_id"] = json!("abcdef0123456789abcdef0123456789");
        sample_request["expires_at_ms"] = json!(1796688000000_u64);
        let mut sample = json!({ "request": sample_request, "reply": body(&reply),
            "operator_confirm": { "type": if mapped.header.ty == FrameType::Error { "ERROR" } else { "RESPONSE" },
                "body": body(&mapped) }});
        save_vector(&directory, update, name, &mut sample, &mut sums);
    }
    for (name, mut sample) in any_device_tests::vectors().await {
        save_vector(&directory, update, name, &mut sample, &mut sums);
    }
    let path = directory.join("SHA256SUMS");
    if update {
        std::fs::write(&path, &sums).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), sums);

    fn save_vector(
        directory: &std::path::Path,
        update: bool,
        name: &str,
        sample: &mut serde_json::Value,
        sums: &mut String,
    ) {
        sample.sort_all_objects();
        let bytes = format!("{}\n", serde_json::to_string_pretty(sample).unwrap());
        let file = format!("{name}.json");
        let path = directory.join(&file);
        if update {
            std::fs::create_dir_all(directory).unwrap();
            std::fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), bytes, "{file}");
        sums.push_str(&format!("{:x}  {file}\n", Sha256::digest(bytes)));
    }
}

#[tokio::test]
async fn phone_requires_ready_capable_registration_without_desktop_fallback() {
    for settings in [None, Some((false, true)), Some((true, false))] {
        let (f, prompts) = phone_fixture(OperatorLimits::default());
        let mut phone = if let Some((capable, ready)) = settings {
            Some(FakePhone::register(&f, capable, ready).await)
        } else {
            None
        };
        let mut asker = f.module("workspace-tools", 43, "nonce").await;
        stamp_phone(&f, &asker);
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        assert_unavailable(&receive(&mut asker.rx).await, "phone_path_unavailable");
        assert_eq!(prompts.load(Ordering::SeqCst), 0);
        if let Some(phone) = phone.as_mut() {
            assert!(phone.rx.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn production_phone_routes_request_presence_under_all_safety_settings() {
    for routine in ["no_prompt", "app_only", "prompt"] {
        for dangerous in ["prompt", "refuse"] {
            for operation in ["rotate", "unlisted"] {
                let scenario = (routine, dangerous, operation);
                let (mut f, prompts) = phone_fixture(OperatorLimits::default());
                let _settings = settings_fixture(
                    &mut f,
                    &json!({"routine_actions": routine, "dangerous_from_terminal": dangerous}),
                );
                let mut phone = FakePhone::register(&f, true, true).await;
                let mut asker = f
                    .module_with_routine_operations(
                        "workspace-tools",
                        43,
                        "nonce",
                        None,
                        Some(vec!["rotate".into()]),
                        Some(vec!["rotate".into()]),
                    )
                    .await;
                stamp_phone(&f, &asker);
                let request = json!({"op":"operator.confirm", "summary":SUMMARY,
                    "kind":"operation", "operation":operation,
                    "route_channel":asker.key.channel, "route_epoch":asker.epoch});
                let immediate = f
                    .handler
                    .handle_control_frame(&asker.ctx, frame(FrameType::Request, 7, request))
                    .await
                    .unwrap();
                assert!(immediate.is_empty(), "{scenario:?}");
                let outbound = phone.request().await;
                let sent: PresenceRequest = serde_json::from_slice(&outbound.body).unwrap();
                assert_eq!(sent.device, DEVICE, "{scenario:?}");
                assert!(asker.rx.try_recv().is_err(), "{scenario:?}");
                phone
                    .reply(
                        &f,
                        frame(
                            FrameType::Response,
                            outbound.header.corr,
                            serde_json::to_value(PresenceReply::new(
                                PresenceOutcome::Verified,
                                None,
                            ))
                            .unwrap(),
                        ),
                    )
                    .await;
                assert_eq!(receive(&mut asker.rx).await.header.ty, FrameType::Response);
                assert_eq!(prompts.load(Ordering::SeqCst), 0, "{scenario:?}");
            }
        }
    }
}

#[tokio::test]
async fn desktop_route_without_build_class_requests_presence() {
    let (f, prompts) = phone_fixture(OperatorLimits::default());
    let mut connected_devices = FakePhone::register_with(
        &f,
        [PRESENCE_REQUEST_CAPABILITY, ANY_DEVICE_PRESENCE_CAPABILITY],
        true,
    )
    .await;
    let mut asker = f.module("workspace-tools", 43, "nonce").await;
    stamp_device_route(&f, &asker, "fed-app", None);

    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let outbound = connected_devices.request().await;
    assert!(body(&outbound).get("any_device").is_none());
    let sent: PresenceRequest = serde_json::from_slice(&outbound.body).unwrap();
    assert_eq!(sent.device, DEVICE);
    connected_devices
        .reply(
            &f,
            frame(
                FrameType::Response,
                outbound.header.corr,
                json!({"op":"presence.request","outcome":"verified"}),
            ),
        )
        .await;
    assert_eq!(
        body(&receive(&mut asker.rx).await),
        json!({"op":"operator.confirm","outcome":"confirmed"})
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn nonproduction_phone_and_other_federated_routes_do_not_request_presence() {
    for (harness, build_class) in [
        ("fed-phone", None),
        ("fed-phone", Some("development")),
        ("fed-sim", Some("production")),
        ("fed-computer", Some("production")),
    ] {
        let (f, prompts) = phone_fixture(OperatorLimits::default());
        let mut connected_devices = FakePhone::register(&f, true, true).await;
        let mut asker = f.module("workspace-tools", 43, "nonce").await;
        stamp_device_route(&f, &asker, harness, build_class);

        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        assert_eq!(
            receive(&mut asker.rx).await.header.ty,
            FrameType::Response,
            "{harness} {build_class:?}"
        );
        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "{harness} {build_class:?}"
        );
        assert!(
            connected_devices.rx.try_recv().is_err(),
            "{harness} {build_class:?}"
        );
    }
}

#[tokio::test]
async fn phone_route_only_direct_route_still_prompts_on_computer() {
    let (f, prompts) = phone_fixture(OperatorLimits::default());
    let mut phone = FakePhone::register(&f, true, true).await;
    let mut asker = f.module("workspace-tools", 43, "nonce").await;
    f.forwarding
        .alter_operator_binding_for_test(asker.key, |binding| {
            binding.harness = format!("fed-phone:{DEVICE}");
            binding.build_class = Some("production".into());
        });
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    assert_eq!(receive(&mut asker.rx).await.header.ty, FrameType::Response);
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    assert!(phone.rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn phone_question_deadline_cancels_without_the_computer_prompt_timer() {
    let limits = OperatorLimits {
        queue_wait: Duration::from_secs(2),
        prompt_timeout: Duration::from_secs(1),
        stuck_grace: Duration::from_secs(1),
    };
    let (f, prompts) = phone_fixture(limits);
    let mut phone = FakePhone::register(&f, true, true).await;
    let mut asker = f.module("workspace-tools", 43, "nonce").await;
    stamp_phone(&f, &asker);
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let outbound = phone.request().await;
    tokio::time::advance(limits.prompt_timeout).await;
    assert!(asker.rx.try_recv().is_err());
    assert!(phone.rx.try_recv().is_err());
    assert_reason(&f.request(&asker, 8, SUMMARY).await[0], "module_limit");
    tokio::time::advance(limits.question_budget() - limits.prompt_timeout).await;
    phone.assert_cancel(outbound.header.corr).await;
    assert_unavailable(&receive(&mut asker.rx).await, "timeout");
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn phone_withdrawal_cancels_and_rejects_late_reply() {
    for disconnect in [false, true] {
        let (f, prompts) = phone_fixture(OperatorLimits::default());
        let mut phone = FakePhone::register(&f, true, true).await;
        let mut asker = f.module("workspace-tools", 43, "nonce").await;
        stamp_phone(&f, &asker);
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let outbound = phone.request().await;
        if disconnect {
            f.handler
                .cleanup_connection(asker.ctx.connection_id)
                .unwrap();
        } else {
            f.close(&asker);
        }
        phone.assert_cancel(outbound.header.corr).await;
        let answer = receive(&mut asker.rx).await;
        assert_eq!(body(&answer)["code"], "operator_declined");
        assert_reason(
            &answer,
            if disconnect {
                "module_closed"
            } else {
                "route_closed"
            },
        );
        phone
            .reply(
                &f,
                frame(
                    FrameType::Response,
                    outbound.header.corr,
                    json!({"op":"presence.request","outcome":"verified"}),
                ),
            )
            .await;
        assert!(asker.rx.try_recv().is_err());
        assert_eq!(prompts.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn phone_disconnection_ends_check_without_prompting() {
    let (f, prompts) = phone_fixture(OperatorLimits::default());
    let mut phone = FakePhone::register(&f, true, true).await;
    let mut asker = f.module("workspace-tools", 43, "nonce").await;
    stamp_phone(&f, &asker);
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    let _outbound = phone.request().await;
    f.handler
        .cleanup_connection(phone.ctx.connection_id)
        .unwrap();
    assert_unavailable(&receive(&mut asker.rx).await, "phone_path_unavailable");
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn phone_reply_is_bound_to_connection_and_correlation_and_consumed_once() {
    let (f, prompts) = phone_fixture(OperatorLimits::default());
    let mut phone = FakePhone::register(&f, true, true).await;
    let mut asker = f.module("workspace-tools", 43, "nonce").await;
    stamp_phone(&f, &asker);
    let verified = json!({"op":"presence.request","outcome":"verified"});
    for corr in [7, 8] {
        assert!(f.request(&asker, corr, SUMMARY).await.is_empty());
        let outbound = phone.request().await;
        let reply = frame(FrameType::Response, outbound.header.corr, verified.clone());
        assert!(f
            .handler
            .handle_control_frame(&asker.ctx, reply.clone())
            .await
            .unwrap()
            .is_empty());
        assert!(asker.rx.try_recv().is_err());
        phone
            .reply(
                &f,
                frame(
                    FrameType::Response,
                    outbound.header.corr + 1,
                    verified.clone(),
                ),
            )
            .await;
        assert!(asker.rx.try_recv().is_err());
        phone.reply(&f, reply.clone()).await;
        let mapped = receive(&mut asker.rx).await;
        assert_eq!(mapped.header.ty, FrameType::Response);
        assert_eq!(mapped.header.corr, corr);
        phone.reply(&f, reply).await;
        assert!(asker.rx.try_recv().is_err());
    }
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn phone_error_and_malformed_replies_are_unavailable() {
    let (f, prompts) = phone_fixture(OperatorLimits::default());
    let mut phone = FakePhone::register(&f, true, true).await;
    let mut asker = f.module("workspace-tools", 43, "nonce").await;
    stamp_phone(&f, &asker);
    for (ty, reply, reason) in [
        (
            FrameType::Error,
            json!({"code":"unavailable","message":"failed","detail":{"reason":"phone error"}}),
            "phone error",
        ),
        (
            FrameType::Error,
            json!({"code":"unavailable","message":"failed"}),
            "phone_path_unavailable",
        ),
        (
            FrameType::Response,
            json!({"op":"route.bind"}),
            "phone_path_unavailable",
        ),
        (
            FrameType::Response,
            json!({"op":"presence.request","outcome":"unknown"}),
            "phone_path_unavailable",
        ),
        (
            FrameType::Response,
            json!({"op":"presence.request","outcome":"unavailable"}),
            "phone_path_unavailable",
        ),
        (
            FrameType::Response,
            json!({"op":"presence.request","outcome":"unavailable","reason":"person"}),
            "person",
        ),
        (
            FrameType::Response,
            json!({"op":"presence.request","outcome":"unavailable","reason":""}),
            "",
        ),
    ] {
        assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
        let outbound = phone.request().await;
        phone
            .reply(&f, frame(ty, outbound.header.corr, reply))
            .await;
        assert_unavailable(&receive(&mut asker.rx).await, reason);
    }
    assert_eq!(prompts.load(Ordering::SeqCst), 0);
}
