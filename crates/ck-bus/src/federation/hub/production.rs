//! The hub area's production seams: callosum's paired-device ops over ck-bus's own subc
//! client connection, and the hub instance through ck-bus's own users on its loopback
//! admin listener.
//!
//! Those users (one in the hub system account, one in the hub account) get nkeys
//! generated in memory once per process, never written anywhere. Each connection
//! presents a freshly signed 15-minute JWT and is reused for at most 10 minutes, then
//! released by a timer and replaced by a new one on the next request, so no JWT is
//! ever renewed in place and the vault signs at most a few times an hour for them.
//! A connection that loses its link tries one reconnect and then ends, since nothing
//! would renew the JWT it presents.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_nats::jetstream;
use async_trait::async_trait;
use cortexkit_bus_naming::federation::HubName;
use futures_util::TryStreamExt as _;
use serde_json::json;
use subc_client_rs::consumer::SubscribeOptions;
use subc_protocol::RouteTarget;
use tokio::sync::{broadcast, mpsc, watch, Mutex, OnceCell};

use super::{
    area::{HubArea, HubDeps, HubFiles, HubTiming},
    conf::{admin_url, port_is_free, HUB_ADMIN_HOST},
    file_release,
    jwt::{
        admin_user_permissions, sign_claims, system_user_permissions, UserJwt,
        ADMIN_JWT_LIFETIME_SECS,
    },
    record::HubRecord,
    seams::{HubServer, HubStream, OwnMachine, PairedDevices, ReleaseConnection},
    streams::config_for,
    HUB_SERVER_MODULE,
};
use crate::{
    bootstrap::{
        config::NATS_URL_ENV,
        plane::{
            apply_account_jwt, reconcile_stream_config, NatsBroker, NatsSystem, OpenClient,
            Reconnect, SystemPlane,
        },
        Ready,
    },
    credentials::{nkey::NkeyRole, refusal::KeyFailure, roots::RootCredential, Credentials},
    federation::leaf::{
        area::log_event,
        production::{body, describe, SubcFederation, CALLOSUM_MODULE_ID},
    },
};

#[async_trait]
impl PairedDevices for SubcFederation {
    async fn watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        let consumer = self.consumer().await?;
        let method = "callosum.paired_devices_watch";
        let mut subscription = consumer
            .subscribe(
                RouteTarget::ManagementSurface {
                    module_id: CALLOSUM_MODULE_ID.to_string(),
                },
                self.bind.clone(),
                body(method, json!({})),
                SubscribeOptions::default(),
            )
            .await
            .map_err(|error| describe(CALLOSUM_MODULE_ID, method, &error))?;
        let (notices, receiver) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Some(notice) = subscription.events().recv().await {
                if notices.send(notice).await.is_err() {
                    return;
                }
            }
        });
        Ok(receiver)
    }

    async fn read(&self) -> Result<Vec<u8>, String> {
        let value = self
            .call(
                CALLOSUM_MODULE_ID,
                "callosum.paired_devices_read",
                json!({}),
            )
            .await?;
        Ok(serde_json::to_vec(&value).expect("a JSON value encodes"))
    }

    async fn peer_keys(&self) -> Result<Vec<u8>, String> {
        let value = self
            .call(CALLOSUM_MODULE_ID, "callosum.peer_keys_read", json!({}))
            .await?;
        Ok(serde_json::to_vec(&value).expect("a JSON value encodes"))
    }
}

/// The hub instance through its admin listener.
pub struct NatsHubServer {
    credentials: Arc<Credentials>,
    system_user: OnceCell<String>,
    admin_user: OnceCell<String>,
    release_user: OnceCell<String>,
    system_connection: Slot,
    admin_connection: Slot,
    /// Numbers each cached connection, so a release timer removes only the connection it
    /// was started for and never one that has since replaced it.
    generations: AtomicU64,
}

/// One cached connection, shared with the timer that releases it.
type Slot = Arc<Mutex<Option<Cached>>>;

/// An open connection, the account it signed into, the port it dialled, and when.
struct Cached {
    open: OpenClient,
    account: String,
    admin_port: u16,
    opened: tokio::time::Instant,
    generation: u64,
}

