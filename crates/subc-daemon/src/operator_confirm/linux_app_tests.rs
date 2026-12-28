//! What Alfonso's connection may do on Linux, where the service proves at each
//! use that the connection belongs to the app that it opened.

use super::*;
use crate::app_open::tests::linux_app::{Build, LinuxApp};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

const DELETE: &str = "Delete your CortexKit account.\nRequested by: Alfonso";
const APPROVE: &str = "Approve the review from Büro PC. Check code 4F2-9AC.\nRequested by: Alfonso";

/// Counts the questions and answers each with `result`.
struct Counted {
    asked: AtomicUsize,
    result: ProviderResult,
}

impl Counted {
    fn new(result: ProviderResult) -> Arc<Self> {
        let asked = AtomicUsize::new(0);
        Arc::new(Self { asked, result })
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl OperatorProvider for Counted {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

/// A service that opened Alfonso and asks its questions through `provider`.
async fn opened(build: Build, provider: Arc<dyn OperatorProvider>) -> (Fixture, LinuxApp) {
    let mut f = Fixture::new(provider.clone(), OperatorLimits::default());
    let mut handler = (*f.handler).clone();
    let app = LinuxApp::open(&mut handler, build).await;
    f.handler = Arc::new(handler);
    f.forwarding
        .operator_confirms()
        .configure(provider, OperatorLimits::default());
    (f, app)
}

fn delete() -> Value {
    json!({"op":"app.confirm", "action":"delete_account"})
}

fn approve() -> Value {
    json!({"op":"app.confirm", "action":"approve_review", "computer":"Büro PC", "check_code":"4F2-9AC"})
}

fn ask(f: &Fixture, ctx: &RouteCtx, request: Value) -> tokio::task::JoinHandle<Vec<Frame>> {
    let (handler, ctx) = (f.handler.clone(), ctx.clone());
    tokio::spawn(async move {
        handler
            .handle_control_frame(&ctx, frame(FrameType::Request, 91, request))
            .await
            .unwrap()
    })
}

async fn answer(asked: tokio::task::JoinHandle<Vec<Frame>>) -> Value {
    let replies = tokio::time::timeout(Duration::from_secs(10), asked)
        .await
        .expect("the request is answered")
        .unwrap();
    assert_eq!(replies.len(), 1);
    body(&replies[0])
}

fn confirmed() -> Value {
    json!({"op":"app.confirm", "outcome":"confirmed"})
}

#[tokio::test]
async fn linux_app_confirm_asks_the_person_for_an_opened_alfonso() {
    for build in [Build::Release, Build::Test] {
        for (request, question) in [(delete(), DELETE), (approve(), APPROVE)] {
            let (provider, mut events) =
                Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
            let (f, app) = opened(build, Arc::new(provider.clone())).await;
            let (client, _rx) = ctx_fn(101);
            app.connect(&f.handler, client.connection_id);
            let asked = ask(&f, &client, request);
            assert_eq!(event(&mut events).await, Event::Shown(question.into()));
            provider.release();
            assert_eq!(answer(asked).await, confirmed(), "{build:?}");
            assert!(
                f.handler.operator_apps.lock().unwrap().is_empty(),
                "a stored mark could outlive the launch"
            );
        }
    }
}

#[tokio::test]
async fn linux_app_confirm_is_refused_after_the_launch_ended() {
    let provider = Counted::new(ProviderResult::Approved);
    let (f, app) = opened(Build::Release, provider.clone()).await;
    let (client, _rx) = ctx_fn(101);
    app.connect(&f.handler, client.connection_id);
    assert_eq!(answer(ask(&f, &client, delete())).await, confirmed());
    app.end(&f.handler).await;
    for request in [delete(), approve()] {
        let refused = answer(ask(&f, &client, request)).await;
        assert_eq!(refused["code"], error_codes::OPERATOR_CARRIER_REQUIRED);
    }
    assert_eq!(provider.asked(), 1, "nobody is asked for an app that ended");
}

/// The person's yes counts only for the app that asked, so the look before the
/// question doesn't decide what holds after it.
#[tokio::test]
async fn linux_app_confirm_looks_again_after_the_person_answered() {
    for request in [delete(), approve()] {
        for change in ["ended", "opened up", "untrusted"] {
            let (provider, mut events) =
                Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
            let build = if change == "untrusted" {
                Build::Test
            } else {
                Build::Release
            };
            let (f, app) = opened(build, Arc::new(provider.clone())).await;
            let (client, _rx) = ctx_fn(101);
            app.connect(&f.handler, client.connection_id);
            let asked = ask(&f, &client, request.clone());
            assert!(matches!(event(&mut events).await, Event::Shown(_)));
            match change {
                "ended" => app.end(&f.handler).await,
                "opened up" => app.open_up().await,
                _ => app.untrust(&f.handler).await,
            }
            provider.release();
            assert_eq!(
                answer(asked).await["code"],
                error_codes::OPERATOR_CARRIER_REQUIRED,
                "{change}: {request}"
            );
        }
    }
}

#[tokio::test]
async fn linux_app_confirm_is_refused_for_other_programs_and_for_modules() {
    let provider = Counted::new(ProviderResult::Approved);
    let (f, app) = opened(Build::Release, provider.clone()).await;
    let (other, _rx) = ctx_fn(101);
    let _program = app
        .connect_other_program(&f.handler, other.connection_id)
        .await;
    let module = f.module("records", 1, "nonce").await;
    app.connect(&f.handler, module.ctx.connection_id);
    for ctx in [&other, &module.ctx] {
        for request in [delete(), approve()] {
            let refused = answer(ask(&f, ctx, request)).await;
            assert_eq!(refused["code"], error_codes::OPERATOR_CARRIER_REQUIRED);
        }
    }
    assert_eq!(provider.asked(), 0);
}

#[tokio::test]
async fn linux_module_question_names_alfonso_for_a_route_that_it_opened() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let (f, app) = opened(Build::Release, Arc::new(provider.clone())).await;
    provider.release();
    let mut from_app = f.module("records", 1, "nonce").await;
    app.connect(&f.handler, from_app.client.connection_id);
    let mut from_other = f.module("notes", 2, "nonce").await;
    let _program = app
        .connect_other_program(&f.handler, from_other.client.connection_id)
        .await;
    for (module, question) in [
        (
            &mut from_app,
            "approve a request from records: write a record (requested by Alfonso)",
        ),
        (
            &mut from_other,
            "approve a request from notes: write a record (requested by a local program)",
        ),
    ] {
        assert!(f.request(module, 4, "write a record").await.is_empty());
        assert_eq!(event(&mut events).await, Event::Shown(question.into()));
        assert_eq!(event(&mut events).await, Event::Returned);
        assert_eq!(receive(&mut module.rx).await.header.ty, FrameType::Response);
    }
}

/// Alfonso starts `ck` to add a computer, and the question comes from that `ck`.
#[tokio::test]
async fn linux_module_question_names_alfonso_for_a_program_that_it_started() {
    for (alfonso_connected, asker) in [(true, "Alfonso"), (false, "a local program")] {
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let (f, app) = opened(Build::Release, Arc::new(provider.clone())).await;
        provider.release();
        if alfonso_connected {
            let (own, _rx) = ctx_fn(101);
            app.connect(&f.handler, own.connection_id);
        }
        let mut module = f.module("records", 1, "nonce").await;
        let _child = app
            .connect_child(&f.handler, module.client.connection_id)
            .await;
        assert!(f.request(&module, 4, "write a record").await.is_empty());
        let question =
            format!("approve a request from records: write a record (requested by {asker})");
        assert_eq!(event(&mut events).await, Event::Shown(question));
        assert_eq!(event(&mut events).await, Event::Returned);
        assert_eq!(receive(&mut module.rx).await.header.ty, FrameType::Response);
    }
}

/// Alfonso's own declared and routine actions need no question, on a route and
/// on its connection, as long as nobody can look into it.
#[tokio::test]
async fn linux_shortcut_holds_only_while_the_app_passes_every_check() {
    for change in ["none", "opened up", "ended"] {
        let folder = cortexkit_test_support::ScratchDir::new("linux-shortcut");
        let provider = Counted::new(ProviderResult::Declined);
        let (mut f, app) = opened(Build::Release, provider.clone()).await;
        f.handler = Arc::new(
            (*f.handler)
                .clone()
                .with_activity_ledger(folder.path(), "linux".into())
                .with_privileged_operator_prompt(
                    crate::daemon_config::PrivilegedOperatorPrompt::Enforce,
                ),
        );
        let mut module = f
            .module_with_manifest_fields("target", 1, "nonce", None, Some(vec!["reset".into()]))
            .await;
        let opener = module.client.connection_id;
        app.connect(&f.handler, opener);
        let bound = f.handler.operator_shortcut_stamp(opener).await.unwrap();
        f.forwarding
            .alter_operator_binding_for_test(module.key, |binding| {
                binding.operator_app = Some(bound);
            });
        match change {
            "none" => {}
            "opened up" => app.open_up().await,
            _ => app.end(&f.handler).await,
        }
        let allowed = change == "none";

        let operation = json!({"op":"operator.confirm", "summary":"reset it", "kind":"operation",
            "operation":"reset", "route_channel":module.key.channel, "route_epoch":module.epoch});
        let queued = f
            .handler
            .handle_control_frame(&module.ctx, frame(FrameType::Request, 5, operation))
            .await;
        assert!(queued.unwrap().is_empty());
        assert_eq!(
            receive(&mut module.rx).await.header.ty == FrameType::Response,
            allowed,
            "{change}"
        );

        let (client, _rx) = ctx_fn(101);
        app.connect(&f.handler, client.connection_id);
        let restarted = f.handler.handle_control_frame(&client, restart(6)).await;
        assert_eq!(
            body(&restarted.unwrap()[0])["code"],
            if allowed {
                "unknown_module"
            } else {
                error_codes::OPERATOR_DECLINED
            },
            "{change}"
        );
        assert_eq!(provider.asked(), if allowed { 0 } else { 2 }, "{change}");
    }
}

/// The service looks at the app a second time when it grants, because writing
/// the record takes a moment in which the app can change.
#[tokio::test]
async fn linux_shortcut_looks_again_before_it_grants() {
    use crate::operator_confirm::shortcut::{Gate, Hooks};

    let folder = cortexkit_test_support::ScratchDir::new("linux-shortcut-late");
    let provider = Counted::new(ProviderResult::Declined);
    let (mut f, app) = opened(Build::Release, provider.clone()).await;
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_activity_ledger(folder.path(), "linux".into()),
    );
    let (client, _rx) = ctx_fn(101);
    app.connect(&f.handler, client.connection_id);
    let stamp = f
        .handler
        .operator_shortcut_stamp(client.connection_id)
        .await;
    let mut context =
        f.handler
            .shortcut_context(Some(stamp.unwrap()), None, None, client.connection_id);
    let gate = Arc::new(Gate::default());
    context.hooks = Hooks {
        after_append: Some(gate.clone()),
        ..Hooks::default()
    };
    let confirms = f.forwarding.operator_confirms();
    let asked = tokio::spawn(async move {
        confirms
            .approve_privileged_with_shortcut(
                &client,
                &restart(7),
                "supervisor.restart",
                "Restart it".to_owned().into(),
                "Alfonso".into(),
                DeclineKey::Connection(client.connection_id),
                Some(context),
                None,
            )
            .await
    });
    gate.entered.notified().await;
    app.open_up().await;
    gate.release.notify_one();
    assert_ne!(asked.await.unwrap().code, "confirmed");
    assert_eq!(provider.asked(), 1);
}
