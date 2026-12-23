use super::*;
use serde_json::{json, Value};
use subc_control::ops::SUPERVISOR_AUTHORIZE_MODULE_CONTROL as AUTHORIZE;
use tracing::instrument::WithSubscriber;

struct ScriptedPrompts {
    results: Mutex<VecDeque<ProviderResult>>,
    shown: Mutex<Vec<String>>,
}

impl ScriptedPrompts {
    fn new(results: impl IntoIterator<Item = ProviderResult>) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.into_iter().collect()),
            shown: Mutex::default(),
        })
    }

    fn calls(&self) -> usize {
        self.shown.lock().unwrap().len()
    }
}

impl OperatorProvider for ScriptedPrompts {
    fn prompt(
        &self,
        text: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.shown.lock().unwrap().push(text.to_owned());
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ProviderResult::Unavailable)
    }
}

async fn request(f: &Fixture, ctx: &RouteCtx, corr: u64, body: Value) -> Frame {
    f.handler
        .handle_control_frame(ctx, frame(FrameType::Request, corr, body))
        .await
        .unwrap()
        .remove(0)
}

async fn authorize(f: &Fixture, ctx: &RouteCtx, corr: u64) -> Frame {
    request(f, ctx, corr, json!({"op": AUTHORIZE})).await
}

#[tokio::test]
async fn module_control_authorize_is_unadvertised_strict_and_free_by_default() {
    let prompts = ScriptedPrompts::new([]);
    let mut f = Fixture::new(prompts.clone(), OperatorLimits::default());
    let _root = settings_fixture(&mut f, &json!({}));
    let (client, _rx) = ctx_fn(1320);
    let describe = request(&f, &client, 1, json!({"op": "server.describe"})).await;
    assert!(!body(&describe)["subc_ops"]
        .as_array()
        .unwrap()
        .contains(&json!(AUTHORIZE)));
    let invalid = request(&f, &client, 2, json!({"op": AUTHORIZE, "extra": true})).await;
    assert_eq!(body(&invalid)["code"], "invalid_control_body");
    let reply = body(&authorize(&f, &client, 3).await);
    assert_eq!(reply, json!({"op": AUTHORIZE, "required": false}));
    assert_eq!(prompts.calls(), 0);
}

#[tokio::test]
async fn module_control_authorize_keeps_reader_open_and_withdraws_on_disconnect() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut f = Fixture::new(Arc::new(provider), OperatorLimits::default());
    let _root = settings_fixture(&mut f, &json!({"confirm_module_control": true}));
    let router = Arc::new(crate::Router::with_control_handler(f.handler.clone()));
    let (mut client, server) = privileged_socket(router).await;
    crate::write_frame(
        &mut client,
        &frame(FrameType::Request, 1, json!({"op": AUTHORIZE})),
    )
    .await
    .unwrap();
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    crate::write_frame(
        &mut client,
        &frame(FrameType::Request, 2, json!({"op":"supervisor.list"})),
    )
    .await
    .unwrap();
    assert_eq!(socket_reply(&mut client).await.header.corr, 2);
    drop(client);
    assert_eq!(
        event(&mut events).await,
        Event::Withdraw("caller_cancelled".into())
    );
    assert_eq!(event(&mut events).await, Event::Returned);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(f
        .forwarding
        .operator_confirms()
        .lock()
        .module_control_grants
        .is_empty());
}

