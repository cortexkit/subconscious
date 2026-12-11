//! The leaf area's state and the task that drives it.
//!
//! One task owns every decision: it follows callosum's hub row, makes sure the
//! federation account exists, reads the leaf key, gets and renews the hub's JWT for it,
//! builds the remote, watches whether the link is up (to reopen a failed Callosum relay
//! bridge or bounce the link after a renewal), and publishes `{generation,
//! remotes}` to every `ckbus.leaf_watch`. `ckbus.leaf_sign` only reads the published
//! remote and the current JWT, so a signature never waits on that task.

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
    credentials::{roots::RootCredential, vault::VaultSigning},
    issuance::{hub_unavailable_reason, HubReference, HubStatus},
};

const INBOX_DRAIN_LIMIT: Duration = Duration::from_secs(120);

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
    /// How long the outbound side must be idle before a renewal kick.
    pub quiet_window: Duration,
    /// The latest a renewal kick waits for a quiet moment.
    pub kick_cap: Duration,
    /// The driving task's idle wake-up.
    pub tick: Duration,
    /// The bound on one `credential.sign`, inside the wrapper's 4 s bound on
    /// `ckbus.leaf_sign`, so the wrapper always gets this module's reason.
    pub sign_timeout: Duration,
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
            tick: Duration::from_secs(1),
            sign_timeout: Duration::from_millis(3_500),
        }
    }
}

/// Everything outside the area.
pub struct LeafDeps {
    pub callosum: Arc<dyn Callosum>,
    pub issuer: Arc<dyn PeerIssuer>,
    pub local_hub: Arc<dyn LocalHub>,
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

/// A renewal or key change replaced the JWT the live connection presented; the
/// connection is bounced once so its reconnect signs with the new one.
#[derive(Debug, Clone, Copy)]
struct KickPlan {
    deadline: Instant,
}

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

    fn succeeded(&mut self) {
        self.at = None;
        self.backoff.reset();
    }
}

struct Inner {
    hub: HubView,
    hub_known: bool,
    moving: bool,
    last_linked_hub: Option<String>,
    /// Set when the stored last-linked hub couldn't be read. This computer may then
    /// have linked before, so a missing link is never read as "not set up yet" on
    /// that evidence alone.
    link_history_unreadable: bool,
    linked_hub_write: Option<Retry>,
    account: Option<String>,
    account_retry: Retry,
    local: Option<LocalHubIdentity>,
    local_retry: Option<Instant>,
    local_failure: Option<String>,
    key: Option<LeafKey>,
    key_next_poll: Option<Instant>,
    key_backoff: Backoff,
    credential: Option<LeafCredential>,
    credential_pin: Option<String>,
    renew_due: Option<Instant>,
    issue_retry: Retry,
    /// Set when the current JWT was dropped because the leaf key changed, so the one that
    /// replaces it also bounces the connection.
    replacing: bool,
    bridge: Option<u16>,
    bridge_retry: Retry,
    link: LinkTrack,
    kick: Option<KickPlan>,
    remote_state: &'static str,
}

impl Inner {
    fn new(last_linked_hub: Option<String>, link_history_unreadable: bool) -> Self {
        Self {
            hub: HubView::None,
            hub_known: false,
            moving: false,
            last_linked_hub,
            link_history_unreadable,
            linked_hub_write: None,
            account: None,
            account_retry: Retry::default(),
            local: None,
            local_retry: None,
            local_failure: None,
            key: None,
            key_next_poll: None,
            key_backoff: Backoff::default(),
            credential: None,
            credential_pin: None,
            renew_due: None,
            issue_retry: Retry::default(),
            replacing: false,
            bridge: None,
            bridge_retry: Retry::default(),
            link: LinkTrack::default(),
            kick: None,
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

    fn never_linked(&self) -> bool {
        self.last_linked_hub.is_none() && !self.link_history_unreadable
    }

    /// Forgets everything tied to the previous hub computer.
    fn leave_hub(&mut self) {
        self.local = None;
        self.local_retry = None;
        self.local_failure = None;
        self.credential = None;
        self.credential_pin = None;
        self.renew_due = None;
        self.issue_retry = Retry::default();
        self.replacing = false;
        self.bridge = None;
        self.bridge_retry = Retry::default();
        self.link = LinkTrack::default();
        self.kick = None;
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
    /// Wakes the driving task early, for example when a signature shows the key moved.
    wake: Notify,
    wall_clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl LeafArea {
    pub fn new(deps: LeafDeps, timing: Timing) -> Arc<Self> {
        Self::with_clock(deps, timing, unix_secs)
    }

    pub(crate) fn with_clock(
        deps: LeafDeps,
        timing: Timing,
        wall_clock: impl Fn() -> i64 + Send + Sync + 'static,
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
        Arc::new(Self {
            deps,
            timing,
            leaf_key_id,
            inner: Mutex::new(Inner::new(last_linked_hub, link_history_unreadable)),
            published,
            inbox_route: watch::channel(None).0,
            inbox_drain: watch::channel(None).0,
            wake: Notify::new(),
            wall_clock: Box::new(wall_clock),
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
        }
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
        inner.hub = view;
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
        self.advance(now).await;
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
            return self.settle("waiting_credential", false);
        }
        let polled = self.poll_link(now, &account).await;
        if let HubView::Peer { fingerprint, .. } = &hub {
            self.ensure_bridge(now, fingerprint, polled).await;
        }
        if polled {
            self.kick_if_due(now).await;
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
            // outlives a ck-bus restart, so a generation is never below wall-clock
            // milliseconds: a restarted ck-bus is always ahead of its predecessor.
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
                    json!({ "reason": reason }),
                );
                inner.account_retry.failed(now);
            }
        }
        inner.account.clone()
    }

    async fn ensure_local(&self, now: Instant) -> Option<LocalHubIdentity> {
        {
            let inner = self.inner();
            if inner.local_retry.is_some_and(|at| now < at) {
                return inner.local.clone();
            }
        }
        // Re-read once per `key_poll`, so a hub certificate reissued for a rotated TLS
        // key reaches the pin; a failed re-read keeps the identity already known.
        let result = self.deps.local_hub.identity().await;
        let mut inner = self.inner();
        inner.local_retry = Some(now + self.timing.key_poll);
        match result {
            Ok(local) => {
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
            }
        }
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
                    inner.replacing = true;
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
                let wait = inner.key_backoff.failed();
                inner.key_next_poll = Some(now + wait.min(self.timing.key_poll));
            }
        }
        inner.key.clone()
    }

