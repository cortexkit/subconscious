//! `SubcConsumer::app_trust` against a stand-in service that counts connections
//! and records every frame it reads.

use super::connection_ops_tests::{answer, fake_consumer};
use super::*;
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use std::sync::atomic::AtomicUsize;
use subc_control::AppBuildEntry;
use subc_transport::connection_file::{ConnectionInfo, Endpoint, SCHEMA_VERSION};
use subc_transport::{authenticate_server, write_atomic};
use tokio::{net::TcpListener, time::timeout};

const BUDGET: Duration = Duration::from_secs(10);
const APP: &str = "/absolute/path/Alfonso.app";

fn sample(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/app-trust-v1")
        .join(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    serde_json::from_slice(&bytes).unwrap()
}

fn description(ops: Value, capabilities: Value) -> Value {
    json!({"op": "server.describe", "protocol_ver": 1, "subc_ops": ops, "capabilities": capabilities, "connected_clients": 1})
}

fn supporting_service() -> Value {
    description(
        sample("hello-ack-subc-ops-macos.json"),
        sample("hello-ack-subc-capabilities-macos.json"),
    )
}

/// What the stand-in does with an `app.trust` request.
#[derive(Clone)]
enum OnTrust {
    Hold,
    CloseConnection,
    Answer(FrameType, Value),
}

struct Seen {
    ty: FrameType,
    corr: u64,
    body: Value,
}

struct Service {
    info: ConnectionInfo,
    connection_describe: Value,
    server_describe: Value,
    on_trust: OnTrust,
    accepted: AtomicUsize,
    seen: Mutex<Vec<Seen>>,
    changed: Notify,
}

impl Service {
    async fn serve(self: Arc<Self>, mut stream: TcpStream) {
        self.accepted.fetch_add(1, Ordering::SeqCst);
        let info = &self.info;
        authenticate_server(
            &mut stream,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            BUDGET,
        )
        .await
        .unwrap();
        while let Ok(Some(request)) = read_frame(&mut stream).await {
            let body = match request.header.ty {
                FrameType::Request => serde_json::from_slice(&request.body).unwrap(),
                _ => Value::Null,
            };
            let op = body["op"].as_str().unwrap_or_default().to_owned();
            self.seen.lock().unwrap().push(Seen {
                ty: request.header.ty,
                corr: request.header.corr,
                body,
            });
            self.changed.notify_waiters();
            let (ty, reply) = match op.as_str() {
                "connection.describe" => (FrameType::Response, self.connection_describe.clone()),
                "server.describe" => (FrameType::Response, self.server_describe.clone()),
                "app.trust" => match self.on_trust.clone() {
                    OnTrust::Hold => continue,
                    OnTrust::CloseConnection => return,
                    OnTrust::Answer(ty, reply) => (ty, reply),
                },
                _ => continue,
            };
            let reply = Frame::build(
                ty,
                crate::control_flags(),
                0,
                0,
                request.header.corr,
                serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
            write_frame(&mut stream, &reply).await.unwrap();
            stream.flush().await.unwrap();
        }
    }

    /// The correlation id of the first frame that `wanted` accepts.
    async fn first(&self, wanted: impl Fn(&Seen) -> bool) -> u64 {
        timeout(BUDGET, async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(seen) = self.seen.lock().unwrap().iter().find(|seen| wanted(seen)) {
                    return seen.corr;
                }
                changed.await;
            }
        })
        .await
        .expect("the stand-in service did not read that frame")
    }

    fn trust_requests(&self) -> Vec<Value> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|seen| seen.body["op"] == "app.trust")
            .map(|seen| seen.body.clone())
            .collect()
    }

    fn connections(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

struct Rig {
    service: Arc<Service>,
    consumer: SubcConsumer,
    server: JoinHandle<()>,
    _dir: ScratchDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Rig {
    async fn start(server_describe: Value, on_trust: OnTrust) -> Self {
        Self::start_as(
            sample("connection-describe-untrusted.json"),
            server_describe,
            on_trust,
        )
        .await
    }

    async fn start_as(
        connection_describe: Value,
        server_describe: Value,
        on_trust: OnTrust,
    ) -> Self {
        let dir = ScratchDir::new("app-trust");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Arc::new(Service {
            info: ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: None,
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                key: vec![0x42; 32],
                daemon_id: [0x21; 16],
                pid: std::process::id(),
                daemon_ver: "0.39.0".into(),
            },
            connection_describe,
            server_describe,
            on_trust,
            accepted: AtomicUsize::new(0),
            seen: Mutex::default(),
            changed: Notify::new(),
        });
        let file = dir.join("connection.json");
        write_atomic(&file, &service.info).unwrap();
        let accepting = Arc::clone(&service);
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(Arc::clone(&accepting).serve(stream));
            }
        });
        let consumer = SubcConsumer::connect_operator_app_resolving(
            ConsumerOptions {
                handshake_timeout: BUDGET,
                call_timeout: BUDGET,
                ..ConsumerOptions::default()
            },
            ConsumerTransport::Tcp,
            || Ok(vec![file]),
        )
        .await
        .unwrap();
        Self {
            service,
            consumer,
            server,
            _dir: dir,
        }
    }

    async fn describe(&self) -> AppTrustConnection {
        self.consumer.app_trust_connection().await.unwrap().unwrap()
    }
}

