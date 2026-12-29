//! The leaf area against fake callosum, hub, vault and leaf report. Time is passed to
//! `step` explicitly, so every deadline is checked without sleeping.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use nkeys::KeyPair;
use serde_json::{json, Value};
use subc_client_rs::{HandlerOutcome, ModuleHandler, RequestCtx};
use subc_control::HubUnreachableReason;
use subc_protocol::{
    manifest::ModuleManifest,
    session::{HealthReport, HealthStatus},
    Principal,
};
use tokio::{sync::mpsc, time::Instant};

use super::{
    area::{follow_hub, LeafArea, LeafDeps, Timing},
    handler::{admitted, advertise, LeafHandler},
    hub::{Candidate, HubView},
    seams::{
        AlwaysQuiet, BridgeRefusal, Callosum, FederationAccounts, LeafLinks, LocalHub,
        LocalHubIdentity, NoLocalHub, OutboundQuiet, PeerIssuer,
    },
    sign_code,
};
use crate::{
    bootstrap::{plane::LeafLink, store::Store},
    credentials::{refusal::KeyFailure, roots::RootCredential},
    federation::test_support::KeyVault,
    issuance::{HubChange, HubCredentials},
};

const HUB: &str = "11111111111111111111111111111111";
const PIN: &str = "abababababababababababababababababababababababababababababababab";
const ACCOUNT: &str = "AFEDERATIONACCOUNTFORTESTS";
/// What nats-server sends: 11 random bytes in unpadded base64url.
const NONCE: &str = "abcdefghijklmn0";
const WALL_START: i64 = 100_000;
const JWT_LIFE: i64 = 86_400;
const HALF_LIFE: u64 = JWT_LIFE as u64 / 2;

fn leaf_id() -> String {
    RootCredential::BusLeaf.credential_id().unwrap()
}

/// An unsigned JWT with the claims the area reads; the hub's signature is not its
/// concern.
fn jwt_at(subject: &str, now: i64, publish: &[String]) -> String {
    static ISSUED: AtomicUsize = AtomicUsize::new(0);
    let jti = ISSUED.fetch_add(1, Ordering::SeqCst);
    format!(
        "{}.{}.sig",
        URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ed25519-nkey"}"#),
        URL_SAFE_NO_PAD.encode(
            json!({"jti": jti, "sub": subject, "iat": now, "exp": now + JWT_LIFE,
                "nats": {"pub": {"allow": publish}}})
            .to_string()
        )
    )
}

#[derive(Default)]
struct FakeCallosum {
    watch_up: AtomicBool,
    reads: AtomicUsize,
    bridges: Mutex<Vec<String>>,
    /// A refusal's text is also the reason word it carries.
    bridge_results: Mutex<VecDeque<Result<u16, &'static str>>>,
}

#[async_trait]
impl Callosum for FakeCallosum {
    async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        if !self.watch_up.load(Ordering::SeqCst) {
            return Err("callosum is not running".to_string());
        }
        let (notices, receiver) = mpsc::channel(1);
        tokio::spawn(async move {
            notices.send(br#"{"hub":null}"#.to_vec()).await.ok();
            // Held open for the rest of the test.
            std::future::pending::<()>().await;
            drop(notices);
        });
        Ok(receiver)
    }

    async fn hub_read(&self) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(br#"{"hub":null}"#.to_vec())
    }

    async fn leaf_bridge_open(&self, fingerprint: &str) -> Result<u16, BridgeRefusal> {
        self.bridges.lock().unwrap().push(fingerprint.to_string());
        self.bridge_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(49152))
            .map_err(|text| BridgeRefusal {
                reason: HubUnreachableReason::read(Some(&json!({ "reason": text }))),
                message: text.to_string(),
            })
    }
}

/// Signs JWTs on the fixture's wall clock, after any configured failures.
struct FakeIssuer {
    calls: Mutex<Vec<(String, String)>>,
    failures: Mutex<usize>,
    clock: Arc<AtomicI64>,
    publish: Mutex<Vec<String>>,
    /// The grant digest the hub reports; `None` is a hub that reports none.
    reported: Mutex<Result<Option<String>, String>>,
    grant_checks: AtomicUsize,
}

impl FakeIssuer {
    /// The hub's build now grants `publish`, and its status says so.
    fn grant(&self, publish: &[&str]) {
        let publish: Vec<String> = publish.iter().map(|s| s.to_string()).collect();
        *self.reported.lock().unwrap() = Ok(Some(digest_of(&publish)));
        *self.publish.lock().unwrap() = publish;
    }
}

fn digest_of(publish: &[String]) -> String {
    let none = Default::default();
    crate::grants::permission_digest(&publish.iter().cloned().collect(), &none, &none, &none)
}

#[async_trait]
impl PeerIssuer for FakeIssuer {
    async fn hub_leaf_grant_digest(&self, hub: &str) -> Result<Option<String>, String> {
        assert!(hub == HUB || hub == NEW_HUB);
        self.grant_checks.fetch_add(1, Ordering::SeqCst);
        self.reported.lock().unwrap().clone()
    }

    async fn hub_leaf_issue(&self, hub: &str, leaf_nkey: &str) -> Result<String, String> {
        self.calls
            .lock()
            .unwrap()
            .push((hub.to_string(), leaf_nkey.to_string()));
        let mut failures = self.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err("the hub is unreachable".to_string());
        }
        Ok(jwt_at(
            leaf_nkey,
            self.clock.load(Ordering::SeqCst),
            &self.publish.lock().unwrap(),
        ))
    }
}

#[derive(Default)]
struct FakeLocalHub {
    /// How many identity reads fail before the hub answers.
    silent: AtomicUsize,
    reads: AtomicUsize,
    issued: AtomicUsize,
    pin: Mutex<String>,
    publish: Mutex<Vec<String>>,
    /// The port after a move; `None` means the usual one.
    moved_to: Mutex<Option<u16>>,
}

#[async_trait]
impl LocalHub for FakeLocalHub {
    async fn identity(&self) -> Result<LocalHubIdentity, String> {
        if self.reads.fetch_add(1, Ordering::SeqCst) < self.silent.load(Ordering::SeqCst) {
            return Err("the hub hasn't read its own record yet".into());
        }
        Ok(LocalHubIdentity {
            spki_sha256: self.pin.lock().unwrap().clone(),
            leaf_port: LocalHub::leaf_port(self).unwrap(),
        })
    }

    async fn issue(&self, leaf_nkey: &str) -> Result<String, KeyFailure> {
        self.issued.fetch_add(1, Ordering::SeqCst);
        Ok(jwt_at(leaf_nkey, WALL_START, &self.publish.lock().unwrap()))
    }

    fn leaf_port(&self) -> Option<u16> {
        Some(self.moved_to.lock().unwrap().unwrap_or(7422))
    }

    fn leaf_grant_digest(&self) -> Option<String> {
        Some(digest_of(&self.publish.lock().unwrap()))
    }
}

/// The local server's leaf report. Like the real server, it reports a connection only
/// after the leaf area signed for it, which `Fixture::at` asks for.
#[derive(Default)]
struct FakeLinks {
    up: AtomicBool,
    /// The connection id, which a new connection changes.
    id: std::sync::atomic::AtomicU64,
    signed: Mutex<Option<(u64, u16)>>,
    /// The peer address an up link reports; `None` means the default bridge port.
    peer: Mutex<Option<(String, u16)>>,
    kicks: Mutex<Vec<u64>>,
    kick_failures: AtomicUsize,
}

impl FakeLinks {
    fn port(&self) -> u16 {
        self.peer.lock().unwrap().as_ref().map_or(49152, |p| p.1)
    }

    /// The server redialled: a new connection to `port`.
    fn reconnected(&self, port: u16) {
        self.id.fetch_add(1, Ordering::SeqCst);
        *self.peer.lock().unwrap() = Some(("127.0.0.1".to_string(), port));
    }

    fn connection(&self) -> (u64, u16) {
        (7 + self.id.load(Ordering::SeqCst), self.port())
    }
}

#[async_trait]
impl LeafLinks for FakeLinks {
    async fn leafs(&self, account: &str) -> Result<Vec<LeafLink>, String> {
        assert_eq!(account, ACCOUNT);
        let signed = *self.signed.lock().unwrap() == Some(self.connection());
        Ok(if self.up.load(Ordering::SeqCst) && signed {
            let (ip, port) = self
                .peer
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| ("127.0.0.1".to_string(), 49152));
            vec![LeafLink {
                server_id: "NSERVER".to_string(),
                id: self.connection().0,
                ip,
                port,
            }]
        } else {
            Vec::new()
        })
    }

    async fn kick(&self, link: &LeafLink) -> Result<(), String> {
        self.kicks.lock().unwrap().push(link.id);
        let failures = self.kick_failures.load(Ordering::SeqCst);
        if failures > 0 {
            self.kick_failures.store(failures - 1, Ordering::SeqCst);
            return Err("the server did not answer".to_string());
        }
        Ok(())
    }
}

struct FixedAccount;

#[async_trait]
impl FederationAccounts for FixedAccount {
    async fn ensure(&self) -> Result<String, KeyFailure> {
        Ok(ACCOUNT.to_string())
    }
}

/// What the area told the modules' credentials, in order.
#[derive(Debug, Clone, PartialEq)]
enum Told {
    End(Option<String>),
    /// The change, and the hub that the published remote led to at that moment.
    Close(HubChange, Option<String>),
}

#[derive(Default)]
struct ModuleCredentials {
    told: Mutex<Vec<Told>>,
    area: std::sync::OnceLock<std::sync::Weak<LeafArea>>,
    never_closes: AtomicBool,
}

