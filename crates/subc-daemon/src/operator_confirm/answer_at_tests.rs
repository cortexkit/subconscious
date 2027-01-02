//! Questions with `answer_at: "this_computer"`: only this computer's own prompt
//! answers them, and the reply says whether a person was there.

use super::*;
use std::sync::atomic::AtomicBool;

const ASKING_MODULE: &str = "workspace-tools";

/// Stands for the operating system's prompt, which knows that it was shown.
struct AtPrompt<P>(P);

impl<P: OperatorProvider> OperatorProvider for AtPrompt<P> {
    fn prompt(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.prompt(text, publish)
    }

    fn ask(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        ProviderAnswer {
            result: self.0.prompt_for(text, program, gate, publish),
            interactive: true,
        }
    }
}

struct NeverAsked(Arc<AtomicBool>);

impl OperatorProvider for NeverAsked {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.store(true, Ordering::SeqCst);
        ProviderResult::Approved
    }
}

fn here(module: &Module) -> serde_json::Value {
    serde_json::to_value(
        OperatorConfirmRequest::new(SUMMARY, module.key.channel, module.epoch)
            .with_answer_at_this_computer(),
    )
    .unwrap()
}

async fn send(f: &Fixture, module: &Module, request: serde_json::Value) -> Vec<Frame> {
    f.handler
        .handle_control_frame(&module.ctx, frame(FrameType::Request, 7, request))
        .await
        .unwrap()
}

#[tokio::test]
async fn answer_at_asks_no_paired_device_and_takes_no_answer_from_one() {
    // The route decides which device would be asked without the member: any
    // paired device for a local program, else the one that opened the route.
    for route in ["local", "fed-phone", "fed-app"] {
        let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let f = Fixture::new(
            Arc::new(AtPrompt(provider.clone())),
            OperatorLimits::default(),
        );
        let mut devices = FakePhone::register_with(
            &f,
            [PRESENCE_REQUEST_CAPABILITY, ANY_DEVICE_PRESENCE_CAPABILITY],
            true,
        )
        .await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        if route != "local" {
            stamp_device_route(&f, &asker, route, Some("production"));
        }
        assert!(send(&f, &asker, here(&asker)).await.is_empty(), "{route}");
        assert!(
            matches!(event(&mut events).await, Event::Shown(_)),
            "{route}"
        );
        assert!(
            devices.rx.try_recv().is_err(),
            "{route}: a device was asked"
        );

        // An answer that nobody asked for, under every correlation the service
        // could have used by now.
        for corr in 1..=16 {
            let mut reply = PresenceReply::new(PresenceOutcome::Declined, None);
            reply.device = Some(DEVICE.into());
            devices
                .reply(
                    &f,
                    frame(
                        FrameType::Response,
                        corr,
                        serde_json::to_value(reply).unwrap(),
                    ),
                )
                .await;
        }
        assert!(asker.rx.try_recv().is_err(), "{route}: a device answered");
        assert!(
            f.forwarding
                .operator_confirms()
                .lock()
                .prompt
                .as_ref()
                .is_some_and(|active| !active.committed),
            "{route}: a device ended the question"
        );

        provider.release();
        let answer = receive(&mut asker.rx).await;
        assert_eq!(
            body(&answer),
            json!({"op":"operator.confirm", "outcome":"confirmed",
                "answered_at":"this_computer", "interactive":true}),
            "{route}"
        );
        assert!(devices.rx.try_recv().is_err(), "{route}");
        let logs = logs.lock().unwrap();
        let audit: Vec<_> = logs
            .iter()
            .filter(|(_, fields)| fields["message"] == "operator_confirm_audit")
            .collect();
        assert_eq!(audit.len(), 1, "{route}");
        for (field, value) in [
            ("answer_at", "this_computer"),
            ("interactive", "true"),
            ("presence", "computer"),
            ("any_device", "not_asked"),
            ("decided_by", "local"),
        ] {
            assert_eq!(audit[0].1[field], value, "{route}: {field}");
        }
    }
}

