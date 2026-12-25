//! The leaf area's state and the task that drives it.
//!
//! One task owns every decision: it follows callosum's hub row, makes sure the
//! federation account exists, reads the leaf key, gets and renews the hub's JWT for it,
//! builds the remote, watches whether the link is up (to reopen a failed Callosum relay
//! bridge or reconnect a link whose permissions are out of date), and publishes
//! `{generation, remotes}` to every `ckbus.leaf_watch`. `ckbus.leaf_sign` only reads the
//! published remote and the current JWT, so a signature never waits on that task.
//!
//! The hub applies the permissions a leaf connection presented when it connected, and
//! keeps them until that connection ends. So the area remembers which credential the live
//! connection was signed with, asks the hub from time to time whether its grant changed,
//! and reconnects the leaf once when the two differ. A renewal that only extends the
//! credential's life leaves the connection alone until shortly before the hub would close
//! it for expiry.
//!
//! The modules' own hub connections go to the local server and stay open when this link
//! moves to another hub. So their credentials of the old hub end in the same step that
//! learns of the new one, and their connections are closed before the new remote is
//! published. That closing can fail or be slow; the change of hub doesn't wait for more
//! than `credential_close_wait` and goes on either way.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_bus_naming::federation::HubName;
use serde_json::{json, Map, Value};
use subc_control::HubUnreachableReason;
use subc_uptime::suspend_inclusive_now;
use tokio::{
    sync::{mpsc, watch, Notify},
    time::Instant,
};

use super::{
    credential::{Backoff, LeafCredential, LeafKey},
    hub::{parse_hub_body, HubView},
    remote::Remote,
    seams::{
        Callosum, FederationAccounts, LeafLinks, LocalHub, LocalHubIdentity, OutboundQuiet,
        PeerIssuer,
    },
    sign_code,
};
use crate::{
    bootstrap::{plane::LeafLink, store::Store},
    credentials::{refusal::KeyFailure, roots::RootCredential, vault::VaultSigning},
    issuance::{hub_unavailable_reason, HubChange, HubCredentials, HubReference, HubStatus},
};

const INBOX_DRAIN_LIMIT: Duration = Duration::from_secs(120);

/// The longest wait before the hub computer is tried again. Computers come back from being
/// offline all day long, and their messages wait for this.
const HUB_RETRY_LIMIT: Duration = Duration::from_secs(30);
/// Callosum's code for a bridge to a computer that it has no connection with. It answers
/// that at once, without a try over the network.
const NO_CONNECTION: &str = "fed_bridge_unsupported";
/// How often to ask again meanwhile. Nothing reports that the connection is back, so the
/// answer to this question is the sign.
const CONNECTION_POLL: Duration = Duration::from_secs(5);

/// How often things happen. Production uses `Timing::default()`; tests shorten it.
#[derive(Debug, Clone)]
pub struct Timing {
    /// `callosum.hub_read` cadence while the watch is down, and the longest wait
    /// between attempts to reopen the watch.
    pub hub_read_period: Duration,
    /// How often the leaf key's public half is re-read, to notice an operator rotation.
    pub key_poll: Duration,
    /// How often the local server's leaf report is read.
    pub link_poll: Duration,
    /// The grace before replacing a bridge with no live link (10 s by default), enough
    /// for a TLS handshake, the engine's 5 s signature wait, and the server's reconnect.
    pub round_per_url: Duration,
    /// How long the outbound side must be idle before a deliberate reconnect.
    pub quiet_window: Duration,
    /// The latest a deliberate reconnect waits for a quiet moment.
    pub kick_cap: Duration,
    /// How often a connected leaf asks the hub whether its grant changed.
    pub grant_check_period: Duration,
    /// How long before the live connection's JWT expires the leaf reconnects with the
    /// renewed one. The hub closes an expired connection; through a relay bridge, which
    /// carries one connection only, coming back would then take the bridge grace.
    pub expiry_margin: Duration,
    /// The driving task's idle wake-up.
    pub tick: Duration,
    /// The bound on one `credential.sign`, inside the wrapper's 4 s bound on
    /// `ckbus.leaf_sign`, so the wrapper always gets this module's reason.
    pub sign_timeout: Duration,
    /// The longest the leaf waits for the old hub's module connections to be closed.
    pub credential_close_wait: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            hub_read_period: Duration::from_secs(60),
            key_poll: Duration::from_secs(60),
            link_poll: Duration::from_secs(5),
            round_per_url: Duration::from_secs(10),
            quiet_window: Duration::from_secs(2),
            kick_cap: Duration::from_secs(3600),
            grant_check_period: Duration::from_secs(600),
            expiry_margin: Duration::from_secs(300),
            tick: Duration::from_secs(1),
            sign_timeout: Duration::from_millis(3_500),
            credential_close_wait: Duration::from_secs(3),
        }
    }
}

/// Everything outside the area.
pub struct LeafDeps {
    pub callosum: Arc<dyn Callosum>,
    pub issuer: Arc<dyn PeerIssuer>,
    pub local_hub: Arc<dyn LocalHub>,
    pub hub_credentials: Arc<dyn HubCredentials>,
    pub vault: Arc<dyn VaultSigning>,
    pub links: Arc<dyn LeafLinks>,
    pub quiet: Arc<dyn OutboundQuiet>,
    pub accounts: Arc<dyn FederationAccounts>,
    pub store: Store,
}

/// What `ckbus.leaf_watch` sends: the engine's `state` without its `v` and `type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafState {
    pub generation: u64,
    pub remotes: Vec<Remote>,
    decided: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboxRoute {
    pub(crate) hub: HubName,
    pub(crate) purge_streams: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct InboxDrain {
    pub(crate) hub: HubName,
    deadline: Instant,
    // Each drain owns its acknowledgement, so a late reply cannot end a later drain.
    drained: Arc<AtomicBool>,
}

impl LeafState {
    pub fn watch_json(&self) -> Option<Value> {
        self.decided.then(|| self.to_json())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "generation": self.generation,
            "remotes": self.remotes.iter().map(Remote::to_json).collect::<Vec<_>>(),
        })
    }
}

/// Why `ckbus.leaf_sign` produced no signature. The code is the short reason the
/// wrapper passes to the engine, which logs "leaf signer via ck-bus: <code>".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignRefusal {
    pub code: &'static str,
    pub message: String,
}

impl SignRefusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// A deliberate reconnect waiting for a quiet moment.
#[derive(Debug, Clone, Copy)]
struct KickPlan {
    deadline: Instant,
}

/// One leaf connection on one run of the local server: its server id and connection id.
/// A reconnect or a server restart gives a new pair.
type LinkId = (String, u64);

fn link_id(link: &LeafLink) -> LinkId {
    (link.server_id.clone(), link.id)
}

/// The credential the last leaf connect was signed with. It is kept on disk because the
/// connection outlives a ck-bus restart.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SignedConnect {
    key_id: String,
    grant_digest: String,
    expires_at: i64,
    /// `expires_at` as time since the computer started, which setting the clock doesn't
    /// change. Older versions wrote none. The record holds only for a connection of the
    /// same run of the local server, so it never outlives a restart of the computer.
    expires_at_uptime: Option<Duration>,
    /// The connection it opened, once a leaf report has shown it. A live connection with
    /// another id was signed by some other ck-bus (an older version, for example), so
    /// this record says nothing about it.
    link: Option<LinkId>,
}