#[tokio::test]
async fn module_control_checks_all_changes_in_log_mode_but_no_previews() {
    let prompts = ScriptedPrompts::new([]);
    let mut f = Fixture::new(prompts.clone(), OperatorLimits::default());
    let _root = settings_fixture(
        &mut f,
        &json!({"confirm_module_control": true, "routine_actions":"no_prompt"}),
    );
    let (client, _rx) = ctx_fn(1321);
    for (index, request_body) in [
        body(&restart(0)),
        json!({"op":"supervisor.set_enabled", "module_id":"missing", "enabled":true}),
        json!({"op":"supervisor.set_enabled", "module_id":"missing", "enabled":false}),
        json!({"op":"supervisor.swap", "module_id":"missing"}),
        json!({"op":"supervisor.reload", "module_id":"missing"}),
        json!({"op":"supervisor.rescan", "preview":false}),
        json!({"op":"supervisor.rescan_checked", "preview":false, "expect":{
            "config_sha256":"0".repeat(64), "staged_generation":{"incarnation":"fixture", "counter":0}
        }}),
    ].into_iter().enumerate() {
        let reply = request(&f, &client, index as u64 + 1, request_body.clone()).await;
        assert_eq!(body(&reply)["code"], error_codes::OPERATOR_PRESENCE_UNAVAILABLE, "{request_body}");
        assert_eq!(prompts.calls(), index + 1);
    }
    for request_body in [
        json!({"op":"supervisor.rescan", "preview":true}),
        json!({"op":"supervisor.rescan_checked", "preview":true, "candidate":"{\"version\":1}"}),
    ] {
        let reply = body(&request(&f, &client, 10, request_body).await);
        assert_ne!(reply["code"], "invalid_control_body");
        assert_ne!(reply["code"], error_codes::OPERATOR_PRESENCE_UNAVAILABLE);
        assert_eq!(prompts.calls(), 7);
    }
}

type CoveredOperations = Arc<Mutex<Vec<(String, String, u64)>>>;

fn covered_operations() -> (tracing::Dispatch, CoveredOperations) {
    use tracing::{
        field::{Field, Visit},
        Event, Subscriber,
    };
    use tracing_subscriber::{layer::Context, prelude::*, Layer};
    struct Capture(CoveredOperations);
    #[derive(Default)]
    struct Fields {
        op: String,
        outcome: String,
        reason: String,
        id: u64,
    }
    impl Visit for Fields {
        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        fn record_str(&mut self, field: &Field, value: &str) {
            match field.name() {
                "module_id" => self.op = value.into(),
                "outcome" => self.outcome = value.into(),
                "reason" => self.reason = value.into(),
                _ => {}
            }
        }
        fn record_u64(&mut self, field: &Field, value: u64) {
            if field.name() == "approval_id" {
                self.id = value;
            }
        }
    }
    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            if event.metadata().target() == "subc_daemon::operator_confirm" {
                let mut fields = Fields::default();
                event.record(&mut fields);
                if fields.reason == "module_control_approval" {
                    self.0
                        .lock()
                        .unwrap()
                        .push((fields.op, fields.outcome, fields.id));
                }
            }
        }
    }
    let records = CoveredOperations::default();
    (
        tracing::Dispatch::new(tracing_subscriber::registry().with(Capture(records.clone()))),
        records,
    )
}

