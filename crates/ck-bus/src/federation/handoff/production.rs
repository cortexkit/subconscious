//! Production connections for the hand-off mover. The only login that imports
//! deliveries into the box belongs to the federation account, not to a box user.

use std::{
    future::Future,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_nats::jetstream::{self, stream};
use async_trait::async_trait;
use cortexkit_bus_naming::{
    federation::{
        deliver_prefix, hub_inbox_stream_name, inbox_stream_name, BoxId, HubName, FEDOUT_STREAM,
        HUB_API_PREFIX,
    },
    AccountNames,
};
use serde_json::Value;
use tokio::sync::{broadcast, watch, Notify};

use super::{
    in_durable,
    mover::{Inputs, Mover},
    new_epoch,
    store::Store as Journal,
    Health, OpenError, Opener, Peer, PeerKeys, Peers, RECEIVE_FAMILIES,
};
use crate::{
    bootstrap::{
        account_jwt::HANDOFF_FAMILIES,
        config::BrokerConfig,
        federation_account::{self, Fedout, SHARING_NOT_SET_UP},
        plane::{NatsBroker, Reconnect},
        store::Store,
        Ready,
    },
    credentials::{
        issue::{sign_user_jwt, UserJwtRequest},
        refusal::{KeyFailure, RefusalWait},
        renewal::{self, OwnRenewal, RenewalTask},
        roots::RootCredential,
        vault::{ClaustrumRoute, VaultError},
        wire::decode_hex_lower,
        Credentials,
    },
    federation::{
        hub::{devices::parse_devices, seams::PairedDevices},
        leaf::{
            area::{InboxRoute, LeafArea},
            production::SubcFederation,
        },
    },
    grants::{Grant, GrantRole},
};

const RETRY: Duration = Duration::from_secs(5);
const USER_NAME: &str = "ckbus-handoff";

pub(crate) fn start(
    callosum: Arc<SubcFederation>,
    opener: Arc<ClaustrumRoute>,
    credentials: Arc<Credentials>,
    root: PathBuf,
    mut ready: watch::Receiver<Option<Arc<Ready>>>,
    leaf: Arc<LeafArea>,
) -> Arc<Health> {
    let health = Arc::new(Health::default());
    let report = health.clone();
    let mut route = leaf.subscribe_inbox();
    // Made here and not for each mover: a new hub makes a new mover in the same start.
    let epoch = new_epoch();
    tokio::spawn(async move {
        let plane = match ready.wait_for(Option::is_some).await {
            Ok(ready) => ready.as_ref().cloned().expect("waited for bootstrap"),
            Err(_) => return,
        };
        let store = Store::new(root);
        loop {
            let Some(box_js) = plane.box_plane.handoff_jetstream() else {
                report.state("fed.mover_waiting", Some("no box connection for the mover"));
                return;
            };
            let start = |pinned: Option<InboxRoute>| {
                let (callosum, opener, box_js) = (callosum.clone(), opener.clone(), box_js.clone());
                let (credentials, store, plane, report) = (&credentials, &store, &plane, &report);
                let linked = leaf.subscribe_link();
                async move {
                    let connection =
                        connect(credentials, store, plane, pinned.as_ref(), epoch).await?;
                    let mover = Mover::new(
                        Inputs {
                            machine: connection.machine.clone(),
                            names: connection.names.clone(),
                            box_js,
                            fed_js: connection.js.clone(),
                            peers: callosum,
                            signing: credentials.vault.clone(),
                            opener,
                            health: report.clone(),
                            epoch,
                            hub: pinned.map(|route| route.hub),
                            linked,
                            sources: connection.sources.clone(),
                            inbox_floor: connection.inbox_floor,
                        },
                        &journal_path(store, &connection.machine),
                    )
                    .map_err(|error| format!("open hand-off journal: {error}"))?;
                    Ok((connection, mover))
                }
            };
            let allowed = &credentials.federation_key_allowed;
            let Some((connection, mover)) =
                start_when_possible(&mut route, allowed, &report, start).await
            else {
                return;
            };
            tokio::select! {
                () = mover.run() => return,
                () = report_drain(&leaf, &connection), if connection.drain_inbox.is_some() => return,
                changed = route.changed() => if changed.is_err() { return; },
            }
        }
    });
    health
}

/// Calls `start` until it succeeds, and returns what it made, or `None` once `route` ends.
///
/// A key the vault refuses is asked for less and less often: on a computer that shares
/// nothing with others the refusal never ends. Any other failure is tried again after
/// `RETRY`, because at a start the vault or the server is often just not ready yet. A new
/// route, or `allowed` (another request got the key), starts at once and resets the wait.
pub(super) async fn start_when_possible<T, F>(
    route: &mut watch::Receiver<Option<InboxRoute>>,
    allowed: &Notify,
    report: &Health,
    mut start: impl FnMut(Option<InboxRoute>) -> F,
) -> Option<T>
where
    F: Future<Output = Result<T, KeyFailure>>,
{
    let mut refusals = RefusalWait::default();
    loop {
        let pinned = route.borrow_and_update().clone();
        let error = match start(pinned).await {
            Ok(started) => {
                report.state("fed.mover_waiting", None);
                return Some(started);
            }
            Err(error) => error,
        };
        let wait = if error.refused {
            report.state("fed.mover_waiting", Some(SHARING_NOT_SET_UP));
            refusals.refused()
        } else {
            report.state("fed.mover_waiting", Some(&error.message));
            RETRY
        };
        tokio::select! {
            changed = route.changed() => {
                if changed.is_err() {
                    return None;
                }
                refusals.reset();
            }
            () = allowed.notified() => refusals.reset(),
            () = tokio::time::sleep(wait) => {}
        }
    }
}

struct Connection {
    machine: BoxId,
    names: AccountNames,
    js: jetstream::Context,
    sources: Vec<String>,
    drain_inbox: Option<(HubName, String)>,
    inbox_floor: u64,
    _renewal: RenewalTask,
    /// See [`crate::bootstrap::plane::OpenClient::owner`].
    _owner: Arc<()>,
    credentials: Arc<Credentials>,
    user: String,
}

pub(crate) fn journal_path(store: &Store, machine: &BoxId) -> PathBuf {
    store.root().join(format!("handoff-v1-{machine}.sqlite3"))
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.credentials.custody.forget(&self.user);
    }
}