#[async_trait]
impl HubCredentials for ModuleCredentials {
    fn end(&self, new_hub: Option<&str>) {
        let told = Told::End(new_hub.map(str::to_owned));
        self.told.lock().unwrap().push(told);
    }

    async fn close(&self, change: HubChange) {
        let area = self.area.get().and_then(std::sync::Weak::upgrade).unwrap();
        let published = area
            .current()
            .remotes
            .first()
            .map(|r| r.pin.sha256_hex.clone());
        self.told
            .lock()
            .unwrap()
            .push(Told::Close(change, published));
        if self.never_closes.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }
}

struct NeverQuiet;

impl OutboundQuiet for NeverQuiet {
    fn quiet_for(&self, _window: Duration) -> bool {
        false
    }
}

struct Fixture {
    area: Arc<LeafArea>,
    vault: Arc<KeyVault>,
    issuer: Arc<FakeIssuer>,
    callosum: Arc<FakeCallosum>,
    links: Arc<FakeLinks>,
    module_credentials: Arc<ModuleCredentials>,
    t0: Instant,
    /// The hub's clock.
    clock: Arc<AtomicI64>,
    /// The seconds since this computer started, sleep included.
    uptime: Arc<AtomicU64>,
    store_dir: tempfile::TempDir,
}

pub(crate) fn test_area() -> (Arc<LeafArea>, tempfile::TempDir) {
    let fixture = Fixture::new();
    (fixture.area, fixture.store_dir)
}

/// A leaf area on a computer whose store records an earlier link to `fingerprint`.
pub(crate) fn test_area_linked_before(fingerprint: &str) -> (Arc<LeafArea>, tempfile::TempDir) {
    let store_dir = tempfile::tempdir().unwrap();
    Store::new(store_dir.path().to_path_buf())
        .write_last_linked_hub(fingerprint)
        .unwrap();
    let fixture = Fixture::with_store(Arc::new(NoLocalHub), Arc::new(AlwaysQuiet), store_dir);
    (fixture.area, fixture.store_dir)
}

impl Fixture {
    fn new() -> Self {
        Self::with(Arc::new(NoLocalHub), Arc::new(AlwaysQuiet))
    }

    fn with(local_hub: Arc<dyn LocalHub>, quiet: Arc<dyn OutboundQuiet>) -> Self {
        Self::with_store(local_hub, quiet, tempfile::tempdir().unwrap())
    }

    fn with_store(
        local_hub: Arc<dyn LocalHub>,
        quiet: Arc<dyn OutboundQuiet>,
        store_dir: tempfile::TempDir,
    ) -> Self {
        let vault = Arc::new(KeyVault::default());
        vault.mint(&leaf_id(), KeyPair::new_user());
        Self::with_vault(local_hub, quiet, store_dir, vault)
    }

    fn with_vault(
        local_hub: Arc<dyn LocalHub>,
        quiet: Arc<dyn OutboundQuiet>,
        store_dir: tempfile::TempDir,
        vault: Arc<KeyVault>,
    ) -> Self {
        let clock = Arc::new(AtomicI64::new(WALL_START));
        let issuer = Arc::new(FakeIssuer {
            publish: Mutex::new(Vec::new()),
            clock: clock.clone(),
            calls: Mutex::default(),
            failures: Mutex::default(),
            reported: Mutex::new(Ok(None)),
            grant_checks: AtomicUsize::new(0),
        });
        let callosum = Arc::new(FakeCallosum::default());
        let links = Arc::new(FakeLinks::default());
        let module_credentials = Arc::new(ModuleCredentials::default());
        let deps = LeafDeps {
            callosum: callosum.clone(),
            issuer: issuer.clone(),
            local_hub,
            hub_credentials: module_credentials.clone(),
            vault: vault.clone(),
            links: links.clone(),
            quiet,
            accounts: Arc::new(FixedAccount),
            store: Store::new(store_dir.path().to_path_buf()),
        };
        let timing = Timing {
            // The report is read on every step, so each step sees the fake's answer.
            link_poll: Duration::ZERO,
            ..Timing::default()
        };
        let uptime = Arc::new(AtomicU64::new(0));
        let area_uptime = uptime.clone();
        let area = LeafArea::with_uptime(deps, timing, move || {
            Duration::from_secs(area_uptime.load(Ordering::SeqCst))
        });
        module_credentials.area.set(Arc::downgrade(&area)).unwrap();
        Self {
            area,
            vault,
            issuer,
            callosum,
            links,
            module_credentials,
            t0: Instant::now(),
            clock,
            uptime,
            store_dir,
        }
    }

    async fn at(&self, seconds: u64) {
        self.clock
            .store(WALL_START + seconds as i64, Ordering::SeqCst);
        self.uptime.store(seconds, Ordering::SeqCst);
        self.connect().await;
        self.area.step(self.t0 + Duration::from_secs(seconds)).await;
    }

    /// A connection the area has not signed for yet asks for its signature now.
    async fn connect(&self) {
        let connection = Some(self.links.connection());
        if !self.links.up.load(Ordering::SeqCst) || *self.links.signed.lock().unwrap() == connection
        {
            return;
        }
        let Some(remote) = self.area.current().remotes.first().cloned() else {
            return;
        };
        if self.area.sign(&remote.name, NONCE).await.is_ok() {
            *self.links.signed.lock().unwrap() = connection;
        }
    }

    /// A peer hub granting `publish`, with the leaf connected at second 1.
    async fn linked(&self, publish: &[&str]) {
        self.issuer.grant(publish);
        self.area.apply_hub(peer(&[]));
        self.at(0).await;
        self.links.up.store(true, Ordering::SeqCst);
        self.at(1).await;
        assert_eq!(self.metric("fed.remote_state"), "connected_via_bridge");
    }

    fn told(&self) -> Vec<Told> {
        self.module_credentials.told.lock().unwrap().clone()
    }

    fn bridges(&self) -> usize {
        self.callosum.bridges.lock().unwrap().len()
    }

    fn kicks(&self) -> Vec<u64> {
        self.links.kicks.lock().unwrap().clone()
    }

    fn next_bridges(&self, results: &[Result<u16, &'static str>]) {
        self.callosum
            .bridge_results
            .lock()
            .unwrap()
            .extend(results.iter().copied());
    }

    fn urls(&self) -> Value {
        self.remotes()[0]["urls"].clone()
    }

    fn leaf_nkey(&self) -> String {
        crate::credentials::nkey::encode_public(
            crate::credentials::nkey::NkeyRole::User,
            &self.vault.raw_public(&leaf_id()),
        )
    }

    fn remotes(&self) -> Vec<Value> {
        self.area
            .current()
            .remotes
            .iter()
            .map(|remote| remote.to_json())
            .collect()
    }

    fn metric(&self, name: &str) -> Value {
        self.area.health_metrics()[name].clone()
    }
}

#[tokio::test]
async fn sleep_refuses_leaf_signature_and_renews_without_a_timer_running() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(peer(&[("10.0.0.1", 7422)]));
    fixture.at(0).await;
    let first = fixture.area.sign(&name(&fixture), NONCE).await.unwrap();

    // Timers stand still while the computer sleeps.
    fixture.uptime.store(JWT_LIFE as u64 - 60, Ordering::SeqCst);
    let refused = fixture.area.sign(&name(&fixture), NONCE).await.unwrap_err();
    assert_eq!(refused.code, sign_code::NO_CREDENTIAL);
    fixture.uptime.store(JWT_LIFE as u64 + 1, Ordering::SeqCst);
    fixture.area.step(fixture.t0).await;
    let renewed = fixture.area.sign(&name(&fixture), NONCE).await.unwrap();
    assert_ne!(first["jwt"], renewed["jwt"]);
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2);
}

/// This computer's clock is never asked, so a JWT whose times lie hours before or after it
/// is used and renewed as usual.
#[tokio::test]
async fn a_hub_whose_clock_is_hours_off_gets_the_usual_renewals() {
    for hours in [-30, 30] {
        let fixture = Fixture::new();
        let hub_time = unix_now() + hours * 3_600;
        fixture.area.apply_hub(peer(&[]));
        fixture.clock.store(hub_time, Ordering::SeqCst);
        fixture.area.step(fixture.t0).await;
        fixture.area.sign(&name(&fixture), NONCE).await.unwrap();
        let mut issued = Vec::new();
        for second in [1, HALF_LIFE - 1, HALF_LIFE, HALF_LIFE + 1] {
            fixture
                .clock
                .store(hub_time + second as i64, Ordering::SeqCst);
            fixture.uptime.store(second, Ordering::SeqCst);
            fixture
                .area
                .step(fixture.t0 + Duration::from_secs(second))
                .await;
            issued.push(fixture.issuer.calls.lock().unwrap().len());
        }
        assert_eq!(issued, [1, 1, 2, 2], "{hours} hours");
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// The hub's clock was set, so it takes no JWT from before. The bridges open, but no link
/// comes up on them.
#[tokio::test]
async fn a_hub_that_lets_the_bridge_in_but_not_the_link_is_asked_for_a_new_jwt() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    let calls = || fixture.issuer.calls.lock().unwrap().len();
    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.next_bridges(&[Ok(NEW_PORT), Ok(NEW_PORT + 1), Ok(NEW_PORT + 2)]);
    // The first new bridge says nothing: the old link may just have broken.
    fixture.at(3_600).await;
    fixture.at(3_610).await;
    assert_eq!((fixture.bridges(), calls()), (2, 1));
    fixture.at(3_620).await;
    fixture.at(3_621).await;
    assert_eq!((fixture.bridges(), calls()), (3, 2));
    // The new JWT is young, so it isn't replaced again and again.
    for second in 3_622..3_700 {
        fixture.at(second).await;
    }
    assert_eq!(calls(), 2);
}

/// A link that was up shows that the hub takes the JWT, so a new bridge after it doesn't
/// ask for another one.
#[tokio::test]
async fn a_new_bridge_after_one_that_had_a_link_keeps_the_jwt() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    let calls = || fixture.issuer.calls.lock().unwrap().len();
    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    fixture.at(3_600).await;
    fixture.at(3_610).await;
    assert_eq!(fixture.bridges(), 2);
    fixture.links.reconnected(NEW_PORT);
    fixture.links.up.store(true, Ordering::SeqCst);
    for second in 3_611..3_620 {
        fixture.at(second).await;
    }
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
    assert_eq!((fixture.bridges(), calls()), (2, 1));
}

