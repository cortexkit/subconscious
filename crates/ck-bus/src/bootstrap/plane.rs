//! What bootstrap does on the broker, behind two traits so the boot sequence can be
//! driven against a recording fake as well as a real `nats-server`.
//!
//! `SystemPlane` is ck-bus's system-account user: the claims list, lookup and update
//! served by the server's full (directory) resolver, the kick, and the connect and
//! disconnect events the kick targets are learned from. `BoxPlane` is ck-bus's
//! box-account user: stream creation, the sentinel subject and the census bucket.
//!
//! A claims update is saved by the server without checking that its issuer is trusted
//! or that its `iat` is newer, so the update's own reply proves nothing about the
//! account the server will load. `apply_account_jwt` therefore reads every push back
//! through the lookup and treats anything but the exact pushed token as not applied.

use std::{fmt, sync::Arc, time::Duration};

use async_nats::jetstream::{self, kv, stream};
use async_trait::async_trait;
use cortexkit_bus_naming::{
    AccountNames, DiscardPolicy, ModuleBucket, StreamKind, StreamSpec, CENSUS_MAX_CONSUMERS, MIB,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, watch};

use crate::credentials::Credentials;

/// Server subjects the resolver and the server's system services answer on. The grant
/// that allows each comes from `cortexkit-bus-naming`'s `system_permissions`.
const CLAIMS_UPDATE: &str = "$SYS.REQ.CLAIMS.UPDATE";
const CLAIMS_LIST: &str = "$SYS.REQ.CLAIMS.LIST";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How many server error lines a slow reader of `SentinelLink::server_errors` may fall
/// behind by before the oldest are dropped. A probe reads them within one round, and a
/// round sees at most a handful.
const SERVER_ERROR_BACKLOG: usize = 64;

/// The census bucket's size cap. The foundation fixes history 1 and no TTL but names no
/// size, and a stream with no stated size is unbounded, so ck-bus states one. One value
/// per live module process, each well under 1 KiB (two keys, a jti, two counters and
/// the bound agent and room lists), so 16 MiB holds tens of thousands of live processes,
/// far past one machine's supervisor. The stream discards NEW when full: a census write
/// that does not fit is refused, and issuance fails loudly, instead of the server
/// evicting a live process's entry, which would read as that process being revoked.
pub const CENSUS_MAX_BYTES: i64 = 16 * MIB as i64;

/// The census bucket: KV puts carry no message id, so the window deduplicates nothing
/// there; it is stated at the value nats-server gives a KV bucket without a TTL.
pub const CENSUS_DUPLICATE_WINDOW: Duration = Duration::from_secs(2 * 60);
/// The census bucket's backing stream as ck-bus creates it.
pub fn census_config(account: &AccountNames) -> stream::Config {
    let buckets = account.buckets();
    // The census is a KV bucket: history 1, no TTL. It is created as its backing
    // stream directly, because the client library's bucket helper first reads the
    // account's JetStream info, which ck-bus's grant does not allow.
    // History 1 bounds messages per key without a stream-wide message count limit.
    // The census consumer cap bounds the shared budget for participant watches.
    stream::Config {
        name: buckets.census_stream.clone(),
        subjects: vec![format!("$KV.{}.>", buckets.census)],
        max_messages_per_subject: 1,
        max_bytes: CENSUS_MAX_BYTES,
        max_messages: -1,
        max_consumers: CENSUS_MAX_CONSUMERS,
        max_age: Duration::ZERO,
        duplicate_window: CENSUS_DUPLICATE_WINDOW,
        allow_rollup: true,
        deny_delete: true,
        allow_direct: true,
        discard: stream::DiscardPolicy::New,
        storage: stream::StorageType::File,
        num_replicas: 1,
        ..Default::default()
    }
}

/// A module KV store, derived from the reviewed naming table. Like census, it is
/// created through its backing stream so bootstrap needs no account-wide API grant.
pub fn module_bucket_config(
    account: &AccountNames,
    bucket: &ModuleBucket,
) -> Result<stream::Config, PlaneError> {
    let name = account
        .module_bucket_name(bucket.owner, bucket.name)
        .map_err(|error| PlaneError::new(error.to_string()))?;
    Ok(stream::Config {
        name: format!("KV_{name}"),
        subjects: vec![format!("$KV.{name}.>")],
        max_messages_per_subject: i64::from(bucket.history),
        max_message_size: i32::try_from(bucket.max_value_bytes)
            .map_err(|_| PlaneError::new(format!("module bucket {name}: value cap exceeds i32")))?,
        max_bytes: i64::try_from(bucket.max_bytes)
            .map_err(|_| PlaneError::new(format!("module bucket {name}: total cap exceeds i64")))?,
        max_age: bucket.ttl.map(Duration::from_secs).unwrap_or_default(),
        max_messages: -1,
        // This is a per-bucket bound, not a per-principal reservation: a reader
        // can block new watches, even the owner's, but not puts, key reads, or other buckets.
        // Unbounded watches would let one reader grow server memory for every module.
        max_consumers: bucket.max_consumers(),
        duplicate_window: bucket
            .ttl
            .map(Duration::from_secs)
            .unwrap_or(CENSUS_DUPLICATE_WINDOW)
            .min(CENSUS_DUPLICATE_WINDOW),
        allow_rollup: true,
        deny_delete: true,
        allow_direct: true,
        discard: stream::DiscardPolicy::New,
        storage: stream::StorageType::File,
        num_replicas: 1,
        ..Default::default()
    })
}

/// A shipped stream as ck-bus creates it. Optional limits stay at the client's
/// defaults unless the naming spec supplies them.
pub fn stream_config(spec: &StreamSpec) -> stream::Config {
    let mut config = stream::Config {
        name: spec.name.clone(),
        subjects: spec.subjects.clone(),
        max_age: spec.max_age,
        max_bytes: i64::try_from(spec.max_bytes).unwrap_or(i64::MAX),
        discard: match spec.discard {
            DiscardPolicy::Old => stream::DiscardPolicy::Old,
            DiscardPolicy::New => stream::DiscardPolicy::New,
        },
        retention: if spec.work_queue {
            stream::RetentionPolicy::WorkQueue
        } else {
            stream::RetentionPolicy::Limits
        },
        storage: stream::StorageType::File,
        num_replicas: 1,
        allow_direct: spec.kind == StreamKind::Event,
        ..Default::default()
    };
    if let Some(cap) = spec.max_msgs_per_subject {
        config.max_messages_per_subject = cap;
    }
    if let Some(cap) = spec.max_message_size {
        config.max_message_size = cap;
    }
    if let Some(cap) = spec.max_consumers {
        config.max_consumers = cap;
    }
    if let Some(window) = spec.duplicate_window {
        config.duplicate_window = window;
    }
    config
}

