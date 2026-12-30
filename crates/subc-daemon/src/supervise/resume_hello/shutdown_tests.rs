use super::super::{RestartPolicy, SpawnRole, Supervisor};
use super::tests::{attach_roster, hello, hello_frame};
use super::*;
use crate::router::RouteCtx;
use crate::{ControlHandler, Registry, Router};
use cortexkit_test_support::ScratchDir;
use serde_json::json;
use subc_control::RouteCloseReason;
use subc_protocol::{Flags, Frame, FrameType};
use tokio::sync::mpsc;

const WAITER: &str = "shutdown-waiter";
const PROVIDER: &str = "shutdown-provider";
const V2: &str = "drain-daemon-shutdown/v2";

struct Peer {
    ctx: RouteCtx,
    rx: mpsc::UnboundedReceiver<Frame>,
}

impl Peer {
    fn new(id: u64) -> Self {
        let (tx, mut outgoing) = mpsc::channel::<crate::router::OutboundFrame>(16);
        let (received, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(mut item) = outgoing.recv().await {
                if received.send(item.frame).is_err() {
                    break;
                }
                if let Some(flushed) = item.flushed.take() {
                    let _ = flushed.send(());
                }
            }
        });
        Self {
            ctx: RouteCtx {
                connection_id: ConnectionId::new(id),
                egress: FrameSink::new(tx),
            },
            rx,
        }
    }

    async fn next(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(30), self.rx.recv())
            .await
            .expect("expected a frame, not a timed-out peer")
            .unwrap()
    }
}

struct Rig {
    supervisor: Arc<Supervisor>,
    router: Router,
    waiter: Peer,
    provider: Peer,
    client: Peer,
    spawn: Arc<RegistrationSpawn>,
    _guard: crate::child_roster::RosterGuard,
    _scratch: ScratchDir,
}