/// How long a connection is reused: well inside its JWT's 15 minutes, after which the
/// server would close it.
pub(crate) const CONNECTION_REUSE: Duration = Duration::from_secs(10 * 60);

impl Cached {
    fn usable(&self, account: &str, admin_port: u16) -> bool {
        self.account == account
            && self.admin_port == admin_port
            && self.opened.elapsed() < CONNECTION_REUSE
            && self.open.client.connection_state() == async_nats::connection::State::Connected
    }
}

/// Drops the cache's handle on connection `generation` when it reaches its reuse limit,
/// unless a newer connection has replaced it by then. The connection then closes as
/// soon as no request still holds a clone, minutes before its JWT expires, so an idle
/// connection never outlives its credential. Waiting for the next request to notice
/// the age is not enough: the hub-account connection can sit idle for days.
fn release_at_reuse_limit(
    slot: Weak<Mutex<Option<Cached>>>,
    generation: u64,
    at: tokio::time::Instant,
) {
    tokio::spawn(async move {
        tokio::time::sleep_until(at).await;
        let Some(slot) = slot.upgrade() else {
            return;
        };
        let mut cached = slot.lock().await;
        if cached
            .as_ref()
            .is_some_and(|open| open.generation == generation)
        {
            *cached = None;
        }
    });
}

impl NatsHubServer {
    pub fn new(credentials: Arc<Credentials>) -> Self {
        Self {
            credentials,
            system_user: OnceCell::new(),
            admin_user: OnceCell::new(),
            release_user: OnceCell::new(),
            system_connection: Arc::new(Mutex::new(None)),
            admin_connection: Arc::new(Mutex::new(None)),
            generations: AtomicU64::new(0),
        }
    }

    /// Signs a short-lived JWT for one of ck-bus's own users on the hub.
    async fn user_jwt(
        &self,
        root: RootCredential,
        user_public: &str,
        account: &str,
        name: &str,
        (publish, subscribe): (Vec<String>, Vec<String>),
        answers_within: Option<Duration>,
    ) -> Result<String, KeyFailure> {
        let credential_id = root.credential_id().map_err(|error| error.to_string())?;
        let issued_at = unix_secs();
        let user = UserJwt {
            user_public,
            issuer_account: account,
            name,
            issued_at,
            expires_at: issued_at + ADMIN_JWT_LIFETIME_SECS,
            publish: &publish,
            subscribe: &subscribe,
            answers_within,
        };
        Ok(sign_claims(
            self.credentials.vault.as_ref(),
            &credential_id,
            NkeyRole::Account,
            |issuer| user.claims(issuer),
        )
        .await?
        .jwt)
    }

    /// A system-account connection. The system account lists the hub operator key as
    /// its signing key, so the operator key signs this user.
    async fn system(&self, record: &HubRecord) -> Result<NatsSystem, KeyFailure> {
        let admin_port = record.ports().admin;
        let mut cached = self.system_connection.lock().await;
        if let Some(open) = cached
            .as_ref()
            .filter(|open| open.usable(&record.system_account, admin_port))
        {
            return Ok(NatsSystem::from_client(open.open.client.clone()));
        }
        let user = self
            .system_user
            .get_or_init(|| async { self.credentials.custody.generate_user() })
            .await
            .clone();
        let jwt = self
            .user_jwt(
                RootCredential::BusHubOperator,
                &user,
                &record.system_account,
                "ckbus-hub-system",
                system_user_permissions(&user),
                None,
            )
            .await?;
        let open = self
            .connect(record, &jwt, &user, "ckbus-hub-system")
            .await?;
        let client = self.cache(
            &self.system_connection,
            &mut cached,
            open,
            &record.system_account,
            admin_port,
        );
        Ok(NatsSystem::from_client(client))
    }

    /// A hub-account connection for the JetStream API.
    async fn admin(&self, record: &HubRecord) -> Result<async_nats::Client, KeyFailure> {
        let admin_port = record.ports().admin;
        let mut cached = self.admin_connection.lock().await;
        if let Some(open) = cached
            .as_ref()
            .filter(|open| open.usable(&record.hub_account, admin_port))
        {
            return Ok(open.open.client.clone());
        }
        let user = self
            .admin_user
            .get_or_init(|| async { self.credentials.custody.generate_user() })
            .await
            .clone();
        let jwt = self
            .user_jwt(
                RootCredential::BusHubAccount,
                &user,
                &record.hub_account,
                "ckbus-hub-admin",
                admin_user_permissions(&user),
                None,
            )
            .await?;
        let open = self.connect(record, &jwt, &user, "ckbus-hub-admin").await?;
        Ok(self.cache(
            &self.admin_connection,
            &mut cached,
            open,
            &record.hub_account,
            admin_port,
        ))
    }