#[tokio::test]
async fn answer_at_yes_without_a_prompt_is_not_interactive() {
    let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
    let (f, prompts) = phone_fixture(OperatorLimits::default());
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(send(&f, &asker, here(&asker)).await.is_empty());
    assert_eq!(
        body(&receive(&mut asker.rx).await),
        json!({"op":"operator.confirm", "outcome":"confirmed",
            "answered_at":"this_computer", "interactive":false})
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    let logs = logs.lock().unwrap();
    let (_, fields) = logs
        .iter()
        .find(|(_, fields)| fields["message"] == "operator_confirm_audit")
        .unwrap();
    assert_eq!(fields["answer_at"], "this_computer");
    assert_eq!(fields["interactive"], "false");
}

/// The setting that development builds and tests use to approve without a
/// person must never look like one.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn answer_at_yes_from_the_operator_script_is_not_interactive() {
    let dir = cortexkit_test_support::ScratchDir::new("answer-at-script");
    let script = dir.join("script");
    std::fs::write(&script, "approve\n").unwrap();
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Unavailable)),
        OperatorLimits::default(),
    );
    configure_script_as(&f.forwarding, "ckdev-answer-at", &script, None, None);
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(send(&f, &asker, here(&asker)).await.is_empty());
    let answer = body(&receive(&mut asker.rx).await);
    assert_eq!(answer["outcome"], "confirmed");
    assert_eq!(answer["interactive"], false);
}

#[tokio::test]
async fn answer_at_refusals_keep_their_code_and_reason() {
    for (result, reason, cause) in [
        (
            ProviderResult::NoPresence,
            "no_presence",
            "verify_nobody_here",
        ),
        (
            ProviderResult::SetupRequired,
            "operator_prompt_setup_required",
            "verify_needs_setup",
        ),
        (
            ProviderResult::Unavailable,
            "provider_error",
            "verify_failed",
        ),
    ] {
        let f = Fixture::new(
            Arc::new(AtPrompt(Immediate(result))),
            OperatorLimits::default(),
        );
        // Without the member, this device would now be waited for.
        let mut devices =
            FakePhone::register_with(&f, [ANY_DEVICE_PRESENCE_CAPABILITY], true).await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        assert!(send(&f, &asker, here(&asker)).await.is_empty());
        let answer = receive(&mut asker.rx).await;
        assert_unavailable(&answer, reason);
        assert_eq!(
            crate::causes::tests::without_cause(body(&answer), cause),
            json!({"code":"operator_presence_unavailable",
                "message":"operator confirmation refused", "detail":{"reason":reason}})
        );
        assert!(devices.rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn answer_at_keeps_the_app_only_refusal_for_terminal_requests() {
    for (route, refused) in [("local", true), ("fed-app", false)] {
        let (mut f, prompts) = phone_fixture(OperatorLimits::default());
        let _settings = settings_fixture(&mut f, &json!({"dangerous_from_terminal":"refuse"}));
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        if !refused {
            stamp_device_route(&f, &asker, route, None);
        }
        let immediate = send(&f, &asker, here(&asker)).await;
        if refused {
            assert_unavailable(&immediate[0], "app_only");
        } else {
            assert!(immediate.is_empty());
            assert_eq!(body(&receive(&mut asker.rx).await)["outcome"], "confirmed");
        }
        assert_eq!(prompts.load(Ordering::SeqCst), usize::from(!refused));
    }
}

fn review() -> serde_json::Value {
    json!({"format":"operator-review/v1", "title":SUMMARY,
        "sections":[{"heading":"Changes", "entries":[{"label":"Workspace"}]}]})
}

#[tokio::test]
async fn answer_at_unknown_value_or_with_a_review_asks_nobody() {
    for (answer_at, with_review) in [
        (json!("any_computer"), false),
        (json!("This_Computer"), false),
        (json!(""), false),
        (json!(null), false),
        (json!(true), false),
        (json!("this_computer"), true),
        (json!("any_computer"), true),
        (json!(null), true),
    ] {
        let context = format!("{answer_at} review={with_review}");
        let asked = Arc::new(AtomicBool::new(false));
        let f = Fixture::new(
            Arc::new(NeverAsked(asked.clone())),
            OperatorLimits::default(),
        );
        let mut devices = FakePhone::register_with(
            &f,
            [
                ANY_DEVICE_PRESENCE_CAPABILITY,
                subc_protocol::session::PRESENCE_REQUEST_REVIEW_CAPABILITY,
            ],
            true,
        )
        .await;
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        let mut request = here(&asker);
        request["answer_at"] = answer_at;
        if with_review {
            request["review"] = review();
        }
        let refusal = send(&f, &asker, request).await;
        assert_eq!(refusal.len(), 1, "{context}");
        assert_eq!(refusal[0].header.ty, FrameType::Error, "{context}");
        assert_eq!(
            body(&refusal[0]),
            json!({"code":"invalid_control_body", "message":"operator confirmation refused"}),
            "{context}"
        );
        assert!(!asked.load(Ordering::SeqCst), "{context}");
        assert!(devices.rx.try_recv().is_err(), "{context}");
        assert!(asker.rx.try_recv().is_err(), "{context}");
        // Nothing waits either: the module can ask again at once.
        assert!(
            f.forwarding.operator_confirms().lock().modules.is_empty(),
            "{context}"
        );
    }
}

#[tokio::test]
async fn without_answer_at_the_reply_bytes_are_unchanged() {
    let (logs, _guard) = crate::test_logs::start_capture("subc_daemon::operator_confirm");
    // Also a prompt that was really shown must not add anything.
    let f = Fixture::new(
        Arc::new(AtPrompt(Immediate(ProviderResult::Approved))),
        OperatorLimits::default(),
    );
    let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
    assert!(f.request(&asker, 7, SUMMARY).await.is_empty());
    assert_eq!(
        receive(&mut asker.rx).await.body,
        br#"{"op":"operator.confirm","outcome":"confirmed"}"#
    );
    for (_, fields) in logs.lock().unwrap().iter() {
        assert!(!fields.contains_key("answer_at"));
        assert!(!fields.contains_key("interactive"));
    }
}

#[tokio::test]
async fn hello_ack_advertises_answer_at_to_modules() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Unavailable)),
        OperatorLimits::default(),
    );
    let (module, mut rx) = ctx_fn(43);
    let hello = ModuleHelloBody {
        module_capabilities: None,
        resume_token: None,
        manifest: ModuleManifest::builder(ASKING_MODULE, "0.1.0")
            .protocol_ver(PROTOCOL_VERSION)
            .build(),
        protocol_ver: PROTOCOL_VERSION,
        control_ops: None,
        launch_nonce: None,
    };
    f.handler
        .handle_control_frame(
            &module,
            frame(FrameType::Hello, 1, serde_json::to_value(hello).unwrap()),
        )
        .await
        .unwrap();
    let ack: ModuleHelloAckBody = serde_json::from_slice(&receive(&mut rx).await.body).unwrap();
    assert!(ack
        .subc_capabilities
        .contains(&"operator-confirm-answer-at/v1".into()));
}