/// Without a connection to the hub computer the question costs nothing and is asked every
/// five seconds, so the link comes back soon after the connection, however long it was away.
#[tokio::test]
async fn the_bridge_opens_within_five_seconds_after_hours_without_a_connection() {
    super::area::LOGGED.with_borrow_mut(Vec::clear);
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    let mut link = fixture.area.subscribe_link();
    assert!(*link.borrow_and_update());
    fixture.links.up.store(false, Ordering::SeqCst);
    let away = "callosum.leaf_bridge_open on callosum: fed_bridge_unsupported: no session";
    fixture.next_bridges(&vec![Err(away); 5_000]);
    let two_hours = 7_200;
    let mut opens = fixture.bridges();
    for second in 2..two_hours {
        fixture.at(second).await;
    }
    assert!(!*link.borrow_and_update());
    opens = fixture.bridges() - opens;
    assert!((1_400..=1_450).contains(&opens), "{opens} tries");
    let logged = super::area::LOGGED.with_borrow(|logged| {
        let failures = |line: &&Value| line["event"] == "ckbus.federation.bridge_unavailable";
        logged.iter().filter(failures).count()
    });
    assert_eq!(logged, 1);

    // The connection is back.
    fixture.callosum.bridge_results.lock().unwrap().clear();
    fixture.links.reconnected(49152);
    fixture.links.up.store(true, Ordering::SeqCst);
    for second in two_hours..two_hours + 6 {
        fixture.at(second).await;
    }
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
    assert!(link.has_changed().unwrap() && *link.borrow());
}

/// Any other failure costs a try over the network, so the wait grows, but not beyond 30
/// seconds. News about the hub ends it.
#[tokio::test]
async fn other_bridge_failures_wait_at_most_thirty_seconds_and_news_ends_the_wait() {
    let fixture = Fixture::new();
    fixture.next_bridges(&vec![Err("the relay didn't answer"); 1_000]);
    fixture.area.apply_hub(peer(&[]));
    let mut tries = Vec::new();
    for second in 0..200 {
        let before = fixture.bridges();
        fixture.at(second).await;
        if fixture.bridges() > before {
            tries.push(second);
        }
    }
    assert_eq!(tries, [0, 1, 3, 7, 15, 31, 61, 91, 121, 151, 181]);
    fixture.area.apply_hub(peer(&[("10.0.0.2", 7422)]));
    fixture.at(200).await;
    assert_eq!(fixture.bridges(), tries.len() + 1);
}

/// Asking the hub for a JWT needs the network, too, so it waits like a bridge that failed.
#[tokio::test]
async fn a_jwt_that_the_hub_does_not_give_is_asked_for_every_thirty_seconds() {
    let fixture = Fixture::new();
    *fixture.issuer.failures.lock().unwrap() = 1_000;
    fixture.area.apply_hub(peer(&[]));
    let calls = || fixture.issuer.calls.lock().unwrap().len();
    let mut tries = Vec::new();
    for second in 0..130 {
        let before = calls();
        fixture.at(second).await;
        if calls() > before {
            tries.push(second);
        }
    }
    assert_eq!(tries, [0, 1, 3, 7, 15, 31, 61, 91, 121]);
}

/// A bridge that opens shows that the hub computer answers again, so a renewal that waits
/// for it is asked for at once.
#[tokio::test]
async fn a_new_bridge_ends_the_wait_for_a_renewal() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    let calls = || fixture.issuer.calls.lock().unwrap().len();
    fixture.links.up.store(false, Ordering::SeqCst);
    let away = "callosum.leaf_bridge_open on callosum: fed_bridge_unsupported: no session";
    fixture.next_bridges(&vec![Err(away); 5_000]);
    *fixture.issuer.failures.lock().unwrap() = 5_000;
    let renewal_due = 43_200;
    let mut second = renewal_due;
    while second < renewal_due + 200 {
        fixture.at(second).await;
        second += 1;
    }
    // Right after a try that failed, the hub computer comes back. The next one would be due
    // in 30 seconds.
    let before = calls();
    while calls() == before {
        fixture.at(second).await;
        second += 1;
    }
    fixture.callosum.bridge_results.lock().unwrap().clear();
    *fixture.issuer.failures.lock().unwrap() = 0;
    let before = calls();
    for _ in 0..8 {
        fixture.at(second).await;
        second += 1;
    }
    assert_eq!(calls(), before + 1);
}

fn peer(candidates: &[(&str, u16)]) -> HubView {
    HubView::Peer {
        fingerprint: HUB.to_string(),
        spki_sha256: PIN.to_string(),
        generation: Some("7".to_owned()),
        candidates: candidates
            .iter()
            .map(|(host, port)| Candidate {
                host: host.to_string(),
                port: *port,
            })
            .collect(),
    }
}

#[tokio::test]
async fn no_hub_means_no_remote_and_neutral_health() {
    let fixture = Fixture::new();
    fixture.at(0).await;
    assert!(fixture.remotes().is_empty());
    assert_eq!(fixture.metric("fed.hub_kind"), "none");
    assert_eq!(fixture.metric("fed.remote_state"), "none");
    assert_eq!(fixture.metric("fed.jwt_expires_at_ms"), Value::Null);
    assert!(fixture.issuer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_peer_hub_opens_its_bridge_and_publishes_only_that_url_at_once() {
    let fixture = Fixture::new();
    fixture
        .area
        .apply_hub(peer(&[("192.168.1.46", 7422), ("10.0.0.9", 7422)]));
    fixture.at(0).await;

    assert_eq!(
        *fixture.issuer.calls.lock().unwrap(),
        vec![(HUB.to_string(), fixture.leaf_nkey())],
        "the JWT is asked of the hub computer, for the vault key's public half"
    );
    let remotes = fixture.remotes();
    assert_eq!(remotes.len(), 1);
    let remote = &remotes[0];
    assert_eq!(remote["account"], ACCOUNT);
    assert_eq!(remote["urls"], json!(["tls://127.0.0.1:49152"]));
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), vec![HUB]);
    assert_eq!(remote["pin"], json!({"kind": "spki", "sha256_hex": PIN}));
    assert_eq!(remote["deny_imports"], json!(["fedlocal.>", "fedout.>"]));
    assert_eq!(remote["deny_exports"], json!(["fedlocal.>", "fedout.>"]));
    assert_eq!(fixture.metric("fed.hub_kind"), "peer");
    assert_eq!(fixture.metric("fed.remote_state"), "connecting");
    assert_eq!(fixture.metric("fed.hub_state"), "not_set_up");
    assert!(fixture.metric("fed.jwt_expires_at_ms").as_u64().is_some());

    fixture.links.up.store(true, Ordering::SeqCst);
    let generation = fixture.area.current().generation;
    fixture.at(1).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
    assert_eq!(fixture.metric("fed.hub_state"), "ok");
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({
            "hub": {"id": PIN, "generation": "7"}, "linked": true, "state": "ok"
        })
    );
    assert_eq!(
        fixture.area.current().generation,
        generation,
        "an unchanged remote is not sent again"
    );
}

const NEW_PORT: u16 = 49153;
const NEW_HUB: &str = "22222222222222222222222222222222";
const NEW_PIN: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

fn move_to_peer(fixture: &Fixture) {
    fixture
        .callosum
        .bridge_results
        .lock()
        .unwrap()
        .push_back(Ok(NEW_PORT));
    fixture.area.apply_hub(HubView::Peer {
        fingerprint: NEW_HUB.to_owned(),
        spki_sha256: NEW_PIN.to_owned(),
        candidates: Vec::new(),
        generation: Some("8".to_owned()),
    });
}

#[tokio::test(start_paused = true)]
async fn moving_keeps_the_old_remote_until_handoff_drains_and_the_new_hub_links() {
    let fixture = Fixture::new();
    let drains = fixture.area.subscribe_drain();
    let route = fixture.area.subscribe_inbox();
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    assert_eq!(
        fixture.metric("fed.hub_state"),
        "not_set_up",
        "first hub is not a move"
    );
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(1).await;
    let old_remote = fixture.remotes();
    let old_route = route.borrow().clone().unwrap();
    let old_name = name(&fixture);
    let old_jwt = fixture.area.sign(&old_name, NONCE).await.unwrap()["jwt"].clone();
    move_to_peer(&fixture);
    fixture.at(2).await;
    assert_eq!(fixture.remotes(), old_remote);
    assert_eq!(
        fixture.area.sign(&old_name, NONCE).await.unwrap()["jwt"],
        old_jwt
    );
    assert_eq!(*route.borrow(), Some(old_route.clone()));
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({
            "hub": null, "linked": false, "state": "moving"
        })
    );
    let drain = drains.borrow().clone().unwrap();
    assert_eq!(drain.hub, old_route.hub);
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), [HUB]);

    fixture.area.report_inbox_drained(&drain);
    fixture.at(3).await;
    assert!(drains.borrow().is_none());
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], NEW_PIN);
    assert_ne!(*route.borrow(), Some(old_route));
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({
            "hub": {"id": NEW_PIN, "generation": "8"}, "linked": false, "state": "moving"
        })
    );
    assert_eq!(
        fixture.metric("fed.hub_state"),
        "moving",
        "old link still up"
    );
    *fixture.links.peer.lock().unwrap() = Some(("127.0.0.1".to_owned(), NEW_PORT));
    fixture.at(4).await;
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({
            "hub": {"id": NEW_PIN, "generation": "8"}, "linked": true, "state": "ok"
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_hub_move_re_pins_at_the_two_minute_drain_bound() {
    let fixture = Fixture::new();
    fixture.linked(&[]).await;
    move_to_peer(&fixture);
    tokio::time::advance(Duration::from_secs(119)).await;
    fixture.at(119).await;
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], PIN);
    tokio::time::advance(Duration::from_secs(1)).await;
    fixture.at(120).await;
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], NEW_PIN);
    assert_eq!(fixture.metric("fed.hub_state"), "moving");
}