    /// Stores a new connection in `cached` (the locked contents of `slot`), starts the
    /// timer that releases it at its reuse limit, and returns a handle for the caller.
    fn cache(
        &self,
        slot: &Slot,
        cached: &mut Option<Cached>,
        open: OpenClient,
        account: &str,
        admin_port: u16,
    ) -> async_nats::Client {
        let client = open.client.clone();
        let generation = self.generations.fetch_add(1, Ordering::Relaxed);
        let opened = tokio::time::Instant::now();
        *cached = Some(Cached {
            open,
            account: account.to_owned(),
            admin_port,
            opened,
            generation,
        });
        release_at_reuse_limit(Arc::downgrade(slot), generation, opened + CONNECTION_REUSE);
        client
    }

    /// Nothing renews the JWT these connections present, so a lost connection gets one
    /// reconnect and then ends; the next request opens a fresh one.
    async fn connect(
        &self,
        record: &HubRecord,
        jwt: &str,
        user: &str,
        name: &str,
    ) -> Result<OpenClient, String> {
        let (server_errors, _) = broadcast::channel(16);
        NatsBroker::new(admin_url(record.ports().admin), self.credentials.clone())
            .connect(jwt, user, name, Reconnect::Once, server_errors)
            .await
            .map_err(|error| error.message)
    }

    /// The cached hub-account connection and the user it signed in as, if one is cached.
    #[cfg(test)]
    #[allow(dead_code)] // Used by the hub connection tests in tests/nats_federation_rig.rs.
    pub(crate) async fn cached_admin(&self) -> Option<(String, OpenClient)> {
        let cached = self.admin_connection.lock().await;
        let open = &cached.as_ref()?.open;
        Some((
            self.admin_user.get()?.clone(),
            OpenClient {
                client: open.client.clone(),
                owner: open.owner.clone(),
                connections: open.connections.clone(),
                gave_up: open.gave_up.clone(),
            },
        ))
    }
}

/// Release the legacy or previous pin's subjects before assigning them to the new
/// inbox. No leaf grant allows publishing on the retired stream's own name.
async fn retire_inbox(context: &jetstream::Context, name: &str) -> Result<bool, String> {
    let mut stream = context
        .get_stream(name)
        .await
        .map_err(|error| format!("stream info {name}: {error}"))?;
    let mut config = stream.cached_info().config.clone();
    let detached = config.subjects != [name];
    if detached {
        config.subjects = vec![name.to_owned()];
        context
            .update_stream(config)
            .await
            .map_err(|error| format!("retire {name}: {error}"))?;
    }
    let messages = stream
        .info()
        .await
        .map_err(|error| format!("stream info {name}: {error}"))?
        .state
        .messages;
    if messages == 0 {
        let reply = context
            .delete_stream(name)
            .await
            .map_err(|error| format!("delete {name}: {error}"))?;
        if !reply.success {
            return Err(format!("delete {name} refused"));
        }
        log_event(
            "ckbus.federation.hub_inbox_retired",
            json!({"stream": name, "messages": 0}),
        );
    } else if detached {
        let legacy = name.len() == "HUB_INBOX_".len() + 32;
        log_event(
            "ckbus.federation.hub_inbox_retained",
            json!({"stream": name, "messages": messages, "level": if legacy { "ERROR" } else { "INFO" }, "legacy": legacy}),
        );
    }
    Ok(messages != 0)
}

fn stream_missing(error: &jetstream::context::GetStreamError) -> bool {
    matches!(
        error.kind(),
        jetstream::context::GetStreamErrorKind::JetStream(ref api)
            if api.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND
    )
}