/// Compares the recorded samples with what the service really sends. Only the
/// route numbers, which the service hands out, are replaced by fixed ones.
#[tokio::test]
async fn answer_at_vectors_match_the_real_exchange() {
    use sha2::{Digest, Sha256};
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/operator-confirm-answer-at-v1");
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let request = OperatorConfirmRequest::new(SUMMARY, 3, 1).with_answer_at_this_computer();
    let mut files: Vec<_> = [
        ("request.json", request.clone()),
        ("request-asked-over.json", request.with_asked_over(7, 2)),
    ]
    .into_iter()
    .map(|(name, request)| {
        (
            name,
            format!("{}\n", serde_json::to_string(&request).unwrap()),
        )
    })
    .collect();
    let mut samples = Vec::new();
    for (name, at_prompt, answer_at, with_review) in [
        ("confirmed-by-a-person.json", true, "this_computer", false),
        (
            "confirmed-without-a-prompt.json",
            false,
            "this_computer",
            false,
        ),
        ("refused-unknown-answer-at.json", true, "elsewhere", false),
        ("refused-with-review.json", true, "this_computer", true),
    ] {
        let approve = Immediate(ProviderResult::Approved);
        let provider: Arc<dyn OperatorProvider> = if at_prompt {
            Arc::new(AtPrompt(approve))
        } else {
            Arc::new(approve)
        };
        let f = Fixture::new(provider, OperatorLimits::default());
        let mut asker = f.module(ASKING_MODULE, 43, "nonce").await;
        let mut request = here(&asker);
        request["answer_at"] = json!(answer_at);
        if with_review {
            request["review"] = review();
        }
        let reply = match send(&f, &asker, request.clone()).await.pop() {
            Some(refusal) => refusal,
            None => receive(&mut asker.rx).await,
        };
        request["route_channel"] = json!(3);
        request["route_epoch"] = json!(1);
        let kind = match reply.header.ty {
            FrameType::Response => "RESPONSE",
            FrameType::Error => "ERROR",
            other => panic!("{name}: unexpected {other:?}"),
        };
        samples.push((
            name,
            json!({"request": request, "reply": {"type": kind, "body": body(&reply)}}),
        ));
    }
    samples.extend(approver_list_tests::samples().await);
    for (name, mut sample) in samples {
        sample.sort_all_objects();
        files.push((
            name,
            format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()),
        ));
    }
    let sums = files
        .iter()
        .map(|(name, bytes)| format!("{:x}  {name}\n", Sha256::digest(bytes)))
        .collect();
    files.push(("SHA256SUMS", sums));
    for (name, expected) in files {
        let path = directory.join(name);
        if update {
            std::fs::write(&path, &expected).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), expected, "{name}");
    }
}