fn assert_not_sent(result: Result<AppBuildEntry, AppTrustError>) {
    let Err(AppTrustError::Call(err)) = result else {
        panic!("expected a call that was not sent, got {result:?}");
    };
    assert!(matches!(err, CallError::NotSent(_)), "{err:?}");
    assert_eq!(err.never_forwarded(), Some(true));
}

#[tokio::test]
async fn app_trust_on_a_lost_connection_is_not_sent_and_connects_no_new_one() {
    let rig = Rig::start(supporting_service(), OnTrust::Hold).await;
    let described = rig.describe().await;
    // The state after the client gave up reconnecting: no writer, and nobody
    // is dialing. An ordinary call would now connect by itself. The sender is
    // kept so that the end of the writer task doesn't start a reconnect.
    let writer = rig.consumer.shared.lock_inner().writer.take();
    assert!(writer.is_some());
    assert_not_sent(rig.consumer.app_trust(&described, APP).await);
    assert_eq!(rig.service.connections(), 1);
    assert!(rig.service.trust_requests().is_empty());

    // The control: with the same state, an ordinary call does connect.
    rig.describe().await;
    assert_eq!(rig.service.connections(), 2);
}

#[tokio::test]
async fn app_trust_never_uses_the_connection_that_replaced_the_described_one() {
    let rig = Rig::start(supporting_service(), OnTrust::Hold).await;
    let described = rig.describe().await;
    rig.consumer.reconnect().await.unwrap();
    assert_not_sent(rig.consumer.app_trust(&described, APP).await);
    // The answers to these requests come after anything sent before them.
    rig.describe().await;
    assert!(rig.service.trust_requests().is_empty());
    assert_eq!(rig.service.connections(), 2);
}

#[tokio::test]
async fn app_trust_refuses_a_connection_of_another_consumer() {
    let described = Rig::start(supporting_service(), OnTrust::Hold)
        .await
        .describe()
        .await;
    let rig = Rig::start(supporting_service(), OnTrust::Hold).await;
    assert_not_sent(rig.consumer.app_trust(&described, APP).await);
    rig.describe().await;
    assert!(rig.service.trust_requests().is_empty());
}

#[tokio::test]
async fn app_trust_is_sent_once_when_the_connection_ends_after_the_send() {
    let rig = Rig::start(supporting_service(), OnTrust::CloseConnection).await;
    let described = rig.describe().await;
    let result = rig.consumer.app_trust(&described, APP).await;
    let Err(AppTrustError::Call(err)) = result else {
        panic!("expected an unknown outcome, got {result:?}");
    };
    assert_eq!(
        err.outcome_cause(),
        Some(OutcomeUnknownCause::ConnectionFailed),
        "{err:?}"
    );
    // A repeat would go over the next connection, ahead of these requests.
    rig.describe().await;
    assert_eq!(rig.service.connections(), 2);
    assert_eq!(rig.service.trust_requests().len(), 1);
}

#[tokio::test]
async fn app_trust_is_sent_once_when_the_service_answers_module_reloading() {
    let refusal = json!({"code": "module_reloading", "message": "try again"});
    let rig = Rig::start(
        supporting_service(),
        OnTrust::Answer(FrameType::Error, refusal),
    )
    .await;
    let described = rig.describe().await;
    let result = rig.consumer.app_trust(&described, APP).await;
    assert!(
        matches!(&result, Err(AppTrustError::Refused { code, .. }) if code == "module_reloading"),
        "{result:?}"
    );
    rig.describe().await;
    assert_eq!(rig.service.trust_requests().len(), 1);
}