async fn connect(
    credentials: &Arc<Credentials>,
    store: &Store,
    ready: &Ready,
    route: Option<&InboxRoute>,
    epoch: u64,
) -> Result<Connection, KeyFailure> {
    let machine = BoxId::parse(&ready.account.machine_id).map_err(|error| error.to_string())?;
    let names = AccountNames::derive(&ready.account.acct).map_err(|error| error.to_string())?;
    let broker = NatsBroker::new(BrokerConfig::from_env()?.url, credentials.clone());
    let issuer = ready
        .fedout_account
        .get_or_try_init(|| async {
            federation_account::provision_fedout(
                ready.system.as_ref(),
                &broker,
                credentials,
                store,
                machine.as_str(),
            )
            .await
            .and_then(|fedout| match fedout {
                Fedout::Ready(account) => Ok(account),
                Fedout::Waiting(error) => Err(error),
            })
        })
        .await?;
    let root = RootCredential::FederationAccount
        .credential_id()
        .map_err(|error| error.to_string())?;
    let issued_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let user = credentials.custody.generate_user();
    let sources = route.map_or_else(Vec::new, |route| inbox_sources(&machine, route));
    let drain_inbox = route.and_then(|route| {
        let inbox = hub_inbox_stream_name(&machine, &route.hub);
        sources.contains(&inbox).then(|| (route.hub.clone(), inbox))
    });
    let grant = mover_grant(
        &machine,
        &user,
        &sources,
        drain_inbox.as_ref().map(|(hub, _)| hub),
    );
    let result = async {
        let signed = sign_user_jwt(
            credentials.vault.as_ref(),
            &credentials.key_ids,
            &UserJwtRequest {
                root_credential_id: &root,
                user_public: &user,
                issuer_account: Some(issuer),
                name: USER_NAME,
                issued_at,
                expires_at: credentials.lifetime.expires_at(issued_at),
                grant: &grant,
            },
        )
        .await?;
        // The mover's connection rides out restarts of the local server for as long as the
        // mover keeps it; the renewal task below keeps its JWT current.
        let open = broker
            .connect(
                &signed.jwt,
                &user,
                USER_NAME,
                Reconnect::WhileOwned,
                broadcast::channel(1).0,
            )
            .await
            .map_err(|error| error.to_string())?;
        let js = jetstream::new(open.client);
        let inbox_floor = ensure_inbox(&js, &machine, &sources, |floor| {
            Journal::open(&journal_path(store, &machine), epoch)
                .and_then(|journal| journal.initialize_inbox_prefix(floor))
                .map_err(|error| format!("initialize hand-off journal: {error}"))
        })
        .await?;
        let renewal = renewal::spawn(
            credentials.clone(),
            OwnRenewal {
                root_credential_id: root,
                user_public: user.clone(),
                issuer_account: issuer.clone(),
                name: USER_NAME.to_owned(),
                grant,
            },
            issued_at,
        );
        Ok(Connection {
            machine,
            names,
            js,
            sources,
            drain_inbox,
            inbox_floor,
            _renewal: renewal,
            _owner: open.owner,
            credentials: credentials.clone(),
            user: user.clone(),
        })
    }
    .await;
    if result.is_err() {
        credentials.custody.forget(&user);
    }
    result
}