fn control(corr: u64, body: Value) -> Frame {
    Frame::build(
        FrameType::Request,
        Flags(0),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

impl Rig {
    async fn new(capabilities: &[&str]) -> Self {
        let scratch = ScratchDir::new("daemon-shutdown-readiness");
        let roster = crate::child_roster::ChildRoster::default();
        roster.record_to(scratch.join("live-children.json"));
        let handle = SupervisorHandle::new();
        let spawn = RegistrationSpawn::new(&handle, WAITER, SpawnRole::Plain, None);
        let mut waiter = Peer::new(1);
        let guard = attach_roster(&spawn, &roster, 42, 10);
        spawn.ready();
        spawn.bind(waiter.ctx.connection_id);
        let registry = Arc::new(Registry::default());
        let forwarding = Arc::new(crate::ForwardingTable::default());
        let supervisor = Arc::new(
            Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
                .with_forwarding(forwarding.clone())
                .with_handle(handle.clone()),
        );
        let router = Router::with_control_handler(Arc::new(
            ControlHandler::with_forwarding(registry, forwarding).with_supervisor(handle),
        ));
        let mut waiter_hello = hello(WAITER, None, None);
        waiter_hello["module_capabilities"] = json!(capabilities);
        router
            .route_for_connection(&waiter.ctx, hello_frame(waiter_hello))
            .await
            .unwrap();
        let ack = waiter.next().await;
        assert_eq!(ack.header.ty, FrameType::HelloAck, "{:?}", body(&ack));
        assert!(body(&ack)["resume_token"].is_string());

        let mut provider = Peer::new(2);
        let mut provider_hello = hello(PROVIDER, None, None);
        provider_hello["manifest"]["provides"] = json!([{"role":"tool_provider","tools":[],
            "identity_scope":[],"concurrency":"module_managed","emits_push":false,"sub_supervises":false}]);
        router
            .route_for_connection(&provider.ctx, hello_frame(provider_hello))
            .await
            .unwrap();
        let ack = provider.next().await;
        assert_eq!(ack.header.ty, FrameType::HelloAck, "{:?}", body(&ack));
        Self {
            supervisor,
            router,
            waiter,
            provider,
            client: Peer::new(3),
            spawn,
            _guard: guard,
            _scratch: scratch,
        }
    }

    async fn bind(&mut self, corr: u64) -> (u16, u32) {
        let open = control(
            corr,
            json!({"op":"route.open","target":{"kind":"tool_provider","module_id":PROVIDER},
                "identity":{"harness":"test","session":"shutdown-readiness"}}),
        );
        let (sent, _) = tokio::join!(
            self.router.route_for_connection(&self.client.ctx, open),
            async {
                let bind = self.provider.next().await;
                assert_eq!(body(&bind)["op"], "route.bind");
                let ack = Frame::build(
                    FrameType::Response,
                    Flags(0),
                    0,
                    0,
                    bind.header.corr,
                    br#"{"op":"route.bind"}"#.to_vec(),
                )
                .unwrap();
                self.router
                    .route_for_connection(&self.provider.ctx, ack)
                    .await
                    .unwrap();
            }
        );
        sent.unwrap();
        let response = self.client.next().await;
        assert_eq!(
            response.header.ty,
            FrameType::Response,
            "{:?}",
            body(&response)
        );
        let opened = body(&response);
        (
            opened["route_channel"].as_u64().unwrap() as u16,
            opened["route_epoch"].as_u64().unwrap() as u32,
        )
    }

    fn shutdown(&self) -> tokio::task::JoinHandle<()> {
        let supervisor = self.supervisor.clone();
        supervisor.begin_daemon_shutdown();
        tokio::spawn(async move { supervisor.drain_for_daemon_shutdown(|| {}).await.unwrap() })
    }

    async fn assert_phase_one_notice(&mut self) {
        let notice = self.waiter.next().await;
        assert_eq!(notice.header.ty, FrameType::Push);
        let notice = body(&notice);
        assert_eq!(notice["op"], "module.draining");
        assert_eq!(notice["reason"], "daemon_shutdown");
        assert_eq!(notice["accepting"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_other_modules_answer_during_phase_one() {
    let mut rig = Rig::new(&[V2]).await;
    let (channel, epoch) = rig.bind(1).await;
    let shutdown = rig.shutdown();
    assert_eq!(body(&rig.waiter.next().await)["op"], "module.draining");

    let request = Frame::build(
        FrameType::Request,
        Flags(0),
        channel,
        epoch,
        2,
        b"tool".to_vec(),
    )
    .unwrap();
    rig.router
        .route_for_connection(&rig.client.ctx, request)
        .await
        .expect("another module must still admit a tool request after the shutdown notice");
    let forwarded = rig.provider.next().await;
    assert_eq!(forwarded.body, b"tool");
    let response = Frame::build(
        FrameType::Response,
        Flags(0),
        forwarded.header.channel,
        forwarded.header.epoch,
        forwarded.header.corr,
        b"tool result".to_vec(),
    )
    .unwrap();
    rig.router
        .route_for_connection(&rig.provider.ctx, response)
        .await
        .unwrap();
    assert_eq!(rig.client.next().await.body, b"tool result");
    rig.bind(3).await;
    assert!(!shutdown.is_finished());
    shutdown.abort();
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_ready_from_the_primary_ends_phase_one_early() {
    let mut rig = Rig::new(&[V2]).await;
    rig.bind(1).await;
    let ready = || control(2, json!({"op":"module.drain_ready"}));
    rig.router
        .route_for_connection(&rig.waiter.ctx, ready())
        .await
        .unwrap();
    assert_eq!(rig.waiter.next().await.header.ty, FrameType::Error);

    rig.supervisor
        .supervisor_handle
        .as_ref()
        .unwrap()
        .announce_daemon_restart();
    let started = Instant::now();
    let shutdown = rig.shutdown();
    rig.assert_phase_one_notice().await;
    rig.router
        .route_for_connection(&rig.provider.ctx, ready())
        .await
        .unwrap();
    assert_eq!(rig.provider.next().await.header.ty, FrameType::Error);
    assert!(!shutdown.is_finished());
    tokio::time::advance(Duration::from_secs(3)).await;

    rig.router
        .route_for_connection(&rig.waiter.ctx, ready())
        .await
        .unwrap();
    let ack = rig.waiter.next().await;
    assert_eq!((ack.header.ty, ack.header.corr), (FrameType::Response, 2));
    assert_eq!(body(&ack), json!({"op":"module.drain_ready"}));
    assert_eq!(body(&rig.client.next().await)["op"], "route.closing");
    shutdown.await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert!(
        rig.waiter.rx.try_recv().is_err(),
        "phase two must not repeat the shutdown notice"
    );
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_wait_is_bounded_at_twenty_seconds() {
    let mut rig = Rig::new(&[DRAIN_DAEMON_SHUTDOWN_CAPABILITY, V2]).await;
    rig.bind(1).await;
    let started = Instant::now();
    let shutdown = rig.shutdown();
    rig.assert_phase_one_notice().await;
    tokio::time::advance(Duration::from_millis(19_999)).await;
    assert!(
        rig.client.rx.try_recv().is_err(),
        "route closed before the deadline"
    );
    assert!(
        rig.provider.rx.try_recv().is_err(),
        "other module was told to drain early"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(body(&rig.client.next().await)["op"], "route.closing");
    shutdown.await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(20));
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_child_ignoring_eof_is_signalled_at_the_total_deadline() {
    let mut rig = Rig::new(&[V2]).await;
    let (channel, epoch) = rig.bind(1).await;
    let child = rig
        .supervisor
        .child_roster
        .admit(
            PROVIDER.into(),
            u32::MAX,
            subc_control::ModuleProtocol::Subc,
            None,
            Default::default(),
        )
        .unwrap();
    let mut signals = child.observe_shutdown_signals();

    let started = Instant::now();
    let drain = rig.shutdown();
    let supervisor = rig.supervisor.clone();
    let shutdown = tokio::spawn(async move {
        drain.await.unwrap();
        supervisor
            .end_children_for_daemon_shutdown(Some(started), false, std::future::pending())
            .await;
    });
    rig.assert_phase_one_notice().await;

    // Neither the v2 primary nor the working provider answers. The daemon must
    // use both the tool-call window and the ordinary forwarding drain budget.
    let request = Frame::build(
        FrameType::Request,
        Flags(0),
        channel,
        epoch,
        2,
        b"held".to_vec(),
    )
    .unwrap();
    rig.router
        .route_for_connection(&rig.client.ctx, request)
        .await
        .unwrap();
    assert_eq!(rig.provider.next().await.body, b"held");
    assert_eq!(body(&rig.client.next().await)["op"], "route.closing");
    assert_eq!(started.elapsed(), Duration::from_secs(20));
    assert_eq!(body(&rig.provider.next().await)["op"], "module.draining");
    assert_eq!(rig.provider.next().await.header.ty, FrameType::Goodbye);
    assert_eq!(started.elapsed(), Duration::from_secs(22));

    let (signal, signalled_at) =
        tokio::time::timeout_at(started + Duration::from_secs(30), signals.recv())
            .await
            .expect("daemon did not signal the child by the total deadline")
            .unwrap();
    assert_eq!(signal, rustix::process::Signal::TERM);
    assert_eq!(signalled_at - started, Duration::from_secs(29));
    drop(child);
    shutdown.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_exit_ends_phase_one_even_if_the_transport_is_still_open() {
    let mut rig = Rig::new(&[V2]).await;
    rig.bind(1).await;
    let started = Instant::now();
    let shutdown = rig.shutdown();
    rig.assert_phase_one_notice().await;
    rig.spawn.retire();
    assert_eq!(body(&rig.client.next().await)["op"], "route.closing");
    shutdown.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_disconnect_ends_phase_one_early() {
    let mut rig = Rig::new(&[V2]).await;
    rig.bind(1).await;
    let started = Instant::now();
    let shutdown = rig.shutdown();
    rig.assert_phase_one_notice().await;
    rig.supervisor
        .forwarding
        .as_ref()
        .unwrap()
        .cleanup_connection(rig.waiter.ctx.connection_id)
        .unwrap();
    assert_eq!(body(&rig.client.next().await)["op"], "route.closing");
    shutdown.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v2_does_not_wait_on_a_primary_in_an_accepting_restart() {
    let mut rig = Rig::new(&[V2]).await;
    rig.bind(1).await;
    let (_, mut restart) = rig
        .supervisor
        .forwarding
        .as_ref()
        .unwrap()
        .begin_accepting_drain(
            WAITER,
            rig.waiter.ctx.connection_id,
            RouteCloseReason::Restart,
            Instant::now(),
            Duration::from_secs(600),
        )
        .unwrap()
        .unwrap();
    let started = Instant::now();
    rig.shutdown().await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
    let notice = body(&rig.waiter.next().await);
    assert_eq!(notice["op"], "module.draining");
    assert!(notice.get("accepting").is_none());
    assert!(
        *restart.borrow_and_update(),
        "the ordinary drain still yields to phase two"
    );
}

async fn assert_no_phase_one(capabilities: &[&str], restart: bool, reason: &str) {
    let mut rig = Rig::new(capabilities).await;
    rig.bind(1).await;
    if restart {
        rig.supervisor
            .supervisor_handle
            .as_ref()
            .unwrap()
            .announce_daemon_restart();
    }
    let started = Instant::now();
    rig.shutdown().await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);
    let notice = body(&rig.waiter.next().await);
    assert_eq!(notice["op"], "module.draining");
    assert_eq!(notice["reason"], reason);
    assert!(notice.get("accepting").is_none());
    assert_eq!(body(&rig.client.next().await)["op"], "route.closing");
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_v1_only_adds_no_delay() {
    assert_no_phase_one(&[DRAIN_DAEMON_SHUTDOWN_CAPABILITY], true, "daemon_shutdown").await;
}

#[tokio::test(start_paused = true)]
async fn daemon_shutdown_no_opt_in_adds_no_delay() {
    assert_no_phase_one(&[], false, "disable").await;
}