#[async_trait]
impl HubServer for NatsHubServer {
    async fn apply_account(
        &self,
        record: &HubRecord,
        account_public: &str,
        jwt: &str,
    ) -> Result<(), KeyFailure> {
        let system = self.system(record).await?;
        apply_account_jwt(&system, account_public, jwt)
            .await
            .map_err(|error| error.to_string().into())
    }

    async fn ensure_streams(
        &self,
        record: &HubRecord,
        streams: &[HubStream],
    ) -> Result<BTreeMap<String, Vec<HubName>>, KeyFailure> {
        let client = self.admin(record).await?;
        let context = jetstream::new(client);
        let mut draining = BTreeMap::new();
        let names: Vec<String> = if streams
            .iter()
            .any(|spec| matches!(spec, HubStream::Inbox { .. }))
        {
            context
                .stream_names()
                .try_collect()
                .await
                .map_err(|error| error.to_string())?
        } else {
            Vec::new()
        };
        for hub_stream in streams {
            if matches!(hub_stream, HubStream::Memory) && record.memory_change.is_some() {
                continue;
            }
            let mut config = config_for(hub_stream)?;
            if let HubStream::Inbox { box_id, hub } = hub_stream {
                let legacy = format!("HUB_INBOX_{box_id}");
                let prefix = format!("{legacy}_");
                let mut previous = Vec::new();
                for name in &names {
                    if name == &legacy {
                        retire_inbox(&context, name).await?;
                    } else if let Some(other) = name
                        .strip_prefix(&prefix)
                        .and_then(|suffix| HubName::parse(suffix).ok())
                    {
                        if &other != hub && retire_inbox(&context, name).await? {
                            previous.push(other);
                        }
                    }
                }
                previous.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
                draining.insert(box_id.clone(), previous);
            }
            // Naming uses zero for unlimited bytes; NATS reports the same limit as -1.
            if config.max_bytes == 0 {
                config.max_bytes = -1;
            }
            let name = config.name.clone();
            match context.get_stream(&name).await {
                Ok(existing) => {
                    let current = existing.cached_info().config.clone();
                    if current.storage != config.storage
                        || current.retention != config.retention
                        || (current.deny_delete && !config.deny_delete)
                    {
                        log_event(
                            "ckbus.stream.update_refused",
                            json!({
                                "level": "WARN", "stream": name,
                                "reason": "immutable stream settings differ",
                                "storage": current.storage, "desired_storage": config.storage,
                                "retention": current.retention, "desired_retention": config.retention,
                                "deny_delete": current.deny_delete, "desired_deny_delete": config.deny_delete,
                            }),
                        );
                        continue;
                    }
                    reconcile_stream_config(
                        &context,
                        current,
                        |current| {
                            current.subjects = config.subjects;
                            current.max_age = config.max_age;
                            current.max_bytes = config.max_bytes;
                            current.discard = config.discard;
                            if config.max_messages_per_subject != 0 {
                                current.max_messages_per_subject = config.max_messages_per_subject;
                            }
                            if config.max_message_size != 0 {
                                current.max_message_size = config.max_message_size;
                            }
                            if config.max_consumers != 0 {
                                // A lower cap gates new consumers without evicting existing ones.
                                current.max_consumers = config.max_consumers;
                            }
                            if !config.duplicate_window.is_zero() {
                                current.duplicate_window = config.duplicate_window;
                            }
                            current.num_replicas = config.num_replicas;
                            current.allow_rollup = config.allow_rollup;
                            current.allow_direct = config.allow_direct;
                            current.deny_delete = config.deny_delete;
                        },
                        |_| {},
                    )
                    .await
                    .map_err(|error| error.message)?;
                    continue;
                }
                Err(error) if stream_missing(&error) => {}
                Err(error) => return Err(format!("stream info {name}: {error}").into()),
            }
            context
                .create_stream(config)
                .await
                .map_err(|error| format!("create {name}: {error}"))?;
        }
        Ok(draining)
    }

    async fn memory_box_created(&self, record: &HubRecord) -> Result<Option<u64>, KeyFailure> {
        let context = jetstream::new(self.admin(record).await?);
        let name = config_for(&HubStream::MemoryBox)?.name;
        match context.get_stream(&name).await {
            Ok(stream) => {
                u64::try_from(stream.cached_info().created.unix_timestamp_nanos() / 1_000_000)
                    .map(Some)
                    .map_err(|error| format!("stream creation time {name}: {error}").into())
            }
            Err(error) if stream_missing(&error) => Ok(None),
            Err(error) => Err(format!("stream info {name}: {error}").into()),
        }
    }