    /// Gets a JWT when there is none and renews it at half its life. Returns whether a
    /// usable one is held.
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
            }
            let renewing = inner
                .credential
                .as_ref()
                .is_some_and(|credential| credential.renew_in((self.wall_clock)()) == 0);
            if (inner.credential.is_some() && !renewing) || !inner.issue_retry.due(now) {
                return inner.credential.is_some();
            }
        }
        let issued = match hub {
            HubView::SelfHub { .. } => self.deps.local_hub.issue(&key.nkey).await,
            _ => {
                self.deps
                    .issuer
                    .hub_leaf_issue(&fingerprint, &key.nkey)
                    .await
            }
        };
        let unix = (self.wall_clock)();
        let accepted = issued.and_then(|jwt| LeafCredential::accept(&jwt, key, &fingerprint, unix));
        let mut inner = self.inner();
        match accepted {
            Ok(credential) => {
                let replaces = inner.credential.is_some() || inner.replacing;
                let renew_in = credential.renew_in(unix);
                log_event(
                    "ckbus.federation.leaf_credential",
                    json!({
                        "hub": fingerprint,
                        "leaf_nkey": key.nkey,
                        "expires_at": credential.expires_at,
                        "renew_in_s": renew_in,
                        "replaces": replaces,
                    }),
                );
                inner.renew_due = Some(now + Duration::from_secs(renew_in));
                inner.credential = Some(credential);
                inner.issue_retry.succeeded();
                inner.replacing = false;
                if replaces {
                    // A kick already waiting keeps its deadline: the cap counts from the
                    // first JWT the live connection is behind on.
                    let deadline = now + self.timing.kick_cap;
                    inner.kick.get_or_insert(KickPlan { deadline });
                }
            }
            Err(reason) => {
                log_event(
                    "ckbus.federation.leaf_credential_failed",
                    json!({ "hub": fingerprint, "reason": reason }),
                );
                inner.issue_retry.failed(now);
            }
        }
        inner.credential.is_some()
    }

    /// Reads the leaf report when due. A bridge counts as up only if its own port is live.
    async fn poll_link(&self, now: Instant, account: &str) -> bool {
        if self.inner().link.next_poll.is_some_and(|at| now < at) {
            return false;
        }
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
                        inner.bridge_retry.succeeded();
                    } else {
                        inner.link.bridge_down_since.get_or_insert(now);
                    }
                }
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
        if let Some(reason) = reopen_reason {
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
                inner.bridge = Some(port);
                inner.bridge_retry.succeeded();
                // The new port gets its own grace period to bring the link up.
                inner.link.bridge_down_since = Some(now);
            }
            Err(reason) => {
                log_event(
                    "ckbus.federation.bridge_unavailable",
                    json!({ "hub": fingerprint, "reason": reason }),
                );
                inner.bridge_retry.failed(now);
            }
        }
    }

    /// Bounces the leaf connection once after its JWT was replaced, at a quiet moment
    /// or when the cap runs out. The server keeps the JWT a connection presented, so only
    /// a reconnect makes the engine sign with the new one.
    async fn kick_if_due(&self, now: Instant) {
        let links = {
            let mut inner = self.inner();
            let Some(plan) = inner.kick else { return };
            match inner.link.connected {
                // Down: its reconnect presents the new JWT anyway.
                Some(false) => {
                    inner.kick = None;
                    return;
                }
                None => return,
                Some(true) => {}
            }
            if !(self.deps.quiet.quiet_for(self.timing.quiet_window) || now >= plan.deadline) {
                return;
            }
            inner.kick = None;
            inner.link.links.clone()
        };
        for link in links {
            let result = self.deps.links.kick(&link).await;
            log_event(
                "ckbus.federation.leaf_kicked",
                json!({
                    "server_id": link.server_id,
                    "id": link.id,
                    "outcome": match &result { Ok(()) => "kicked".to_string(), Err(e) => e.clone() },
                }),
            );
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
        let (jwt, key_id, expires_at) = {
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
            self.check_sign_expiry(credential.expires_at)?;
            (
                credential.jwt.clone(),
                credential.key_id.clone(),
                credential.expires_at,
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
        self.check_sign_expiry(expires_at)?;
        Ok(json!({
            "jwt": jwt,
            "signature_b64": URL_SAFE_NO_PAD.encode(signature.signature),
        }))
    }

    fn check_sign_expiry(&self, expires_at: i64) -> Result<(), SignRefusal> {
        if expires_at <= (self.wall_clock)().saturating_add(60) {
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

pub(crate) fn log_event(event: &str, fields: Value) {
    let mut line = json!({ "event": event, "at_ms": unix_ms() });
    if let (Some(line), Value::Object(fields)) = (line.as_object_mut(), fields) {
        line.extend(fields);
    }
    eprintln!("{line}");
}
