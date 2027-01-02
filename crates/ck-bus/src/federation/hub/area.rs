//! The hub area's state and the task that drives it.
//!
//! One task owns every decision: it follows callosum's hub row, runs hub setup when the
//! row names this computer as the hub (and again only after a hub key rotates), brings
//! the hub instance's accounts and streams up once the instance answers, follows the
//! paired devices to revoke a removed computer's leaf key, and publishes the listener
//! state `ckbus.hub_server_watch` sends. The ops (`hub_tls_sign`, `hub_identity_read`,
//! `hub_leaf_issue`) read what the task published and never wait on it. One op decides, too:
//! `hub_port_taken` moves the hub to other ports, under the lock for the record.
//!
//! A hub that this computer served, before another computer had the role, doesn't come back.
//! Its streams are from a time that the other computers have left behind, and its id is one
//! they know. So the task first makes the hub a new one, with another key and empty streams
//! (see [`Renewal`]).

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_bus_naming::federation::{BoxId, HubName};
use nkeys::KeyPair;
use serde_json::{json, Map, Value};
use tokio::{
    sync::{mpsc, watch, Notify},
    time::Instant,
};

use super::{
    cert::{certificate_public_key, self_issued_certificate, spki_sha256_hex},
    conf::{
        admin_port, choose_ports, url_port, with_admin_port, with_current_paths, HubConf, HubPorts,
    },
    devices::{machine_id_for, parse_devices, Devices},
    earlier,
    grant::{leaf_grant_digest, leaf_permissions},
    issue_code,
    jwt::{
        as_account_key, hub_account_claims, new_account_identity, operator_claims, sign_claims,
        system_account_claims, UserJwt, LEAF_JWT_LIFETIME_SECS,
    },
    rate::TokenBucket,
    record::{self, FinishedRenewal, HubRecord, Issued, RecordFile, Removed},
    seams::{HubServer, HubStream, OwnMachine, PairedDevices, ReleaseConnection, RestartBus},
    tls_code,
};
use crate::{
    bootstrap::store::Store,
    credentials::{
        nkey::NkeyRole,
        refusal::{KeyFailure, RefusalWait},
        roots::RootCredential,
        vault::VaultSigning,
        wire::{VaultPublicKey, HUB_TLS_ROTATE_CAPABILITY},
    },
    federation::leaf::{
        area::{follow_hub, log_event},
        credential::Backoff,
        hub::HubView,
        seams::{Callosum, LocalHub, LocalHubIdentity},
    },
};

mod memory;
mod requested;
pub(super) use memory::{MemoryStep, NOT_READY as MEMORY_NOT_READY};
use requested::Requested;
pub(super) use requested::{RenewRefusal, RenewReply, Request as RenewRequest};

/// How often things happen. Production uses `HubTiming::default()`; tests shorten it.
#[derive(Debug, Clone)]
pub struct HubTiming {
    /// `callosum.hub_read` and `callosum.paired_devices_read` cadence while their
    /// watches are down.
    pub read_period: Duration,
    /// How often the hub keys' public halves are re-read, to notice a rotation.
    pub key_poll: Duration,
    /// How often the hub's leaf report is read for health.
    pub leaf_poll: Duration,
    /// The driving task's idle wake-up.
    pub tick: Duration,
    /// The bound on one `credential.sign` for a TLS handshake, inside the wrapper's 4 s
    /// bound on `ckbus.hub_tls_sign`, so the wrapper always gets this module's reason.
    pub sign_timeout: Duration,
    /// How long a live hub server wrapper must have had the withdrawal of the listener
    /// before its engine counts as ended.
    ///
    /// That the admin port is silent isn't enough. NATS reads its whole store before it
    /// opens the port, which takes minutes after an unclean stop, so a server that is still
    /// starting has the stream files open and answers nobody. The time is what counts: on
    /// the withdrawal the wrapper tells the engine to stop, and the engine leaves the
    /// process after at most 5 s, whatever NATS is doing (`run` in engine/nats/main.go). The
    /// wrapper waits up to 20 s for that before it gives up (`stop_child` in
    /// crates/ck-nats-server/src/engine.rs). Whoever raises one of the two has to keep this
    /// one above it.
    pub engine_gone_after: Duration,
}

impl Default for HubTiming {
    fn default() -> Self {
        Self {
            read_period: Duration::from_secs(60),
            key_poll: Duration::from_secs(60),
            leaf_poll: Duration::from_secs(10),
            tick: Duration::from_secs(1),
            sign_timeout: Duration::from_millis(3_500),
            engine_gone_after: Duration::from_secs(30),
        }
    }
}

/// Where the hub's files live.
#[derive(Debug, Clone)]
pub struct HubFiles {
    /// ck-bus's store, which holds `hub.json`.
    pub store_root: PathBuf,
    /// `<cortexkit data dir>/nats-hub`: `server.conf`, `operator.jwt`, the resolver
    /// directory and the JetStream store.
    pub hub_dir: PathBuf,
}

impl HubFiles {
    pub fn server_conf(&self) -> PathBuf {
        self.hub_dir.join("server.conf")
    }

    pub fn operator_jwt(&self) -> PathBuf {
        self.hub_dir.join("operator.jwt")
    }

    pub fn jwt_dir(&self) -> PathBuf {
        self.hub_dir.join("jwt")
    }

    pub fn js_dir(&self) -> PathBuf {
        self.hub_dir.join("js")
    }

    fn repair_config_paths(&self) -> Result<(), String> {
        let path = self.server_conf();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let updated =
            with_current_paths(&text, &self.js_dir(), &self.operator_jwt(), &self.jwt_dir())
                .map_err(|error| format!("{}: {error}", path.display()))?;
        if let Some(updated) = updated {
            write_text(&path, &updated)?;
        }
        Ok(())
    }

    /// Finishes a change of ports that stopped halfway. [`Self::write_ports`] writes
    /// `server.conf` first, so only the record can be behind. The engine takes its admin
    /// port from that file, and may already have started with it, so the record follows.
    fn finish_port_change(&self, record: &mut HubRecord) -> Result<(), String> {
        let ports = record.ports();
        // Without a readable port in the file there is nothing to follow.
        let Some(admin) = fs::read_to_string(self.server_conf())
            .ok()
            .and_then(|text| admin_port(&text).ok())
            .filter(|admin| *admin != ports.admin)
        else {
            return Ok(());
        };
        record.leaf_port = Some(ports.leaf);
        record.admin_port = Some(admin);
        record::write(&self.store_root, record)
    }

    /// Writes other ports for the hub: `server.conf` first, then the record.
    ///
    /// ck-bus can stop between the two. Then the file has the new admin port, and the record
    /// still has the old pair. The next start takes the admin port over into the record (see
    /// [`Self::finish_port_change`]), so the engine and ck-bus agree on it, and the leaf port
    /// is the old one for both, because only the record has it. That hub starts. If its leaf
    /// port was the taken one, the hub moves once more. The other order would leave an engine
    /// on the old admin port while the record says that this port was given up.
    fn write_ports(&self, record: &mut HubRecord, ports: HubPorts) -> Result<(), String> {
        let path = self.server_conf();
        let before =
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let after = with_admin_port(&before, ports.admin)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        write_text(&path, &after)?;
        record.leaf_port = Some(ports.leaf);
        record.admin_port = Some(ports.admin);
        record::write(&self.store_root, record).map_err(|error| {
            // This ck-bus goes on with the old ports, so the file has to name them again.
            match write_text(&path, &before) {
                Ok(()) => error,
                Err(undo) => format!("{error}; {undo}"),
            }
        })
    }
}

/// Everything outside the area.
pub struct HubDeps {
    pub callosum: Arc<dyn Callosum>,
    pub devices: Arc<dyn PairedDevices>,
    pub vault: Arc<dyn VaultSigning>,
    pub server: Arc<dyn HubServer>,
    pub own: Arc<dyn OwnMachine>,
    pub files: HubFiles,
    /// The local server's client URL, whose port the hub never uses.
    pub local_server_url: Option<String>,
    /// The number of the account this hub is for, which decides where the search for the
    /// ports of a new hub starts.
    pub account: u32,
    /// Whether a loopback port is free, for choosing the ports of a new hub.
    pub port_is_free: fn(u16) -> bool,
}

/// The leaf listener the engine opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubListener {
    pub port: u16,
    pub cert_der: Vec<u8>,
}

impl From<&HubRecord> for HubListener {
    fn from(record: &HubRecord) -> Self {
        Self {
            port: record.ports().leaf,
            cert_der: record.cert_der.clone(),
        }
    }
}

/// What `ckbus.hub_server_watch` sends: the engine's `state` without its `v`, `type` and
/// (always empty) remotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubServerState {
    pub generation: u64,
    pub listener: Option<HubListener>,
    decided: bool,
}

impl HubServerState {
    pub fn watch_json(&self) -> Option<Value> {
        self.decided.then(|| self.to_json())
    }

    pub fn to_json(&self) -> Value {
        let mut state = json!({ "generation": self.generation });
        if let Some(listener) = &self.listener {
            state["hub_listener"] = json!({
                "port": listener.port,
                "cert_der_b64": URL_SAFE_NO_PAD.encode(&listener.cert_der),
            });
        }
        state
    }
}

/// Why an op produced no answer. The code is the short reason a caller logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
    /// The vault refused ck-bus the key this op needs.
    pub key_refused: bool,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            key_refused: false,
        }
    }

    fn from_key(code: &'static str, error: KeyFailure) -> Self {
        Self {
            key_refused: error.refused,
            ..Self::new(code, error.message)
        }
    }
}

/// Hub setup as health reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SetupState {
    NotHub,
    SettingUp,
    Ready,
    Failed,
}