    async fn seal_old_memory(&self, record: &HubRecord) -> Result<bool, KeyFailure> {
        let context = jetstream::new(self.admin(record).await?);
        let name = config_for(&HubStream::Memory)?.name;
        let mut config = match context.get_stream(&name).await {
            Ok(stream) => stream.cached_info().config.clone(),
            Err(error) if stream_missing(&error) => return Ok(false),
            Err(error) => return Err(format!("stream info {name}: {error}").into()),
        };
        if !config.sealed {
            config.sealed = true;
            let info = context
                .update_stream(config)
                .await
                .map_err(|error| format!("seal {name}: {error}"))?;
            if !info.config.sealed {
                return Err(format!("seal {name}: JetStream did not confirm the seal").into());
            }
        }
        Ok(true)
    }

    async fn delete_old_memory(&self, record: &HubRecord) -> Result<(), KeyFailure> {
        let context = jetstream::new(self.admin(record).await?);
        let name = config_for(&HubStream::Memory)?.name;
        match context.get_stream(&name).await {
            Ok(stream) if stream.cached_info().config.sealed => {}
            Ok(_) => return Err(format!("delete {name}: the stream is not sealed").into()),
            Err(error) if stream_missing(&error) => return Ok(()),
            Err(error) => return Err(format!("stream info {name}: {error}").into()),
        }
        let reply = context
            .delete_stream(&name)
            .await
            .map_err(|error| format!("delete {name}: {error}"))?;
        if !reply.success {
            return Err(format!("delete {name} refused").into());
        }
        Ok(())
    }

    async fn serve_releases(
        &self,
        record: &HubRecord,
    ) -> Result<Box<dyn ReleaseConnection>, KeyFailure> {
        let user = self
            .release_user
            .get_or_init(|| async { self.credentials.custody.generate_user() })
            .await
            .clone();
        let jwt = self
            .user_jwt(
                RootCredential::BusHubAccount,
                &user,
                &record.hub_account,
                "ckbus-hub-files",
                file_release::user_permissions(&user),
                Some(file_release::ANSWER_WITHIN),
            )
            .await?;
        let open = self.connect(record, &jwt, &user, "ckbus-hub-files").await?;
        Ok(Box::new(file_release::ReleaseService::start(open).await?))
    }