impl SignedConnect {
    fn to_json(&self) -> Value {
        json!({
            "key_id": self.key_id,
            "grant_digest": self.grant_digest,
            "expires_at": self.expires_at,
            "expires_at_uptime_s": self.expires_at_uptime.map(|at| at.as_secs()),
            "link": self.link.as_ref().map(|(server_id, id)| json!({
                "server_id": server_id,
                "id": id,
            })),
        })
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let text = |name: &str| {
            value[name]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{name} is missing or not a string"))
        };
        let link = match &value["link"] {
            Value::Null => None,
            link => Some(
                link["server_id"]
                    .as_str()
                    .map(str::to_owned)
                    .zip(link["id"].as_u64())
                    .ok_or("link names no connection")?,
            ),
        };
        Ok(Self {
            key_id: text("key_id")?,
            grant_digest: text("grant_digest")?,
            expires_at: value["expires_at"]
                .as_i64()
                .ok_or("expires_at is missing or not a number")?,
            expires_at_uptime: value["expires_at_uptime_s"]
                .as_u64()
                .map(Duration::from_secs),
            link,
        })
    }
}

const EXPIRING: &str = "expiring";

/// What the area knows about the link from the local server's leaf report.
#[derive(Debug, Default)]
struct LinkTrack {
    next_poll: Option<Instant>,
    /// The last report: `None` before the first one or after a read that failed.
    connected: Option<bool>,
    links: Vec<LeafLink>,
    bridge_down_since: Option<Instant>,
    read_failure_logged: bool,
}

impl LinkTrack {
    fn reaches_loopback(&self, port: u16) -> bool {
        self.connected == Some(true)
            && self
                .links
                .iter()
                .any(|link| link.ip == "127.0.0.1" && link.port == port)
    }
}

#[derive(Debug, Default)]
struct Retry {
    at: Option<Instant>,
    backoff: Backoff,
}

impl Retry {
    fn due(&self, now: Instant) -> bool {
        self.at.is_none_or(|at| now >= at)
    }

    fn failed(&mut self, now: Instant) {
        self.at = Some(now + self.backoff.failed());
    }

    fn failed_within(&mut self, now: Instant, longest: Duration) {
        self.at = Some(now + self.backoff.failed().min(longest));
    }

    /// A failure that may be the vault refusing a key.
    fn failed_key(&mut self, now: Instant, error: &KeyFailure) {
        self.at = Some(now + self.backoff.failed_key(error.refused));
    }

    fn succeeded(&mut self) {
        self.at = None;
        self.backoff.reset();
    }
}

/// A change of hub for which the modules' credentials have ended, until the leaf has
/// linked to the new hub.
struct EndedCredentials {
    change: HubChange,
    /// Whether closing their connections was already tried.
    closed: bool,
}

struct Inner {
    hub: HubView,
    hub_known: bool,
    moving: bool,
    last_linked_hub: Option<String>,
    /// The hub id at that link, while this process has seen one. Together with
    /// `last_linked_hub` it names the hub that the modules' credentials are for, because
    /// none is issued without a link.
    linked_hub_id: Option<String>,
    ended_credentials: Option<EndedCredentials>,
    /// Set when the stored last-linked hub couldn't be read. This computer may then
    /// have linked before, so a missing link is never read as "not set up yet" on
    /// that evidence alone.
    link_history_unreadable: bool,
    linked_hub_write: Option<Retry>,
    account: Option<String>,
    account_retry: Retry,
    local: Option<LocalHubIdentity>,
    local_next_read: Option<Instant>,
    local_backoff: Backoff,
    local_failure: Option<String>,
    key: Option<LeafKey>,
    key_next_poll: Option<Instant>,
    key_backoff: Backoff,
    credential: Option<LeafCredential>,
    credential_pin: Option<String>,
    renew_due: Option<Instant>,
    issue_retry: Retry,
    /// The digest the hub reported when its grant differed from the current JWT's: a new
    /// JWT is due now rather than at half its life.
    reissue: Option<String>,
    /// A reported digest that a new JWT did not match. The same report does not ask for
    /// another one.
    unmatched_grant: Option<String>,
    grant_check: Retry,
    grant_check_failure: Option<String>,
    bridge: Option<u16>,
    /// Whether the link was up on this bridge.
    bridge_linked: bool,
    bridge_retry: Retry,
    /// Why callosum last opened no bridge, until the link is up.
    bridge_refused: Option<HubUnreachableReason>,
    /// Why the last bridge couldn't be opened, which is logged once.
    bridge_failure: Option<String>,
    link: LinkTrack,
    /// The live connection the last usable leaf report showed.
    seen_link: Option<LinkId>,
    signed: Option<SignedConnect>,
    signed_on_disk: Option<Value>,
    /// Counts signed connects, so a leaf report taken around one is not matched to it.
    signs: u64,
    kick: Option<KickPlan>,
    reconnect_retry: Retry,
    /// The last connection closed on purpose, which is never closed twice.
    kicked: Option<LinkId>,
    remote_state: &'static str,
}

impl Inner {
    fn new(
        last_linked_hub: Option<String>,
        link_history_unreadable: bool,
        signed: Option<SignedConnect>,
    ) -> Self {
        Self {
            hub: HubView::None,
            hub_known: false,
            moving: false,
            last_linked_hub,
            linked_hub_id: None,
            ended_credentials: None,
            link_history_unreadable,
            linked_hub_write: None,
            account: None,
            account_retry: Retry::default(),
            local: None,
            local_next_read: None,
            local_backoff: Backoff::default(),
            local_failure: None,
            key: None,
            key_next_poll: None,
            key_backoff: Backoff::default(),
            credential: None,
            credential_pin: None,
            renew_due: None,
            issue_retry: Retry::default(),
            reissue: None,
            unmatched_grant: None,
            grant_check: Retry::default(),
            grant_check_failure: None,
            bridge: None,
            bridge_linked: false,
            bridge_retry: Retry::default(),
            bridge_refused: None,
            bridge_failure: None,
            link: LinkTrack::default(),
            seen_link: None,
            signed,
            signed_on_disk: None,
            signs: 0,
            kick: None,
            reconnect_retry: Retry::default(),
            kicked: None,
            remote_state: "none",
        }
    }

    fn has_hub_link(&self) -> bool {
        self.link.connected == Some(true)
            && matches!(self.remote_state, "connected" | "connected_via_bridge")
    }