/// Update the settings owned by the provisioner while keeping the stream and its data.
pub(crate) async fn reconcile_stream_config(
    context: &jetstream::Context,
    mut config: stream::Config,
    edit: impl FnOnce(&mut stream::Config),
    prepare_update: impl FnOnce(&mut stream::Config),
) -> Result<(), PlaneError> {
    let name = config.name.clone();
    let what = format!("stream config {name}");
    let encode = |config: &stream::Config| {
        serde_json::to_value(config).map_err(|error| PlaneError::new(format!("{what}: {error}")))
    };
    let old = encode(&config)?;
    edit(&mut config);
    let new = encode(&config)?;
    if old != new {
        prepare_update(&mut config);
        context
            .update_stream(config)
            .await
            .map_err(|error| PlaneError::new(format!("update stream {name}: {error}")))?;
        super::log_event(
            "ckbus.stream.limit_updated",
            json!({"stream": name, "config_old": old, "config_new": new}),
        );
    }
    Ok(())
}

/// One stored census value and the KV revision it is stored at. The revision is what a
/// compare-and-delete names, so a value overwritten since it was read is never deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CensusRecord {
    pub value: Vec<u8>,
    pub revision: u64,
}

/// One client connect or disconnect in the box account, from the server's `$SYS`
/// account events. `user` is the connecting user's public key (`U...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEvent {
    Connected {
        server_id: String,
        client_id: u64,
        user: String,
    },
    Disconnected {
        server_id: String,
        client_id: u64,
        user: String,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaneError {
    pub message: String,
}

impl PlaneError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PlaneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

#[async_trait]
pub trait SystemPlane: Send + Sync {
    /// The connected server instance's id, or `None` when it is not known.
    fn server_id(&self) -> Option<String> {
        None
    }
    /// Every account id the resolver has stored.
    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError>;
    /// The stored account JWT, `None` when the resolver answers that it holds none.
    async fn lookup(&self, account_public: &str) -> Result<Option<String>, PlaneError>;
    /// Pushes an account JWT. `Ok` means the server answered the update; it does NOT
    /// mean the JWT is trusted or current (see `apply_account_jwt`).
    async fn update(&self, jwt: &str) -> Result<(), PlaneError>;
    /// Disconnects one client connection on one server.
    async fn kick(&self, server_id: &str, client_id: u64) -> Result<(), PlaneError>;
    /// Subscribes to the connect and disconnect events of `account_public`'s clients.
    /// Only connections made while the subscription is open are seen: a client that
    /// connected earlier appears first in its disconnect event.
    async fn watch_connections(
        &self,
        account_public: &str,
    ) -> Result<mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError>;
    /// The leaf connections bound to `account_public` on the connected server, from its
    /// `LEAFZ` report. A plane that cannot read it (a test double) refuses by default.
    async fn leafz(&self, _account_public: &str) -> Result<Vec<LeafLink>, PlaneError> {
        Err(PlaneError::new("this plane cannot read leaf connections"))
    }
}

/// One leaf connection as the server's `LEAFZ` report names it: enough to tell that the
/// link is up and to kick it by id on the server that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafLink {
    pub server_id: String,
    /// The connection id `KICK` takes.
    pub id: u64,
    pub ip: String,
    pub port: u16,
}

#[async_trait]
pub trait BoxPlane: Send + Sync {
    /// The newest stored event on exactly one subject, without creating a consumer.
    async fn last_event(
        &self,
        _account: &AccountNames,
        _subject: &str,
    ) -> Result<Option<jetstream::message::StreamMessage>, PlaneError> {
        Err(PlaneError::new("EVENT direct get is unavailable"))
    }

    fn handoff_jetstream(&self) -> Option<jetstream::Context> {
        None
    }
    /// Creates the census bucket's backing stream if absent, and brings an existing one
    /// to the configuration below (its messages are kept).
    async fn ensure_census(&self, account: &AccountNames) -> Result<(), PlaneError>;
    /// Ensures a declared module KV store, retaining its keys on reconciliation.
    async fn ensure_module_bucket(
        &self,
        _account: &AccountNames,
        _bucket: &ModuleBucket,
    ) -> Result<(), PlaneError> {
        Err(PlaneError::new("this plane cannot ensure module buckets"))
    }
    async fn ensure_stream(&self, spec: &StreamSpec) -> Result<(), PlaneError>;
    async fn publish(&self, subject: &str, payload: Vec<u8>) -> Result<(), PlaneError>;
    /// A projection may checkpoint only after JetStream acknowledges storage.
    /// Publish-and-flush alone can succeed before a broker rejects the message.
    async fn publish_stored(&self, _subject: &str, _payload: Vec<u8>) -> Result<(), PlaneError> {
        Err(PlaneError::new(
            "this plane cannot acknowledge stored publishes",
        ))
    }
    /// Writes one census record: a JetStream publish on the census key's KV subject
    /// (`AccountNames::census_subject`), answered only once the census stream has stored
    /// it. The bucket keeps one value per key, so this overwrites the module's entry.
    async fn census_put(&self, subject: &str, value: Vec<u8>) -> Result<(), PlaneError>;
    /// Reads one census key (`AccountNames::census_key`). `Ok(None)` is the bucket's own
    /// answer that the key holds no value (never written, or deleted); a read that fails
    /// is an `Err`, never `None`.
    async fn census_get(
        &self,
        account: &AccountNames,
        key: &str,
    ) -> Result<Option<CensusRecord>, PlaneError>;
    /// Every census key that holds a value now (a deleted key is not listed). A listing
    /// that fails is an `Err`, never an empty list. A plane that cannot list (a test
    /// double that wraps only the calls it records) answers `Err` by default, which
    /// the spawn consumer's reconciliation reads as "unknown" and defers on.
    async fn census_keys(&self, _account: &AccountNames) -> Result<Vec<String>, PlaneError> {
        Err(PlaneError::new("this census plane cannot list keys"))
    }
    /// Deletes one census key only while it is still at `revision`. A key written again
    /// since that revision is left as it is and the call fails.
    async fn census_delete(
        &self,
        account: &AccountNames,
        key: &str,
        revision: u64,
    ) -> Result<(), PlaneError>;
    /// Creates an agent's durable pull consumer. Create only: an existing consumer of the
    /// same name with a different configuration is refused by the server and left as it
    /// is, never updated. An identical one is the server's idempotent success.
    async fn create_durable(&self, durable: &DurableConsumer) -> Result<(), PlaneError>;
    /// Creates a module durable with the bootstrap settings and a specific start sequence.
    async fn create_durable_at(
        &self,
        _durable: &DurableConsumer,
        _from_seq: u64,
    ) -> Result<(), PlaneError> {
        Err(PlaneError::new(
            "this plane cannot create a durable at a sequence",
        ))
    }
    async fn stream_position(&self, _stream: &str) -> Result<StreamPosition, PlaneError> {
        Err(PlaneError::new("this plane cannot report stream positions"))
    }
    /// Reconciles a bootstrap-owned module durable without deleting its cursor. The
    /// broker refuses changes to immutable settings rather than resetting its ack floor.
    async fn ensure_module_durable(
        &self,
        _account: &AccountNames,
        durable: &DurableConsumer,
    ) -> Result<(), PlaneError> {
        self.create_durable(durable).await
    }
    /// One consumer's configuration and counters. `Ok(None)` is the server's own answer
    /// that the stream holds no consumer of that name; a read that fails is an `Err`.
    async fn consumer_state(
        &self,
        stream: &str,
        durable: &str,
    ) -> Result<Option<ConsumerState>, PlaneError>;
    /// Deletes one consumer. `Ok(false)` when the server answers that it did not exist.
    async fn delete_durable(&self, stream: &str, durable: &str) -> Result<bool, PlaneError>;
    /// Removes every message on `stream` matching `filter_subject`, returning how many.
    async fn purge_subject(&self, stream: &str, filter_subject: &str) -> Result<u64, PlaneError>;
    /// The name of every consumer on `stream`.
    async fn consumer_names(&self, stream: &str) -> Result<Vec<String>, PlaneError>;
    /// The connection itself, for the sentinel probe's request and responder. A plane
    /// with no real connection (a test double) has none, and the sentinel reports that
    /// it cannot probe.
    fn sentinel_link(&self) -> Option<SentinelLink> {
        None
    }
}