#[tokio::test(start_paused = true)]
async fn a_hub_move_skips_the_drain_if_the_old_link_is_down() {
    let fixture = Fixture::new();
    let mut drains = fixture.area.subscribe_drain();
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], PIN);
    move_to_peer(&fixture);
    fixture.at(1).await;
    assert!(!drains.has_changed().unwrap());
    assert!(drains.borrow_and_update().is_none());
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], NEW_PIN);
    assert_eq!(fixture.metric("fed.hub_state"), "moving");
}

#[tokio::test]
async fn generations_strictly_increase_and_start_at_wall_clock() {
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let fixture = Fixture::new();
    let first = fixture.area.current().generation;
    assert!(first >= before);
    fixture.area.apply_hub(peer(&[("10.0.0.1", 7422)]));
    fixture.at(0).await;
    let second = fixture.area.current().generation;
    fixture.area.apply_hub(HubView::None);
    fixture.at(1).await;
    let third = fixture.area.current().generation;
    assert!(first < second && second < third, "{first} {second} {third}");
    assert!(
        fixture.remotes().is_empty(),
        "a removed hub drops its remote"
    );
}

#[tokio::test]
async fn refused_and_hosted_hubs_get_no_remote() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(HubView::Refused {
        reason: "callosum named 2 hubs; exactly one is allowed".to_string(),
    });
    fixture.at(0).await;
    assert!(fixture.remotes().is_empty());
    assert_eq!(fixture.metric("fed.hub_kind"), "refused");
    fixture.area.apply_hub(HubView::Hosted);
    fixture.at(1).await;
    assert!(fixture.remotes().is_empty());
    assert_eq!(fixture.metric("fed.remote_state"), "hosted_unsupported");
    assert!(fixture.issuer.calls.lock().unwrap().is_empty());
}

/// After a start the leaf usually asks before this computer's own hub can answer.
#[tokio::test]
async fn a_self_hub_that_answers_late_is_asked_again_within_seconds() {
    let local = Arc::new(FakeLocalHub {
        pin: Mutex::new("cd".repeat(32)),
        silent: AtomicUsize::new(2),
        ..Default::default()
    });
    let fixture = Fixture::with(local.clone(), Arc::new(AlwaysQuiet));
    fixture.area.apply_hub(HubView::SelfHub {
        fingerprint: HUB.to_string(),
        generation: Some("8".to_owned()),
        resume_hub_id: None,
    });
    fixture.at(0).await;
    assert_eq!(fixture.metric("fed.remote_state"), "self_hub_unavailable");
    fixture.at(1).await;
    fixture.at(2).await;
    assert_eq!(local.reads.load(Ordering::SeqCst), 2, "the pauses grow");
    fixture.at(3).await;
    assert_eq!(local.reads.load(Ordering::SeqCst), 3);
    assert_eq!(local.issued.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], "cd".repeat(32));

    // Once it has answered, the ordinary slow re-read applies, also when it fails.
    local.silent.store(usize::MAX, Ordering::SeqCst);
    let poll = Timing::default().key_poll.as_secs();
    fixture.at(3 + poll).await;
    fixture.at(3 + poll + 2).await;
    assert_eq!(local.reads.load(Ordering::SeqCst), 4);
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], "cd".repeat(32));
}

#[tokio::test]
async fn a_self_hub_waits_for_the_local_hub_seam() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(HubView::SelfHub {
        fingerprint: HUB.to_string(),
        generation: Some("8".to_owned()),
        resume_hub_id: None,
    });
    fixture.at(0).await;
    assert!(fixture.remotes().is_empty());
    assert_eq!(fixture.metric("fed.remote_state"), "self_hub_unavailable");
    assert_eq!(fixture.metric("fed.hub_state"), "not_set_up");

    let local = Arc::new(FakeLocalHub {
        pin: Mutex::new("cd".repeat(32)),
        ..Default::default()
    });
    let fixture = Fixture::with(local.clone(), Arc::new(AlwaysQuiet));
    fixture.area.apply_hub(HubView::SelfHub {
        fingerprint: HUB.to_string(),
        generation: Some("8".to_owned()),
        resume_hub_id: None,
    });
    fixture.at(0).await;
    let remotes = fixture.remotes();
    assert_eq!(remotes[0]["urls"], json!(["tls://127.0.0.1:7422"]));
    assert_eq!(remotes[0]["pin"]["sha256_hex"], "cd".repeat(32));
    assert_eq!(local.issued.load(Ordering::SeqCst), 1);
    *fixture.links.peer.lock().unwrap() = Some(("127.0.0.1".to_string(), 7422));
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(1).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected");
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({
            "hub": {"id": "cd".repeat(32), "generation": "8"}, "linked": true, "state": "ok"
        })
    );
    *local.pin.lock().unwrap() = "ef".repeat(32);
    fixture.at(Timing::default().key_poll.as_secs()).await;
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], "ef".repeat(32));
    assert_eq!(local.issued.load(Ordering::SeqCst), 2);
    assert!(
        fixture.issuer.calls.lock().unwrap().is_empty(),
        "a self hub is never asked through callosum"
    );
    assert!(fixture.callosum.bridges.lock().unwrap().is_empty());
}