#[tokio::test]
async fn app_trust_sends_nothing_to_a_service_that_would_ignore_the_hash() {
    let ops = sample("hello-ack-subc-ops-macos.json");
    let capabilities = sample("hello-ack-subc-capabilities-macos.json");
    for (case, server_describe) in [
        (
            "no capability",
            description(
                ops.clone(),
                sample("hello-ack-subc-capabilities-other.json"),
            ),
        ),
        (
            "no operation",
            description(sample("hello-ack-subc-ops-other.json"), capabilities),
        ),
        (
            "no capability list",
            json!({"op": "server.describe", "subc_ops": ops}),
        ),
    ] {
        let rig = Rig::start(server_describe, OnTrust::Hold).await;
        let described = rig.describe().await;
        assert!(!described.offers_app_trust(), "{case}");
        let result = rig.consumer.app_trust(&described, APP).await;
        assert!(
            matches!(result, Err(AppTrustError::Unsupported)),
            "{case}: {result:?}"
        );
        rig.describe().await;
        assert!(rig.service.trust_requests().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn app_trust_sends_nothing_without_an_untrusted_build() {
    for name in [
        "connection-describe-operator-app.json",
        "connection-describe-ineligible.json",
        "connection-describe-unavailable.json",
        "connection-describe-unknown-status.json",
        "connection-describe-neither.json",
        "connection-describe-check-incomplete.json",
    ] {
        let rig = Rig::start_as(sample(name), supporting_service(), OnTrust::Hold).await;
        let described = rig.describe().await;
        assert!(described.offers_app_trust());
        assert_not_sent(rig.consumer.app_trust(&described, APP).await);
        rig.describe().await;
        assert!(rig.service.trust_requests().is_empty(), "{name}");
    }
}

#[tokio::test]
async fn dropping_app_trust_withdraws_the_question() {
    let rig = Rig::start(supporting_service(), OnTrust::Hold).await;
    let described = rig.describe().await;
    let mut call = Box::pin(rig.consumer.app_trust(&described, APP));
    let asked = tokio::select! {
        result = &mut call => panic!("app.trust ended before its answer: {result:?}"),
        asked = rig.service.first(|seen| seen.body["op"] == "app.trust") => asked,
    };
    drop(call);
    let withdrawn = rig.service.first(|seen| seen.ty == FrameType::Cancel).await;
    assert_eq!(withdrawn, asked);
}

#[tokio::test]
async fn app_trust_decodes_every_recorded_reply() {
    for name in [
        "app-trust-added.json",
        "app-trust-already-trusted.json",
        "app-trust-checksum-added.json",
    ] {
        let reply = sample(name);
        let rig = Rig::start(
            supporting_service(),
            OnTrust::Answer(FrameType::Response, reply.clone()),
        )
        .await;
        let described = rig.describe().await;
        let entry = rig.consumer.app_trust(&described, APP).await.unwrap();
        assert_eq!(
            matches!(entry, AppBuildEntry::Checksum(_)),
            name == "app-trust-checksum-added.json"
        );
        assert_eq!(serde_json::to_value(&entry).unwrap(), reply["entry"]);
        // The request names the hash from this connection's description.
        assert_eq!(
            rig.service.trust_requests(),
            [sample("app-trust-request-expected-cdhash.json")]
        );
    }

    for (name, expected_code, expected_detail) in [
        (
            "app-trust-build-changed.json",
            "build_changed",
            Some(json!({"cdhash": "0123456789abcdef0123456789abcdef01234567"})),
        ),
        (
            "app-trust-build-ineligible.json",
            "app_build_ineligible",
            None,
        ),
        ("app-trust-busy.json", "app_trust_busy", None),
        (
            "app-trust-caller-not-authorized.json",
            "caller_not_authorized",
            None,
        ),
        (
            "app-trust-store-unavailable.json",
            "app_trust_store_unavailable",
            None,
        ),
        (
            "app-trust-operator-declined.json",
            "operator_declined",
            Some(json!({"reason": "person"})),
        ),
        (
            "app-trust-no-presence.json",
            "operator_presence_unavailable",
            Some(json!({"reason": "no_presence"})),
        ),
        (
            "app-trust-timeout.json",
            "operator_presence_unavailable",
            Some(json!({"reason": "timeout"})),
        ),
    ] {
        let reply = sample(name);
        let rig = Rig::start(
            supporting_service(),
            OnTrust::Answer(FrameType::Error, reply.clone()),
        )
        .await;
        let described = rig.describe().await;
        let result = rig.consumer.app_trust(&described, APP).await;
        let Err(AppTrustError::Refused {
            code,
            message,
            mut detail,
        }) = result
        else {
            panic!("{name}: expected a refusal, got {result:?}");
        };
        // The service's causes stand beside the reason.
        if let Some(detail) = detail.as_mut().and_then(|detail| detail.as_object_mut()) {
            detail.remove("causes");
        }
        assert_eq!(code, expected_code, "{name}");
        assert_eq!(reply["message"], message, "{name}");
        assert_eq!(detail, expected_detail, "{name}");
    }
}

#[tokio::test]
async fn an_unreadable_app_trust_reply_is_an_unknown_outcome() {
    let reply = json!({"op": "app.trust", "entry": {}});
    let rig = Rig::start(
        supporting_service(),
        OnTrust::Answer(FrameType::Response, reply),
    )
    .await;
    let described = rig.describe().await;
    let result = rig.consumer.app_trust(&described, APP).await;
    assert!(
        matches!(&result, Err(AppTrustError::Call(err)) if err.outcome_cause() == Some(OutcomeUnknownCause::CompletionFailed)),
        "{result:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn app_trust_waits_300_seconds_and_then_withdraws_the_question() {
    let (consumer, mut rx) = fake_consumer();
    let caller = Arc::clone(&consumer);
    let describing = tokio::spawn(async move { caller.app_trust_connection().await });
    for reply in [
        sample("connection-describe-untrusted.json"),
        supporting_service(),
    ] {
        let request = rx.recv().await.unwrap();
        answer(&consumer, request, FrameType::Response, reply).await;
    }
    let described = describing.await.unwrap().unwrap().unwrap();

    let mut call = Box::pin(consumer.app_trust(&described, APP));
    let request = tokio::select! {
        result = &mut call => panic!("app.trust ended before sending: {result:?}"),
        command = rx.recv() => command.unwrap(),
    };
    let key = request.pending.unwrap();
    assert!(consumer.shared.mark_pending_accepted(key));
    tokio::time::advance(Duration::from_secs(299)).await;
    std::future::poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    tokio::time::advance(Duration::from_secs(1)).await;
    let result = call.await;
    assert!(
        matches!(&result, Err(AppTrustError::Call(err)) if err.outcome_cause() == Some(OutcomeUnknownCause::Deadline)),
        "{result:?}"
    );
    let cancel = rx.try_recv().unwrap();
    assert_eq!(cancel.frame.header.ty, FrameType::Cancel);
    assert_eq!(cancel.frame.header.corr, key.corr);
}

/// The service defines its limits in another crate that this one can't depend
/// on. So read them from the source: a change there fails here, and somebody
/// decides whether the client still waits long enough.
#[test]
fn app_trust_waits_longer_than_the_service() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../subc-daemon/src/operator_confirm.rs");
    let source: String = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .split_whitespace()
        .collect();
    let between = |start: &str, end: &str| {
        let (_, rest) = source
            .split_once(start)
            .unwrap_or_else(|| panic!("no {start}"));
        rest.split_once(end)
            .unwrap_or_else(|| panic!("no {end} after {start}"))
            .0
    };
    let limits = between("implDefaultforOperatorLimits{fndefault()->Self{Self{", "}");
    let mut longest = 0;
    for name in ["queue_wait", "prompt_timeout", "stuck_grace"] {
        let (_, value) = limits
            .split_once(&format!("{name}:Duration::from_secs("))
            .unwrap_or_else(|| panic!("no {name} in {limits}"));
        longest += value.split_once(')').unwrap().0.parse::<u64>().unwrap();
    }
    let sum = between("fndelivery_budget(self)->Duration{", "}");
    let delivery = sum
        .strip_prefix("self.queue_wait+self.prompt_timeout+self.stuck_grace+Duration::from_secs(")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("the service adds up its limits in a new way: {sum}"));
    longest += delivery.parse::<u64>().unwrap();
    let longest = Duration::from_secs(longest);
    assert_eq!(longest, OPERATOR_RESPONSE_BUDGET);
    assert_eq!(
        app_ops::APP_TRUST_TIMEOUT,
        longest + Duration::from_secs(10)
    );
}