    fn hub_state(&self) -> &'static str {
        if self.moving {
            hub_unavailable_reason::MOVING
        } else if self.has_hub_link() {
            "ok"
        } else if self.hub_known
            && (self.hub == HubView::None
                || (self.hub.is_selected()
                    && !self.hub.fingerprint().is_some_and(|fingerprint| {
                        self.last_linked_hub.as_deref() == Some(fingerprint)
                    })))
        {
            hub_unavailable_reason::NOT_SET_UP
        } else if !self.hub_known && self.never_linked() {
            // Callosum hasn't answered yet; during a first install it may not even be
            // installed. A computer that has never linked to any hub has no link that
            // could have stopped working, so this is setup, not an outage.
            hub_unavailable_reason::NOT_SET_UP
        } else {
            // An established link is down, or Callosum stopped answering after a link.
            hub_unavailable_reason::UNREACHABLE
        }
    }

    /// Why the hub can't be reached. Only for a hub this computer was linked to before: a
    /// first link or a move that is still being set up isn't a connection that was lost.
    fn not_connected(&self) -> Option<HubUnreachableReason> {
        self.bridge_refused
            .filter(|_| self.hub_state() == hub_unavailable_reason::UNREACHABLE)
    }

    fn never_linked(&self) -> bool {
        self.last_linked_hub.is_none() && !self.link_history_unreadable
    }

    fn forget_grant(&mut self) {
        self.reissue = None;
        self.unmatched_grant = None;
        self.grant_check = Retry::default();
        self.grant_check_failure = None;
    }

    /// The live connection at the port the current remote dials. A connection still up on
    /// an earlier bridge port is replaced when the engine applies the new one.
    fn live_link(&self) -> Option<&LeafLink> {
        let port = self
            .bridge
            .or_else(|| self.local.as_ref().map(|hub| hub.leaf_port))?;
        if self.link.connected != Some(true) {
            return None;
        }
        self.link
            .links
            .iter()
            .find(|link| link.ip == "127.0.0.1" && link.port == port)
    }

    /// Ties the live connection to the credential it was signed with. `signs_before` is
    /// the sign count from before the report was requested: a connect signed since then
    /// may or may not be the connection the report shows.
    fn match_live_link(&mut self, signs_before: u64) {
        if self.signs != signs_before {
            return;
        }
        let Some(link) = self.live_link().map(link_id) else {
            return;
        };
        if self.seen_link.as_ref() != Some(&link) {
            // The hub may have been upgraded while the leaf was away from it.
            self.grant_check = Retry::default();
            self.seen_link = Some(link.clone());
        }
        if let Some(signed) = &mut self.signed {
            if signed.link.get_or_insert_with(|| link.clone()) != &link {
                self.signed = None;
            }
        }
    }

    /// Why the live connection has to be replaced, if it has to. `None` also when no
    /// connection is up: the next connect presents the current JWT anyway.
    fn reconnect_reason(&self, uptime: Duration, expiry_margin: Duration) -> Option<&'static str> {
        let credential = self.credential.as_ref()?;
        let link = self.live_link()?;
        let Some(signed) = &self.signed else {
            return Some("unknown_credential");
        };
        if signed.link != Some(link_id(link)) {
            return None;
        }
        if signed.key_id != credential.key_id {
            return Some("key_changed");
        }
        if signed.grant_digest != credential.grant_digest {
            return Some("grant_changed");
        }
        let (newer, soon) = match signed.expires_at_uptime {
            Some(expires) => (
                credential.expires_at_uptime() > expires,
                expires.saturating_sub(expiry_margin) <= uptime,
            ),
            None => {
                let margin = i64::try_from(expiry_margin.as_secs()).unwrap_or(i64::MAX);
                (
                    credential.expires_at > signed.expires_at,
                    signed.expires_at.saturating_sub(margin) <= unix_secs(),
                )
            }
        };
        (newer && soon).then_some(EXPIRING)
    }

    /// Forgets everything tied to the previous hub computer. What the live connection was
    /// signed with stays: it names a connection, not a hub.
    fn leave_hub(&mut self) {
        // A key the vault refused under the last hub choice is asked for again at once.
        self.account_retry = Retry::default();
        self.key_backoff.reset();
        if self.key.is_none() {
            self.key_next_poll = None;
        }
        self.local = None;
        self.local_next_read = None;
        self.local_backoff.reset();
        self.local_failure = None;
        self.credential = None;
        self.credential_pin = None;
        self.renew_due = None;
        self.issue_retry = Retry::default();
        self.forget_grant();
        self.bridge = None;
        self.bridge_retry = Retry::default();
        self.bridge_refused = None;
        self.bridge_failure = None;
        self.link = LinkTrack::default();
        self.kick = None;
        self.reconnect_retry = Retry::default();
    }
}

pub struct LeafArea {
    deps: LeafDeps,
    timing: Timing,
    leaf_key_id: String,
    inner: Mutex<Inner>,
    published: watch::Sender<LeafState>,
    inbox_route: watch::Sender<Option<InboxRoute>>,
    inbox_drain: watch::Sender<Option<InboxDrain>>,
    /// Whether the link to the hub is up.
    linked: watch::Sender<bool>,
    /// Wakes the driving task early, for example when a signature shows the key moved.
    wake: Notify,
    /// The time since the computer started, sleep included. Unlike the clock, nobody sets
    /// it.
    uptime: Box<dyn Fn() -> Duration + Send + Sync>,
}

impl LeafArea {
    pub fn new(deps: LeafDeps, timing: Timing) -> Arc<Self> {
        Self::with_uptime(deps, timing, suspend_inclusive_now)
    }