#[tokio::test]
async fn module_control_grant_audits_each_change_and_expires_on_time_or_disconnect() {
    let prompts = ScriptedPrompts::new([
        ProviderResult::Approved,
        ProviderResult::Unavailable,
        ProviderResult::Unavailable,
        ProviderResult::Unavailable,
        ProviderResult::Approved,
    ]);
    let mut f = privileged_fixture(prompts.clone(), OperatorLimits::default());
    let _root = settings_fixture(&mut f, &json!({"confirm_module_control": true}));
    f.handler = Arc::new((*f.handler).clone().with_caller_lookup_for_test(|_| {
        crate::caller_identity::CallerIdentity::from_lookup_result(Some(
            subc_os::socket_peer::SocketPeer {
                pid: 4321,
                executable: "/bin/ck\u{202e}".into(),
            },
        ))
    }));
    let (client, _rx) = ctx_fn(1322);
    let (other, _other_rx) = ctx_fn(1323);
    let reply = body(&authorize(&f, &client, 1).await);
    assert_eq!(reply["required"], true);
    assert!((1_790_000..=1_800_000).contains(&reply["expires_in_ms"].as_u64().unwrap()));
    assert_eq!(prompts.shown.lock().unwrap()[0], "Allow process 4321 (/bin/ck?) to restart, stop, start, swap, reload and rescan modules for up to 30 minutes, until it disconnects?");
    let confirms = f.forwarding.operator_confirms();
    let grant = confirms.module_control_grant(client.connection_id).unwrap();
    let (trace, records) = covered_operations();
    for (corr, operation) in [(2, "supervisor.restart"), (3, "supervisor.reload")] {
        let reply = request(
            &f,
            &client,
            corr,
            json!({"op":operation, "module_id":"missing"}),
        )
        .with_subscriber(trace.clone())
        .await;
        assert_eq!(body(&reply)["code"], "unknown_module");
    }
    assert_eq!(
        *records.lock().unwrap(),
        [
            ("supervisor.restart".into(), "confirmed".into(), grant.id),
            ("supervisor.reload".into(), "confirmed".into(), grant.id),
        ]
    );
    assert_eq!(prompts.calls(), 1);
    assert_eq!(
        body(&request(&f, &other, 4, body(&restart(0))).await)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    let release = request(
        &f,
        &client,
        5,
        json!({"op":"supervisor.release_reserved", "module_id":"missing"}),
    )
    .await;
    assert_eq!(
        body(&release)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    assert_eq!(prompts.calls(), 3);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30 * 60)).await;
    tokio::time::resume();
    assert_eq!(
        body(&request(&f, &client, 6, body(&restart(0))).await)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    assert_eq!(prompts.calls(), 4);
    assert_eq!(body(&authorize(&f, &client, 7).await)["required"], true);
    confirms.connection_closed(client.connection_id);
    assert!(confirms
        .module_control_grant(client.connection_id)
        .is_none());
}

#[tokio::test]
async fn module_control_authorize_rechecks_and_clears_grants_on_refusal_and_uses_cooldown() {
    let prompts = ScriptedPrompts::new([
        ProviderResult::Approved,
        ProviderResult::Declined,
        ProviderResult::Unavailable,
        ProviderResult::Approved,
        ProviderResult::Unavailable,
        ProviderResult::Unavailable,
        ProviderResult::Declined,
        ProviderResult::Declined,
        ProviderResult::Approved,
    ]);
    let mut f = Fixture::new(prompts.clone(), OperatorLimits::default());
    let _root = settings_fixture(&mut f, &json!({"confirm_module_control": true}));
    let confirms = f.forwarding.operator_confirms();
    let clock = Arc::new(Mutex::new(Instant::now()));
    let source = clock.clone();
    confirms.lock().cooldown_clock = Arc::new(move || *source.lock().unwrap());
    let (client, _rx) = ctx_fn(1324);
    assert_eq!(body(&authorize(&f, &client, 1).await)["required"], true);
    assert_eq!(
        body(&authorize(&f, &client, 2).await)["code"],
        error_codes::OPERATOR_DECLINED
    );
    assert_eq!(
        body(&request(&f, &client, 3, body(&restart(0))).await)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    assert_eq!(body(&authorize(&f, &client, 4).await)["required"], true);
    assert_eq!(
        body(&authorize(&f, &client, 5).await)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    assert_eq!(
        body(&request(&f, &client, 6, body(&restart(0))).await)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    for corr in [7, 8] {
        assert_reason(&authorize(&f, &client, corr).await, "person");
    }
    assert_eq!(prompts.calls(), 8);
    let blocked = authorize(&f, &client, 9).await;
    assert_eq!(body(&blocked)["code"], error_codes::OPERATOR_DECLINED);
    assert_reason(&blocked, "backoff");
    assert_eq!(prompts.calls(), 8);
    *clock.lock().unwrap() += Duration::from_secs(10 * 60);
    assert_eq!(body(&authorize(&f, &client, 10).await)["required"], true);
    assert_eq!(prompts.calls(), 9);
}