/// The hub on this computer moves when another program takes its port. The leaf dials the
/// new port on its next pass, not at the next slow re-read, and the link to the old port
/// doesn't count as one to the hub.
#[tokio::test]
async fn a_self_hub_that_moved_is_dialed_at_its_new_port_at_once() {
    let local = Arc::new(FakeLocalHub {
        pin: Mutex::new("cd".repeat(32)),
        ..Default::default()
    });
    let fixture = Fixture::with(local.clone(), Arc::new(AlwaysQuiet));
    fixture.area.apply_hub(HubView::SelfHub {
        fingerprint: HUB.to_string(),
        generation: Some("8".to_owned()),
        resume_hub_id: None,
    });
    fixture.at(0).await;
    *fixture.links.peer.lock().unwrap() = Some(("127.0.0.1".to_string(), 7422));
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(1).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected");
    let before = fixture.area.current().generation;

    *local.moved_to.lock().unwrap() = Some(7432);
    fixture.at(2).await;
    assert_eq!(fixture.urls(), json!(["tls://127.0.0.1:7432"]));
    assert!(fixture.area.current().generation > before);
    assert_eq!(fixture.metric("fed.remote_state"), "connecting");
    fixture.links.reconnected(7432);
    fixture.at(3).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected");
    assert_eq!(
        local.issued.load(Ordering::SeqCst),
        1,
        "the credential stays"
    );
    assert_eq!(local.reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_self_hub_only_reports_outage_after_its_first_link() {
    let local = Arc::new(FakeLocalHub {
        pin: Mutex::new(PIN.to_owned()),
        ..Default::default()
    });
    let hub = HubView::SelfHub {
        fingerprint: HUB.to_owned(),
        generation: Some("1".to_owned()),
        resume_hub_id: None,
    };
    let fixture = Fixture::with(local.clone(), Arc::new(AlwaysQuiet));
    fixture.area.apply_hub(HubView::None);
    assert_eq!(fixture.area.hub_status().state, "not_set_up");
    assert_eq!(fixture.metric("fed.hub_never_linked"), true);

    fixture.area.apply_hub(hub.clone());
    fixture.at(0).await;
    assert!(!fixture.remotes().is_empty());
    assert_eq!(fixture.area.hub_status().state, "not_set_up");
    assert_eq!(fixture.metric("fed.hub_state"), "not_set_up");

    *fixture.links.peer.lock().unwrap() = Some(("127.0.0.1".to_owned(), 7422));
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(1).await;
    assert_eq!(fixture.area.hub_status().state, "ok");
    assert!(fixture.area.hub_status().linked);

    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.at(2).await;
    assert_eq!(fixture.area.hub_status().state, "unreachable");
    assert!(!fixture.area.hub_status().linked);

    drop(fixture.area);
    let restarted = Fixture::with_store(local, Arc::new(AlwaysQuiet), fixture.store_dir);
    restarted.area.apply_hub(hub);
    restarted.at(0).await;
    assert_eq!(restarted.area.hub_status().state, "unreachable");
    assert_eq!(restarted.metric("fed.hub_state"), "unreachable");
    assert_eq!(restarted.metric("fed.hub_never_linked"), false);

    restarted.area.apply_hub(HubView::None);
    assert_eq!(restarted.metric("fed.hub_state"), "not_set_up");
    assert_eq!(restarted.metric("fed.hub_never_linked"), false);
    restarted.area.apply_hub(HubView::Peer {
        fingerprint: NEW_HUB.to_owned(),
        spki_sha256: PIN.to_owned(),
        candidates: Vec::new(),
        generation: Some("2".to_owned()),
    });
    restarted.at(1).await;
    assert_eq!(restarted.area.hub_status().state, "not_set_up");
    assert_eq!(restarted.metric("fed.hub_state"), "not_set_up");
}

#[test]
fn unreadable_hub_history_does_not_report_never_linked() {
    let store_dir = tempfile::tempdir().unwrap();
    std::fs::write(store_dir.path().join("last_linked_hub.json"), b"corrupt").unwrap();
    let fixture = Fixture::with_store(Arc::new(NoLocalHub), Arc::new(AlwaysQuiet), store_dir);
    fixture.area.apply_hub(HubView::None);
    assert_eq!(fixture.metric("fed.hub_state"), "not_set_up");
    assert_eq!(fixture.metric("fed.hub_never_linked"), false);
}

#[tokio::test]
async fn a_new_peer_pin_reissues_the_leaf_grant_and_publishes_its_inbox_route() {
    let fixture = Fixture::new();
    let route = fixture.area.subscribe_inbox();
    let old = "HUB_INBOX_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_abababababababab";
    let new = "HUB_INBOX_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_cdcdcdcdcdcdcdcd";
    let grant = |streams: &[&str]| {
        *fixture.issuer.publish.lock().unwrap() = streams
            .iter()
            .map(|name| format!("$JS.hub.API.STREAM.PURGE.{name}"))
            .collect();
    };
    grant(&[old]);
    let peer = peer(&[("10.0.0.1", 7422)]);
    fixture.area.apply_hub(peer.clone());
    fixture.at(0).await;
    assert_eq!(route.borrow().as_ref().unwrap().purge_streams, [old]);

    grant(&[old, new]);
    let HubView::Peer {
        fingerprint,
        candidates,
        ..
    } = peer
    else {
        unreachable!()
    };
    fixture.area.apply_hub(HubView::Peer {
        fingerprint,
        candidates,
        spki_sha256: "cd".repeat(32),
        generation: Some("8".to_owned()),
    });
    fixture.at(1).await;
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2);
    let next = route.borrow();
    let next = next.as_ref().unwrap();
    assert_eq!(next.hub.as_str(), "cdcdcdcdcdcdcdcd");
    assert_eq!(next.purge_streams, [old, new]);
}

#[tokio::test]
async fn a_failed_issue_backs_off_from_one_second_doubling() {
    let fixture = Fixture::new();
    *fixture.issuer.failures.lock().unwrap() = 3;
    fixture.area.apply_hub(peer(&[("10.0.0.1", 7422)]));
    let calls = || fixture.issuer.calls.lock().unwrap().len();
    let mut seen = Vec::new();
    for second in 0..8 {
        fixture.at(second).await;
        seen.push(calls());
    }
    // Fails at 0, 1 and 3 (waits of 1 s and 2 s), succeeds at 7 (a 4 s wait).
    assert_eq!(seen, [1, 2, 2, 3, 3, 3, 3, 4]);
    assert_eq!(fixture.remotes().len(), 1);
    assert_eq!(fixture.metric("fed.remote_state"), "connecting");
}

#[tokio::test]
async fn a_same_grant_renewal_keeps_the_link_until_shortly_before_expiry() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    let first_jwt = fixture.area.sign(&name(&fixture), NONCE).await.unwrap()["jwt"].clone();
    fixture.at(HALF_LIFE - 1).await;
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 1);

    // Renewal at the midpoint replaces the JWT and leaves the connection alone.
    for second in [HALF_LIFE, HALF_LIFE + 1, JWT_LIFE as u64 - 301] {
        fixture.at(second).await;
        assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2);
        assert_eq!(
            (fixture.bridges(), fixture.kicks()),
            (1, vec![]),
            "{second}"
        );
    }
    assert_eq!(fixture.metric("fed.leaf_reconnect_pending"), Value::Null);

    // Five minutes before the hub would close it, the connection is replaced once.
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    let expiring = JWT_LIFE as u64 - 300;
    fixture.at(expiring).await;
    assert_eq!(fixture.urls(), json!(["tls://127.0.0.1:49153"]));
    fixture.links.reconnected(NEW_PORT);
    for second in 1..20 {
        fixture.at(expiring + second).await;
    }
    assert_eq!((fixture.bridges(), fixture.kicks()), (2, vec![]));
    let second_jwt = fixture.area.sign(&name(&fixture), NONCE).await.unwrap()["jwt"].clone();
    assert_ne!(
        first_jwt, second_jwt,
        "the reconnect presents the renewed JWT"
    );
}

#[tokio::test]
async fn a_grant_change_at_the_hub_replaces_the_link_once_within_a_check_period() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    let checks = || fixture.issuer.grant_checks.load(Ordering::SeqCst);
    assert_eq!(checks(), 1, "a new connection asks at once");
    fixture.issuer.grant(&["ck.a", "ck.b"]);
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    fixture.at(600).await;
    assert_eq!((checks(), fixture.bridges()), (1, 1));

    fixture.at(601).await;
    assert_eq!(checks(), 2);
    fixture.at(602).await;
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2, "one new JWT");
    assert_eq!(fixture.urls(), json!(["tls://127.0.0.1:49153"]));
    fixture.links.reconnected(NEW_PORT);
    for second in 603..2_000 {
        fixture.at(second).await;
    }
    assert_eq!((fixture.bridges(), fixture.kicks()), (2, vec![]));
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2);
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
}

/// The order of a grant's subjects is not part of the grant.
#[tokio::test]
async fn a_reordered_grant_is_the_same_grant() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a", "ck.b"]).await;
    fixture.issuer.grant(&["ck.b", "ck.a"]);
    fixture.at(HALF_LIFE).await;
    fixture.at(HALF_LIFE + 1).await;
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2);
    assert_eq!((fixture.bridges(), fixture.kicks()), (1, vec![]));
}

#[tokio::test]
async fn a_hub_that_reports_no_grant_is_followed_at_the_half_life_renewal() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    fixture.issuer.grant(&["ck.b"]);
    *fixture.issuer.reported.lock().unwrap() = Ok(None);
    for second in (2..HALF_LIFE).step_by(600) {
        fixture.at(second).await;
    }
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 1);
    assert_eq!(fixture.bridges(), 1);
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    fixture.at(HALF_LIFE).await;
    assert_eq!(fixture.urls(), json!(["tls://127.0.0.1:49153"]));
}

#[tokio::test]
async fn a_reported_grant_the_new_jwt_does_not_carry_is_requested_only_once() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    *fixture.issuer.reported.lock().unwrap() = Ok(Some("other".to_string()));
    for second in (2..HALF_LIFE).step_by(300) {
        fixture.at(second).await;
    }
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 2);
    assert_eq!((fixture.bridges(), fixture.kicks()), (1, vec![]));
}

#[tokio::test]
async fn an_unanswered_grant_check_backs_off_and_keeps_the_link() {
    let fixture = Fixture::new();
    *fixture.issuer.reported.lock().unwrap() = Err("the hub is unreachable".to_string());
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    fixture.links.up.store(true, Ordering::SeqCst);
    let mut seen = Vec::new();
    for second in 1..9 {
        fixture.at(second).await;
        seen.push(fixture.issuer.grant_checks.load(Ordering::SeqCst));
    }
    assert_eq!(seen, [1, 2, 2, 3, 3, 3, 3, 4]);
    assert_eq!((fixture.bridges(), fixture.kicks()), (1, vec![]));
}

/// While the daemon is upgraded in place, this process and its link stay up, but calls to
/// the hub computer fail for a while and callosum's hub watch opens again.
#[tokio::test]
async fn a_daemon_upgraded_in_place_does_not_reconnect_the_link() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    *fixture.issuer.reported.lock().unwrap() = Err("the daemon connection ended".to_string());
    for second in 601..640 {
        fixture.at(second).await;
    }
    fixture.area.apply_hub(peer(&[]));
    fixture.issuer.grant(&["ck.a"]);
    let generation = fixture.area.current().generation;
    for second in 640..1_300 {
        fixture.at(second).await;
    }
    assert!(fixture.issuer.grant_checks.load(Ordering::SeqCst) > 3);
    assert_eq!((fixture.bridges(), fixture.kicks()), (1, vec![]));
    assert_eq!(fixture.issuer.calls.lock().unwrap().len(), 1);
    assert_eq!(fixture.area.current().generation, generation);
}

#[tokio::test]
async fn a_failed_replacement_bridge_keeps_the_old_link_and_backs_off() {
    let fixture = Fixture::new();
    fixture.linked(&["ck.a"]).await;
    fixture.issuer.grant(&["ck.b"]);
    fixture.next_bridges(&[Err("refused"), Err("refused"), Ok(NEW_PORT)]);
    fixture.at(601).await;
    let mut seen = Vec::new();
    for second in 602..606 {
        fixture.at(second).await;
        seen.push(fixture.bridges());
        if second < 605 {
            assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
            assert_eq!(
                fixture.metric("fed.leaf_reconnect_pending"),
                "grant_changed"
            );
        }
    }
    assert_eq!(seen, [2, 3, 3, 4]);
    assert_eq!(fixture.urls(), json!(["tls://127.0.0.1:49153"]));
    assert!(fixture.kicks().is_empty());
}

#[tokio::test]
async fn a_busy_link_is_replaced_no_later_than_an_hour_after_its_grant_changed() {
    let fixture = Fixture::with(Arc::new(NoLocalHub), Arc::new(NeverQuiet));
    fixture.linked(&["ck.a"]).await;
    fixture.issuer.grant(&["ck.b"]);
    fixture.at(HALF_LIFE).await;
    fixture.at(HALF_LIFE + 3599).await;
    assert_eq!(fixture.bridges(), 1);
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    fixture.at(HALF_LIFE + 3600).await;
    assert_eq!(fixture.bridges(), 2);
}