/// ck-bus's box-account connection as the sentinel probe uses it. The server reports a
/// permissions violation only as an error line on the connection, never to the request
/// that caused it, so every such line is forwarded on `server_errors` for the probe to
/// read.
#[derive(Clone)]
pub struct SentinelLink {
    pub client: async_nats::Client,
    /// The connection's user, which names its inbox prefix `_INBOX.<user_public>`.
    pub user_public: String,
    pub server_errors: broadcast::Sender<String>,
}

/// One participant durable consumer, with every limit stated rather than left to a
/// server default. The foundation fixes pull, explicit ack, ack wait 30 s, max-deliver 5
/// on the effect stream and unlimited (`-1`) elsewhere; it names no ack-pending cap, so
/// the caller sets one explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableConsumer {
    pub stream: String,
    pub durable: String,
    pub filter_subjects: Vec<String>,
    pub ack_wait: Duration,
    pub max_deliver: i64,
    pub max_ack_pending: i64,
}

/// A consumer as the server reports it: the configuration ck-bus compares against what it
/// would create, and the two counters the agent-durable ops report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerState {
    pub config: DurableConsumer,
    pub created: String,
    pub ack_floor_seq: u64,
    pub start_seq: Option<u64>,
    /// The server's names for the ack and deliver policies (`explicit`, `all`, ...).
    pub ack_policy: String,
    pub deliver_policy: String,
    /// Messages matching the filter that the consumer has not delivered yet.
    pub num_pending: u64,
    /// Messages delivered and not yet acknowledged, which the server will redeliver
    /// unless they are acked, terminated or exhaust `max_deliver`.
    pub num_ack_pending: u64,
}

pub struct StreamPosition {
    pub messages: u64,
    pub first_seq: u64,
    pub last_seq: u64,
}

/// Connects ck-bus's own users. Each connection answers the server's nonce with the
/// user's seed held in ck-bus's memory.
#[async_trait]
pub trait Broker: Send + Sync {
    async fn connect_system(
        &self,
        jwt: &str,
        user_public: &str,
    ) -> Result<Arc<dyn SystemPlane>, PlaneError>;
    /// `reconnect` says whether the box connection rides out server restarts (the
    /// bootstrap box user) or ends after one failed reconnect (a one-off user).
    async fn connect_box(
        &self,
        jwt: &str,
        user_public: &str,
        reconnect: Reconnect,
    ) -> Result<Arc<dyn BoxPlane>, PlaneError>;
}

/// Why a pushed account JWT is not treated as applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    Plane(PlaneError),
    /// The lookup after the push returned something other than the pushed token.
    ReadBackMismatch {
        account_public: String,
        pushed_jti: String,
        read_back: String,
    },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plane(error) => error.fmt(f),
            Self::ReadBackMismatch {
                account_public,
                pushed_jti,
                read_back,
            } => write!(
                f,
                "claims update for {account_public} not applied: pushed jti {pushed_jti}, \
                 read back {read_back}"
            ),
        }
    }
}

/// Pushes `jwt` and reads it back. Only an exact read-back counts as applied.
pub async fn apply_account_jwt(
    plane: &dyn SystemPlane,
    account_public: &str,
    jwt: &str,
) -> Result<(), ApplyError> {
    plane.update(jwt).await.map_err(ApplyError::Plane)?;
    let read_back = plane
        .lookup(account_public)
        .await
        .map_err(ApplyError::Plane)?;
    if read_back.as_deref().map(str::trim) == Some(jwt) {
        return Ok(());
    }
    let jti = |token: &str| {
        super::account_jwt::decode_claims(token)
            .and_then(|claims| claims["jti"].as_str().map(str::to_string))
            .unwrap_or_else(|| "an undecodable token".to_string())
    };
    Err(ApplyError::ReadBackMismatch {
        account_public: account_public.to_string(),
        pushed_jti: jti(jwt),
        read_back: match read_back {
            None => "nothing (the resolver holds no JWT for the account)".to_string(),
            Some(token) => format!("jti {}", jti(&token)),
        },
    })
}

/// What a client does after it loses its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconnect {
    /// Reconnect for as long as the owner keeps [`OpenClient::owner`]. For connections
    /// that must ride out a server restart; a renewal task keeps their JWT current, so a
    /// reconnect presents a valid one.
    WhileOwned,
    /// Try one reconnect, and if it fails, end the client and log one WARN line. For
    /// short-lived connections whose JWT nobody renews: the owner opens a fresh
    /// connection with a fresh JWT when it next needs one. Left unlimited, such a client
    /// would present the same refused credential every few seconds forever, because
    /// async-nats keeps reconnecting even after every handle to the client is dropped.
    Once,
}

impl Reconnect {
    /// The async-nats `max_reconnects` setting. `Some(n)` allows n attempts after each
    /// lost connection, counted from the last successful connect. `None` is unlimited,
    /// and so is `Some(0)`, which async-nats stores as `None`.
    fn max_reconnects(self) -> Option<usize> {
        match self {
            Self::WhileOwned => None,
            Self::Once => Some(1),
        }
    }
}

/// How long a client waits before a reconnect attempt that nobody wants any more. No
/// attempt follows in practice, and the waiting client costs one idle task.
const ABANDONED: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The wait before the given reconnect attempt, counted from 1. While somebody owns the
/// connection, these are the waits async-nats uses by itself: none, then doubling up to
/// four seconds.
fn reconnect_delay(attempt: usize, owned: bool) -> Duration {
    if !owned {
        return ABANDONED;
    }
    match attempt {
        0 | 1 => Duration::ZERO,
        _ => Duration::from_millis(1 << (attempt - 1).min(12)).min(Duration::from_secs(4)),
    }
}