async fn report_drain(leaf: &LeafArea, connection: &Connection) {
    let (hub, inbox) = connection
        .drain_inbox
        .as_ref()
        .expect("a drain probe has an inbox");
    let js = jetstream::with_prefix(connection.js.client(), HUB_API_PREFIX);
    let mut requests = leaf.subscribe_drain();
    loop {
        let Ok(drain) = requests
            .wait_for(|request| request.as_ref().is_some_and(|drain| &drain.hub == hub))
            .await
            .map(|request| {
                request
                    .as_ref()
                    .expect("waited for a drain request")
                    .clone()
            })
        else {
            return;
        };
        let empty = tokio::select! {
            _ = requests.changed() => continue,
            info = js.get_stream(inbox) => info.is_ok_and(|stream| stream.cached_info().state.messages == 0),
        };
        // The mover keeps sourcing, processing and purging while the probe waits.
        if empty {
            leaf.report_inbox_drained(&drain);
            if requests.changed().await.is_err() {
                return;
            }
        } else {
            tokio::select! {
                _ = requests.changed() => {},
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
    }
}

fn inbox_sources(machine: &BoxId, route: &InboxRoute) -> Vec<String> {
    let current = hub_inbox_stream_name(machine, &route.hub);
    // The JWT can also grant a draining inbox after a key rotation. Accept those
    // extra names only if it also grants the inbox named by the current hub key.
    if !route.purge_streams.contains(&current) {
        return Vec::new();
    }
    let prefix = format!("HUB_INBOX_{machine}_");
    route
        .purge_streams
        .iter()
        .filter(|stream| {
            stream
                .strip_prefix(&prefix)
                .is_some_and(|suffix| HubName::parse(suffix).is_ok())
        })
        .cloned()
        .collect()
}

pub(crate) fn mover_grant(
    machine: &BoxId,
    user: &str,
    sources: &[String],
    pinned_hub: Option<&HubName>,
) -> Grant {
    let inbox = inbox_stream_name(machine);
    let mut publish = vec![
        format!("$JS.API.STREAM.INFO.{inbox}"),
        format!("$JS.API.STREAM.CREATE.{inbox}"),
        format!("$JS.API.STREAM.UPDATE.{inbox}"),
        "fedout.>".into(),
    ];
    for source in sources {
        publish.push(format!("{HUB_API_PREFIX}.STREAM.PURGE.{source}"));
    }
    if let Some(inbox) = pinned_hub
        .map(|hub| hub_inbox_stream_name(machine, hub))
        .filter(|inbox| sources.contains(inbox))
    {
        publish.push(format!("{HUB_API_PREFIX}.STREAM.INFO.{inbox}"));
    }
    // A recipient is learned after the mover connects. Limit the wildcard to the
    // consumer token on FEDOUT; each receive consumer has an exact grant.
    let receive = RECEIVE_FAMILIES.map(in_durable);
    let consumers = std::iter::once((FEDOUT_STREAM, "*")).chain(
        receive
            .iter()
            .map(|durable| (inbox.as_str(), durable.as_str())),
    );
    for (stream, durable) in consumers {
        publish.extend([
            format!("$JS.API.CONSUMER.CREATE.{stream}.{durable}"),
            format!("$JS.API.CONSUMER.DURABLE.CREATE.{stream}.{durable}"),
            format!("$JS.API.CONSUMER.INFO.{stream}.{durable}"),
            format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{durable}"),
            format!("$JS.ACK.{stream}.{durable}.>"),
        ]);
    }
    for family in HANDOFF_FAMILIES {
        publish.extend([
            format!("fedlocal.{family}.fed.>"),
            format!("ck.*.{family}.>"),
        ]);
    }
    Grant::with_denies(
        GrantRole::BusModule,
        &federation_account::federation_account_name(machine.as_str()),
        publish.into_iter().collect(),
        [format!("_INBOX.{user}.>")].into(),
        Vec::new(),
    )
}

pub(crate) async fn ensure_inbox(
    js: &jetstream::Context,
    machine: &BoxId,
    sources: &[String],
    initialize_prefix: impl FnOnce(u64) -> Result<(), String>,
) -> Result<u64, String> {
    let config = stream::Config {
        name: inbox_stream_name(machine),
        subjects: if sources.is_empty() {
            vec![inbox_stream_name(machine)]
        } else {
            Vec::new()
        },
        sources: (!sources.is_empty()).then(|| {
            sources
                .iter()
                .map(|name| stream::Source {
                    name: name.clone(),
                    external: Some(stream::External {
                        api_prefix: HUB_API_PREFIX.to_owned(),
                        delivery_prefix: Some(deliver_prefix(machine)),
                    }),
                    ..Default::default()
                })
                .collect()
        }),
        storage: stream::StorageType::File,
        discard: stream::DiscardPolicy::New,
        max_age: Duration::from_secs(7 * 24 * 60 * 60),
        ..Default::default()
    };
    let inbox = js
        .get_or_create_stream(config.clone())
        .await
        .map_err(|error| error.to_string())?;
    let info = inbox.cached_info();
    let actual = &info.config;
    if !(actual.subjects.is_empty() || actual.subjects == [config.name.as_str()])
        || actual.mirror.is_some()
        || actual.storage != config.storage
        || actual.discard != config.discard
        || actual.max_age != config.max_age
    {
        return Err(format!(
            "{} has a different inbox configuration; not replacing it",
            config.name
        ));
    }
    let legacy = format!("HUB_INBOX_{machine}");
    // Existing legacy deliveries still open normally, but none may set the first
    // named purge cut. An already-ACKed legacy frame won't be delivered again.
    let floor = if actual
        .sources
        .iter()
        .flatten()
        .any(|source| source.name == legacy)
    {
        info.state.last_sequence
    } else {
        info.state.first_sequence.saturating_sub(1)
    };
    initialize_prefix(floor)?;
    if actual.sources != config.sources || actual.subjects != config.subjects {
        let mut update = actual.clone();
        update.sources = config.sources;
        update.subjects = config.subjects;
        js.update_stream(update)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(floor)
}

#[async_trait]
impl Opener for ClaustrumRoute {
    async fn open(&self, enc: &[u8], ciphertext: &[u8], info: &[u8]) -> Result<Vec<u8>, OpenError> {
        match self.open_bus_seal(enc, ciphertext, info).await {
            Ok(plaintext) => Ok(plaintext),
            Err(error) => Err(classify_open(error)),
        }
    }
}

fn classify_open(error: VaultError) -> OpenError {
    match error {
        VaultError::Refused { ref code, .. }
        | VaultError::Route {
            code: Some(ref code),
            ..
        } if code == "open_rate_limited" => OpenError::RateLimited,
        VaultError::Refused { ref class, .. } if class.as_deref() == Some("transient") => {
            OpenError::Unavailable(error.to_string())
        }
        VaultError::Refused { code, .. } if code == "open_failed" => OpenError::Refused(code),
        VaultError::RootKeyUnreachable { .. } => OpenError::KeyRefused("not_found".into()),
        // A bad reply, bad grant or protocol error cannot prove the frame is bad.
        error => OpenError::Unavailable(error.to_string()),
    }
}

#[async_trait]
impl Peers for SubcFederation {
    async fn lookup(&self, peer: &BoxId) -> Result<Peer, String> {
        let document: Value = serde_json::from_slice(&PairedDevices::peer_keys(self).await?)
            .map_err(|error| error.to_string())?;
        let records = document["peers"]
            .as_array()
            .ok_or("the peer keys answer has no peers list")?;
        let mut records = records
            .iter()
            .filter(|record| record["machine_id"].as_str() == Some(peer.as_str()));
        let Some(record) = records.next() else {
            return Ok(Peer::Unpaired);
        };
        if records.next().is_some() {
            return Ok(Peer::Ambiguous);
        }
        let fingerprint = record["fingerprint"]
            .as_str()
            .ok_or("peer key record has no fingerprint")?;
        if !parse_devices(&PairedDevices::read(self).await?)?.is_live_computer(fingerprint) {
            return Ok(Peer::Unpaired);
        }
        let keys = &record["key_record"]["keys"];
        let public = |name: &str| -> Option<[u8; 32]> {
            decode_hex_lower(keys[name]["pub"].as_str()?)?
                .try_into()
                .ok()
        };
        Ok(
            match (public("bus_seal_x25519"), public("msgsig_ed25519")) {
                (Some(seal), Some(sign)) => Peer::Live(PeerKeys { seal, sign }),
                _ => Peer::MissingKey,
            },
        )
    }
}