#[tokio::test]
async fn a_replaced_leaf_key_gets_a_new_jwt_at_once() {
    let fixture = Fixture::new();
    fixture.linked(&[]).await;
    let old = fixture.leaf_nkey();
    fixture.vault.mint(&leaf_id(), KeyPair::new_user());
    let new = fixture.leaf_nkey();

    // Before the next poll a signature already shows the key moved.
    let refused = fixture.area.sign(&name(&fixture), NONCE).await.unwrap_err();
    assert_eq!(refused.code, sign_code::KEY_ROTATED);
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    fixture.at(2).await;
    let calls = fixture.issuer.calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().map(|(_, key)| key.clone()).collect::<Vec<_>>(),
        vec![old, new]
    );
    assert_eq!(fixture.urls(), json!(["tls://127.0.0.1:49153"]));
    fixture.area.sign(&name(&fixture), NONCE).await.unwrap();
}

fn self_hub() -> HubView {
    HubView::SelfHub {
        fingerprint: HUB.to_owned(),
        generation: Some("1".to_owned()),
        resume_hub_id: None,
    }
}

fn change(old: Option<&str>, new: Option<&str>) -> HubChange {
    HubChange {
        old_computer: Some(HUB.to_owned()),
        old_hub: old.map(str::to_owned),
        new_computer: Some(NEW_HUB.to_owned()),
        new_hub: new.map(str::to_owned),
    }
}

fn close(change: &HubChange, published: Option<&str>) -> Told {
    Told::Close(change.clone(), published.map(str::to_owned))
}

#[tokio::test(start_paused = true)]
async fn hub_change_ends_module_credentials_at_once_and_closes_them_before_the_new_remote() {
    let fixture = Fixture::new();
    let drains = fixture.area.subscribe_drain();
    fixture.linked(&[]).await;
    assert_eq!(fixture.told(), [], "the first hub ends nothing");

    move_to_peer(&fixture);
    let end = Told::End(Some(NEW_PIN.to_owned()));
    assert_eq!(fixture.told(), std::slice::from_ref(&end));
    let moved = change(Some(PIN), Some(NEW_PIN));
    fixture.at(2).await;
    fixture.at(3).await;
    // The hand-off still fetches from the old hub, and the modules are off it already.
    assert_eq!(fixture.told(), [end.clone(), close(&moved, Some(PIN))]);

    let drain = drains.borrow().clone().unwrap();
    fixture.area.report_inbox_drained(&drain);
    fixture.at(4).await;
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], NEW_PIN);
    // Once more just before the new remote is published.
    let closed_twice = [end, close(&moved, Some(PIN)), close(&moved, Some(PIN))];
    assert_eq!(fixture.told(), closed_twice);
    fixture.links.reconnected(NEW_PORT);
    fixture.at(5).await;
    fixture.at(6).await;
    assert_eq!(fixture.metric("fed.hub_state"), "ok");
    assert_eq!(fixture.told(), closed_twice);
}

#[tokio::test(start_paused = true)]
async fn hub_change_to_and_from_this_computer_ends_module_credentials() {
    let local = Arc::new(FakeLocalHub::default());
    *local.pin.lock().unwrap() = NEW_PIN.to_owned();
    let fixture = Fixture::with(local, Arc::new(AlwaysQuiet));
    fixture.linked(&[]).await;
    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.at(2).await;
    // No hub in between ends nothing by itself.
    fixture.area.apply_hub(HubView::None);
    fixture.at(3).await;
    assert_eq!(fixture.told(), []);

    // This computer becomes the hub. Its id is read a moment later.
    fixture.area.apply_hub(HubView::SelfHub {
        fingerprint: NEW_HUB.to_owned(),
        generation: Some("8".to_owned()),
        resume_hub_id: None,
    });
    assert_eq!(fixture.told(), [Told::End(None)]);
    fixture.at(4).await;
    let own = change(Some(PIN), Some(NEW_PIN));
    assert_eq!(
        fixture.told()[1..],
        [close(&own, None), close(&own, None)],
        "nothing is published yet"
    );
    fixture.links.reconnected(7422);
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(5).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected");

    // It steps back, and the first computer is the hub again.
    fixture.module_credentials.told.lock().unwrap().clear();
    fixture.area.apply_hub(peer(&[]));
    assert_eq!(fixture.told(), [Told::End(Some(PIN.to_owned()))]);
}

#[tokio::test(start_paused = true)]
async fn hub_change_while_ck_bus_was_down_ends_module_credentials() {
    let before = Fixture::new();
    before.linked(&[]).await;
    let connection = before.links.connection();
    let fixture = Fixture::with_vault(
        Arc::new(NoLocalHub),
        Arc::new(AlwaysQuiet),
        before.store_dir,
        before.vault,
    );
    fixture.links.id.store(connection.0 - 7, Ordering::SeqCst);
    move_to_peer(&fixture);
    fixture.at(0).await;
    let moved = change(None, Some(NEW_PIN));
    assert_eq!(
        fixture.told(),
        [
            Told::End(Some(NEW_PIN.to_owned())),
            close(&moved, None),
            close(&moved, None)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn hub_change_of_nothing_but_the_link_the_row_or_the_generation_ends_nothing() {
    let fixture = Fixture::new();
    fixture.linked(&[]).await;
    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.at(2).await;
    fixture.links.reconnected(49152);
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(3).await;
    let same = |generation: &str| HubView::Peer {
        fingerprint: HUB.to_owned(),
        spki_sha256: PIN.to_owned(),
        generation: Some(generation.to_owned()),
        candidates: vec![Candidate {
            host: "10.0.0.9".to_owned(),
            port: 7422,
        }],
    };
    fixture.area.apply_hub(same("8"));
    fixture.at(4).await;
    let unreadable = HubView::Refused {
        reason: "unreadable".to_owned(),
    };
    for gone in [HubView::None, HubView::Hosted, unreadable] {
        fixture.area.apply_hub(gone);
        fixture.at(5).await;
        fixture.area.apply_hub(same("9"));
        fixture.at(6).await;
    }
    assert_eq!(fixture.told(), []);

    let connection = fixture.links.connection();
    let restarted = Fixture::with_vault(
        Arc::new(NoLocalHub),
        Arc::new(AlwaysQuiet),
        fixture.store_dir,
        fixture.vault,
    );
    restarted.links.id.store(connection.0 - 7, Ordering::SeqCst);
    restarted.area.apply_hub(same("9"));
    restarted.at(0).await;
    assert_eq!(restarted.told(), [], "nor does a restart");
}

#[tokio::test(start_paused = true)]
async fn hub_change_of_the_id_on_the_same_computer_ends_module_credentials() {
    let local = Arc::new(FakeLocalHub::default());
    let fixture = linked_self_hub(local.clone()).await;
    *local.pin.lock().unwrap() = NEW_PIN.to_owned();
    fixture.at(62).await;
    let renamed = HubChange {
        new_computer: Some(HUB.to_owned()),
        ..change(Some(PIN), Some(NEW_PIN))
    };
    assert_eq!(
        fixture.told(),
        [
            Told::End(Some(NEW_PIN.to_owned())),
            close(&renamed, Some(PIN))
        ]
    );
    assert_eq!(fixture.metric("fed.hub_state"), "moving");
    fixture.links.reconnected(7422);
    fixture.at(63).await;
    fixture.at(64).await;
    assert_eq!(fixture.metric("fed.hub_state"), "ok");
}

#[tokio::test(start_paused = true)]
async fn hub_change_does_not_wait_for_module_connections_that_never_close() {
    let fixture = Fixture::new();
    fixture.linked(&[]).await;
    fixture
        .module_credentials
        .never_closes
        .store(true, Ordering::SeqCst);
    fixture.links.up.store(false, Ordering::SeqCst);
    move_to_peer(&fixture);
    let start = Instant::now();
    fixture.at(2).await;
    assert_eq!(fixture.remotes()[0]["pin"]["sha256_hex"], NEW_PIN);
    assert_eq!(
        start.elapsed(),
        Timing::default().credential_close_wait * 2,
        "one wait for each try"
    );
}

/// A computer that is its own hub, linked to it at second 1.
async fn linked_self_hub(local: Arc<FakeLocalHub>) -> Fixture {
    *local.pin.lock().unwrap() = PIN.to_owned();
    let fixture = Fixture::with(local, Arc::new(AlwaysQuiet));
    fixture.area.apply_hub(self_hub());
    fixture.at(0).await;
    fixture.links.reconnected(7422);
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(1).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected");
    fixture
}

/// The next ck-bus process on the same store. The local server kept its connection, so
/// nothing is signed for it.
async fn restart(before: Fixture, local: Arc<FakeLocalHub>) -> Fixture {
    let connection = before.links.connection();
    let fixture = Fixture::with_vault(local, Arc::new(AlwaysQuiet), before.store_dir, before.vault);
    fixture.links.id.store(connection.0 - 7, Ordering::SeqCst);
    *fixture.links.peer.lock().unwrap() = Some(("127.0.0.1".to_string(), connection.1));
    *fixture.links.signed.lock().unwrap() = Some(connection);
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.area.apply_hub(self_hub());
    fixture.at(0).await;
    fixture.at(1).await;
    fixture
}

#[tokio::test]
async fn a_restart_reconnects_a_self_hub_link_only_when_its_grant_changed() {
    let local = Arc::new(FakeLocalHub::default());
    let fixture = linked_self_hub(local.clone()).await;
    let fixture = restart(fixture, local.clone()).await;
    assert!(fixture.kicks().is_empty(), "the same grant keeps the link");

    // The upgraded ck-bus grants more, and the first process never got to reconnect.
    *local.publish.lock().unwrap() = vec!["ck.b".to_string()];
    let fixture = restart(fixture, local.clone()).await;
    let old = fixture.links.connection().0;
    assert_eq!(fixture.kicks(), [old]);
    fixture.at(2).await;
    assert_eq!(fixture.kicks(), [old], "a connection is closed once");
    fixture.links.reconnected(7422);
    fixture.at(3).await;
    let fixture = restart(fixture, local).await;
    assert!(
        fixture.kicks().is_empty(),
        "the new connection is on record"
    );
}

#[tokio::test]
async fn a_link_signed_by_an_older_ck_bus_is_reconnected_once() {
    let local = Arc::new(FakeLocalHub::default());
    let fixture = linked_self_hub(local.clone()).await;
    // A ck-bus that keeps no record signed for the connection that is up now.
    fixture.links.reconnected(7422);
    let fixture = restart(fixture, local).await;
    assert_eq!(fixture.kicks(), [fixture.links.connection().0]);
}

#[tokio::test]
async fn a_self_hub_link_follows_its_own_grant_and_retries_a_failed_close() {
    let local = Arc::new(FakeLocalHub::default());
    let fixture = linked_self_hub(local.clone()).await;
    let old = fixture.links.connection().0;
    *local.publish.lock().unwrap() = vec!["ck.b".to_string()];
    fixture.links.kick_failures.store(1, Ordering::SeqCst);
    for second in 601..610 {
        fixture.at(second).await;
    }
    assert_eq!(local.issued.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.kicks(), [old, old], "one failure, one success");
}

#[tokio::test]
async fn a_down_bridge_is_replaced_without_renaming_the_remote() {
    let fixture = Fixture::new();
    *fixture.callosum.bridge_results.lock().unwrap() = [Ok(49152), Ok(49153)].into();
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    let name_before = name(&fixture);
    let generation_before = fixture.area.current().generation;
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(30).await;
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), vec![HUB]);
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");

    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.at(31).await;
    fixture.at(40).await;
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), vec![HUB]);
    assert_eq!(
        fixture.remotes()[0]["urls"],
        json!(["tls://127.0.0.1:49152"])
    );
    fixture.at(41).await;
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), vec![HUB, HUB]);
    assert_eq!(fixture.remotes().len(), 1);
    assert_eq!(
        fixture.remotes()[0]["urls"],
        json!(["tls://127.0.0.1:49153"])
    );
    assert_eq!(name(&fixture), name_before);
    assert!(fixture.area.current().generation > generation_before);

    // A report for the previous port is not evidence that the new bridge is live.
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(42).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connecting");
    *fixture.links.peer.lock().unwrap() = Some(("127.0.0.1".to_string(), 49153));
    fixture.at(43).await;
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
}