/// A connected client and what it reports about itself.
pub(crate) struct OpenClient {
    pub(crate) client: async_nats::Client,
    /// Kept for as long as the connection is wanted. async-nats goes on reconnecting even
    /// after every handle to the client is dropped, and by then the owner has forgotten
    /// the user's key or stopped renewing its JWT. Without this, such a client would
    /// present a refused credential every four seconds until the process ends.
    pub(crate) owner: Arc<()>,
    /// Counts successful connects, reconnects included. The sender is dropped once the
    /// client has ended, so `changed()` then fails.
    pub(crate) connections: watch::Receiver<u64>,
    /// Why the client stopped reconnecting: set once, when a `Reconnect::Once` client
    /// gives up, in the same step that logs the WARN line.
    #[cfg_attr(not(test), allow(dead_code))] // Tests read it to count the WARN lines.
    pub(crate) gave_up: watch::Receiver<Option<String>>,
}

/// The real broker: `async-nats` against the local `nats-server`.
pub struct NatsBroker {
    url: String,
    credentials: Arc<Credentials>,
}

impl NatsBroker {
    pub fn new(url: String, credentials: Arc<Credentials>) -> Self {
        Self { url, credentials }
    }

    pub(crate) async fn connect(
        &self,
        jwt: &str,
        user_public: &str,
        name: &str,
        reconnect: Reconnect,
        server_errors: broadcast::Sender<String>,
    ) -> Result<OpenClient, PlaneError> {
        let credentials = self.credentials.clone();
        let user = user_public.to_string();
        let (connected, connections) = watch::channel(0_u64);
        let (gave_up_sender, gave_up) = watch::channel(None);
        // The most recent failed connect attempt, which is why a client gives up.
        let last_error = Arc::new(std::sync::Mutex::new(None::<String>));
        let connection_name = name.to_string();
        let owner = Arc::new(());
        // A `Reconnect::Once` client ends by itself, so it needs no owner.
        let owned = (reconnect == Reconnect::WhileOwned).then(|| Arc::downgrade(&owner));
        // Every connect, reconnects included, presents the user's current JWT: the
        // renewal task replaces it before `exp`, so the reconnect nats-server forces at
        // expiry uses the renewed one (R16).
        credentials.own_jwts.set(user_public, jwt);
        let client = async_nats::ConnectOptions::with_auth_callback(move |nonce| {
            let credentials = credentials.clone();
            let user = user.clone();
            async move {
                let mut auth = async_nats::Auth::new();
                auth.jwt = credentials.own_jwts.get(&user);
                auth.signature = Some(
                    credentials
                        .custody
                        .sign_nonce(&user, &nonce)
                        .map_err(|superseded| async_nats::AuthError::new(superseded.to_string()))?,
                );
                Ok(auth)
            }
        })
        // Replies come back on the user's own inbox, the only inbox its grant allows.
        .custom_inbox_prefix(format!("_INBOX.{user_public}"))
        .event_callback(move |event| {
            let server_errors = server_errors.clone();
            let connected = connected.clone();
            let gave_up = gave_up_sender.clone();
            let last_error = last_error.clone();
            let name = connection_name.clone();
            async move {
                // Each write replaces the whole value, so a poisoned slot is still whole.
                let error_slot = || last_error.lock().unwrap_or_else(|p| p.into_inner());
                match event {
                    async_nats::Event::Connected => {
                        *error_slot() = None;
                        connected.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
                    }
                    async_nats::Event::ServerError(async_nats::ServerError::Other(line)) => {
                        // Nobody listening is normal; the line is only for a probe in flight.
                        let _ = server_errors.send(line);
                    }
                    async_nats::Event::ClientError(async_nats::ClientError::Other(error)) => {
                        *error_slot() = Some(error);
                    }
                    async_nats::Event::ClientError(async_nats::ClientError::MaxReconnects) => {
                        let previous = error_slot().take();
                        let reason = match previous {
                            Some(error) => format!("reconnect failed: {error}"),
                            None => "reconnect attempts exhausted".to_string(),
                        };
                        let first = gave_up.send_if_modified(|current| {
                            if current.is_some() {
                                return false;
                            }
                            *current = Some(reason.clone());
                            true
                        });
                        if first {
                            super::log_event(
                                "ckbus.connection.gave_up",
                                json!({"level": "WARN", "connection": name, "reason": reason}),
                            );
                        }
                    }
                    _ => {}
                }
            }
        })
        .name(name)
        .max_reconnects(reconnect.max_reconnects())
        .reconnect_delay_callback(move |attempt| {
            let owned = owned.as_ref().is_none_or(|owner| owner.strong_count() > 0);
            reconnect_delay(attempt, owned)
        })
        .connection_timeout(REQUEST_TIMEOUT)
        .connect(&self.url)
        .await
        .map_err(|error| PlaneError::new(format!("connect as {name} to {}: {error}", self.url)))?;
        Ok(OpenClient {
            client,
            owner,
            connections,
            gave_up,
        })
    }
}

#[async_trait]
impl Broker for NatsBroker {
    async fn connect_system(
        &self,
        jwt: &str,
        user_public: &str,
    ) -> Result<Arc<dyn SystemPlane>, PlaneError> {
        let (server_errors, _) = broadcast::channel(SERVER_ERROR_BACKLOG);
        let open = self
            .connect(
                jwt,
                user_public,
                "ckbus-system",
                Reconnect::WhileOwned,
                server_errors,
            )
            .await?;
        Ok(Arc::new(NatsSystem {
            client: open.client,
            _owner: Some(open.owner),
        }))
    }

    async fn connect_box(
        &self,
        jwt: &str,
        user_public: &str,
        reconnect: Reconnect,
    ) -> Result<Arc<dyn BoxPlane>, PlaneError> {
        let (server_errors, _) = broadcast::channel(SERVER_ERROR_BACKLOG);
        let OpenClient {
            client,
            owner,
            connections,
            ..
        } = self
            .connect(
                jwt,
                user_public,
                "ckbus-box",
                reconnect,
                server_errors.clone(),
            )
            .await?;
        let jetstream = jetstream::new(client.clone());
        let link = SentinelLink {
            client: client.clone(),
            user_public: user_public.to_string(),
            server_errors,
        };
        Ok(Arc::new(NatsBox {
            client,
            jetstream,
            link,
            connections,
            _owner: owner,
        }))
    }
}

pub struct NatsSystem {
    client: async_nats::Client,
    /// See [`OpenClient::owner`]. A client of somebody else has none here.
    _owner: Option<Arc<()>>,
}

impl NatsSystem {
    /// A system plane over an already connected system-account client.
    pub fn from_client(client: async_nats::Client) -> Self {
        Self {
            client,
            _owner: None,
        }
    }

