use super::*;

pub(super) fn opened_by(f: &Fixture, asking: &Module, opener: &str) {
    f.forwarding.inject_operator_principal(
        asking.key,
        Principal::Reserved {
            module_id: opener.into(),
        },
    );
}

pub(super) fn ask_on(asking: &Module, named: &Module) -> OperatorConfirmRequest {
    OperatorConfirmRequest::new("reset the cache", asking.key.channel, asking.epoch)
        .with_asked_over(named.key.channel, named.epoch)
}

pub(super) async fn send_asked_over(
    f: &Fixture,
    asking: &Module,
    request: OperatorConfirmRequest,
) -> Vec<Frame> {
    f.handler
        .handle_control_frame(
            &asking.ctx,
            frame(
                FrameType::Request,
                4,
                serde_json::to_value(request).unwrap(),
            ),
        )
        .await
        .unwrap()
}

fn fixture() -> (Fixture, Arc<Controlled>, mpsc::UnboundedReceiver<Event>) {
    let (provider, events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    (f, provider, events)
}

async fn chain(f: &Fixture) -> (Module, Module) {
    let opener = f.module("opener", 10, "opener-nonce").await;
    let asking = f.module("asker", 11, "asker-nonce").await;
    opened_by(f, &asking, "opener");
    (opener, asking)
}

async fn assert_prompt_from(events: &mut mpsc::UnboundedReceiver<Event>, opener: &str) {
    assert_eq!(
        event(events).await,
        Event::Shown(format!(
            "approve a request from asker: reset the cache (requested by {opener})"
        ))
    );
}

#[tokio::test]
async fn asked_over_cannot_name_another_modules_route() {
    let (f, provider, mut events) = fixture();
    let (opener, mut asking) = chain(&f).await;
    f.close(&opener);
    let unrelated = f.module("unrelated", 12, "unrelated-nonce").await;
    let (client, mut rx) = ctx_fn(13);
    let other_route = f
        .forwarding
        .begin_route_bind_relay_for_test(client.connection_id, client.egress, 2, "unrelated")
        .unwrap();
    f.forwarding
        .complete_pending_relay(
            unrelated.ctx.connection_id,
            other_route.corr,
            RouteBindRelayOutcome::Accepted,
        )
        .unwrap();
    receive(&mut rx).await;
    assert_ne!(other_route.module_channel, asking.key.channel);
    let request = OperatorConfirmRequest::new("reset the cache", asking.key.channel, asking.epoch)
        .with_asked_over(other_route.module_channel, other_route.module_epoch);
    assert!(send_asked_over(&f, &asking, request).await.is_empty());
    assert_prompt_from(&mut events, "opener").await;
    provider.release();
    assert_eq!(body(&receive(&mut asking.rx).await)["outcome"], "confirmed");
}

#[tokio::test]
async fn asked_over_ignores_stale_epoch() {
    let (f, provider, mut events) = fixture();
    let (opener, mut asking) = chain(&f).await;
    let request = ask_on(&asking, &opener).with_asked_over(opener.key.channel, opener.epoch ^ 1);
    assert!(send_asked_over(&f, &asking, request).await.is_empty());
    assert_prompt_from(&mut events, "opener").await;
    provider.release();
    assert_eq!(body(&receive(&mut asking.rx).await)["outcome"], "confirmed");
}

#[tokio::test]
async fn asked_over_ignores_routes_opened_by_modules_and_paired_devices() {
    for (module_id, harness) in [
        ("worker", ""),
        ("callosum", "fed-phone:0123456789abcdef0123456789abcdef"),
        ("callosum", "fed-app:0123456789abcdef0123456789abcdef"),
    ] {
        let (f, provider, mut events) = fixture();
        let (opener, mut asking) = chain(&f).await;
        f.forwarding
            .alter_operator_binding_for_test(opener.key, |binding| {
                binding.principal = Principal::Reserved {
                    module_id: module_id.into(),
                };
                binding.harness = harness.into();
                binding.build_class = Some("production".into());
            });
        assert!(send_asked_over(&f, &asking, ask_on(&asking, &opener))
            .await
            .is_empty());
        assert_prompt_from(&mut events, "opener").await;
        provider.release();
        assert_eq!(body(&receive(&mut asking.rx).await)["outcome"], "confirmed");
    }
}

#[tokio::test]
async fn asked_over_route_close_withdraws_the_question_and_audits_both_callers() {
    let (f, _provider, mut events) = fixture();
    let (opener, mut asking) = chain(&f).await;
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    assert!(send_asked_over(&f, &asking, ask_on(&asking, &opener))
        .await
        .is_empty());
    assert_prompt_from(&mut events, "a local program").await;
    f.close(&opener);
    let refused = receive(&mut asking.rx).await;
    assert_eq!(body(&refused)["code"], error_codes::OPERATOR_DECLINED);
    assert_reason(&refused, "route_closed");
    assert_eq!(
        event(&mut events).await,
        Event::Withdraw("route_closed".into())
    );
    assert_eq!(event(&mut events).await, Event::Returned);
    let logs = crate::router::test_log::captured_logs(&logs);
    let audit = logs
        .lines()
        .find(|line| line.contains("operator_confirm_audit"))
        .unwrap();
    assert!(audit.contains("module_id=\"asker\""), "{audit}");
    assert!(audit.contains("principal=\"reserved:opener\""), "{audit}");
    assert!(
        audit.contains(&format!(
            "asked_for_connection={}",
            opener.client.connection_id.get()
        )),
        "{audit}"
    );
}