#[tokio::test]
async fn a_failed_bridge_open_backs_off_and_publishes_no_remote() {
    let fixture = Fixture::new();
    *fixture.callosum.bridge_results.lock().unwrap() = [Err("bridge refused"); 3].into();
    fixture.area.apply_hub(peer(&[("10.0.0.1", 7422)]));
    let mut seen = Vec::new();
    for second in 0..7 {
        fixture.at(second).await;
        seen.push(fixture.callosum.bridges.lock().unwrap().len());
        assert_eq!(
            fixture.area.current().watch_json().unwrap()["remotes"],
            json!([])
        );
        assert_eq!(fixture.metric("fed.remote_state"), "waiting_bridge");
    }
    assert_eq!(seen, [1, 2, 2, 3, 3, 3, 3]);
    fixture.at(7).await;
    assert_eq!(fixture.callosum.bridges.lock().unwrap().len(), 4);
    assert_eq!(fixture.remotes().len(), 1);
    assert_eq!(
        fixture.remotes()[0]["urls"],
        json!(["tls://127.0.0.1:49152"])
    );
}

#[tokio::test]
async fn a_recovered_bridge_is_kept_after_a_failed_reopen() {
    let fixture = Fixture::new();
    *fixture.callosum.bridge_results.lock().unwrap() =
        [Ok(49152), Err("bridge refused"), Ok(49153)].into();
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    fixture.at(10).await;
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), vec![HUB, HUB]);
    assert_eq!(
        fixture.remotes()[0]["urls"],
        json!(["tls://127.0.0.1:49152"])
    );

    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(11).await;
    fixture.at(30).await;
    assert_eq!(*fixture.callosum.bridges.lock().unwrap(), vec![HUB, HUB]);
    assert_eq!(fixture.metric("fed.remote_state"), "connected_via_bridge");
}

fn name(fixture: &Fixture) -> String {
    fixture.area.current().remotes[0].name.clone()
}

#[tokio::test]
async fn leaf_sign_signs_only_a_nats_nonce_for_the_current_remote() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(peer(&[("10.0.0.1", 7422)]));
    fixture.at(0).await;
    let remote = name(&fixture);

    let answer = fixture.area.sign(&remote, NONCE).await.unwrap();
    let signature = URL_SAFE_NO_PAD
        .decode(answer["signature_b64"].as_str().unwrap())
        .unwrap();
    KeyPair::from_public_key(&fixture.leaf_nkey())
        .unwrap()
        .verify(NONCE.as_bytes(), &signature)
        .expect("the signature is the leaf key's, over the nonce text");
    assert_eq!(
        crate::bootstrap::account_jwt::decode_claims(answer["jwt"].as_str().unwrap()).unwrap()
            ["sub"],
        fixture.leaf_nkey()
    );

    for bad in [
        "abcdefghijklmn",
        "abcdefghijklmn01",
        "abcdefghijklm+0",
        "abcdefghijklm=0",
    ] {
        assert_eq!(
            fixture.area.sign(&remote, bad).await.unwrap_err().code,
            sign_code::INVALID_NONCE,
            "{bad}"
        );
    }
    assert_eq!(
        fixture
            .area
            .sign("hub-0000000000000000", NONCE)
            .await
            .unwrap_err()
            .code,
        sign_code::UNKNOWN_REMOTE
    );
    let signs_before = fixture.vault.calls.lock().unwrap().len();
    fixture.vault.down.store(true, Ordering::SeqCst);
    let refused = fixture.area.sign(&remote, NONCE).await.unwrap_err();
    assert_eq!(refused.code, sign_code::VAULT_UNAVAILABLE);
    assert_eq!(refused.code, "vault unavailable");
    assert_eq!(
        fixture.vault.calls.lock().unwrap().len(),
        signs_before + 1,
        "only the well-formed request reached the vault"
    );
}