impl SetupState {
    fn name(&self) -> &'static str {
        match self {
            Self::NotHub => "not_hub",
            Self::SettingUp => "setting_up",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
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

    /// A failure that may be the vault refusing a key.
    fn failed_key(&mut self, now: Instant, error: &KeyFailure) {
        self.at = Some(now + self.backoff.failed_key(error.refused));
    }

    fn succeeded(&mut self) {
        self.at = None;
        self.backoff.reset();
    }
}

const HUB_RETIREMENT: Duration = Duration::from_secs(600);

/// The shortest time between two changes of the hub's ports. Each one ends every connection
/// to the hub, so a mistake must not repeat it all the time.
const PORT_CHANGE_PAUSE: Duration = Duration::from_secs(60);

/// How often to look for set-aside streams that are old enough to delete.
const EARLIER_LOOK_EVERY: Duration = Duration::from_secs(60 * 60);

struct Inner {
    view: HubView,
    view_known: bool,
    /// The old self fingerprint and when it stops serving existing leaves.
    retiring: Option<(String, Instant)>,
    record: Option<HubRecord>,
    /// Set once `hub.json` has been read this process (present or absent).
    record_read: bool,
    setup: SetupState,
    last_error: Option<String>,
    setup_retry: Retry,
    key_next_poll: Option<Instant>,
    key_refusals: RefusalWait,
    /// The hub instance has the current accounts and the account-wide streams.
    online: bool,
    online_retry: Retry,
    memory_ready: bool,
    memory_retry: Retry,
    memory_error: Option<String>,
    /// Answers requests to delete files in this hub account.
    releases: Option<(String, Box<dyn ReleaseConnection>)>,
    releases_retry: Retry,
    revocation_retry: Retry,
    /// The latest `iat` given to the hub account JWT: the server keeps the newer of two.
    account_iat: i64,
    devices: Option<Devices>,
    following_devices: bool,
    leafs_connected: Option<usize>,
    leaf_next_poll: Option<Instant>,
    leaf_refusals: RefusalWait,
    tls_bucket: TokenBucket,
    /// When the hub last moved to other ports.
    ports_changed: Option<Instant>,
    /// Set from the moment the hub row names this computer until its hub is a new one. While
    /// it is set, nobody is told the old identity and nothing serves under it.
    renewal: Option<Renewal>,
    requested: Option<Requested>,
    request_read: bool,
    renew_admissions: usize,
    /// This computer has the role, and the record's identity is the one for it.
    role_settled: bool,
    link_history_logged: bool,
    earlier_next_look: Option<Instant>,
}

/// What is known so far about replacing the hub's identity.
///
/// Nothing here has to survive a restart. Until the new `hub.json` is written, the record,
/// the last linked hub and the hub row still say that the hub has to be made new, so the next
/// start begins again. Every step finds out by itself whether it is already done: the
/// streams are gone, or the vault answers that the old key was replaced before.
#[derive(Debug, Default)]
struct Renewal {
    /// The vault has the new operation and signs with the hub's keys.
    vault_ready: bool,
    /// Something answered at the admin port since this renewal began.
    answered: bool,
}

struct PreparedSetup {
    record: HubRecord,
    account_iat: i64,
    operator_jwt: String,
    server_conf: String,
}

impl Inner {
    fn serving_fingerprint(&self, now: Instant) -> Option<&str> {
        match &self.view {
            HubView::SelfHub { fingerprint, .. } => Some(fingerprint),
            _ => self
                .retiring
                .as_ref()
                .filter(|(_, until)| now < *until)
                .map(|(fp, _)| fp.as_str()),
        }
    }

    /// Whether the hub recorded here isn't the one that this computer is to go back to.
    fn is_another_hub(&self) -> bool {
        match &self.view {
            HubView::SelfHub {
                resume_hub_id: Some(expected),
                ..
            } => self
                .record
                .as_ref()
                .is_none_or(|record| record.spki_sha256 != *expected),
            _ => false,
        }
    }

    /// Notes in `record`, which is about to be written, that its identity serves under the
    /// current hub row.
    fn note_role(&self, record: &mut HubRecord) {
        if let Some(generation) = self.view.generation().filter(|_| self.role_settled) {
            record.role_generation = Some(generation.to_owned());
        }
    }

    /// Whether the hub still has the ports it had in `record`. A request to the instance can
    /// outlast a change of ports, and its result then says nothing about the hub.
    fn still_at(&self, record: &HubRecord) -> bool {
        self.record
            .as_ref()
            .is_some_and(|current| current.ports() == record.ports())
    }
}

pub struct HubArea {
    deps: HubDeps,
    timing: HubTiming,
    operator_key: String,
    account_key: String,
    tls_key: String,
    inner: Mutex<Inner>,
    published: watch::Sender<HubServerState>,
    wake: Notify,
    /// One issue or removal at a time, so two never interleave their record writes.
    record_lock: tokio::sync::Mutex<()>,
    device_views: Mutex<Option<mpsc::Sender<Devices>>>,
    withdrawal: Mutex<Withdrawal>,
    restarter: Mutex<Option<Arc<dyn RestartBus>>>,
}

/// Which watch of the listener state counts, and since when it has the withdrawal.
#[derive(Debug, Default)]
struct Withdrawal {
    /// The newest watch. An older one can belong to a connection that is already lost.
    watch: u64,
    since: Option<Instant>,
}

/// One open `ckbus.hub_server_watch`. The hub server's wrapper knows about a withdrawal only
/// from here, so this keeps track of what it was sent.
pub struct ServerWatch {
    area: Arc<HubArea>,
    number: u64,
}

impl ServerWatch {
    fn note(&self, since: impl FnOnce(Option<Instant>) -> Option<Instant>) {
        let mut withdrawal = self.area.withdrawal();
        if withdrawal.watch == self.number {
            withdrawal.since = since(withdrawal.since);
        }
    }

    /// Call it before `state` is sent. A state with a listener starts the engine again, so
    /// an earlier withdrawal no longer counts.
    pub fn sending(&self, state: &HubServerState) {
        if state.listener.is_some() {
            self.note(|_| None);
        }
    }

    /// Call it after `state` was sent.
    pub fn sent(&self, state: &HubServerState) {
        if state.listener.is_none() {
            self.note(|since| since.or_else(|| Some(Instant::now())));
        }
    }
}

impl Drop for ServerWatch {
    fn drop(&mut self) {
        self.note(|_| None);
    }
}

fn credential_id(root: RootCredential) -> String {
    root.credential_id()
        .expect("the naming crate accepts the hub key provider tokens")
}

impl HubArea {
    pub fn new(deps: HubDeps, timing: HubTiming) -> Arc<Self> {
        let (published, _) = watch::channel(HubServerState {
            generation: unix_ms(),
            listener: None,
            decided: false,
        });
        Arc::new(Self {
            deps,
            timing,
            operator_key: credential_id(RootCredential::BusHubOperator),
            account_key: credential_id(RootCredential::BusHubAccount),
            tls_key: credential_id(RootCredential::BusHubTls),
            inner: Mutex::new(Inner {
                view: HubView::None,
                view_known: false,
                retiring: None,
                record: None,
                record_read: false,
                setup: SetupState::NotHub,
                last_error: None,
                setup_retry: Retry::default(),
                key_next_poll: None,
                key_refusals: RefusalWait::default(),
                online: false,
                online_retry: Retry::default(),
                memory_ready: false,
                memory_retry: Retry::default(),
                memory_error: None,
                releases: None,
                releases_retry: Retry::default(),
                revocation_retry: Retry::default(),
                account_iat: 0,
                devices: None,
                following_devices: false,
                leafs_connected: None,
                leaf_next_poll: None,
                leaf_refusals: RefusalWait::default(),
                tls_bucket: TokenBucket::hub_tls(Instant::now()),
                ports_changed: None,
                renewal: None,
                requested: None,
                request_read: false,
                renew_admissions: 0,
                role_settled: false,
                link_history_logged: false,
                earlier_next_look: None,
            }),
            published,
            wake: Notify::new(),
            record_lock: tokio::sync::Mutex::new(()),
            device_views: Mutex::new(None),
            withdrawal: Mutex::default(),
            restarter: Mutex::default(),
        })
    }