    async fn leaf_count(&self, record: &HubRecord) -> Result<usize, KeyFailure> {
        let system = self.system(record).await?;
        // The system connection must have learned the server's id first.
        for _ in 0..20 {
            if system.server_id().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        system
            .leafz(&record.hub_account)
            .await
            .map(|links| links.len())
            .map_err(|error| error.message.into())
    }

    async fn disconnect(&self) {
        for slot in [&self.system_connection, &self.admin_connection] {
            *slot.lock().await = None;
        }
    }

    async fn answers(&self, admin_port: u16) -> bool {
        let connect = tokio::net::TcpStream::connect((HUB_ADMIN_HOST, admin_port));
        // Windows tries a refused port for about two seconds before it says so.
        match tokio::time::timeout(Duration::from_secs(5), connect).await {
            Ok(Err(error)) => error.kind() != std::io::ErrorKind::ConnectionRefused,
            Ok(Ok(_)) | Err(_) => true,
        }
    }
}

/// This machine's id, once bootstrap is ready.
pub struct ReadyOwnMachine {
    pub ready: watch::Receiver<Option<Arc<Ready>>>,
}

#[async_trait]
impl OwnMachine for ReadyOwnMachine {
    async fn machine_id(&self) -> Result<String, String> {
        self.ready
            .borrow()
            .as_ref()
            .map(|ready| ready.account.machine_id.clone())
            .ok_or_else(|| "bootstrap has not finished".to_string())
    }
}

/// Starts the hub area with its production seams. It shares the leaf area's callosum
/// connection; nothing is set up until callosum names this computer as the hub.
pub fn start(
    federation: Arc<SubcFederation>,
    credentials: Arc<Credentials>,
    store_root: &std::path::Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
) -> Arc<HubArea> {
    let area = HubArea::new(
        HubDeps {
            callosum: federation.clone(),
            devices: federation,
            vault: credentials.vault.clone(),
            server: Arc::new(NatsHubServer::new(credentials.clone())),
            own: Arc::new(ReadyOwnMachine { ready }),
            files: HubFiles {
                store_root: store_root.to_path_buf(),
                hub_dir: PathBuf::from(cortexkit_store_types::module_data_dir(HUB_SERVER_MODULE)),
            },
            local_server_url: std::env::var(NATS_URL_ENV).ok(),
            account: subc_os::account_number(),
            port_is_free,
        },
        HubTiming::default(),
    );
    area.spawn();
    area
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use nkeys::KeyPair;
    use tokio::{
        io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
        net::TcpListener,
    };

    use super::*;
    use crate::federation::test_support::KeyVault;

    /// A server that speaks just enough NATS to be connected to.
    struct StandInServer {
        port: u16,
        open: watch::Receiver<usize>,
    }

    impl StandInServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (count, open) = watch::channel(0);
            let count = Arc::new(count);
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let count = count.clone();
                    count.send_modify(|open| *open += 1);
                    tokio::spawn(async move {
                        let (read, mut write) = stream.into_split();
                        let info = json!({
                            "server_id": "NSERVER", "server_name": "stand-in",
                            "version": "2.15.3", "proto": 1, "host": "127.0.0.1",
                            "port": port, "headers": true, "max_payload": 1_048_576,
                            "auth_required": true, "nonce": "abcdefghijklmno",
                        });
                        let _ = write.write_all(format!("INFO {info}\r\n").as_bytes()).await;
                        let mut lines = BufReader::new(read).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if line == "PING" {
                                let _ = write.write_all(b"PONG\r\n").await;
                            }
                        }
                        count.send_modify(|open| *open -= 1);
                    });
                }
            });
            Self { port, open }
        }

        async fn has_open(&self, connections: usize) {
            let mut open = self.open.clone();
            tokio::time::timeout(
                Duration::from_secs(10),
                open.wait_for(|open| *open == connections),
            )
            .await
            .unwrap_or_else(|_| panic!("{} open, not {connections}", *self.open.borrow()))
            .unwrap();
        }

        fn record(&self) -> HubRecord {
            HubRecord {
                operator_public: String::new(),
                operator_key_id: String::new(),
                account_key_id: String::new(),
                tls_key_id: String::new(),
                system_account: "ASYS".into(),
                hub_account: "AHUB".into(),
                cert_der: Vec::new(),
                spki_sha256: String::new(),
                issued: BTreeMap::new(),
                removed: BTreeMap::new(),
                revocations: BTreeMap::new(),
                revocations_pushed: true,
                leaf_port: Some(1),
                admin_port: Some(self.port),
                role_generation: None,
                memory_change: None,
                last_renewal: None,
            }
        }
    }

    #[tokio::test]
    async fn no_connection_to_the_old_port_stays_after_a_change_of_ports() {
        let vault = KeyVault::default();
        for (root, pair) in [
            (RootCredential::BusHubOperator, KeyPair::new_operator()),
            (RootCredential::BusHubAccount, KeyPair::new_account()),
        ] {
            vault.mint(&root.credential_id().unwrap(), pair);
        }
        let hub = NatsHubServer::new(Arc::new(Credentials::new(Arc::new(vault))));
        let (old, new) = (StandInServer::start().await, StandInServer::start().await);
        assert!(hub.answers(old.port).await);
        old.has_open(0).await;
        drop(hub.system(&old.record()).await.unwrap());
        drop(hub.admin(&old.record()).await.unwrap());
        old.has_open(2).await;

        hub.disconnect().await;
        old.has_open(0).await;

        // A request that was under way can still have opened one. The next request sees
        // that it leads to another port.
        drop(hub.system(&old.record()).await.unwrap());
        drop(hub.admin(&old.record()).await.unwrap());
        old.has_open(2).await;
        drop(hub.system(&new.record()).await.unwrap());
        drop(hub.admin(&new.record()).await.unwrap());
        new.has_open(2).await;
        old.has_open(0).await;
    }
}