    async fn request(&self, subject: String, payload: Vec<u8>) -> Result<Vec<u8>, PlaneError> {
        let reply = tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.client.request(subject.clone(), payload.into()),
        )
        .await
        .map_err(|_| PlaneError::new(format!("{subject}: no reply within {REQUEST_TIMEOUT:?}")))?
        .map_err(|error| PlaneError::new(format!("{subject}: {error}")))?;
        Ok(reply.payload.to_vec())
    }
}

#[async_trait]
impl SystemPlane for NatsSystem {
    fn server_id(&self) -> Option<String> {
        if self.client.connection_state() != async_nats::connection::State::Connected {
            return None;
        }
        let id = self.client.server_info().server_id;
        (!id.is_empty()).then_some(id)
    }

    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError> {
        let body = self.request(CLAIMS_LIST.to_string(), Vec::new()).await?;
        let value: Value = serde_json::from_slice(&body).map_err(|error| {
            PlaneError::new(format!("{CLAIMS_LIST} reply is not JSON: {error}"))
        })?;
        if let Some(error) = value.get("error") {
            return Err(PlaneError::new(format!("{CLAIMS_LIST} refused: {error}")));
        }
        value["data"]
            .as_array()
            .ok_or_else(|| PlaneError::new(format!("{CLAIMS_LIST} reply has no data list")))?
            .iter()
            .map(|id| {
                id.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| PlaneError::new(format!("{CLAIMS_LIST} listed a non-string")))
            })
            .collect()
    }

    async fn lookup(&self, account_public: &str) -> Result<Option<String>, PlaneError> {
        let body = self
            .request(
                format!("$SYS.REQ.ACCOUNT.{account_public}.CLAIMS.LOOKUP"),
                Vec::new(),
            )
            .await?;
        // The directory resolver answers an empty body for an account it holds no JWT
        // for, which is its own confirmed absence.
        if body.is_empty() {
            return Ok(None);
        }
        String::from_utf8(body)
            .map(Some)
            .map_err(|_| PlaneError::new("claims lookup reply is not UTF-8"))
    }

    async fn update(&self, jwt: &str) -> Result<(), PlaneError> {
        let body = self
            .request(CLAIMS_UPDATE.to_string(), jwt.as_bytes().to_vec())
            .await?;
        let value: Value = serde_json::from_slice(&body).map_err(|error| {
            PlaneError::new(format!("{CLAIMS_UPDATE} reply is not JSON: {error}"))
        })?;
        if let Some(error) = value.get("error") {
            return Err(PlaneError::new(format!("{CLAIMS_UPDATE} refused: {error}")));
        }
        Ok(())
    }

    async fn kick(&self, server_id: &str, client_id: u64) -> Result<(), PlaneError> {
        let body = self
            .request(
                format!("$SYS.REQ.SERVER.{server_id}.KICK"),
                serde_json::to_vec(&json!({"cid": client_id})).map_err(|error| {
                    PlaneError::new(format!("kick request does not encode: {error}"))
                })?,
            )
            .await?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|error| PlaneError::new(format!("kick reply is not JSON: {error}")))?;
        match value.get("error") {
            Some(error) => Err(PlaneError::new(format!("kick refused: {error}"))),
            None => Ok(()),
        }
    }

    async fn watch_connections(
        &self,
        account_public: &str,
    ) -> Result<mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError> {
        let mut subscriptions = Vec::new();
        for kind in ["CONNECT", "DISCONNECT"] {
            let subject = format!("$SYS.ACCOUNT.{account_public}.{kind}");
            subscriptions.push(
                self.client
                    .subscribe(subject.clone())
                    .await
                    .map_err(|error| PlaneError::new(format!("subscribe {subject}: {error}")))?,
            );
        }
        // The subscriptions are registered with the server once this flush returns, so
        // every connect after it is seen.
        self.client
            .flush()
            .await
            .map_err(|error| PlaneError::new(format!("flush connection watch: {error}")))?;
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut merged = futures_util::stream::select_all(subscriptions);
        tokio::spawn(async move {
            while let Some(message) = merged.next().await {
                if let Some(event) = parse_connection_event(&message.payload) {
                    if sender.send(event).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(receiver)
    }

    async fn leafz(&self, account_public: &str) -> Result<Vec<LeafLink>, PlaneError> {
        let server_id = self
            .server_id()
            .ok_or_else(|| PlaneError::new("LEAFZ: the system connection is not connected"))?;
        let subject = format!("$SYS.REQ.SERVER.{server_id}.LEAFZ");
        let body = self
            .request(
                subject.clone(),
                serde_json::to_vec(&json!({ "account": account_public })).map_err(|error| {
                    PlaneError::new(format!("LEAFZ request does not encode: {error}"))
                })?,
            )
            .await?;
        parse_leafz(&body, account_public)
            .map_err(|reason| PlaneError::new(format!("{subject}: {reason}")))
    }
}

/// Reads a `LEAFZ` reply (`{server, data: {server_id, leafs: [{id, account, ip, port}]}}`),
/// keeping the leafs bound to `account_public`.
pub fn parse_leafz(body: &[u8], account_public: &str) -> Result<Vec<LeafLink>, String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| format!("reply is not JSON: {error}"))?;
    if let Some(error) = value.get("error") {
        return Err(format!("refused: {error}"));
    }
    let data = &value["data"];
    let server_id = data["server_id"]
        .as_str()
        .or_else(|| value["server"]["id"].as_str())
        .ok_or("reply names no server id")?;
    // A server with no leaf connections omits the list.
    let Some(leafs) = data["leafs"].as_array() else {
        return Ok(Vec::new());
    };
    Ok(leafs
        .iter()
        .filter(|leaf| leaf["account"].as_str() == Some(account_public))
        .filter_map(|leaf| {
            Some(LeafLink {
                server_id: server_id.to_string(),
                id: leaf["id"].as_u64()?,
                ip: leaf["ip"].as_str().unwrap_or_default().to_string(),
                port: leaf["port"]
                    .as_u64()
                    .and_then(|port| u16::try_from(port).ok())
                    .unwrap_or_default(),
            })
        })
        .collect())
}

/// Reads one `$SYS` account connect or disconnect event. The server names the connection
/// by its server id and client id (`cid`), which is what a kick addresses, and the user
/// by the public key it authenticated with.
pub fn parse_connection_event(payload: &[u8]) -> Option<ConnectionEvent> {
    let value: Value = serde_json::from_slice(payload).ok()?;
    let server_id = value["server"]["id"].as_str()?.to_string();
    let client = &value["client"];
    let client_id = client["id"].as_u64()?;
    let user = client["user"]
        .as_str()
        .filter(|user| user.starts_with('U'))
        .or_else(|| client["nkey"].as_str())?
        .to_string();
    match value["type"].as_str()? {
        "io.nats.server.advisory.v1.client_connect" => Some(ConnectionEvent::Connected {
            server_id,
            client_id,
            user,
        }),
        "io.nats.server.advisory.v1.client_disconnect" => Some(ConnectionEvent::Disconnected {
            server_id,
            client_id,
            user,
            reason: value["reason"].as_str().unwrap_or_default().to_string(),
        }),
        _ => None,
    }
}

pub struct NatsBox {
    client: async_nats::Client,
    jetstream: jetstream::Context,
    link: SentinelLink,
    /// Changes on every completed connect, even if the disconnect/reconnect was too
    /// brief to see through `Client::connection_state()`.
    connections: watch::Receiver<u64>,
    /// See [`OpenClient::owner`].
    _owner: Arc<()>,
}

#[async_trait]
impl BoxPlane for NatsBox {
    async fn last_event(
        &self,
        account: &AccountNames,
        subject: &str,
    ) -> Result<Option<jetstream::message::StreamMessage>, PlaneError> {
        let stream = self
            .jetstream
            .get_stream_no_info(&account.streams().event)
            .await
            .map_err(|err| PlaneError::new(format!("open EVENT: {err}")))?;
        match stream.direct_get_last_for_subject(subject).await {
            Ok(message) => Ok(Some(message)),
            Err(err) if err.kind() == stream::DirectGetErrorKind::NotFound => Ok(None),
            Err(err) => Err(PlaneError::new(format!("EVENT direct get: {err}"))),
        }
    }

    fn handoff_jetstream(&self) -> Option<jetstream::Context> {
        Some(self.jetstream.clone())
    }
    async fn ensure_module_bucket(
        &self,
        account: &AccountNames,
        bucket: &ModuleBucket,
    ) -> Result<(), PlaneError> {
        let desired = module_bucket_config(account, bucket)?;
        let what = format!("module bucket {}", desired.name);
        let reply = self
            .api(format!("STREAM.INFO.{}", desired.name), json!({}), &what)
            .await?;
        if api_error_code(&reply) == Some(STREAM_NOT_FOUND) {
            return self.create(desired).await;
        }
        api_refusal(&reply, &what)?;
        let mut config: stream::Config = serde_json::from_value(reply["config"].clone())
            .map_err(|error| PlaneError::new(format!("{what}: {error}")))?;
        // A bucket must remain a plain, file-backed limits stream. Never replace a
        // conflicting stream: recreation would silently discard the existing keys.
        for (setting, differs) in [
            ("storage", config.storage != desired.storage),
            ("retention", config.retention != desired.retention),
            ("mirror", config.mirror.is_some()),
            ("sources", config.sources.is_some()),
            ("sealed", config.sealed),
        ] {
            if differs {
                return Err(PlaneError::new(format!(
                    "module-bucket-immutable: {what}: incompatible {setting}; keys retained"
                )));
            }
        }
        config.subjects = desired.subjects;
        config.max_messages_per_subject = desired.max_messages_per_subject;
        config.max_message_size = desired.max_message_size;
        config.max_bytes = desired.max_bytes;
        config.max_age = desired.max_age;
        config.duplicate_window = desired.duplicate_window;
        config.max_messages = desired.max_messages;
        // NATS accepts a cap below the current count without evicting consumers.
        // It refuses new consumers until the count falls below the cap.
        config.max_consumers = desired.max_consumers;
        config.allow_rollup = desired.allow_rollup;
        config.deny_delete = desired.deny_delete;
        config.allow_direct = desired.allow_direct;
        config.discard = desired.discard;
        self.jetstream
            .update_stream(config)
            .await
            .map_err(|error| {
                PlaneError::new(format!(
                    "module-bucket-reconcile-refused: {what}: {error}; keys retained"
                ))
            })?;
        Ok(())
    }

    async fn ensure_census(&self, account: &AccountNames) -> Result<(), PlaneError> {
        let config = census_config(account);
        // Update first, create when absent: a census stream an earlier ck-bus created
        // without the current caps is updated in place rather than refused as a
        // configuration mismatch, and its values are kept.
        let name = config.name.clone();
        self.jetstream
            .create_or_update_stream(config)
            .await
            .map(|_| ())
            .map_err(|error| PlaneError::new(format!("create or update stream {name}: {error}")))
    }

    async fn ensure_stream(&self, spec: &StreamSpec) -> Result<(), PlaneError> {
        let handoff_destination = matches!(
            spec.kind,
            StreamKind::Room | StreamKind::Wake | StreamKind::Peer
        );
        if spec.max_msgs_per_subject.is_some()
            || spec.max_message_size.is_some()
            || spec.max_consumers.is_some()
            || spec.duplicate_window.is_some()
            || spec.kind == StreamKind::Effect
            || spec.kind == StreamKind::Event
            || handoff_destination
        {
            let what = format!("stream info {}", spec.name);
            let reply = self
                .api(format!("STREAM.INFO.{}", spec.name), json!({}), &what)
                .await?;
            if api_error_code(&reply) != Some(STREAM_NOT_FOUND) {
                api_refusal(&reply, &what)?;
                let config: stream::Config = serde_json::from_value(reply["config"].clone())
                    .map_err(|error| PlaneError::new(format!("{what}: {error}")))?;
                return reconcile_stream_config(
                    &self.jetstream,
                    config,
                    |config| {
                        if let Some(cap) = spec.max_msgs_per_subject {
                            config.max_messages_per_subject = cap;
                        }
                        if let Some(cap) = spec.max_message_size {
                            config.max_message_size = cap;
                        }
                        if let Some(cap) = spec.max_consumers {
                            config.max_consumers = cap;
                        }
                        if let Some(window) = spec.duplicate_window {
                            config.duplicate_window = window;
                        }
                        if spec.kind == StreamKind::Effect || handoff_destination {
                            config.max_age = spec.max_age;
                        }
                        if spec.kind == StreamKind::Event {
                            config.allow_direct = true;
                        }
                        if handoff_destination {
                            let desired = stream_config(spec);
                            config.discard = desired.discard;
                            config.subjects = desired.subjects;
                        }
                    },
                    |config| {
                        // Zero tells the client to omit the setting from the update.
                        if !handoff_destination && spec.max_message_size.is_none() {
                            config.max_message_size = 0;
                        }
                        if !handoff_destination && spec.duplicate_window.is_none() {
                            config.duplicate_window = Duration::ZERO;
                        }
                    },
                )
                .await;
            }
        }
        self.create(stream_config(spec)).await
    }

    async fn publish(&self, subject: &str, payload: Vec<u8>) -> Result<(), PlaneError> {
        self.client
            .publish(subject.to_string(), payload.into())
            .await
            .map_err(|error| PlaneError::new(format!("publish {subject}: {error}")))?;
        self.client
            .flush()
            .await
            .map_err(|error| PlaneError::new(format!("flush after {subject}: {error}")))
    }

    async fn publish_stored(&self, subject: &str, payload: Vec<u8>) -> Result<(), PlaneError> {
        self.jetstream
            .publish(subject.to_string(), payload.into())
            .await
            .map_err(|error| PlaneError::new(format!("publish {subject}: {error}")))?
            .await
            .map_err(|error| PlaneError::new(format!("store {subject}: {error}")))?;
        Ok(())
    }

    async fn census_put(&self, subject: &str, value: Vec<u8>) -> Result<(), PlaneError> {
        let ack = self
            .jetstream
            .publish(subject.to_string(), value.into())
            .await
            .map_err(|error| PlaneError::new(format!("census put {subject}: {error}")))?;
        ack.await
            .map(|_| ())
            .map_err(|error| PlaneError::new(format!("census put {subject} not stored: {error}")))
    }

    async fn census_get(
        &self,
        account: &AccountNames,
        key: &str,
    ) -> Result<Option<CensusRecord>, PlaneError> {
        let mut connections = self.connections.clone();
        connections.borrow_and_update();
        // async-nats restores subscriptions after a reconnect, but does not replay a
        // request already written on the old socket. At JWT expiry a healthy census
        // can therefore time out even though the renewed box user is connected again.
        // A completed reconnect invalidates an in-flight read; replay both metadata
        // and entry reads, which have no side effects. Real read errors still refuse.
        // All attempts share the plane's existing five-second broker request budget;
        // reconnects never extend it, and a permanently unavailable census stays closed.
        let entry = tokio::time::timeout(REQUEST_TIMEOUT, async {
            loop {
                let read = async {
                    self.census_store(account)
                        .await?
                        .entry(key)
                        .await
                        .map_err(|error| PlaneError::new(format!("census get {key}: {error}")))
                };
                tokio::select! {
                    biased;
                    changed = connections.changed() => {
                        changed.map_err(|_| PlaneError::new("census connection watch closed"))?;
                        super::log_event("ckbus.census.read_replayed", json!({ "key": key }));
                    }
                    result = read => return result,
                }
            }
        })
        .await
        .map_err(|_| {
            PlaneError::new(format!(
                "census get {key}: no reply within {REQUEST_TIMEOUT:?}"
            ))
        })??;
        Ok(entry
            .filter(|entry| entry.operation == kv::Operation::Put)
            .map(|entry| CensusRecord {
                value: entry.value.to_vec(),
                revision: entry.revision,
            }))
    }

    async fn census_keys(&self, account: &AccountNames) -> Result<Vec<String>, PlaneError> {
        let mut keys = self
            .census_store(account)
            .await?
            .keys()
            .await
            .map_err(|error| PlaneError::new(format!("census keys: {error}")))?;
        let mut listed = Vec::new();
        while let Some(key) = keys.next().await {
            listed.push(key.map_err(|error| PlaneError::new(format!("census keys: {error}")))?);
        }
        Ok(listed)
    }

    async fn census_delete(
        &self,
        account: &AccountNames,
        key: &str,
        revision: u64,
    ) -> Result<(), PlaneError> {
        self.census_store(account)
            .await?
            .delete_expect_revision(key, Some(revision))
            .await
            .map_err(|error| {
                PlaneError::new(format!(
                    "census delete {key} at revision {revision}: {error}"
                ))
            })
    }

    fn sentinel_link(&self) -> Option<SentinelLink> {
        Some(self.link.clone())
    }

    async fn create_durable(&self, durable: &DurableConsumer) -> Result<(), PlaneError> {
        self.create_durable_with(durable, durable_config(durable))
            .await
    }

    async fn create_durable_at(
        &self,
        durable: &DurableConsumer,
        from_seq: u64,
    ) -> Result<(), PlaneError> {
        let mut config = durable_config(durable);
        config.deliver_policy = jetstream::consumer::DeliverPolicy::ByStartSequence {
            start_sequence: from_seq,
        };
        self.create_durable_with(durable, config).await
    }

    async fn stream_position(&self, stream: &str) -> Result<StreamPosition, PlaneError> {
        let what = format!("stream position on {stream}");
        let reply = self
            .api(format!("STREAM.INFO.{stream}"), json!({}), &what)
            .await?;
        api_refusal(&reply, &what)?;
        let state = &reply["state"];
        let field = |key| {
            state[key]
                .as_u64()
                .ok_or_else(|| PlaneError::new(format!("{what}: unreadable {key}")))
        };
        Ok(StreamPosition {
            messages: field("messages")?,
            first_seq: field("first_seq")?,
            last_seq: field("last_seq")?,
        })
    }

    async fn ensure_module_durable(
        &self,
        account: &AccountNames,
        durable: &DurableConsumer,
    ) -> Result<(), PlaneError> {
        use jetstream::consumer::DeliverPolicy;

        let mut config = durable_config(durable);
        let streams = account.streams();
        let room = durable.stream == streams.room;
        if room || super::module_durables::rewind::supports_stream(streams, &durable.stream) {
            if let Some(mut reply) = self
                .consumer_info(&durable.stream, &durable.durable)
                .await?
            {
                let existing: jetstream::consumer::pull::Config =
                    serde_json::from_value(reply["config"].take()).map_err(|error| {
                        PlaneError::new(format!(
                            "read consumer config {} on {}: {error}",
                            durable.durable, durable.stream
                        ))
                    })?;
                // ROOM may skip posts delivered before it existed. Rewound readers also
                // have an immutable sequence start; keep it when changing mutable fields.
                if room
                    || matches!(
                        existing.deliver_policy,
                        DeliverPolicy::ByStartSequence { .. }
                    )
                {
                    config.deliver_policy = existing.deliver_policy;
                }
            }
        }
        // JetStream's create-or-update is idempotent for identical settings. Mutable
        // settings (including filters) change in place; immutable ones return an error.
        // Never fall back to delete-and-create: a live module may already have acked.
        self.jetstream
            .create_consumer_on_stream(config, durable.stream.as_str())
            .await
            .map(|_| ())
            .map_err(|error| {
                let message = format!(
                    "reconcile module durable {} on {} (cursor retained): {error}",
                    durable.durable, durable.stream
                );
                super::log_event(
                    "ckbus.bootstrap.module_durable_refused",
                    json!({
                        "stream": durable.stream, "durable": durable.durable, "error": message,
                    }),
                );
                PlaneError::new(message)
            })
    }

    async fn consumer_state(
        &self,
        stream: &str,
        durable: &str,
    ) -> Result<Option<ConsumerState>, PlaneError> {
        self.consumer_info(stream, durable)
            .await?
            .map(|reply| {
                parse_consumer_state(&reply).ok_or_else(|| {
                    PlaneError::new(format!(
                        "consumer info {durable} on {stream}: unreadable reply {reply}"
                    ))
                })
            })
            .transpose()
    }

    async fn delete_durable(&self, stream: &str, durable: &str) -> Result<bool, PlaneError> {
        let what = format!("delete consumer {durable} on {stream}");
        let reply = self
            .api(
                format!("CONSUMER.DELETE.{stream}.{durable}"),
                json!({}),
                &what,
            )
            .await?;
        if api_error_code(&reply) == Some(CONSUMER_NOT_FOUND) {
            return Ok(false);
        }
        api_refusal(&reply, &what)?;
        Ok(true)
    }

    async fn purge_subject(&self, stream: &str, filter_subject: &str) -> Result<u64, PlaneError> {
        let what = format!("purge {filter_subject} from {stream}");
        let reply = self
            .api(
                format!("STREAM.PURGE.{stream}"),
                json!({ "filter": filter_subject }),
                &what,
            )
            .await?;
        api_refusal(&reply, &what)?;
        reply["purged"]
            .as_u64()
            .ok_or_else(|| PlaneError::new(format!("{what}: reply names no purged count: {reply}")))
    }

    async fn consumer_names(&self, stream: &str) -> Result<Vec<String>, PlaneError> {
        let what = format!("consumer names on {stream}");
        let mut names = Vec::new();
        // The server pages its answer; `total` says when every page has been read.
        loop {
            let reply = self
                .api(
                    format!("CONSUMER.NAMES.{stream}"),
                    json!({ "offset": names.len() }),
                    &what,
                )
                .await?;
            api_refusal(&reply, &what)?;
            let page = reply["consumers"].as_array().cloned().unwrap_or_default();
            let total = reply["total"].as_u64().unwrap_or_default() as usize;
            for name in &page {
                names.push(
                    name.as_str()
                        .ok_or_else(|| PlaneError::new(format!("{what}: a non-string name")))?
                        .to_string(),
                );
            }
            if page.is_empty() || names.len() >= total {
                return Ok(names);
            }
        }
    }
}

/// The JetStream API's error code for a consumer the stream does not have.
const CONSUMER_NOT_FOUND: u64 = 10014;
const STREAM_NOT_FOUND: u64 = 10059;

fn durable_config(durable: &DurableConsumer) -> jetstream::consumer::pull::Config {
    jetstream::consumer::pull::Config {
        durable_name: Some(durable.durable.clone()),
        ack_policy: jetstream::consumer::AckPolicy::Explicit,
        deliver_policy: jetstream::consumer::DeliverPolicy::All,
        ack_wait: durable.ack_wait,
        max_deliver: durable.max_deliver,
        max_ack_pending: durable.max_ack_pending,
        filter_subjects: durable.filter_subjects.clone(),
        ..Default::default()
    }
}

fn api_error_code(reply: &Value) -> Option<u64> {
    reply.get("error")?.get("err_code")?.as_u64()
}

/// An `error` member in a JetStream API reply, as a plane error naming the request.
fn api_refusal(reply: &Value, what: &str) -> Result<(), PlaneError> {
    match reply.get("error") {
        Some(error) => Err(PlaneError::new(format!("{what} refused: {error}"))),
        None => Ok(()),
    }
}

/// Reads the fields of a `CONSUMER.INFO` reply that the agent-durable ops compare and
/// report. Durations arrive in nanoseconds.
pub fn parse_consumer_state(reply: &Value) -> Option<ConsumerState> {
    let config = &reply["config"];
    let filter_subjects = match config.get("filter_subjects").and_then(Value::as_array) {
        Some(subjects) => subjects
            .iter()
            .map(|subject| subject.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?,
        None => config
            .get("filter_subject")
            .and_then(Value::as_str)
            .filter(|subject| !subject.is_empty())
            .map(|subject| vec![subject.to_string()])
            .unwrap_or_default(),
    };
    Some(ConsumerState {
        config: DurableConsumer {
            stream: reply["stream_name"].as_str()?.to_string(),
            durable: config["durable_name"].as_str()?.to_string(),
            filter_subjects,
            ack_wait: Duration::from_nanos(config["ack_wait"].as_u64()?),
            max_deliver: config["max_deliver"].as_i64()?,
            max_ack_pending: config["max_ack_pending"].as_i64()?,
        },
        ack_policy: config["ack_policy"].as_str()?.to_string(),
        deliver_policy: config["deliver_policy"].as_str()?.to_string(),
        created: reply["created"].as_str()?.to_string(),
        ack_floor_seq: reply["ack_floor"]["stream_seq"].as_u64()?,
        start_seq: config["opt_start_seq"].as_u64(),
        num_pending: reply["num_pending"].as_u64()?,
        num_ack_pending: reply["num_ack_pending"].as_u64()?,
    })
}

impl NatsBox {
    async fn create_durable_with(
        &self,
        durable: &DurableConsumer,
        config: jetstream::consumer::pull::Config,
    ) -> Result<(), PlaneError> {
        self.jetstream
            .create_consumer_strict_on_stream(config, durable.stream.as_str())
            .await
            .map(|_| ())
            .map_err(|error| {
                PlaneError::new(format!(
                    "create durable {} on {}: {error}",
                    durable.durable, durable.stream
                ))
            })
    }

    async fn consumer_info(
        &self,
        stream: &str,
        durable: &str,
    ) -> Result<Option<Value>, PlaneError> {
        let what = format!("consumer info {durable} on {stream}");
        let reply = self
            .api(
                format!("CONSUMER.INFO.{stream}.{durable}"),
                json!({}),
                &what,
            )
            .await?;
        if api_error_code(&reply) == Some(CONSUMER_NOT_FOUND) {
            return Ok(None);
        }
        api_refusal(&reply, &what)?;
        Ok(Some(reply))
    }

    /// The census bucket. Binding to it reads the census stream's info, which the
    /// bus-module grant allows; the bucket itself is created by `ensure_census`.
    async fn census_store(&self, account: &AccountNames) -> Result<kv::Store, PlaneError> {
        let bucket = account.buckets().census.clone();
        self.jetstream
            .get_key_value(bucket.clone())
            .await
            .map_err(|error| PlaneError::new(format!("census bucket {bucket}: {error}")))
    }

    /// One JetStream API request (`subject` is relative to `$JS.API.`), its reply as
    /// JSON. An `error` member is left for the caller, which knows which codes it expects.
    async fn api(&self, subject: String, body: Value, what: &str) -> Result<Value, PlaneError> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.jetstream.request(subject, &body))
            .await
            .map_err(|_| PlaneError::new(format!("{what}: no reply within {REQUEST_TIMEOUT:?}")))?
            .map_err(|error| PlaneError::new(format!("{what}: {error}")))
    }

    /// `STREAM.CREATE` is idempotent for an identical configuration, so creating on
    /// every boot is "create if absent" and never touches the stream's messages.
    async fn create(&self, config: stream::Config) -> Result<(), PlaneError> {
        let name = config.name.clone();
        self.jetstream
            .create_stream(config)
            .await
            .map(|_| ())
            .map_err(|error| PlaneError::new(format!("create stream {name}: {error}")))
    }
}

#[cfg(test)]
#[test]
fn an_owned_connection_waits_as_async_nats_does_by_itself() {
    let millis = |attempt| reconnect_delay(attempt, true).as_millis();
    assert_eq!(
        [1, 2, 3, 4, 12, 13, 14, 1000].map(millis),
        [0, 2, 4, 8, 2048, 4000, 4000, 4000]
    );
    assert_eq!(reconnect_delay(1, false), ABANDONED);
}