    fn withdrawal(&self) -> MutexGuard<'_, Withdrawal> {
        self.withdrawal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Opens a watch of the listener state for the hub server's wrapper.
    pub fn watch_opened(self: &Arc<Self>) -> ServerWatch {
        let mut withdrawal = self.withdrawal();
        withdrawal.watch += 1;
        withdrawal.since = None;
        ServerWatch {
            area: self.clone(),
            number: withdrawal.watch,
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        // Every update leaves the state consistent, so a poisoned lock is still usable.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The published listener state now and after each change, for
    /// `ckbus.hub_server_watch`.
    pub fn subscribe(&self) -> watch::Receiver<HubServerState> {
        self.published.subscribe()
    }

    pub fn current(&self) -> HubServerState {
        self.published.borrow().clone()
    }

    /// Why the message hub on this computer can't start or finish a memory change.
    pub fn setup_failure(&self) -> Option<String> {
        let inner = self.inner();
        (inner.setup == SetupState::Failed)
            .then(|| inner.last_error.clone())
            .flatten()
            .or_else(|| inner.active_memory_error().cloned())
    }

    /// The hub's `fed.` entries in health. They never change the module's status.
    pub fn health_metrics(&self) -> Map<String, Value> {
        let inner = self.inner();
        let mut metrics = Map::new();
        metrics.insert("fed.hub_setup".into(), json!(inner.setup.name()));
        metrics.insert(
            "fed.hub_setup_error".into(),
            json!(inner
                .last_error
                .as_ref()
                .or_else(|| inner.active_memory_error())),
        );
        metrics.insert(
            "fed.hub_leafs_connected".into(),
            json!(inner.leafs_connected),
        );
        metrics.insert(
            "fed.hub_issued".into(),
            json!(inner
                .record
                .as_ref()
                .map_or(0, |record| record.issued.len())),
        );
        metrics
    }

    /// Starts the hub follower and the driving task. The paired-device follower starts
    /// the first time this computer is the hub.
    pub fn spawn(self: &Arc<Self>) {
        let (notices, hub_views) = mpsc::channel(16);
        tokio::spawn(follow_hub(
            self.deps.callosum.clone(),
            notices,
            self.timing.read_period,
        ));
        let (devices_tx, device_views) = mpsc::channel(16);
        *self
            .device_views
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(devices_tx);
        tokio::spawn(self.clone().run(hub_views, device_views));
    }

    async fn run(
        self: Arc<Self>,
        mut hub_views: mpsc::Receiver<HubView>,
        mut device_views: mpsc::Receiver<Devices>,
    ) {
        loop {
            self.step(Instant::now()).await;
            let sleep = self
                .inner()
                .retiring
                .as_ref()
                .map_or(self.timing.tick, |(_, until)| {
                    self.timing
                        .tick
                        .min(until.saturating_duration_since(Instant::now()))
                });
            tokio::select! {
                view = hub_views.recv() => match view {
                    Some(view) => self.apply_hub(view),
                    None => return,
                },
                Some(devices) = device_views.recv() => self.apply_devices(devices),
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(sleep) => {}
            }
        }
    }

    /// Takes in a hub notice.
    pub fn apply_hub(&self, view: HubView) {
        let mut inner = self.inner();
        inner.view_known = true;
        if inner.view == view {
            return;
        }
        let was_self = matches!(inner.view, HubView::SelfHub { .. });
        let is_self = matches!(view, HubView::SelfHub { .. });
        let now = Instant::now();
        let was_serving = inner.serving_fingerprint(now).is_some();
        if is_self {
            inner.retiring = None;
        } else if let HubView::SelfHub { fingerprint, .. } = &inner.view {
            if self.published.borrow().listener.is_some() {
                inner.retiring = Some((fingerprint.clone(), now + HUB_RETIREMENT));
            }
        }
        if was_self != is_self {
            log_event(
                "ckbus.federation.hub_role",
                json!({ "this_computer_is_hub": is_self }),
            );
            // Becoming the hub from cold re-checks the instance; cancelling a
            // retirement keeps serving the leaves without interruption.
            if is_self && !was_serving {
                inner.online = false;
                inner.online_retry = Retry::default();
                inner.setup_retry = Retry::default();
                inner.key_next_poll = None;
                inner.key_refusals.reset();
            }
        }
        // Decided here and not on the next step, so that no request in between gets an
        // identity that is about to go.
        let same_row = inner.view.fingerprint() == view.fingerprint()
            && inner.view.generation() == view.generation();
        inner.view = view;
        if !(was_self && is_self && same_row) {
            self.judge_role(&mut inner);
        }
    }

    /// Decides whether the recorded hub identity may serve under the current hub row.
    ///
    /// It may not if the leaf on this computer linked to another computer's hub since: the
    /// streams and the id are then from before that hub. That the row has another generation
    /// is no reason by itself, because the number also goes up while this hub runs, for
    /// example when somebody chooses the same hub again.
    fn judge_role(&self, inner: &mut Inner) {
        let renewal = inner.renewal.take();
        inner.role_settled = false;
        let HubView::SelfHub {
            fingerprint,
            generation,
            resume_hub_id,
        } = &inner.view
        else {
            return;
        };
        if !inner.record_read || inner.requested.is_some() {
            return;
        }
        if resume_hub_id.is_some() {
            // Nobody else served meanwhile, says callosum, so the messages here are current.
            inner.role_settled = !inner.is_another_hub();
            return;
        }
        let Some(record) = &inner.record else {
            inner.role_settled = true;
            return;
        };
        let store = Store::new(self.deps.files.store_root.clone());
        let linked_elsewhere = match store.read_last_linked_hub() {
            Ok(last) => last.is_some_and(|last| last != *fingerprint),
            Err(error) => {
                // Without the history nobody knows, and a hub that is fine must not lose
                // its streams.
                if !inner.link_history_logged {
                    log_event(
                        "ckbus.federation.hub_identity_kept",
                        json!({ "level": "WARN", "reason": error }),
                    );
                    inner.link_history_logged = true;
                }
                return;
            }
        };
        let made_for_this_row = generation.is_some() && record.role_generation == *generation;
        if !linked_elsewhere || made_for_this_row {
            inner.role_settled = true;
            return;
        }
        log_event(
            "ckbus.federation.hub_renewal_due",
            json!({ "generation": generation, "spki_sha256": record.spki_sha256 }),
        );
        inner.renewal = Some(renewal.unwrap_or_default());
        inner.setup_retry = Retry::default();
    }

    /// Takes in a paired-devices snapshot.
    pub fn apply_devices(&self, devices: Devices) {
        self.inner().devices = Some(devices);
    }

    fn self_fingerprint(&self) -> Option<String> {
        match &self.inner().view {
            HubView::SelfHub { fingerprint, .. } => Some(fingerprint.clone()),
            _ => None,
        }
    }

    /// One pass over everything due at `now`.
    pub async fn step(&self, now: Instant) {
        self.delete_old_streams(now).await;
        if !self.inner().view_known || !self.ensure_request_read() {
            return;
        }
        let serving = {
            let mut inner = self.inner();
            if inner.serving_fingerprint(now).is_some() {
                true
            } else {
                inner.retiring = None;
                inner.setup = SetupState::NotHub;
                inner.online = false;
                inner.releases = None;
                false
            }
        };
        if !serving {
            // The store under nats-hub and `hub.json` stay; only the listener goes.
            self.publish(None);
            if self.inner().requested.is_none() {
                return;
            }
        } else {
            self.start_following_devices();
        }
        if !self.ensure_record_read()
            || !self.renewed(now).await
            || !serving
            || self.refuses_another_hub()
        {
            return;
        }
        self.record_role().await;
        self.ensure_setup(now).await;
        {
            // One lock for both, so that a change of ports can't come in between and be
            // followed by the old listener.
            let inner = self.inner();
            if !inner.request_read || inner.requested.is_some() || inner.renewal.is_some() {
                return;
            }
            self.publish(inner.record.as_ref().map(HubListener::from));
            if inner.record.is_none() {
                return;
            }
        }
        self.ensure_online(now).await;
        self.restart_after_renewal().await;
        self.ensure_releases(now).await;
        self.ensure_memory(now).await;
        self.revoke_removed().await;
        self.push_revocations(now).await;
        self.poll_leafs(now).await;
    }

    fn publish(&self, listener: Option<HubListener>) {
        self.published.send_if_modified(|state| {
            if state.decided && state.listener == listener {
                return false;
            }
            // The engine ignores a state at or below the generation it holds, and it
            // outlives a ck-bus restart. By the clock, a restarted ck-bus is ahead of its
            // predecessor; if the clock was set back meanwhile, ck-nats-server gives the
            // engine larger numbers.
            state.generation = (state.generation + 1).max(unix_ms());
            state.listener = listener;
            state.decided = true;
            log_event(
                "ckbus.federation.hub_listener",
                json!({
                    "generation": state.generation,
                    "listening": state.listener.is_some(),
                }),
            );
            true
        });
    }

    fn start_following_devices(&self) {
        let mut inner = self.inner();
        if inner.following_devices {
            return;
        }
        let Some(sender) = self
            .device_views
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        else {
            return;
        };
        inner.following_devices = true;
        tokio::spawn(follow_devices(
            self.deps.devices.clone(),
            sender,
            self.timing.read_period,
        ));
    }

    /// Reads `hub.json` once. A damaged record fails setup and is left as it is.
    /// Repair moved config paths, and finish a change of ports, before the listener can make
    /// the engine read them.
    fn ensure_record_read(&self) -> bool {
        let mut inner = self.inner();
        if inner.record_read {
            return true;
        }
        let files = &self.deps.files;
        let record = match record::read(&files.store_root) {
            RecordFile::Absent => Ok(None),
            RecordFile::Present(mut record) => files
                .repair_config_paths()
                .and_then(|()| files.finish_port_change(&mut record))
                .map(|()| Some(*record)),
            RecordFile::Damaged { path, reason } => Err(format!(
                "{} is damaged ({reason}); it is left as it is",
                path.display()
            )),
        };
        match record {
            Ok(record) => inner.record = record,
            Err(error) => {
                if inner.last_error.as_deref() != Some(error.as_str()) {
                    log_event(
                        "ckbus.federation.hub_setup_failed",
                        json!({ "reason": error }),
                    );
                }
                inner.setup = SetupState::Failed;
                inner.last_error = Some(error);
                return false;
            }
        }
        inner.record_read = true;
        self.judge_role(&mut inner);
        true
    }

    /// Keeps a hub off that isn't the one this computer is to go back to. A new one would be
    /// empty, and the person's own records would seem to be gone.
    fn refuses_another_hub(&self) -> bool {
        let mut inner = self.inner();
        if !inner.is_another_hub() {
            return false;
        }
        let reason = "The message hub that this computer had before isn't here any more.";
        if inner.last_error.as_deref() != Some(reason) {
            log_event(
                "ckbus.federation.hub_setup_failed",
                json!({ "reason": reason }),
            );
        }
        inner.setup = SetupState::Failed;
        inner.last_error = Some(reason.to_string());
        drop(inner);
        self.publish(None);
        true
    }

    /// Deletes the streams of earlier times as the hub once they are old enough. This runs on
    /// every computer, because one that is no longer the hub has them, too.
    async fn delete_old_streams(&self, now: Instant) {
        {
            let mut inner = self.inner();
            if inner.earlier_next_look.is_some_and(|at| now < at) {
                return;
            }
            inner.earlier_next_look = Some(now + EARLIER_LOOK_EVERY);
        }
        let hub_dir = self.deps.files.hub_dir.clone();
        // There can be gigabytes of them.
        let deleted = tokio::task::spawn_blocking(move || earlier::delete_old(&hub_dir, unix_ms()));
        let failures = deleted
            .await
            .unwrap_or_else(|error| vec![error.to_string()]);
        for reason in failures {
            log_event(
                "ckbus.federation.hub_earlier_streams_undeleted",
                json!({ "level": "WARN", "reason": reason }),
            );
        }
    }

    /// Notes the hub row's generation in a record that has none, because an earlier ck-bus
    /// wrote it, or when this computer goes back to the hub that it had. In the second case
    /// the note is what keeps the hub once callosum leaves `resume_hub_id` out: without it,
    /// the link to the other hub in between would count as a reason to make a new one.
    async fn record_role(&self) {
        let _guard = self.record_lock.lock().await;
        let record = {
            let mut inner = self.inner();
            let goes_back = matches!(
                &inner.view,
                HubView::SelfHub {
                    resume_hub_id: Some(_),
                    ..
                }
            );
            let Some(before) = inner
                .record
                .clone()
                .filter(|record| record.role_generation.is_none() || goes_back)
            else {
                return;
            };
            let mut record = before.clone();
            inner.note_role(&mut record);
            if record.role_generation == before.role_generation {
                return;
            }
            inner.record = Some(record.clone());
            record
        };
        if let Err(error) = record::write(&self.deps.files.store_root, &record) {
            log_event(
                "ckbus.federation.hub_record_unwritten",
                json!({ "reason": error }),
            );
        }
    }

    /// Makes the hub a new one, on request or if [`Self::judge_role`] said so. True when
    /// nothing is left to do, and only then may the new hub serve.
    ///
    /// The order matters. Nobody may link between the start of the server and the emptying
    /// of its streams, so the listener goes first and comes last. The old key goes only after
    /// the streams, and the record is written only when both are done, so a stop anywhere in
    /// between leads back here.
    async fn renewed(&self, now: Instant) -> bool {
        let _guard = self.record_lock.lock().await;
        let (mut record, vault_ready, answered_before, account_iat) = {
            let mut inner = self.inner();
            let Some(progress) = inner
                .requested
                .as_ref()
                .map(|pending| &pending.progress)
                .or(inner.renewal.as_ref())
            else {
                return true;
            };
            if !inner.setup_retry.due(now) {
                return false;
            }
            let (vault_ready, answered) = (progress.vault_ready, progress.answered);
            if let Some(pending) = &inner.requested {
                if inner
                    .record
                    .as_ref()
                    .and_then(|record| record.last_renewal.as_ref())
                    .is_some_and(|last| last.request_key == pending.saved.key())
                {
                    return match self.clear_request(&mut inner) {
                        Ok(()) => {
                            inner.role_settled = matches!(inner.view, HubView::SelfHub { .. })
                                && !inner.is_another_hub();
                            true
                        }
                        Err(error) => {
                            self.fail(&mut inner, now, error);
                            false
                        }
                    };
                }
                if pending.saved.streams_at_ms.is_none() {
                    if let Err(refusal) = inner.self_row() {
                        if let Err(error) = self.drop_request(&mut inner, refusal) {
                            self.fail(&mut inner, now, error);
                        }
                        return false;
                    }
                }
                if inner
                    .record
                    .as_ref()
                    .is_none_or(|record| record.spki_sha256 != pending.saved.old_id())
                {
                    self.fail(
                        &mut inner,
                        now,
                        "the pending hub renewal has no matching earlier record".into(),
                    );
                    return false;
                }
            }
            let Some(record) = inner.record.clone() else {
                return inner.requested.is_none();
            };
            (record, vault_ready, answered, inner.account_iat)
        };
        if !vault_ready {
            // Asked while a server may still run: without the vault there is no new hub, and
            // then the leaves that are still linked keep their link.
            match self.vault_can_renew(&record).await {
                Ok(true) => {
                    let mut inner = self.inner();
                    inner.setup_retry.succeeded();
                    if let Some(renewal) = inner.renewal_progress() {
                        renewal.vault_ready = true;
                    }
                }
                Ok(false) => {
                    let mut inner = self.inner();
                    if let Some(request) = &inner.requested {
                        let error = if request.saved.streams_at_ms.is_some() {
                            Err(vault_must_renew(
                                "the vault no longer supports hub TLS rotation".into(),
                            ))
                        } else {
                            self.drop_request(&mut inner, RenewRefusal::VaultTooOld)
                        };
                        if let Err(error) = error {
                            self.fail(&mut inner, now, error);
                        }
                        return false;
                    }
                    drop(inner);
                    self.keep_identity();
                    return true;
                }
                Err(error) => {
                    self.fail(&mut self.inner(), now, vault_must_renew(error));
                    return false;
                }
            }
        }

        let admin = record.ports().admin;
        let answers = self.deps.server.answers(admin).await;
        self.publish(None);
        {
            let mut inner = self.inner();
            inner.online = false;
            inner.online_retry = Retry::default();
            inner.releases = None;
            inner.leafs_connected = None;
            inner.leaf_next_poll = None;
            if let Some(renewal) = inner.renewal_progress() {
                renewal.answered |= answers;
            }
        }
        self.deps.server.disconnect().await;
        let told = self.withdrawal().since;
        let engine_gone = told.is_some_and(|since| {
            now.saturating_duration_since(since) >= self.timing.engine_gone_after
        });
        // NATS closes its port only after its store, so a port that was open and is closed
        // now means that the files are at rest. After the longer wait the engine has ended
        // for certain, and what still answers there is another program.
        if !(engine_gone || (answered_before && !answers)) {
            let waiting = if told.is_some() || answers {
                "The message hub on this computer starts again as soon as its earlier server \
                 has ended."
            } else {
                "The message hub on this computer starts again as soon as its server program, \
                 the Message Bus Hub, runs and answers."
            };
            let mut inner = self.inner();
            if inner.last_error.as_deref() != Some(waiting) {
                log_event(
                    "ckbus.federation.hub_renewal_waits",
                    json!({ "reason": waiting, "admin_port": admin, "answers": answers }),
                );
            }
            inner.setup = SetupState::SettingUp;
            inner.last_error = Some(waiting.to_string());
            return false;
        }

        let (moved, requested) = match self.move_renewal_streams(&record) {
            Ok(Some(moved)) => moved,
            Ok(None) => return false,
            Err(error) => {
                self.fail(&mut self.inner(), now, error);
                return false;
            }
        };
        if moved != 0 && requested.is_none() {
            log_event(
                "ckbus.federation.hub_streams_set_aside",
                json!({ "streams": moved }),
            );
        }

        let keys = match match &requested {
            Some(request) => self.replace_requested_key(request).await,
            None => self.replace_tls_key(&record).await,
        } {
            Ok(keys) => keys,
            Err(error) => {
                self.fail(&mut self.inner(), now, vault_must_renew(error));
                return false;
            }
        };
        let generation = self.inner().view.generation().map(str::to_owned);
        let result = async {
            let local_port = self.local_port();
            if local_port == Some(admin) {
                // The local server took the port while this computer wasn't the hub. Without
                // a listener nobody reports a taken port, so the hub moves here.
                let ports = choose_ports(self.deps.account, local_port, self.deps.port_is_free)?;
                (record.leaf_port, record.admin_port) = (Some(ports.leaf), Some(ports.admin));
            }
            // The new identity serves a fresh store, not the streams just set aside.
            record.memory_change = None;
            let mut prepared = self
                .prepare_setup(Some(&record), &keys, account_iat, generation)
                .await?;
            let streams = if let Some(request) = &requested {
                prepared.record.last_renewal = Some(FinishedRenewal {
                    request_key: request.key().to_owned(),
                    hub_id: prepared.record.spki_sha256.clone(),
                    restart_attempted: false,
                });
                earlier::archive_count(
                    &self.deps.files.hub_dir,
                    request.streams_at_ms.expect("move committed"),
                )?
            } else {
                0
            };
            let (record, iat) = self.write_setup(prepared)?;
            Ok((record, iat, streams))
        }
        .await;
        let mut inner = self.inner();
        match result {
            Ok((record, iat, streams)) => {
                inner.renewal = None;
                inner.role_settled = true;
                if let Some(request) = &requested {
                    log_event(
                        "ckbus.federation.hub_renew_finished",
                        json!({
                            "old_hub_id": request.old_id(), "new_hub_id": record.spki_sha256, "streams": streams
                        }),
                    );
                }
                self.set_up(&mut inner, now, record, iat);
                if requested.is_some() {
                    if let Err(error) = self.clear_request(&mut inner) {
                        self.fail(&mut inner, now, error);
                        return false;
                    }
                }
                true
            }
            Err(error) => {
                self.fail(&mut inner, now, error);
                false
            }
        }
    }

    /// Whether the vault can give the hub a new key and signs what hub setup needs. An error
    /// when it can't say or doesn't sign now, for example because it is locked.
    async fn vault_can_renew(&self, record: &HubRecord) -> Result<bool, KeyFailure> {
        let vault = self.deps.vault.as_ref();
        if !vault.can_rotate_hub_tls().await? {
            return Ok(false);
        }
        let keys = self.read_keys().await?;
        self.remember_vault_key(keys.tls.public)?;
        // A locked vault may still answer with public keys. Only a signature shows that it
        // is open, and this one is thrown away.
        sign_claims(vault, &self.operator_key, NkeyRole::Operator, |issuer| {
            operator_claims(issuer, &record.system_account, unix_secs())
        })
        .await?;
        Ok(true)
    }

    /// Goes on with the old identity and the old streams, because the vault is too old to
    /// make another key. Emptied streams under an id that other computers know would look
    /// like damage to them.
    fn keep_identity(&self) {
        log_event(
            "ckbus.federation.hub_identity_kept",
            json!({
                "level": "WARN",
                "reason": format!(
                    "the vault doesn't have {HUB_TLS_ROTATE_CAPABILITY}; the hub keeps its \
                     earlier id and messages"
                ),
            }),
        );
        let mut inner = self.inner();
        inner.renewal = None;
        // A hub that ran all the time is still ready. Any other state comes from this
        // renewal or an earlier role and is found out again.
        if inner.setup != SetupState::Ready {
            inner.online = false;
            inner.online_retry = Retry::default();
            inner.last_error = None;
        }
        inner.setup_retry = Retry::default();
    }

    /// Has the vault replace the TLS key of `record` and reads the hub's keys. It names the
    /// record's key and never the vault's current one, so repeating this after a stop doesn't
    /// replace the new key as well.
    async fn replace_tls_key(&self, record: &HubRecord) -> Result<HubKeys, KeyFailure> {
        let old = certificate_public_key(&record.cert_der)
            .ok_or("hub.json has no readable certificate, so the old key isn't known")?;
        let new = self
            .deps
            .vault
            .rotate_hub_tls(&old)
            .await
            .map_err(|error| KeyFailure::for_key(&self.tls_key, &error))?;
        let keys = self.read_keys().await?;
        if new.public == old || keys.tls.public == old {
            return Err("the vault still has the hub's old key".into());
        }
        Ok(keys)
    }

    fn local_port(&self) -> Option<u16> {
        self.deps.local_server_url.as_deref().and_then(url_port)
    }

    /// Runs setup when there is no record, or when a hub key's `key_id` moved since the
    /// record was made; otherwise only re-reads the keys once per `key_poll`.
    async fn ensure_setup(&self, now: Instant) {
        let _guard = self.record_lock.lock().await;
        {
            let inner = self.inner();
            if inner.setup_deferred() {
                return;
            }
            let polled = inner.key_next_poll.is_some_and(|at| now < at);
            if (inner.record.is_some() && polled) || !inner.setup_retry.due(now) {
                return;
            }
        }
        let keys = self.read_keys().await;
        let (keys, previous, account_iat, generation) = {
            let mut inner = self.inner();
            if inner.setup_deferred() {
                return;
            }
            let keys = match keys {
                Ok(keys) => keys,
                Err(error) => {
                    if inner.record.is_some() {
                        // The record stays in force; the next poll tries again.
                        let mut wait = self.timing.key_poll;
                        if error.refused {
                            wait = wait.max(inner.key_refusals.refused());
                        }
                        inner.key_next_poll = Some(now + wait);
                    } else {
                        self.fail(&mut inner, now, error);
                    }
                    return;
                }
            };
            inner.key_refusals.reset();
            let current = inner.record.as_ref().is_some_and(|record| {
                record.operator_key_id == keys.operator.key_id
                    && record.account_key_id == keys.account.key_id
                    && record.tls_key_id == keys.tls.key_id
            });
            if current {
                inner.key_next_poll = Some(now + self.timing.key_poll);
                return;
            }
            let previous = inner.record.clone();
            let generation = inner
                .view
                .generation()
                .filter(|_| inner.role_settled)
                .or_else(|| previous.as_ref()?.role_generation.as_deref())
                .map(str::to_owned);
            (keys, previous, inner.account_iat, generation)
        };
        log_event(
            "ckbus.federation.hub_setup",
            json!({ "reason": if previous.is_some() { "key_rotated" } else { "first" } }),
        );
        let result = self
            .prepare_setup(previous.as_ref(), &keys, account_iat, generation)
            .await;
        let mut inner = self.inner();
        // A request can arrive while setup was waiting for signatures. Check again before
        // committing, so setup cannot adopt the restored vault's TLS key first.
        if inner.setup_deferred() {
            return;
        }
        match result.and_then(|prepared| self.write_setup(prepared)) {
            Ok((record, iat)) => self.set_up(&mut inner, now, record, iat),
            Err(error) => self.fail(&mut inner, now, error),
        }
    }

    /// Takes over what [`Self::write_setup`] wrote.
    fn set_up(&self, inner: &mut Inner, now: Instant, record: HubRecord, account_iat: i64) {
        log_event(
            "ckbus.federation.hub_setup_written",
            json!({
                "operator": record.operator_public,
                "system_account": record.system_account,
                "hub_account": record.hub_account,
                "spki_sha256": record.spki_sha256,
            }),
        );
        inner.record = Some(record);
        inner.account_iat = account_iat;
        inner.setup = SetupState::SettingUp;
        inner.online = false;
        inner.online_retry = Retry::default();
        inner.memory_ready = false;
        inner.memory_retry = Retry::default();
        inner.memory_error = None;
        inner.setup_retry.succeeded();
        inner.key_next_poll = Some(now + self.timing.key_poll);
        inner.last_error = None;
    }

    fn fail(&self, inner: &mut Inner, now: Instant, error: KeyFailure) {
        log_event(
            "ckbus.federation.hub_setup_failed",
            json!({ "reason": error.message }),
        );
        inner.setup = SetupState::Failed;
        inner.setup_retry.failed_key(now, &error);
        inner.last_error = Some(error.message);
    }

    async fn read_keys(&self) -> Result<HubKeys, KeyFailure> {
        let read = |id: &str| {
            let id = id.to_string();
            async move {
                self.deps
                    .vault
                    .public_key(&id)
                    .await
                    .map_err(|error| KeyFailure::for_key(&id, &error))
            }
        };
        Ok(HubKeys {
            operator: read(&self.operator_key).await?,
            account: read(&self.account_key).await?,
            tls: read(&self.tls_key).await?,
        })
    }

    /// Hub setup: the operator JWT, the system account and the hub account, all signed
    /// by the hub operator key; the listener certificate; `server.conf`; then the
    /// record. Account ids, issue records and revocations carry over a rotation.
    async fn prepare_setup(
        &self,
        previous: Option<&HubRecord>,
        keys: &HubKeys,
        account_iat: i64,
        role_generation: Option<String>,
    ) -> Result<PreparedSetup, KeyFailure> {
        let local_port = self.local_port();
        let ports = match previous {
            // Other computers and the running instance already use these. Only a taken port
            // moves them (see `port_taken`).
            Some(record) => record.ports(),
            None => choose_ports(self.deps.account, local_port, self.deps.port_is_free)?,
        };
        if local_port == Some(ports.admin) {
            return Err(format!(
                "the local server listens on {}, the hub's admin port; hub setup \
                 writes nothing",
                ports.admin
            )
            .into());
        }
        let system_account = previous
            .map(|record| record.system_account.clone())
            .unwrap_or_else(new_account_identity);
        let hub_account = previous
            .map(|record| record.hub_account.clone())
            .unwrap_or_else(new_account_identity);
        let revocations = previous
            .map(|record| record.revocations.clone())
            .unwrap_or_default();
        let now = unix_secs();
        let iat = now.max(account_iat + 1);
        let vault = self.deps.vault.as_ref();
        let operator = sign_claims(vault, &self.operator_key, NkeyRole::Operator, |issuer| {
            operator_claims(issuer, &system_account, now)
        })
        .await?;
        let operator_as_account = as_account_key(&operator.signer);
        let system = sign_claims(vault, &self.operator_key, NkeyRole::Operator, |issuer| {
            system_account_claims(issuer, &system_account, &operator_as_account, iat)
        })
        .await?;
        let account_signing_key = as_account_key(&keys.account);
        let hub = sign_claims(vault, &self.operator_key, NkeyRole::Operator, |issuer| {
            hub_account_claims(
                issuer,
                &hub_account,
                &account_signing_key,
                &revocations,
                iat,
            )
        })
        .await?;
        let operator_public =
            crate::credentials::nkey::encode_public(NkeyRole::Operator, &operator.signer.public);
        // Reissued only when the TLS key rotates, so the SPKI callosum announces and the
        // bytes the engine serves stay the same across restarts.
        let cert_der = match previous {
            Some(record)
                if record.tls_key_id == keys.tls.key_id
                    && certificate_public_key(&record.cert_der) == Some(keys.tls.public) =>
            {
                record.cert_der.clone()
            }
            _ => self_issued_certificate(&keys.tls.public),
        };
        let files = &self.deps.files;
        let conf = HubConf {
            admin_port: ports.admin,
            js_dir: &files.js_dir(),
            operator_jwt: &files.operator_jwt(),
            jwt_dir: &files.jwt_dir(),
            system_account: &system_account,
            system_account_jwt: &system.jwt,
            hub_account: &hub_account,
            hub_account_jwt: &hub.jwt,
        }
        .render()?;
        let record = HubRecord {
            operator_public,
            operator_key_id: operator.signer.key_id.clone(),
            account_key_id: keys.account.key_id.clone(),
            tls_key_id: keys.tls.key_id.clone(),
            system_account,
            hub_account,
            spki_sha256: spki_sha256_hex(&keys.tls.public),
            cert_der,
            issued: previous.map(|r| r.issued.clone()).unwrap_or_default(),
            removed: previous.map(|r| r.removed.clone()).unwrap_or_default(),
            revocations,
            // The preloaded hub account JWT carries every revocation, and the instance
            // gets the same JWT pushed when it comes up.
            revocations_pushed: false,
            leaf_port: previous.map_or(Some(ports.leaf), |r| r.leaf_port),
            admin_port: previous.map_or(Some(ports.admin), |r| r.admin_port),
            role_generation,
            memory_change: previous.and_then(|record| record.memory_change),
            last_renewal: previous.and_then(|record| record.last_renewal.clone()),
        };
        Ok(PreparedSetup {
            record,
            account_iat: iat,
            operator_jwt: operator.jwt,
            server_conf: conf,
        })
    }

    fn write_setup(&self, prepared: PreparedSetup) -> Result<(HubRecord, i64), KeyFailure> {
        let files = &self.deps.files;
        let PreparedSetup {
            record,
            account_iat,
            operator_jwt,
            server_conf,
        } = prepared;
        for dir in [&files.hub_dir, &files.jwt_dir(), &files.js_dir()] {
            fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        }
        write_text(&files.operator_jwt(), &operator_jwt)?;
        write_text(&files.server_conf(), &server_conf)?;
        record::write(&files.store_root, &record)?;
        Ok((record, account_iat))
    }

    /// Once per hub role and after each setup: pushes the hub account JWT through the
    /// system account and creates the account-wide streams and every issued box's
    /// inbox. Until the instance answers, setup stays `setting_up` and is retried.
    async fn ensure_online(&self, now: Instant) {
        let _guard = self.record_lock.lock().await;
        let record = {
            let inner = self.inner();
            if inner.online || !inner.online_retry.due(now) {
                return;
            }
            match inner.record.clone() {
                Some(record) => record,
                None => return,
            }
        };
        let result = self.bring_online(&record).await;
        let mut inner = self.inner();
        match result {
            Ok(iat) => {
                log_event(
                    "ckbus.federation.hub_ready",
                    json!({ "hub_account": record.hub_account }),
                );
                inner.online = true;
                inner.online_retry.succeeded();
                inner.memory_ready = false;
                inner.memory_retry = Retry::default();
                inner.memory_error = None;
                inner.setup = SetupState::Ready;
                inner.last_error = None;
                inner.account_iat = iat;
                if let Some(current) = inner.record.as_mut() {
                    if current.revocations == record.revocations {
                        current.revocations_pushed = true;
                    }
                }
            }
            Err(error) => {
                if inner.last_error.as_deref() != Some(error.message.as_str()) {
                    log_event(
                        "ckbus.federation.hub_instance_unavailable",
                        json!({ "reason": error.message }),
                    );
                }
                inner.setup = SetupState::SettingUp;
                inner.online_retry.failed_key(now, &error);
                inner.last_error = Some(error.message);
            }
        }
    }

    /// Keeps one connection that answers release requests. A new one is subscribed
    /// before the old one goes, so no request falls between them.
    async fn ensure_releases(&self, now: Instant) {
        let record = {
            let inner = self.inner();
            let Some(record) = inner.record.as_ref().filter(|_| inner.online) else {
                return;
            };
            let served = inner
                .releases
                .as_ref()
                .is_some_and(|(account, open)| *account == record.hub_account && open.usable());
            if served || !inner.releases_retry.due(now) {
                return;
            }
            record.clone()
        };
        let result = self.deps.server.serve_releases(&record).await;
        let mut inner = self.inner();
        if !inner.still_at(&record) {
            return;
        }
        match result {
            Ok(releases) => {
                inner.releases = Some((record.hub_account, releases));
                inner.releases_retry.succeeded();
            }
            Err(error) => {
                if inner.releases_retry.at.is_none() {
                    log_event(
                        "ckbus.federation.file_release_unavailable",
                        json!({ "reason": error.message }),
                    );
                }
                inner.releases_retry.failed_key(now, &error);
            }
        }
    }

    async fn bring_online(&self, record: &HubRecord) -> Result<i64, KeyFailure> {
        let iat = self.push_hub_account(record).await?;
        let mut streams = vec![
            HubStream::IdLog,
            HubStream::Residence,
            HubStream::Cuts,
            HubStream::Rooms,
            HubStream::VaultSharedLogins,
            HubStream::VaultManifestActive,
            HubStream::VaultRecoveryKey,
            HubStream::SpendTotals,
            HubStream::VaultSyncedItems,
            HubStream::FleetRecords,
            HubStream::FleetRecordResults,
            HubStream::PlexusEvents,
            HubStream::PlexusWatches,
            HubStream::EngramDeletions,
        ];
        let mut boxes: Vec<&str> = record.issued.values().map(|i| i.box_id.as_str()).collect();
        boxes.sort_unstable();
        boxes.dedup();
        let hub = HubName::from_key_pin(&record.spki_sha256).map_err(|error| error.to_string())?;
        streams.extend(boxes.into_iter().map(|box_id| HubStream::Inbox {
            box_id: box_id.to_string(),
            hub: hub.clone(),
        }));
        self.deps.server.ensure_streams(record, &streams).await?;
        Ok(iat)
    }

    /// Re-signs the hub account JWT with the record's revocations and pushes it.
    async fn push_hub_account(&self, record: &HubRecord) -> Result<i64, KeyFailure> {
        let account = self
            .deps
            .vault
            .public_key(&self.account_key)
            .await
            .map_err(|error| KeyFailure::for_key(&self.account_key, &error))?;
        let account_signing_key = as_account_key(&account);
        let iat = unix_secs().max(self.inner().account_iat + 1);
        let signed = sign_claims(
            self.deps.vault.as_ref(),
            &self.operator_key,
            NkeyRole::Operator,
            |issuer| {
                hub_account_claims(
                    issuer,
                    &record.hub_account,
                    &account_signing_key,
                    &record.revocations,
                    iat,
                )
            },
        )
        .await?;
        self.inner().account_iat = iat;
        self.deps
            .server
            .apply_account(record, &record.hub_account, &signed.jwt)
            .await?;
        Ok(iat)
    }

    /// Moves every issued computer that the paired devices no longer list as live to
    /// the removed list and revokes every key that could still have a valid JWT.
    async fn revoke_removed(&self) {
        let _guard = self.record_lock.lock().await;
        let self_fp = self
            .inner()
            .serving_fingerprint(Instant::now())
            .map(str::to_owned);
        let mut inner = self.inner();
        let Some(devices) = inner.devices.clone() else {
            return;
        };
        let Some(record) = inner.record.as_mut() else {
            return;
        };
        let gone: Vec<String> = record
            .issued
            .keys()
            .filter(|fp| Some(fp.as_str()) != self_fp.as_deref() && devices.is_removed(fp))
            .cloned()
            .collect();
        if gone.is_empty() {
            return;
        }
        let now = unix_secs();
        for fingerprint in gone {
            let Some(issued) = record.issued.remove(&fingerprint) else {
                continue;
            };
            log_event(
                "ckbus.federation.hub_leaf_revoked",
                json!({
                    "fingerprint": fingerprint,
                    "box": issued.box_id,
                    "leaf_nkey": issued.leaf_nkey,
                }),
            );
            revoke_key(
                &mut record.revocations,
                &issued.leaf_nkey,
                now.max(issued.issued_at),
            );
            for (key, last_issue) in issued.previous_keys {
                if last_issue.saturating_add(LEAF_JWT_LIFETIME_SECS) > now {
                    revoke_key(&mut record.revocations, &key, now.max(last_issue));
                }
            }
            record.removed.insert(
                fingerprint,
                Removed {
                    box_id: issued.box_id,
                    leaf_nkey: issued.leaf_nkey,
                    removed_at: now,
                },
            );
        }
        record.revocations_pushed = false;
        let mut snapshot = record.clone();
        inner.note_role(&mut snapshot);
        inner.record = Some(snapshot.clone());
        inner.revocation_retry = Retry::default();
        drop(inner);
        if let Err(error) = record::write(&self.deps.files.store_root, &snapshot) {
            log_event(
                "ckbus.federation.hub_record_unwritten",
                json!({ "reason": error }),
            );
        }
    }

    /// Pushes recorded revocations the instance has not read back yet. The claims
    /// update itself closes the revoked leaf's connection.
    async fn push_revocations(&self, now: Instant) {
        let _guard = self.record_lock.lock().await;
        let record = {
            let inner = self.inner();
            if !inner.online || !inner.revocation_retry.due(now) {
                return;
            }
            match inner.record.as_ref() {
                Some(record) if !record.revocations_pushed => record.clone(),
                _ => return,
            }
        };
        let result = self.push_hub_account(&record).await;
        let mut inner = self.inner();
        match result {
            Ok(_) => {
                log_event(
                    "ckbus.federation.hub_revocations_pushed",
                    json!({ "revoked": record.revocations.len() }),
                );
                inner.revocation_retry.succeeded();
                // Leaf counts are read again at once, so health shows the kick.
                inner.leaf_next_poll = None;
                if let Some(current) = inner.record.as_mut() {
                    if current.revocations == record.revocations {
                        current.revocations_pushed = true;
                        let mut snapshot = current.clone();
                        inner.note_role(&mut snapshot);
                        inner.record = Some(snapshot.clone());
                        drop(inner);
                        let _ = record::write(&self.deps.files.store_root, &snapshot);
                    }
                }
            }
            Err(error) => {
                log_event(
                    "ckbus.federation.hub_revocations_unpushed",
                    json!({ "reason": error.message }),
                );
                inner.revocation_retry.failed_key(now, &error);
            }
        }
    }

    async fn poll_leafs(&self, now: Instant) {
        let record = {
            let inner = self.inner();
            if !inner.online || inner.leaf_next_poll.is_some_and(|at| now < at) {
                return;
            }
            inner.record.clone()
        };
        let Some(record) = record else { return };
        let count = self.deps.server.leaf_count(&record).await;
        let mut inner = self.inner();
        if !inner.still_at(&record) {
            return;
        }
        let mut wait = self.timing.leaf_poll;
        match &count {
            Ok(_) => inner.leaf_refusals.reset(),
            // Reading the count opens a connection, which needs a vault signature.
            Err(error) if error.refused => wait = wait.max(inner.leaf_refusals.refused()),
            Err(_) => {}
        }
        inner.leafs_connected = count.ok();
        inner.leaf_next_poll = Some(now + wait);
    }

    /// `ckbus.hub_port_taken`: the hub's server can't start on the listener of state
    /// `generation`, because another program holds `port`. Moves the hub to another pair of
    /// ports and says whether it did. The server only looks again after `false`, so nothing
    /// changes for a report about a listener that is gone, a port that isn't the hub's or
    /// one that is free again.
    pub async fn port_taken(&self, generation: u64, port: u16) -> bool {
        let _guard = self.record_lock.lock().await;
        let now = Instant::now();
        let mut record = {
            let inner = self.inner();
            let current = {
                let state = self.published.borrow();
                state.listener.is_some() && state.generation == generation
            };
            let paused = inner
                .ports_changed
                .is_some_and(|at| now < at + PORT_CHANGE_PAUSE);
            match &inner.record {
                Some(record)
                    if current
                        && !paused
                        && inner.renewal.is_none()
                        && inner.requested.is_none() =>
                {
                    let mut record = record.clone();
                    inner.note_role(&mut record);
                    record
                }
                _ => return false,
            }
        };
        let old = record.ports();
        let own = |port| [old.leaf, old.admin].contains(&port);
        let is_free = self.deps.port_is_free;
        if !own(port) || is_free(port) {
            return false;
        }
        let local_port = self.local_port();
        // Both ports change. The other program may end while this looks, and the old pair
        // would then be the first free one again.
        let written = choose_ports(self.deps.account, local_port, |port| {
            !own(port) && is_free(port)
        })
        .and_then(|new| self.deps.files.write_ports(&mut record, new).map(|()| new));
        let new = match written {
            Ok(new) => new,
            Err(reason) => {
                log_event(
                    "ckbus.federation.hub_ports_unchanged",
                    json!({ "taken_port": port, "reason": reason }),
                );
                return false;
            }
        };
        let pair = |ports: HubPorts| json!({ "leaf": ports.leaf, "admin": ports.admin });
        log_event(
            "ckbus.federation.hub_ports_changed",
            json!({ "old": pair(old), "new": pair(new) }),
        );
        {
            let mut inner = self.inner();
            inner.ports_changed = Some(now);
            // The instance starts again on the new ports, so everything ck-bus sets up in
            // it is due again, over new connections.
            inner.setup = SetupState::SettingUp;
            inner.online = false;
            inner.online_retry = Retry::default();
            inner.releases = None;
            inner.releases_retry = Retry::default();
            inner.leafs_connected = None;
            inner.leaf_next_poll = None;
            let listener = HubListener::from(&record);
            inner.record = Some(record);
            // The hub role can end meanwhile. The listener is withdrawn then, and stays so.
            if self.current().listener.is_some() {
                self.publish(Some(listener));
            }
        }
        self.wake.notify_one();
        self.deps.server.disconnect().await;
        true
    }

    /// `ckbus.hub_identity_read`: `{spki_sha256, leaf_port}` while this computer is the
    /// hub and setup has written its certificate, `{hub: null}` once ck-bus knows it
    /// serves no hub certificate, and `None` while it can't tell yet: before the first
    /// hub view arrives, on the hub before it has read its record after a start, and while
    /// the hub is being made a new one.
    /// Callosum takes `null` as a withdrawal of its pin and rotates every computer
    /// session, so that window must never answer `null`. Nor may it answer the old pin:
    /// Callosum tells every other computer the first one it gets.
    pub fn identity_json(&self) -> Option<Value> {
        let inner = self.inner();
        if !inner.view_known || inner.requested.is_some() {
            return None;
        }
        if !matches!(inner.view, HubView::SelfHub { .. }) {
            return Some(json!({ "hub": null }));
        }
        if !inner.request_read
            || !inner.record_read
            || inner.renewal.is_some()
            || inner.is_another_hub()
        {
            return None;
        }
        Some(match inner.record.as_ref() {
            Some(record) => json!({
                "spki_sha256": record.spki_sha256,
                "leaf_port": record.ports().leaf,
            }),
            None => json!({ "hub": null }),
        })
    }

    /// `ckbus.own_hub_read`: the hub that this computer ran last, also while another
    /// computer is the hub. A computer whose join came to nothing goes back to it: callosum
    /// then names this computer with `hub_id` as the row's `resume_hub_id`.
    ///
    /// `Ok(None)` while the hub is being made new.
    pub fn own_hub_json(&self) -> Result<Option<Value>, String> {
        let inner = self.inner();
        if inner.renewal.is_some() || inner.requested.is_some() {
            return Ok(None);
        }
        let answer = |record: Option<&HubRecord>| {
            Ok(Some(json!({
                "own_hub": record.map(|record| json!({
                    "hub_id": record.spki_sha256,
                    "generation": record.role_generation,
                })),
            })))
        };
        if inner.record_read {
            return answer(inner.record.as_ref());
        }
        // A computer that isn't the hub has had no reason to read its record.
        match record::read(&self.deps.files.store_root) {
            RecordFile::Absent => answer(None),
            RecordFile::Present(record) => answer(Some(&record)),
            RecordFile::Damaged { path, reason } => {
                Err(format!("{} is damaged ({reason})", path.display()))
            }
        }
    }

    fn identity(&self) -> Option<LocalHubIdentity> {
        let inner = self.inner();
        if !matches!(inner.view, HubView::SelfHub { .. })
            || inner.renewal.is_some()
            || inner.requested.is_some()
            || inner.is_another_hub()
        {
            return None;
        }
        inner.record.as_ref().map(|record| LocalHubIdentity {
            spki_sha256: record.spki_sha256.clone(),
            leaf_port: record.ports().leaf,
        })
    }

    /// `ckbus.hub_tls_sign`: one TLS 1.3 handshake signature for the hub listener.
    pub async fn tls_sign(&self, message_b64: &str, scheme: &str) -> Result<Value, Refusal> {
        let taken = self.inner().tls_bucket.try_take(Instant::now());
        if !taken {
            let wait = self.inner().tls_bucket.next_token_in();
            return Err(Refusal::new(
                tls_code::RATE_LIMITED,
                format!("more than 20 hub handshakes a second; next in {wait:?}"),
            ));
        }
        if scheme != "ed25519" {
            return Err(Refusal::new(
                tls_code::BAD_REQUEST,
                format!("scheme {scheme:?} is not ed25519"),
            ));
        }
        let message = URL_SAFE_NO_PAD
            .decode(message_b64)
            .map_err(|_| Refusal::new(tls_code::BAD_REQUEST, "message_b64 is not base64url"))?;
        if !is_certificate_verify_content(&message) {
            return Err(Refusal::new(
                tls_code::INVALID_MESSAGE,
                "the message is not TLS 1.3 server CertificateVerify content",
            ));
        }
        let tls_key_id = {
            let inner = self.inner();
            match (inner.serving_fingerprint(Instant::now()), &inner.record) {
                (Some(_), Some(record)) if !inner.blocks_login() => record.tls_key_id.clone(),
                _ => {
                    return Err(Refusal::new(
                        tls_code::NOT_HUB,
                        "this computer serves no hub listener",
                    ))
                }
            }
        };
        let signed = tokio::time::timeout(
            self.timing.sign_timeout,
            self.deps.vault.sign(&self.tls_key, &message),
        )
        .await;
        let signature = match signed {
            Ok(Ok(signature)) => signature,
            Ok(Err(error)) => {
                return Err(Refusal::new(tls_code::VAULT_UNAVAILABLE, error.to_string()))
            }
            Err(_) => {
                return Err(Refusal::new(
                    tls_code::VAULT_UNAVAILABLE,
                    format!(
                        "credential.sign took longer than {:?}",
                        self.timing.sign_timeout
                    ),
                ))
            }
        };
        if signature.key_id != tls_key_id {
            // The certificate names the old key, so a client would refuse this
            // signature. Setup runs again now and reissues the certificate.
            self.inner().key_next_poll = None;
            self.wake.notify_one();
            return Err(Refusal::new(
                tls_code::KEY_ROTATED,
                "the hub TLS key changed since its certificate was issued",
            ));
        }
        Ok(json!({ "signature_b64": URL_SAFE_NO_PAD.encode(signature.signature) }))
    }

    /// `ckbus.hub_leaf_issue` for the paired computer `fingerprint`.
    pub async fn leaf_issue(&self, fingerprint: &str, leaf_nkey: &str) -> Result<String, Refusal> {
        self.ready_to_issue()?;
        check_leaf_nkey(leaf_nkey)?;
        let devices = self
            .deps
            .devices
            .read()
            .await
            .map_err(|error| Refusal::new(issue_code::CALLOSUM_UNAVAILABLE, error))?;
        let devices = parse_devices(&devices)
            .map_err(|error| Refusal::new(issue_code::CALLOSUM_UNAVAILABLE, error))?;
        if !devices.is_live_computer(fingerprint) {
            return Err(Refusal::new(
                issue_code::NOT_PAIRED,
                format!("{fingerprint} is not a live paired computer"),
            ));
        }
        let peers = self
            .deps
            .devices
            .peer_keys()
            .await
            .map_err(|error| Refusal::new(issue_code::CALLOSUM_UNAVAILABLE, error))?;
        let box_id = machine_id_for(&peers, fingerprint)
            .map_err(|error| Refusal::new(issue_code::CALLOSUM_UNAVAILABLE, error))?
            .ok_or_else(|| {
                Refusal::new(
                    issue_code::NO_MACHINE_ID,
                    format!("callosum binds no machine id to {fingerprint}"),
                )
            })?;
        self.issue_for(fingerprint, &box_id, leaf_nkey).await
    }

    /// The digest of the leaf grant this build gives `fingerprint`, or `None` when this
    /// computer serves no hub or has issued that computer nothing. It reads only the
    /// record, so asking costs no vault signature and no hub request.
    pub fn leaf_grant_digest(&self, fingerprint: &str) -> Option<String> {
        let inner = self.inner();
        inner.serving_fingerprint(Instant::now())?;
        if inner.renewal.is_some() {
            return None;
        }
        let record = inner.record.as_ref()?;
        let issued = record.issued.get(fingerprint)?;
        let hub = HubName::from_key_pin(&record.spki_sha256).ok()?;
        let machine = BoxId::parse(&issued.box_id).ok()?;
        Some(leaf_grant_digest(&machine, &hub, &issued.draining))
    }

    fn ready_to_issue(&self) -> Result<(), Refusal> {
        let inner = self.inner();
        if inner.serving_fingerprint(Instant::now()).is_none() {
            return Err(Refusal::new(
                issue_code::NOT_HUB,
                "this computer is not the hub",
            ));
        }
        if !inner.online || inner.blocks_login() {
            return Err(Refusal::new(
                issue_code::HUB_NOT_READY,
                format!(
                    "hub setup is {}{}",
                    inner.setup.name(),
                    inner
                        .last_error
                        .as_ref()
                        .map(|error| format!(": {error}"))
                        .unwrap_or_default()
                ),
            ));
        }
        Ok(())
    }

    /// Signs a 24 h leaf user JWT for `leaf_nkey` carrying `{box}`'s grant, creates the
    /// box's hub inbox if missing, and records the issue under `fingerprint`.
    async fn issue_for(
        &self,
        fingerprint: &str,
        box_id: &str,
        leaf_nkey: &str,
    ) -> Result<String, Refusal> {
        let machine = BoxId::parse(box_id)
            .map_err(|error| Refusal::new(issue_code::INVALID_MACHINE_ID, error.to_string()))?;
        let guard = self.record_lock.lock().await;
        // Looked at again under the lock: the role can have come back since the request came.
        let mut record = {
            let inner = self.inner();
            let record = inner.record.clone().filter(|_| !inner.blocks_login());
            record
                .ok_or_else(|| Refusal::new(issue_code::HUB_NOT_READY, "hub setup has not run"))?
        };
        let hub = HubName::from_key_pin(&record.spki_sha256)
            .map_err(|error| Refusal::new(issue_code::HUB_NOT_READY, error.to_string()))?;
        // Renewals also reconcile the inbox: a stream draining after a key rotation
        // can disappear from the grant as soon as it has no messages left.
        let mut draining = self
            .deps
            .server
            .ensure_streams(
                &record,
                &[HubStream::Inbox {
                    box_id: box_id.to_string(),
                    hub: hub.clone(),
                }],
            )
            .await
            .map_err(|error| Refusal::from_key(issue_code::HUB_UNAVAILABLE, error))?;
        let draining = draining.remove(box_id).unwrap_or_default();
        let (publish, subscribe) = leaf_permissions(&machine, &hub, &draining);
        // A key revoked at second `t` refuses every JWT issued at or before `t`, so a
        // re-paired computer's new JWT must be issued after its old cutoff.
        let now = unix_secs();
        let issued_at = record
            .revocations
            .get(leaf_nkey)
            .map_or(now, |cutoff| now.max(cutoff + 1));
        let name = format!("leaf_{box_id}");
        let user = UserJwt {
            user_public: leaf_nkey,
            issuer_account: &record.hub_account,
            name: &name,
            issued_at,
            expires_at: issued_at + LEAF_JWT_LIFETIME_SECS,
            publish: &publish,
            subscribe: &subscribe,
            answers_within: None,
        };
        let signed = sign_claims(
            self.deps.vault.as_ref(),
            &self.account_key,
            NkeyRole::Account,
            |issuer| user.claims(issuer),
        )
        .await
        .map_err(|error| Refusal::from_key(issue_code::VAULT_UNAVAILABLE, error))?;
        if signed.signer.key_id != record.account_key_id {
            // The hub account lists the old signing key, so the server would refuse this
            // JWT. Setup runs again now and re-signs the account.
            self.inner().key_next_poll = None;
            self.wake.notify_one();
            return Err(Refusal::new(
                issue_code::HUB_NOT_READY,
                "the hub account key changed since the hub account was signed",
            ));
        }
        let previous = record.issued.get(fingerprint);
        let mut previous_keys = previous
            .map(|issued| issued.previous_keys.clone())
            .unwrap_or_default();
        let mut rotated = false;
        if let Some(previous) = previous.filter(|issued| issued.leaf_nkey != leaf_nkey) {
            // A same-second re-pair can put the old JWT's issue time just ahead of now.
            revoke_key(
                &mut record.revocations,
                &previous.leaf_nkey,
                now.max(previous.issued_at),
            );
            previous_keys.insert(previous.leaf_nkey.clone(), previous.issued_at);
            record.revocations_pushed = false;
            rotated = true;
        }
        previous_keys.retain(|key, last_issue| {
            key != leaf_nkey && last_issue.saturating_add(LEAF_JWT_LIFETIME_SECS) > now
        });
        let entry = Issued {
            box_id: box_id.to_string(),
            leaf_nkey: leaf_nkey.to_string(),
            issued_at,
            previous_keys,
            draining,
        };
        if previous != Some(&entry) {
            record.removed.remove(fingerprint);
            record.issued.insert(fingerprint.to_string(), entry);
            self.inner().note_role(&mut record);
            record::write(&self.deps.files.store_root, &record)
                .map_err(|error| Refusal::new(issue_code::HUB_UNAVAILABLE, error))?;
            let mut inner = self.inner();
            inner.record = Some(record);
            if rotated {
                inner.revocation_retry = Retry::default();
            }
        }
        drop(guard);
        if rotated {
            self.push_revocations(Instant::now()).await;
        }
        log_event(
            "ckbus.federation.hub_leaf_issued",
            json!({
                "fingerprint": fingerprint,
                "box": box_id,
                "leaf_nkey": leaf_nkey,
                "expires_at": issued_at + LEAF_JWT_LIFETIME_SECS,
            }),
        );
        Ok(signed.jwt)
    }
}

fn revoke_key(revocations: &mut BTreeMap<String, i64>, key: &str, cutoff: i64) {
    revocations
        .entry(key.to_owned())
        .and_modify(|at| *at = (*at).max(cutoff))
        .or_insert(cutoff);
}

/// What a person reads while the hub waits for the vault.
fn vault_must_renew(error: KeyFailure) -> KeyFailure {
    KeyFailure {
        message: format!(
            "The message hub on this computer needs a new key before it starts again, and the \
             vault can't make one now. If the vault is locked, unlock it. ({})",
            error.message
        ),
        ..error
    }
}

/// The three hub keys' public halves as the vault reports them.
struct HubKeys {
    operator: VaultPublicKey,
    account: VaultPublicKey,
    tls: VaultPublicKey,
}

/// The hub machine's own leaf credential and listener, for its own leaf area.
#[async_trait]
impl LocalHub for HubArea {
    async fn identity(&self) -> Result<LocalHubIdentity, String> {
        if let Some(identity) = HubArea::identity(self) {
            return Ok(identity);
        }
        let inner = self.inner();
        Err(if !matches!(inner.view, HubView::SelfHub { .. }) {
            "the hub on this computer hasn't been told yet that it is the hub"
        } else if !inner.record_read {
            "the hub on this computer hasn't read its own record yet"
        } else if inner.renewal.is_some() {
            "the hub on this computer gets a new key first"
        } else {
            "hub setup has not written a certificate"
        }
        .into())
    }

    async fn issue(&self, leaf_nkey: &str) -> Result<String, KeyFailure> {
        let describe = |refusal: Refusal| KeyFailure {
            refused: refusal.key_refused,
            message: format!("{}: {}", refusal.code, refusal.message),
        };
        self.ready_to_issue().map_err(describe)?;
        check_leaf_nkey(leaf_nkey).map_err(describe)?;
        let fingerprint = self
            .self_fingerprint()
            .ok_or("this computer is not the hub")?;
        let box_id = self.deps.own.machine_id().await?;
        self.issue_for(&fingerprint, &box_id, leaf_nkey)
            .await
            .map_err(describe)
    }

    fn leaf_port(&self) -> Option<u16> {
        HubArea::identity(self).map(|identity| identity.leaf_port)
    }

    fn leaf_grant_digest(&self) -> Option<String> {
        HubArea::leaf_grant_digest(self, &self.self_fingerprint()?)
    }
}

fn check_leaf_nkey(leaf_nkey: &str) -> Result<(), Refusal> {
    if leaf_nkey.starts_with('U') && KeyPair::from_public_key(leaf_nkey).is_ok() {
        return Ok(());
    }
    Err(Refusal::new(
        issue_code::BAD_REQUEST,
        "leaf_nkey must be a user public nkey",
    ))
}

/// TLS 1.3 server `CertificateVerify` content (RFC 8446 section 4.4.3): 64 spaces, the
/// context string, a zero byte, then a SHA-256 or SHA-384 transcript hash. The vault
/// refuses anything else under the TLS key; checking here first keeps a malformed
/// request from spending a vault call.
pub fn is_certificate_verify_content(message: &[u8]) -> bool {
    const CONTEXT: &[u8] = b"TLS 1.3, server CertificateVerify\0";
    let prefix = 64 + CONTEXT.len();
    message.len() > prefix
        && message[..64].iter().all(|byte| *byte == b' ')
        && &message[64..prefix] == CONTEXT
        && matches!(message.len() - prefix, 32 | 48)
}

/// Follows `callosum.paired_devices_watch`, and reads `callosum.paired_devices_read`
/// every `period` while the watch is down. A snapshot that does not parse is dropped, so
/// it is never read as every computer leaving.
async fn follow_devices(
    devices: Arc<dyn PairedDevices>,
    views: mpsc::Sender<Devices>,
    period: Duration,
) {
    let mut retry = Duration::from_secs(1).min(period);
    let mut next_read = Instant::now();
    let forward = |body: Vec<u8>| match parse_devices(&body) {
        Ok(snapshot) => Some(snapshot),
        Err(reason) => {
            log_event(
                "ckbus.federation.paired_devices_unreadable",
                json!({ "reason": reason }),
            );
            None
        }
    };
    loop {
        match devices.watch().await {
            Ok(mut notices) => {
                retry = Duration::from_secs(1).min(period);
                while let Some(body) = notices.recv().await {
                    if let Some(snapshot) = forward(body) {
                        if views.send(snapshot).await.is_err() {
                            return;
                        }
                    }
                }
                next_read = Instant::now();
            }
            Err(reason) => log_event(
                "ckbus.federation.paired_devices_watch",
                json!({ "state": "unavailable", "reason": reason }),
            ),
        }
        if Instant::now() >= next_read {
            if let Ok(body) = devices.read().await {
                if let Some(snapshot) = forward(body) {
                    if views.send(snapshot).await.is_err() {
                        return;
                    }
                }
            }
            next_read = Instant::now() + period;
        }
        tokio::time::sleep(retry.min(next_read.saturating_duration_since(Instant::now()))).await;
        retry = (retry * 2).min(period);
    }
}

/// Replaces a text file as a whole, so a reader never sees half of it.
fn write_text(path: &Path, text: &str) -> Result<(), String> {
    crate::bootstrap::replace_file::replace_file(path, text.as_bytes(), None)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// For tests: the issue records as `{fingerprint: (box, nkey)}`.
#[cfg(test)]
pub fn issued(area: &HubArea) -> BTreeMap<String, (String, String)> {
    area.inner()
        .record
        .as_ref()
        .map(|record| {
            record
                .issued
                .iter()
                .map(|(fp, i)| (fp.clone(), (i.box_id.clone(), i.leaf_nkey.clone())))
                .collect()
        })
        .unwrap_or_default()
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