#[tokio::test(start_paused = true)]
async fn hub_read_polls_every_minute_only_while_the_watch_is_down() {
    let callosum = Arc::new(FakeCallosum::default());
    let (views, mut received) = mpsc::channel(16);
    tokio::spawn(follow_hub(callosum.clone(), views, Duration::from_secs(60)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(callosum.reads.load(Ordering::SeqCst), 1, "read at once");
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert_eq!(callosum.reads.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(callosum.reads.load(Ordering::SeqCst), 2);

    callosum.watch_up.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(300)).await;
    let reads = callosum.reads.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(
        callosum.reads.load(Ordering::SeqCst),
        reads,
        "no reads while the watch is up"
    );
    let mut notices = VecDeque::new();
    while let Ok(view) = received.try_recv() {
        notices.push_back(view);
    }
    assert!(notices.iter().all(|view| *view == HubView::None));
    assert!(notices.len() >= 3);
}

#[test]
fn only_the_local_servers_wrapper_is_admitted() {
    let reserved = |module_id: &str| Principal::Reserved {
        module_id: module_id.to_string(),
    };
    assert!(admitted(Some(&reserved("nats-server"))));
    assert!(!admitted(Some(&reserved("nats-hub"))));
    assert!(!admitted(Some(&reserved("callosum"))));
    assert!(!admitted(Some(&Principal::Direct)));
    assert!(!admitted(None));
}

#[test]
fn the_watch_is_advertised_as_a_watch() {
    use subc_protocol::manifest::{Concurrency, ProviderRole};
    let manifest = ModuleManifest::builder("ckbus", "0.0.0")
        .provides(vec![ProviderRole::ManagementSurface {
            operations: vec![],
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build();
    let manifest = advertise(manifest);
    assert!(manifest.is_watch_operation("ckbus.leaf_watch"));
    assert!(!manifest.is_watch_operation("ckbus.leaf_sign"));
    assert!(manifest.provides.iter().any(|role| matches!(
        role,
        subc_protocol::manifest::ProviderRole::ManagementSurface { operations, .. }
            if operations.iter().any(|op| op.name == "ckbus.leaf_sign")
    )));
}

/// What a person reads about a bus that itself works.
async fn summary(fixture: &Fixture) -> Option<String> {
    let report = LeafHandler::new(Up, fixture.area.clone(), "ckbus".into())
        .health()
        .await;
    assert_eq!(
        report.status,
        HealthStatus::Ok,
        "the bus works without its hub"
    );
    report.summary
}

const SIGNED_OUT: &str = "Not connected to your main computer. This computer is signed out of CortexKit, so it only reaches computers on the same network. To sign in, run ck account login.";
const PEER_AWAY: &str = "Not connected to your main computer. Projects shared with it don't change here until it can be reached again.";

#[tokio::test]
async fn a_refused_bridge_says_why_until_the_link_is_back() {
    let fixture = Fixture::new();
    fixture.linked(&[]).await;
    assert_eq!(summary(&fixture).await, None);
    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.next_bridges(&[Err("signed_out"), Err("a_later_word"), Err("signed_out")]);
    fixture.at(2).await;
    assert_eq!(fixture.area.hub_status().state, "unreachable");
    assert_eq!(summary(&fixture).await, None, "no bridge was refused yet");

    fixture.at(12).await;
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({
            "hub": {"id": PIN, "generation": "7"}, "linked": false, "state": "unreachable",
            "not_connected": {"reason": "signed_out"},
        })
    );
    assert_eq!(summary(&fixture).await.as_deref(), Some(SIGNED_OUT));
    // A bus that doesn't work is the worse problem.
    let failing = LeafHandler::new(Inner, fixture.area.clone(), "ckbus".into())
        .health()
        .await;
    assert_eq!(failing.status, HealthStatus::Failing);
    assert_eq!(failing.summary, None);

    fixture.at(13).await;
    assert_eq!(summary(&fixture).await.as_deref(), Some(PEER_AWAY));
    fixture.at(15).await;
    assert_eq!(summary(&fixture).await.as_deref(), Some(SIGNED_OUT));

    // The next bridge opens. Until it carries the link, only the account is ruled out.
    fixture.next_bridges(&[Ok(NEW_PORT)]);
    fixture.at(19).await;
    assert_eq!(
        fixture.area.hub_status().to_json()["not_connected"],
        json!({"reason": "peer_away"})
    );
    fixture.links.reconnected(NEW_PORT);
    fixture.links.up.store(true, Ordering::SeqCst);
    fixture.at(20).await;
    assert_eq!(
        fixture.area.hub_status().to_json(),
        json!({"hub": {"id": PIN, "generation": "7"}, "linked": true, "state": "ok"})
    );
    // The next interruption starts without the reason of the last one.
    fixture.links.up.store(false, Ordering::SeqCst);
    fixture.at(21).await;
    assert_eq!(fixture.area.hub_status().state, "unreachable");
    assert_eq!(fixture.area.hub_status().not_connected, None);
    assert_eq!(summary(&fixture).await, None);
}

/// A restarted bus holds no credential from the hub computer, and gets none while that
/// computer can't be reached.
#[tokio::test]
async fn a_restarted_bus_says_why_without_a_credential_and_forgets_it_with_the_hub() {
    let store_dir = tempfile::tempdir().unwrap();
    Store::new(store_dir.path().to_path_buf())
        .write_last_linked_hub(HUB)
        .unwrap();
    let fixture = Fixture::with_store(Arc::new(NoLocalHub), Arc::new(AlwaysQuiet), store_dir);
    *fixture.issuer.failures.lock().unwrap() = 1;
    let refuse = || fixture.next_bridges(&[Err("signed_out")]);
    refuse();
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    assert_eq!(fixture.metric("fed.remote_state"), "waiting_credential");
    assert_eq!(summary(&fixture).await.as_deref(), Some(SIGNED_OUT));

    fixture.area.apply_hub(HubView::None);
    assert_eq!(fixture.area.hub_status().not_connected, None);
    fixture.area.apply_hub(peer(&[]));
    assert_eq!(fixture.area.hub_status().state, "unreachable");
    assert_eq!(fixture.area.hub_status().not_connected, None);

    refuse();
    fixture.at(1).await;
    assert_eq!(summary(&fixture).await.as_deref(), Some(SIGNED_OUT));
    move_to_peer(&fixture);
    assert_eq!(fixture.area.hub_status().not_connected, None);
}

/// Once the hub computer has issued the credential it can be reached, so the bridge is
/// opened at once and not after the wait of the refusals before.
#[tokio::test]
async fn a_new_credential_ends_the_wait_after_refused_bridges() {
    let store_dir = tempfile::tempdir().unwrap();
    Store::new(store_dir.path().to_path_buf())
        .write_last_linked_hub(HUB)
        .unwrap();
    let fixture = Fixture::with_store(Arc::new(NoLocalHub), Arc::new(AlwaysQuiet), store_dir);
    *fixture.issuer.failures.lock().unwrap() = 1;
    fixture.next_bridges(&[Err("signed_out"), Err("signed_out")]);
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    fixture.at(1).await;
    assert_eq!(fixture.bridges(), 2);
    assert_eq!(fixture.remotes().len(), 0);
    fixture.at(3).await;
    assert_eq!(fixture.remotes().len(), 1);
}

/// A first link that is still being set up is nothing a person has lost.
#[tokio::test]
async fn a_first_link_that_is_refused_says_nothing() {
    let fixture = Fixture::new();
    *fixture.issuer.failures.lock().unwrap() = 1;
    fixture.next_bridges(&[Err("signed_out")]);
    fixture.area.apply_hub(peer(&[]));
    fixture.at(0).await;
    assert_eq!(fixture.bridges(), 0, "no bridge before the credential");
    fixture.at(1).await;
    assert_eq!(fixture.bridges(), 1);
    assert_eq!(fixture.area.hub_status().not_connected, None);
    assert_eq!(summary(&fixture).await, None);
}

/// A bus without a trouble of its own.
struct Up;

#[async_trait]
impl ModuleHandler for Up {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        unreachable!()
    }
}

struct Inner;

#[async_trait]
impl ModuleHandler for Inner {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        unreachable!()
    }

    async fn health(&self) -> HealthReport {
        HealthReport {
            status: HealthStatus::Failing,
            detail: Some("Message bus is down.".to_string()),
            metrics: Some(json!({"class": "Unavailable", "cause": "broker-unavailable"})),
            summary: None,
        }
    }
}

#[test]
fn settings_declaration_is_empty_and_valid() {
    let fixture = Fixture::new();
    let handler = LeafHandler::new(Inner, fixture.area.clone(), "ckbus".into());
    let declaration = handler
        .config_declaration()
        .expect("the served handler declares that it has no settings");
    assert_eq!(declaration.schema["title"], "Message bus");
    assert_eq!(declaration.schema["properties"], json!({}));
    subc_client_rs::config::Schema::new(declaration.schema)
        .expect("the settings schema must be valid");
}

#[test]
fn module_page_says_that_there_are_no_settings() {
    let fixture = Fixture::new();
    let handler = LeafHandler::new(Inner, fixture.area.clone(), "ckbus".into());
    let schema = handler
        .config_declaration()
        .expect("the served handler declares its settings")
        .schema;
    let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/module/ckbus.md");
    let page = std::fs::read_to_string(&page)
        .unwrap_or_else(|error| panic!("{}: {error}", page.display()));
    let coverage = subc_config::settings_coverage(&schema, &page).unwrap();
    assert!(
        coverage.missing.is_empty(),
        "settings without a heading on the page: {:?}",
        coverage.missing
    );
    assert!(
        coverage.unknown.is_empty(),
        "headings that name no setting: {:?}",
        coverage.unknown
    );
    assert!(
        page.contains("\n## Settings\n\nThis module has no settings.\n"),
        "the page must say under `## Settings` that there are none"
    );
}

#[tokio::test]
async fn health_gains_fed_entries_and_keeps_everything_else() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(HubView::None);
    let handler = LeafHandler::new(Inner, fixture.area.clone(), "ckbus".into());
    let report = handler.health().await;
    assert_eq!(report.status, HealthStatus::Failing);
    assert_eq!(report.detail.as_deref(), Some("Message bus is down."));
    assert_eq!(
        report.metrics.unwrap(),
        json!({
            "class": "Unavailable",
            "cause": "broker-unavailable",
            "fed.hub_kind": "none",
            "fed.hub_state": "not_set_up",
            "fed.hub_never_linked": true,
            "fed.remote_state": "none",
            "fed.jwt_expires_at_ms": null,
            "fed.leaf_reconnect_pending": null,
        })
    );
}

fn key_reads(vault: &KeyVault, id: &str) -> usize {
    let read = format!("public_key {id}");
    vault
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| **call == read)
        .count()
}

fn without_leaf_key() -> Fixture {
    Fixture::with_vault(
        Arc::new(NoLocalHub),
        Arc::new(AlwaysQuiet),
        tempfile::tempdir().unwrap(),
        Arc::new(KeyVault::default()),
    )
}

/// The seconds up to `last` at which the leaf key was read.
async fn seconds_read(fixture: &Fixture, seconds: std::ops::RangeInclusive<u64>) -> Vec<u64> {
    let mut read = Vec::new();
    for second in seconds {
        let before = key_reads(&fixture.vault, &leaf_id());
        fixture.at(second).await;
        if key_reads(&fixture.vault, &leaf_id()) > before {
            read.push(second);
        }
    }
    read
}

#[tokio::test]
async fn a_refused_leaf_key_is_read_less_often_until_the_hub_choice_changes() {
    let fixture = without_leaf_key();
    fixture.area.apply_hub(peer(&[]));
    assert_eq!(
        seconds_read(&fixture, 0..=1_300).await,
        [0, 5, 15, 35, 75, 155, 315, 635, 1_235]
    );
    fixture.area.apply_hub(HubView::None);
    fixture.at(1_301).await;
    fixture.vault.mint(&leaf_id(), KeyPair::new_user());
    fixture.area.apply_hub(peer(&[]));
    fixture.at(1_302).await;
    assert_eq!(fixture.remotes().len(), 1);
}

#[tokio::test]
async fn a_leaf_key_the_vault_cannot_serve_yet_is_still_read_every_minute() {
    let fixture = without_leaf_key();
    fixture.vault.down.store(true, Ordering::SeqCst);
    fixture.area.apply_hub(peer(&[]));
    assert_eq!(
        seconds_read(&fixture, 0..=250).await,
        [0, 1, 3, 7, 15, 31, 63, 123, 183, 243]
    );
}

#[tokio::test]
async fn a_leaf_key_read_that_succeeds_resets_the_wait_after_a_refusal() {
    let fixture = without_leaf_key();
    fixture.area.apply_hub(peer(&[]));
    assert_eq!(seconds_read(&fixture, 0..=74).await, [0, 5, 15, 35]);
    fixture.vault.mint(&leaf_id(), KeyPair::new_user());
    assert_eq!(seconds_read(&fixture, 75..=134).await, [75]);
    fixture.vault.forget();
    assert_eq!(
        seconds_read(&fixture, 135..=170).await,
        [135, 140, 150, 170]
    );
}