    pub(crate) fn with_uptime(
        deps: LeafDeps,
        timing: Timing,
        uptime: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Arc<Self> {
        let leaf_key_id = RootCredential::BusLeaf
            .credential_id()
            .expect("the naming crate accepts the bus-leaf provider token");
        let (published, _) = watch::channel(LeafState {
            generation: unix_ms(),
            remotes: Vec::new(),
            decided: false,
        });
        let (last_linked_hub, link_history_unreadable) = match deps.store.read_last_linked_hub() {
            Ok(fingerprint) => (fingerprint, false),
            Err(error) => {
                log_event(
                    "ckbus.federation.linked_hub_read_failed",
                    json!({"error": error}),
                );
                (None, true)
            }
        };
        let signed = deps
            .store
            .read_leaf_connection()
            .and_then(|value| value.as_ref().map(SignedConnect::from_json).transpose())
            .unwrap_or_else(|error| {
                log_event(
                    "ckbus.federation.leaf_connection_unreadable",
                    json!({
                        "error": error,
                        "residual": "a leaf link that is already up is reconnected once",
                    }),
                );
                None
            });
        Arc::new(Self {
            deps,
            timing,
            leaf_key_id,
            inner: Mutex::new(Inner::new(last_linked_hub, link_history_unreadable, signed)),
            published,
            inbox_route: watch::channel(None).0,
            inbox_drain: watch::channel(None).0,
            linked: watch::channel(false).0,
            wake: Notify::new(),
            uptime: Box::new(uptime),
        })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        // Every update leaves the state consistent, so a poisoned lock is still usable.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The published state now and after each change, for `ckbus.leaf_watch`.
    pub fn subscribe(&self) -> watch::Receiver<LeafState> {
        self.published.subscribe()
    }

    pub fn current(&self) -> LeafState {
        self.published.borrow().clone()
    }

    pub(crate) fn subscribe_inbox(&self) -> watch::Receiver<Option<InboxRoute>> {
        self.inbox_route.subscribe()
    }

    pub(crate) fn subscribe_drain(&self) -> watch::Receiver<Option<InboxDrain>> {
        self.inbox_drain.subscribe()
    }

    pub(crate) fn subscribe_link(&self) -> watch::Receiver<bool> {
        self.linked.subscribe()
    }

    pub(crate) fn report_inbox_drained(&self, drain: &InboxDrain) {
        drain.drained.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }

    pub fn hub_status(&self) -> HubStatus {
        let inner = self.inner();
        let state = inner.hub_state();
        let hub = (|| {
            // Until the old remote is retired it is not pinned to the selected hub.
            if self.inbox_drain.borrow().is_some() {
                return None;
            }
            let generation = inner.hub.generation()?;
            let pin = match &inner.hub {
                HubView::Peer { spki_sha256, .. } => spki_sha256.as_str(),
                HubView::SelfHub { .. } => &inner.local.as_ref()?.spki_sha256,
                _ => return None,
            };
            let published = self.published.borrow();
            let remote = published
                .remotes
                .first()
                .filter(|remote| remote.pin.sha256_hex == pin)?;
            Some(HubReference {
                id: remote.pin.sha256_hex.clone(),
                generation: generation.to_owned(),
            })
        })();
        HubStatus {
            hub,
            linked: state == "ok",
            state,
            not_connected: inner.not_connected(),
        }
    }

    /// What health tells a person while the hub can't be reached. Callosum doesn't tell
    /// ck-bus the names of the computers.
    pub fn health_summary(&self) -> Option<String> {
        let reason = self.inner().not_connected()?;
        Some(reason.sentence(None))
    }

    /// The `fed.` entries health carries. They never change the module's status: the
    /// local bus works without a hub.
    pub fn health_metrics(&self) -> Map<String, Value> {
        let inner = self.inner();
        let mut metrics = Map::new();
        metrics.insert("fed.hub_kind".into(), json!(inner.hub.kind()));
        metrics.insert("fed.hub_state".into(), json!(inner.hub_state()));
        metrics.insert("fed.hub_never_linked".into(), json!(inner.never_linked()));
        metrics.insert("fed.remote_state".into(), json!(inner.remote_state));
        metrics.insert(
            "fed.jwt_expires_at_ms".into(),
            json!(inner
                .credential
                .as_ref()
                .map(|credential| credential.expires_at.saturating_mul(1000))),
        );
        metrics.insert(
            "fed.leaf_reconnect_pending".into(),
            json!(inner.reconnect_reason((self.uptime)(), self.timing.expiry_margin)),
        );
        metrics
    }

    /// Starts the hub follower and the driving task.
    pub fn spawn(self: &Arc<Self>) {
        let (notices, hub_views) = mpsc::channel(16);
        tokio::spawn(follow_hub(
            self.deps.callosum.clone(),
            notices,
            self.timing.hub_read_period,
        ));
        tokio::spawn(self.clone().run(hub_views));
    }

    async fn run(self: Arc<Self>, mut hub_views: mpsc::Receiver<HubView>) {
        loop {
            self.step(Instant::now()).await;
            let now = Instant::now();
            let mut sleep = self
                .timing
                .tick
                .min(crate::credentials::renewal::WALL_CLOCK_RECHECK);
            if let Some(hint) = self.inner().renew_due.filter(|hint| *hint > now) {
                sleep = sleep.min(hint - now);
            }
            if let Some(drain) = self.inbox_drain.borrow().as_ref() {
                sleep = sleep.min(drain.deadline.saturating_duration_since(now));
            }
            tokio::select! {
                view = hub_views.recv() => match view {
                    Some(view) => self.apply_hub(view),
                    None => return,
                },
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(sleep) => {}
            }
        }
    }

    /// A move keeps a live old remote until hand-off has drained its inbox. A notice
    /// for the same computer (such as an address update) does not start a move.
    pub fn apply_hub(&self, view: HubView) {
        let mut inner = self.inner();
        inner.hub_known = true;
        if inner.hub == view {
            return;
        }
        if inner.hub.kind() != view.kind() || inner.hub.fingerprint() != view.fingerprint() {
            let moving = inner.hub.is_selected() && view.is_selected();
            inner.moving = moving;
            if !moving {
                self.inbox_drain
                    .send_if_modified(|drain| drain.take().is_some());
                inner.leave_hub();
            } else if self.inbox_drain.borrow().is_none() {
                let old_hub = self
                    .inbox_route
                    .borrow()
                    .as_ref()
                    .map(|route| route.hub.clone());
                if let Some(hub) = old_hub.filter(|_| inner.has_hub_link()) {
                    // Check the old link again before waiting: it may have dropped
                    // since the last periodic report.
                    inner.link.next_poll = None;
                    self.inbox_drain.send_replace(Some(InboxDrain {
                        hub,
                        deadline: Instant::now() + INBOX_DRAIN_LIMIT,
                        drained: Arc::new(AtomicBool::new(false)),
                    }));
                } else {
                    inner.leave_hub();
                    log_inbox_drain("old hub down");
                }
            }
        }
        // Something about the hub changed, a new address for example, so a bridge that
        // couldn't be opened before may open now.
        inner.bridge_retry = Retry::default();
        log_event(
            "ckbus.federation.hub",
            match &view {
                HubView::Refused { reason } => json!({ "kind": "refused", "reason": reason }),
                HubView::Hosted => json!({
                    "kind": "hosted",
                    "residual": "this build does not dial the hosted hub; no remote",
                }),
                other => json!({ "kind": other.kind(), "fingerprint": other.fingerprint() }),
            },
        );
        if let Some(computer) = view.fingerprint() {
            let hub_id = match &view {
                HubView::Peer { spki_sha256, .. } => Some(spki_sha256.as_str()),
                _ => None,
            };
            self.end_other_credentials(&mut inner, computer, hub_id);
        }
        inner.hub = view;
    }

    /// Ends the modules' hub credentials if the hub on `computer`, with the id `hub_id` if
    /// that is known, is not the one they were issued under. Called under the lock that
    /// `hub_status` takes, so no request can read the old hub after they ended.
    ///
    /// Having no hub at all ends nothing: the leaf then reaches none, and the same hub may
    /// come back. The credentials end when a different one is named.
    fn end_other_credentials(&self, inner: &mut Inner, computer: &str, hub_id: Option<&str>) {
        if let Some(ended) = inner
            .ended_credentials
            .as_mut()
            .filter(|ended| ended.change.new_computer.as_deref() == Some(computer))
        {
            if hub_id.is_some() {
                ended.change.new_hub = hub_id.map(str::to_owned);
            }
            return;
        }
        let same_computer = inner
            .last_linked_hub
            .as_deref()
            .is_none_or(|last| last == computer);
        // The hub's certificate has another key, so its id changed on the same computer.
        let new_id = hub_id
            .zip(inner.linked_hub_id.as_deref())
            .is_some_and(|(id, linked)| id != linked);
        if same_computer && !new_id {
            return;
        }
        if same_computer {
            // The link up now is to the old id; it says nothing about the new one.
            inner.moving = true;
        }
        self.deps.hub_credentials.end(hub_id);
        inner.ended_credentials = Some(EndedCredentials {
            change: HubChange {
                old_computer: inner.last_linked_hub.clone(),
                old_hub: inner.linked_hub_id.clone(),
                new_computer: Some(computer.to_owned()),
                new_hub: hub_id.map(str::to_owned),
            },
            closed: false,
        });
    }

    /// Closes the connections of the credentials that ended with a change of hub. With
    /// `again`, also when that was tried before: a connect that was signed just before the
    /// credentials ended can have opened since.
    async fn close_ended_credentials(&self, again: bool) {
        let mut change = {
            let mut inner = self.inner();
            let Some(ended) = inner
                .ended_credentials
                .as_mut()
                .filter(|ended| again || !ended.closed)
            else {
                return;
            };
            ended.closed = true;
            ended.change.clone()
        };
        let credentials = self.deps.hub_credentials.clone();
        let local_hub = self.deps.local_hub.clone();
        let own_hub = matches!(self.inner().hub, HubView::SelfHub { .. });
        // A task of its own, so it finishes even if the leaf stops waiting for it.
        let closing = tokio::spawn(async move {
            if change.new_hub.is_none() && own_hub {
                change.new_hub = local_hub.identity().await.ok().map(|hub| hub.spki_sha256);
            }
            credentials.close(change).await;
        });
        let outcome = match tokio::time::timeout(self.timing.credential_close_wait, closing).await {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!(
                "still closing after {:?}",
                self.timing.credential_close_wait
            ),
        };
        log_event(
            "ckbus.federation.hub_credentials_close_unfinished",
            json!({ "level": "WARN", "reason": outcome }),
        );
    }

    /// Returns true while the old remote must stay published for the mover.
    async fn draining_inbox(&self, now: Instant) -> bool {
        let Some(drain) = self.inbox_drain.borrow().clone() else {
            return false;
        };
        let end = if drain.drained.load(Ordering::Relaxed) {
            "drained"
        } else if now >= drain.deadline {
            "timed out"
        } else {
            let account = self
                .inner()
                .account
                .clone()
                .expect("an old remote has an account");
            if tokio::time::timeout_at(drain.deadline, self.poll_link(now, &account))
                .await
                .is_err()
            {
                "timed out"
            } else {
                let inner = self.inner();
                // A failed report does not tell us whether the old link went down.
                let old_port = inner
                    .bridge
                    .or_else(|| inner.local.as_ref().map(|hub| hub.leaf_port));
                let down = inner.link.connected.is_some_and(|connected| {
                    !connected || old_port.is_some_and(|port| !inner.link.reaches_loopback(port))
                });
                if !down {
                    return true;
                }
                "old hub down"
            }
        };
        let mut inner = self.inner();
        self.inbox_drain.send_replace(None);
        inner.leave_hub();
        log_inbox_drain(end);
        false
    }

    /// One pass over everything due at `now`.
    pub async fn step(&self, now: Instant) {
        self.close_ended_credentials(false).await;
        self.advance(now).await;
        let linked = self.inner().has_hub_link();
        self.linked.send_if_modified(|was| {
            let changed = *was != linked;
            *was = linked;
            changed
        });
        self.save_linked_hub(now);
    }

    async fn advance(&self, now: Instant) {
        if self.draining_inbox(now).await {
            return;
        }
        let hub = {
            let inner = self.inner();
            if !inner.hub_known {
                return;
            }
            inner.hub.clone()
        };
        let state = match hub {
            HubView::None => "none",
            HubView::Hosted => "hosted_unsupported",
            HubView::Refused { .. } => "refused",
            _ => "",
        };
        if !state.is_empty() {
            return self.settle(state, true);
        }
        let Some(account) = self.ensure_account(now).await else {
            return self.settle("waiting_account", false);
        };
        let local = match &hub {
            HubView::SelfHub { .. } => match self.ensure_local(now).await {
                Some(local) => Some(local),
                None => return self.settle("self_hub_unavailable", false),
            },
            _ => None,
        };
        let Some(key) = self.ensure_key(now).await else {
            return self.settle("waiting_leaf_key", false);
        };
        let pin = match (&hub, &local) {
            (HubView::Peer { spki_sha256, .. }, _) => spki_sha256,
            (HubView::SelfHub { .. }, Some(local)) => &local.spki_sha256,
            _ => return,
        };
        if !self.ensure_credential(now, &hub, &key, pin).await {
            // The credential comes from the hub computer, so without a way there it fails
            // first, and that failure can't say why. A refused bridge does. After a restart
            // this computer holds no credential and would otherwise never learn the reason.
            if let HubView::Peer { fingerprint, .. } = &hub {
                let linked_before =
                    self.inner().last_linked_hub.as_deref() == Some(fingerprint.as_str());
                if linked_before {
                    self.ensure_bridge(now, fingerprint, false).await;
                }
            }
            return self.settle("waiting_credential", false);
        }
        let polled = self.poll_link(now, &account).await;
        if let HubView::Peer { fingerprint, .. } = &hub {
            self.ensure_bridge(now, fingerprint, polled).await;
        }
        self.check_grant(now, &hub).await;
        if polled {
            self.reconnect_if_due(now, &hub).await;
        }
        let bridge = self.inner().bridge;
        let remote = match (&hub, &local) {
            (HubView::Peer { spki_sha256, .. }, _) => bridge.map(|port| {
                Remote::spki(
                    &account,
                    vec![format!("tls://127.0.0.1:{port}")],
                    spki_sha256,
                )
            }),
            (HubView::SelfHub { .. }, Some(local)) => Some(Remote::spki(
                &account,
                vec![format!("tls://127.0.0.1:{}", local.leaf_port)],
                &local.spki_sha256,
            )),
            _ => None,
        };
        let remotes: Vec<_> = remote.into_iter().collect();
        // The report precedes publication. A link seen on this pass cannot confirm
        // a new remote until the server has been told to use it.
        let already_published = self.published.borrow().remotes == remotes;
        if !already_published && !remotes.is_empty() {
            self.close_ended_credentials(true).await;
        }
        self.publish(remotes);
        let mut inner = self.inner();
        inner.remote_state = match (&hub, bridge) {
            (HubView::Peer { .. }, None) => "waiting_bridge",
            (HubView::Peer { .. }, Some(port)) if inner.link.reaches_loopback(port) => {
                "connected_via_bridge"
            }
            (HubView::SelfHub { .. }, _)
                if local
                    .as_ref()
                    .is_some_and(|hub| inner.link.reaches_loopback(hub.leaf_port)) =>
            {
                "connected"
            }
            _ => "connecting",
        };
        if inner.moving {
            if !already_published {
                inner.link.next_poll = None;
            } else if inner.has_hub_link() {
                inner.moving = false;
            }
        }
        if !inner.moving && inner.has_hub_link() {
            // Callosum names the hub computer before it can serve TLS. Its fingerprint
            // identifies the same hub across address and certificate changes.
            if let Some(fingerprint) = hub.fingerprint() {
                inner.linked_hub_id = Some(pin.to_owned());
                inner.ended_credentials = None;
                if inner.last_linked_hub.as_deref() != Some(fingerprint) {
                    inner.last_linked_hub = Some(fingerprint.to_owned());
                    inner.linked_hub_write = Some(Retry::default());
                }
            }
        }
    }

    fn save_linked_hub(&self, now: Instant) {
        let fingerprint = {
            let inner = self.inner();
            if !inner
                .linked_hub_write
                .as_ref()
                .is_some_and(|retry| retry.due(now))
            {
                return;
            }
            inner
                .last_linked_hub
                .clone()
                .expect("a pending write has a fingerprint")
        };
        match self.deps.store.write_last_linked_hub(&fingerprint) {
            Ok(()) => self.inner().linked_hub_write = None,
            Err(error) => {
                log_event(
                    "ckbus.federation.linked_hub_write_failed",
                    json!({"error": error.to_string()}),
                );
                if let Some(retry) = self.inner().linked_hub_write.as_mut() {
                    retry.failed(now);
                }
            }
        }
    }

    /// Once the first decision has been published, a later loss of credentials still
    /// withdraws the old remote. Before that, leave the engine's running link alone.
    fn settle(&self, remote_state: &'static str, complete: bool) {
        self.inner().remote_state = remote_state;
        if complete || self.published.borrow().decided {
            self.publish(Vec::new());
        }
    }

    fn publish(&self, remotes: Vec<Remote>) {
        let route = remotes.first().and_then(|remote| {
            let hub = HubName::from_key_pin(&remote.pin.sha256_hex).ok()?;
            let purge_streams = self.inner().credential.as_ref()?.purge_streams.clone();
            Some(InboxRoute { hub, purge_streams })
        });
        self.inbox_route.send_if_modified(|old| {
            if *old == route {
                return false;
            }
            *old = route;
            true
        });
        self.published.send_if_modified(|state| {
            if state.decided && state.remotes == remotes {
                return false;
            }
            // The engine ignores a state at or below the generation it holds, and it
            // outlives a ck-bus restart. By the clock, a restarted ck-bus is ahead of its
            // predecessor; if the clock was set back meanwhile, ck-nats-server gives the
            // engine larger numbers.
            state.generation = (state.generation + 1).max(unix_ms());
            state.remotes = remotes;
            state.decided = true;
            log_event(
                "ckbus.federation.leaf_state",
                json!({
                    "generation": state.generation,
                    "remotes": state.remotes.iter().map(|r| json!({
                        "name": r.name,
                        "urls": r.urls,
                    })).collect::<Vec<_>>(),
                }),
            );
            true
        });
    }

    async fn ensure_account(&self, now: Instant) -> Option<String> {
        {
            let inner = self.inner();
            if inner.account.is_some() || !inner.account_retry.due(now) {
                return inner.account.clone();
            }
        }
        let result = self.deps.accounts.ensure().await;
        let mut inner = self.inner();
        match result {
            Ok(account) => {
                log_event(
                    "ckbus.federation.account_ready",
                    json!({ "account_public": account }),
                );
                inner.account_retry.succeeded();
                inner.account = Some(account);
            }
            Err(reason) => {
                log_event(
                    "ckbus.federation.account_unavailable",
                    json!({ "reason": reason.message }),
                );
                inner.account_retry.failed_key(now, &reason);
            }
        }
        inner.account.clone()
    }

    async fn ensure_local(&self, now: Instant) -> Option<LocalHubIdentity> {
        let port = self.deps.local_hub.leaf_port();
        {
            let inner = self.inner();
            let moved = inner
                .local
                .as_ref()
                .zip(port)
                .is_some_and(|(local, port)| local.leaf_port != port);
            if !moved && inner.local_next_read.is_some_and(|at| now < at) {
                return inner.local.clone();
            }
        }
        // Re-read once per `key_poll`, so a hub certificate reissued for a rotated TLS
        // key reaches the pin, and at once when the hub has moved to another port. A failed
        // re-read keeps the identity already known.
        let result = self.deps.local_hub.identity().await;
        let mut inner = self.inner();
        let mut wait = self.timing.key_poll;
        match result {
            Ok(local) => {
                inner.local_backoff.reset();
                if let HubView::SelfHub { fingerprint, .. } = &inner.hub {
                    let computer = fingerprint.clone();
                    self.end_other_credentials(&mut inner, &computer, Some(&local.spki_sha256));
                }
                inner.local = Some(local);
                inner.local_failure = None;
            }
            Err(reason) => {
                // Logged once per distinct reason, then retried quietly.
                if inner.local_failure.as_deref() != Some(reason.as_str()) {
                    log_event(
                        "ckbus.federation.self_hub_unavailable",
                        json!({ "reason": reason, "residual": "no remote until it answers" }),
                    );
                    inner.local_failure = Some(reason);
                }
                // At every start this computer's hub answers a moment later than its leaf
                // asks. Without an identity there is no link, so ask again soon instead of
                // leaving every module without the hub for a whole `key_poll`.
                if inner.local.is_none() {
                    wait = wait.min(inner.local_backoff.failed());
                }
            }
        }
        inner.local_next_read = Some(now + wait);
        inner.local.clone()
    }

    /// Reads the leaf key's public half once per `key_poll`. A new `key_id` means the
    /// operator replaced the key: the JWT naming the old one is dropped and a new one
    /// requested at once.
    async fn ensure_key(&self, now: Instant) -> Option<LeafKey> {
        {
            let inner = self.inner();
            if inner.key_next_poll.is_some_and(|at| now < at) {
                return inner.key.clone();
            }
        }
        let result = self.deps.vault.public_key(&self.leaf_key_id).await;
        let mut inner = self.inner();
        match result {
            Ok(public) => {
                let key = LeafKey::from_vault(&public);
                let stale = inner
                    .credential
                    .as_ref()
                    .is_some_and(|credential| credential.key_id != key.key_id);
                if stale {
                    log_event(
                        "ckbus.federation.leaf_key_changed",
                        json!({ "key_id": key.key_id, "leaf_nkey": key.nkey }),
                    );
                    inner.credential = None;
                    inner.renew_due = None;
                    inner.issue_retry = Retry::default();
                }
                inner.key = Some(key);
                inner.key_backoff.reset();
                inner.key_next_poll = Some(now + self.timing.key_poll);
            }
            Err(error) => {
                log_event(
                    "ckbus.federation.leaf_key_unavailable",
                    json!({ "credential_id": self.leaf_key_id, "reason": error.to_string() }),
                );
                let refused = error.is_refusal();
                let mut wait = inner.key_backoff.failed_key(refused);
                if !refused {
                    wait = wait.min(self.timing.key_poll);
                }
                inner.key_next_poll = Some(now + wait);
            }
        }
        inner.key.clone()
    }

    /// Gets a JWT when there is none, and renews it at half its life or once the hub's
    /// grant changed. Returns whether a usable one is held.
    async fn ensure_credential(
        &self,
        now: Instant,
        hub: &HubView,
        key: &LeafKey,
        pin: &str,
    ) -> bool {
        let Some(fingerprint) = hub.fingerprint().map(str::to_string) else {
            return false;
        };
        {
            let mut inner = self.inner();
            if inner.credential_pin.as_deref() != Some(pin) {
                inner.credential_pin = Some(pin.to_owned());
                inner.credential = None;
                inner.renew_due = None;
                inner.issue_retry = Retry::default();
                inner.forget_grant();
            }
            let renewing = inner.reissue.is_some()
                || inner
                    .credential
                    .as_ref()
                    .is_some_and(|credential| credential.renew_in((self.uptime)()).is_zero());
            if (inner.credential.is_some() && !renewing) || !inner.issue_retry.due(now) {
                return inner.credential.is_some();
            }
        }
        let issued = match hub {
            HubView::SelfHub { .. } => self.deps.local_hub.issue(&key.nkey).await,
            _ => self
                .deps
                .issuer
                .hub_leaf_issue(&fingerprint, &key.nkey)
                .await
                .map_err(KeyFailure::from),
        };
        let uptime = (self.uptime)();
        let accepted = issued.and_then(|jwt| {
            LeafCredential::accept(&jwt, key, &fingerprint, uptime).map_err(KeyFailure::from)
        });
        let mut inner = self.inner();
        match accepted {
            Ok(credential) => {
                let replaces = inner.credential.is_some();
                if !replaces {
                    // The hub computer has just answered, so a wait after refused bridges
                    // is out of date.
                    inner.bridge_retry = Retry::default();
                }
                let renew_in = credential.renew_in(uptime);
                log_event(
                    "ckbus.federation.leaf_credential",
                    json!({
                        "hub": fingerprint,
                        "leaf_nkey": key.nkey,
                        "expires_at": credential.expires_at,
                        "renew_in_s": renew_in.as_secs(),
                        "replaces": replaces,
                        "grant_digest": credential.grant_digest,
                    }),
                );
                if let Some(wanted) = inner.reissue.take() {
                    if wanted != credential.grant_digest {
                        inner.unmatched_grant = Some(wanted);
                    }
                }
                inner.renew_due = Some(now + renew_in);
                inner.credential = Some(credential);
                inner.issue_retry.succeeded();
            }
            Err(reason) => {
                log_event(
                    "ckbus.federation.leaf_credential_failed",
                    json!({ "hub": fingerprint, "reason": reason.message }),
                );
                if reason.refused {
                    inner.issue_retry.failed_key(now, &reason);
                } else {
                    inner.issue_retry.failed_within(now, HUB_RETRY_LIMIT);
                }
            }
        }
        inner.credential.is_some()
    }

    /// Reads the leaf report when due. A bridge counts as up only if its own port is live.
    async fn poll_link(&self, now: Instant, account: &str) -> bool {
        if self.inner().link.next_poll.is_some_and(|at| now < at) {
            return false;
        }
        let signs_before = self.inner().signs;
        let report = self.deps.links.leafs(account).await;
        let mut inner = self.inner();
        inner.link.next_poll = Some(now + self.timing.link_poll);
        match report {
            Ok(links) => {
                inner.link.read_failure_logged = false;
                inner.link.connected = Some(!links.is_empty());
                inner.link.links = links;
                if let Some(port) = inner.bridge {
                    if inner.link.reaches_loopback(port) {
                        inner.link.bridge_down_since = None;
                        inner.bridge_linked = true;
                        inner.bridge_retry.succeeded();
                        inner.bridge_refused = None;
                    } else {
                        inner.link.bridge_down_since.get_or_insert(now);
                    }
                }
                inner.match_live_link(signs_before);
                self.store_signed(&mut inner);
            }
            Err(reason) => {
                // An unreadable report is not evidence that a live link went down.
                if !inner.link.read_failure_logged {
                    log_event(
                        "ckbus.federation.leaf_report_unavailable",
                        json!({ "reason": reason }),
                    );
                    inner.link.read_failure_logged = true;
                }
                inner.link.connected = None;
                inner.link.bridge_down_since = None;
            }
        }
        true
    }

    async fn ensure_bridge(&self, now: Instant, fingerprint: &str, polled: bool) {
        let reopen_reason = {
            let inner = self.inner();
            if !inner.bridge_retry.due(now) {
                return;
            }
            // Replacing an existing port requires a fresh report: a link may have
            // recovered since the last poll. An initial open needs no report at all.
            if inner.bridge.is_some()
                && (!polled
                    || inner
                        .link
                        .bridge_down_since
                        .is_none_or(|since| now.duration_since(since) < self.timing.round_per_url))
            {
                return;
            }
            if inner.bridge_retry.at.is_some() {
                Some("open_failed")
            } else {
                inner.bridge.map(|_| "link_down")
            }
        };
        if let Some(reason) = reopen_reason.filter(|_| self.inner().bridge_failure.is_none()) {
            log_event(
                "ckbus.federation.bridge_reopening",
                json!({ "hub": fingerprint, "reason": reason }),
            );
        }
        let opened = self.deps.callosum.leaf_bridge_open(fingerprint).await;
        let mut inner = self.inner();
        match opened {
            Ok(port) => {
                log_event(
                    "ckbus.federation.bridge_opened",
                    json!({ "hub": fingerprint, "port": port }),
                );
                if inner.bridge.replace(port).is_some() && !inner.bridge_linked {
                    // The hub computer let the last bridge in, but not this link.
                    let uptime = (self.uptime)();
                    if let Some(credential) = &mut inner.credential {
                        credential.doubt(uptime);
                    }
                }
                inner.bridge_linked = false;
                inner.bridge_retry.succeeded();
                inner.bridge_failure = None;
                // The hub computer answers, so what failed without it is worth a try now.
                if inner.issue_retry.at.is_some() {
                    inner.issue_retry = Retry::default();
                }
                // The new port gets its own grace period to bring the link up.
                inner.link.bridge_down_since = Some(now);
                if inner.bridge_refused.is_some() {
                    // The hub computer was reached, so if the link still doesn't come up,
                    // this computer's account isn't the cause.
                    inner.bridge_refused = Some(HubUnreachableReason::PeerAway);
                }
            }
            Err(refusal) => {
                if refusal.message.contains(NO_CONNECTION) {
                    inner.bridge_retry.failed_within(now, CONNECTION_POLL);
                } else {
                    inner.bridge_retry.failed_within(now, HUB_RETRY_LIMIT);
                }
                if inner.bridge_failure.as_ref() != Some(&refusal.message) {
                    log_event(
                        "ckbus.federation.bridge_unavailable",
                        json!({
                            "hub": fingerprint,
                            "reason": refusal.message,
                            "not_connected": refusal.reason.as_str(),
                        }),
                    );
                    inner.bridge_failure = Some(refusal.message);
                }
                inner.bridge_refused = Some(refusal.reason);
            }
        }
    }

    /// Asks the hub, every `grant_check_period` and after each new connection, which grant
    /// it would issue now. A digest other than the current JWT's makes a new JWT due at
    /// once: otherwise a hub upgrade would reach this computer only at the next renewal.
    async fn check_grant(&self, now: Instant, hub: &HubView) {
        {
            let inner = self.inner();
            if inner.live_link().is_none() || inner.reissue.is_some() || !inner.grant_check.due(now)
            {
                return;
            }
        }
        let answer = match hub {
            HubView::SelfHub { .. } => Ok(self.deps.local_hub.leaf_grant_digest()),
            _ => {
                let Some(fingerprint) = hub.fingerprint() else {
                    return;
                };
                self.deps.issuer.hub_leaf_grant_digest(fingerprint).await
            }
        };
        let mut inner = self.inner();
        match answer {
            Ok(reported) => {
                inner.grant_check.succeeded();
                inner.grant_check.at = Some(now + self.timing.grant_check_period);
                inner.grant_check_failure = None;
                // A hub that reports no digest changes nothing: the half-life renewal
                // still picks up its grant.
                let Some(reported) = reported else { return };
                let current = inner
                    .credential
                    .as_ref()
                    .map(|credential| credential.grant_digest.clone());
                if current.as_ref() == Some(&reported)
                    || inner.unmatched_grant.as_ref() == Some(&reported)
                {
                    return;
                }
                log_event(
                    "ckbus.federation.leaf_grant_changed",
                    json!({ "hub": hub.fingerprint(), "from": current, "to": reported }),
                );
                inner.reissue = Some(reported);
                inner.issue_retry = Retry::default();
                self.wake.notify_one();
            }
            Err(reason) => {
                if inner.grant_check_failure.as_deref() != Some(reason.as_str()) {
                    log_event(
                        "ckbus.federation.leaf_grant_unread",
                        json!({ "hub": hub.fingerprint(), "reason": reason }),
                    );
                    inner.grant_check_failure = Some(reason);
                }
                let wait = inner.grant_check.backoff.failed();
                inner.grant_check.at = Some(now + wait.min(self.timing.grant_check_period));
            }
        }
    }

    /// Replaces the live leaf connection once when the credential it presented is out of
    /// date, at a quiet moment or when the cap runs out. Nothing else on the local server
    /// is touched.
    ///
    /// Through a peer hub the replacement is a new bridge: the engine closes the old
    /// connection when it applies the new port, and the old one stays up if the bridge
    /// can't be opened. A self hub's listener keeps its port, so there the server is asked
    /// to close that one connection, and it redials by itself.
    async fn reconnect_if_due(&self, now: Instant, hub: &HubView) {
        let (reason, link, old_bridge) = {
            let mut inner = self.inner();
            let uptime = (self.uptime)();
            let Some(reason) = inner.reconnect_reason(uptime, self.timing.expiry_margin) else {
                inner.kick = None;
                inner.reconnect_retry.succeeded();
                return;
            };
            let deadline = now + self.timing.kick_cap;
            let deadline = inner.kick.get_or_insert(KickPlan { deadline }).deadline;
            if (reason != EXPIRING
                && now < deadline
                && !self.deps.quiet.quiet_for(self.timing.quiet_window))
                || !inner.reconnect_retry.due(now)
            {
                return;
            }
            let link = inner.live_link().expect("a reason has a live link").clone();
            if inner.kicked == Some(link_id(&link)) {
                return;
            }
            (reason, link, inner.bridge)
        };
        let log = |via: &str, outcome: &str| {
            log_event(
                "ckbus.federation.leaf_reconnect",
                json!({
                    "reason": reason,
                    "via": via,
                    "server_id": link.server_id,
                    "id": link.id,
                    "outcome": outcome,
                }),
            );
        };
        if let HubView::Peer { fingerprint, .. } = hub {
            let opened = self.deps.callosum.leaf_bridge_open(fingerprint).await;
            let mut inner = self.inner();
            match opened {
                Ok(port) if Some(port) != old_bridge => {
                    log("bridge", "opened");
                    inner.bridge = Some(port);
                    inner.bridge_linked = false;
                    inner.link.bridge_down_since = Some(now);
                    return;
                }
                // The same port again gives the engine nothing to apply, so the server
                // has to close the connection itself.
                Ok(_) => {}
                Err(refusal) => {
                    log("bridge", &refusal.message);
                    inner.reconnect_retry.failed(now);
                    return;
                }
            }
        }
        let result = self.deps.links.kick(&link).await;
        let mut inner = self.inner();
        match result {
            Ok(()) => {
                log("kick", "closed");
                inner.kicked = Some(link_id(&link));
            }
            Err(error) => {
                log("kick", &error);
                inner.reconnect_retry.failed(now);
            }
        }
    }

    /// Writes what the leaf connection was signed with, if that changed. A failed write
    /// costs at most one needless reconnect after a restart.
    fn store_signed(&self, inner: &mut Inner) {
        let Some(value) = inner.signed.as_ref().map(SignedConnect::to_json) else {
            return;
        };
        if inner.signed_on_disk.as_ref() == Some(&value) {
            return;
        }
        match self.deps.store.write_leaf_connection(&value) {
            Ok(()) => inner.signed_on_disk = Some(value),
            Err(error) => log_event(
                "ckbus.federation.leaf_connection_unwritten",
                json!({ "error": error.to_string() }),
            ),
        }
    }

    /// `ckbus.leaf_sign`: signs the hub's connect nonce for the remote named `remote` with
    /// the leaf key, and returns that remote's current JWT.
    pub async fn sign(&self, remote: &str, nonce_b64: &str) -> Result<Value, SignRefusal> {
        // nats-server's nonce is 11 random bytes in unpadded base64url: exactly 15
        // characters. Anything else is refused, so this op can never sign arbitrary data.
        let nonce_ok = nonce_b64.len() == 15
            && nonce_b64
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !nonce_ok {
            return Err(SignRefusal::new(
                sign_code::INVALID_NONCE,
                "nonce_b64 must be the 15-character base64url nonce nats-server sends",
            ));
        }
        let (jwt, key_id, grant_digest, expires_at, expires_at_uptime) = {
            let inner = self.inner();
            let published = self.published.borrow();
            let Some(remote) = published.remotes.iter().find(|r| r.name == remote) else {
                return Err(SignRefusal::new(
                    sign_code::UNKNOWN_REMOTE,
                    format!("no current remote is named {remote:?}"),
                ));
            };
            // The next hub's JWT can arrive before its remote is published. Never
            // return it to the old remote while the switch is being applied.
            let Some(credential) = inner.credential.as_ref().filter(|_| {
                inner.credential_pin.as_deref() == Some(remote.pin.sha256_hex.as_str())
            }) else {
                return Err(SignRefusal::new(
                    sign_code::NO_CREDENTIAL,
                    "no leaf JWT is held for the hub",
                ));
            };
            self.check_sign_expiry(credential.expires_at_uptime())?;
            (
                credential.jwt.clone(),
                credential.key_id.clone(),
                credential.grant_digest.clone(),
                credential.expires_at,
                credential.expires_at_uptime(),
            )
        };
        let signed = tokio::time::timeout(
            self.timing.sign_timeout,
            self.deps
                .vault
                .sign(&self.leaf_key_id, nonce_b64.as_bytes()),
        )
        .await;
        let signature = match signed {
            Ok(Ok(signature)) => signature,
            Ok(Err(error)) => {
                return Err(SignRefusal::new(
                    sign_code::VAULT_UNAVAILABLE,
                    error.to_string(),
                ))
            }
            Err(_) => {
                return Err(SignRefusal::new(
                    sign_code::VAULT_UNAVAILABLE,
                    format!(
                        "credential.sign took longer than {:?}",
                        self.timing.sign_timeout
                    ),
                ))
            }
        };
        if signature.key_id != key_id {
            // The key moved since the JWT was issued, so the hub would refuse this
            // signature. Re-read the key now; the next connect gets a new JWT.
            self.inner().key_next_poll = None;
            self.wake.notify_one();
            return Err(SignRefusal::new(
                sign_code::KEY_ROTATED,
                "the leaf key changed since its JWT was issued; a new JWT is being requested",
            ));
        }
        self.check_sign_expiry(expires_at_uptime)?;
        {
            let mut inner = self.inner();
            inner.signs += 1;
            inner.signed = Some(SignedConnect {
                key_id,
                grant_digest,
                expires_at,
                expires_at_uptime: Some(expires_at_uptime),
                link: None,
            });
            self.store_signed(&mut inner);
        }
        Ok(json!({
            "jwt": jwt,
            "signature_b64": URL_SAFE_NO_PAD.encode(signature.signature),
        }))
    }

    fn check_sign_expiry(&self, expires_at: Duration) -> Result<(), SignRefusal> {
        if expires_at <= (self.uptime)() + Duration::from_secs(60) {
            self.wake.notify_one();
            return Err(SignRefusal::new(
                sign_code::NO_CREDENTIAL,
                "the leaf JWT expires within 60 seconds; a fresh JWT is needed",
            ));
        }
        Ok(())
    }
}

/// Follows `callosum.hub_watch`, and reads `callosum.hub_read` every `period` while the
/// watch is down. Reopening the watch is retried from 1 s, doubling up to `period`.
pub(crate) async fn follow_hub(
    callosum: Arc<dyn Callosum>,
    views: mpsc::Sender<HubView>,
    period: Duration,
) {
    let mut retry = Duration::from_secs(1).min(period);
    let mut next_read = Instant::now();
    loop {
        match callosum.hub_watch().await {
            Ok(mut notices) => {
                log_event("ckbus.federation.hub_watch", json!({ "state": "open" }));
                retry = Duration::from_secs(1).min(period);
                while let Some(body) = notices.recv().await {
                    if views.send(parse_hub_body(&body)).await.is_err() {
                        return;
                    }
                }
                log_event("ckbus.federation.hub_watch", json!({ "state": "ended" }));
                next_read = Instant::now();
            }
            Err(reason) => log_event(
                "ckbus.federation.hub_watch",
                json!({ "state": "unavailable", "reason": reason }),
            ),
        }
        let now = Instant::now();
        if now >= next_read {
            match callosum.hub_read().await {
                Ok(body) => {
                    if views.send(parse_hub_body(&body)).await.is_err() {
                        return;
                    }
                }
                // The last known hub stays in force; a failed read changes nothing.
                Err(reason) => log_event(
                    "ckbus.federation.hub_read_failed",
                    json!({ "reason": reason }),
                ),
            }
            next_read = Instant::now() + period;
        }
        tokio::time::sleep(retry.min(next_read.saturating_duration_since(Instant::now()))).await;
        retry = (retry * 2).min(period);
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

fn unix_secs() -> i64 {
    (unix_ms() / 1000) as i64
}

fn log_inbox_drain(outcome: &str) {
    log_event(
        "ckbus.federation.hub_inbox_drain_ended",
        json!({ "outcome": outcome }),
    );
}

#[cfg(test)]
thread_local! {
    /// The events this thread logged, for the tests that check one.
    pub(crate) static LOGGED: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn log_event(event: &str, fields: Value) {
    let mut line = json!({ "event": event, "at_ms": unix_ms() });
    if let (Some(line), Value::Object(fields)) = (line.as_object_mut(), fields) {
        line.extend(fields);
    }
    eprintln!("{line}");
    #[cfg(test)]
    LOGGED.with_borrow_mut(|logged| logged.push(line));
}
