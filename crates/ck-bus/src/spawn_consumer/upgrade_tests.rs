//! What the consumer keeps and what it revokes when the daemon is upgraded in place.
//!
//! The fake daemon has two incarnations. The first runs `carried` at generation 7 and
//! `stopped` at generation 9. The upgrade carries `carried` with its process and
//! generation, while `stopped` ended with the old daemon and, once started again, is
//! numbered from 1.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use subc_client_rs::consumer::{LiveSpawn, SpawnCursor, SpawnEvent, SpawnEventKind, SpawnSnapshot};
use tokio::{sync::mpsc, time::Instant};

use super::{
    cursor::{CursorRead, CursorStore},
    Census, CensusEntry, FeedEnd, Fence, RevokeOutcome, SpawnConsumer, SpawnFeed, SpawnSource,
};
use crate::bootstrap::upgrade_window::{UpgradeWindow, SETTLE_MARGIN};

const RETRY: Duration = Duration::from_secs(10);
const RECONNECT: Duration = Duration::from_secs(30);

type Item = Result<Option<SpawnEvent>, FeedEnd>;

struct Daemon {
    incarnation: &'static str,
    live: Vec<(&'static str, u64)>,
    subscriptions: Vec<SpawnCursor>,
    feed: Option<mpsc::UnboundedSender<Item>>,
}

struct FakeDaemon(Mutex<Daemon>);

impl FakeDaemon {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Daemon {
            incarnation: "old",
            live: vec![("carried", 7), ("stopped", 9)],
            subscriptions: Vec::new(),
            feed: None,
        })))
    }

    fn send(&self, item: Item) {
        let daemon = self.0.lock().unwrap();
        let _ = daemon.feed.as_ref().expect("a stream is open").send(item);
    }

    /// The new daemon answers while it has taken over only the modules in `live`.
    async fn replace(&self, live: Vec<(&'static str, u64)>) {
        self.send(Err(FeedEnd::Failed("connection lost".into())));
        settle().await;
        let mut daemon = self.0.lock().unwrap();
        daemon.incarnation = "new";
        daemon.live = live;
        daemon.feed = None;
    }

    fn set_live(&self, live: Vec<(&'static str, u64)>) {
        self.0.lock().unwrap().live = live;
    }
}

#[async_trait]
impl SpawnSource for FakeDaemon {
    async fn snapshot(&self) -> Result<SpawnSnapshot, String> {
        let daemon = self.0.lock().unwrap();
        Ok(SpawnSnapshot {
            cursor: SpawnCursor {
                daemon_incarnation: daemon.incarnation.into(),
                seq: 3,
            },
            ring_bound: 16,
            live: daemon
                .live
                .iter()
                .map(|(module_id, spawn_generation)| LiveSpawn {
                    module_id: (*module_id).into(),
                    spawn_generation: *spawn_generation,
                    pid: 1,
                    spawned_at_ms: 0,
                })
                .collect(),
        })
    }

    async fn subscribe(&self, since: SpawnCursor) -> Result<Box<dyn SpawnFeed>, FeedEnd> {
        let mut daemon = self.0.lock().unwrap();
        daemon.subscriptions.push(since.clone());
        if since.daemon_incarnation != daemon.incarnation {
            return Err(FeedEnd::CursorRefused {
                code: subc_client_rs::SPAWN_CURSOR_INCARNATION_MISMATCH.into(),
            });
        }
        let (feed, items) = mpsc::unbounded_channel();
        daemon.feed = Some(feed);
        Ok(Box::new(FakeFeed(items)))
    }
}

struct FakeFeed(mpsc::UnboundedReceiver<Item>);

#[async_trait]
impl SpawnFeed for FakeFeed {
    async fn next(&mut self) -> Item {
        match self.0.recv().await {
            Some(item) => item,
            None => std::future::pending().await,
        }
    }
}

/// The census as the revoker would leave it: a revoked entry is gone.
struct FakeCensus {
    entries: Mutex<BTreeMap<String, u64>>,
    revoked: Mutex<Vec<(String, u64)>>,
}

impl FakeCensus {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new([("carried".into(), 7), ("stopped".into(), 9)].into()),
            revoked: Mutex::default(),
        })
    }

    fn revoked(&self) -> Vec<(String, u64)> {
        self.revoked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Census for FakeCensus {
    async fn entries(&self) -> Result<Vec<CensusEntry>, String> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(|(module_id, spawn_generation)| CensusEntry {
                module_id: module_id.clone(),
                spawn_generation: *spawn_generation,
            })
            .collect())
    }

    async fn revoke(&self, module_id: &str, fence: Fence) -> Result<RevokeOutcome, String> {
        let mut entries = self.entries.lock().unwrap();
        let Some(entry_generation) = entries.get(module_id).copied() else {
            return Ok(RevokeOutcome::NoEntry);
        };
        if !fence.admits(entry_generation) {
            return Ok(RevokeOutcome::Fenced { entry_generation });
        }
        entries.remove(module_id);
        self.revoked
            .lock()
            .unwrap()
            .push((module_id.into(), entry_generation));
        Ok(RevokeOutcome::Revoked { entry_generation })
    }
}

fn exited(incarnation: &str, module_id: &str, spawn_generation: u64) -> SpawnEvent {
    SpawnEvent {
        cursor: SpawnCursor {
            daemon_incarnation: incarnation.into(),
            seq: 4,
        },
        kind: SpawnEventKind::Exited,
        module_id: module_id.into(),
        spawn_generation,
        pid: 1,
        exit_code: Some(0),
        exit_signal: None,
    }
}

struct Rig {
    daemon: Arc<FakeDaemon>,
    census: Arc<FakeCensus>,
    upgrades: Arc<UpgradeWindow>,
    store: tempfile::TempDir,
}

impl Rig {
    async fn start() -> Self {
        let rig = Self {
            daemon: FakeDaemon::new(),
            census: FakeCensus::new(),
            upgrades: Arc::default(),
            store: tempfile::tempdir().unwrap(),
        };
        let consumer = SpawnConsumer::new(
            rig.daemon.clone(),
            rig.census.clone(),
            rig.store.path(),
            "ckbus".into(),
            Duration::from_secs(60),
            RETRY,
        )
        .with_upgrades(rig.upgrades.clone());
        tokio::spawn(consumer.run());
        settle().await;
        assert_eq!(rig.daemon.0.lock().unwrap().subscriptions.len(), 1);
        rig
    }

    fn cursor(&self) -> SpawnCursor {
        stored_cursor(self.store.path())
    }
}

fn stored_cursor(store: &Path) -> SpawnCursor {
    match CursorStore::new(store).read() {
        CursorRead::Present(cursor) => cursor,
        other => panic!("no spawn cursor: {other:?}"),
    }
}

/// Lets the consumer run everything that is due without moving the paused clock.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

async fn pass(time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        tokio::time::advance(Duration::from_secs(1).min(end - Instant::now())).await;
        settle().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_partial_snapshot_after_an_upgrade_revokes_nothing_until_the_window_closes() {
    let rig = Rig::start().await;
    assert_eq!(rig.cursor().daemon_incarnation, "old");
    rig.upgrades.announce(Instant::now() + RECONNECT);
    rig.daemon.replace(vec![]).await;

    // The old cursor is refused, and the consumer follows the new daemon's stream while
    // that daemon still lists nobody.
    pass(RECONNECT - Duration::from_secs(2)).await;
    assert_eq!(rig.census.revoked(), []);
    assert_eq!(rig.cursor().daemon_incarnation, "new");
    assert_eq!(
        rig.daemon.0.lock().unwrap().subscriptions.len(),
        3,
        "the first stream, the refused old cursor, and the new daemon's stream"
    );

    // The carried module appears with its own generation. The other never does.
    rig.daemon.set_live(vec![("carried", 7)]);
    pass(SETTLE_MARGIN).await;
    assert_eq!(rig.census.revoked(), []);
    pass(RETRY * 2).await;
    assert_eq!(rig.census.revoked(), [("stopped".to_string(), 9)]);
}

#[tokio::test(start_paused = true)]
async fn an_unannounced_new_daemon_is_judged_at_once() {
    let rig = Rig::start().await;
    rig.daemon.replace(vec![("carried", 7)]).await;
    pass(RETRY).await;
    assert_eq!(rig.census.revoked(), [("stopped".to_string(), 9)]);
}

#[tokio::test(start_paused = true)]
async fn an_exit_queued_by_the_replaced_daemon_does_not_revoke_the_new_process() {
    let rig = Rig::start().await;
    rig.upgrades.announce(Instant::now() + RECONNECT);
    // The new daemon's process has fetched its credential before ck-bus gets to the exit
    // of its predecessor.
    rig.census
        .entries
        .lock()
        .unwrap()
        .insert("stopped".into(), 1);
    rig.daemon.send(Ok(Some(exited("old", "stopped", 9))));
    settle().await;
    assert_eq!(rig.census.revoked(), []);

    rig.daemon
        .replace(vec![("carried", 7), ("stopped", 1)])
        .await;
    pass(RECONNECT + SETTLE_MARGIN + RETRY * 2).await;
    assert_eq!(rig.census.revoked(), []);
}

#[tokio::test(start_paused = true)]
async fn a_carried_module_that_exits_under_the_new_daemon_is_revoked_at_once() {
    let rig = Rig::start().await;
    rig.upgrades.announce(Instant::now() + RECONNECT);
    rig.daemon.replace(vec![("carried", 7)]).await;
    pass(RETRY * 2).await;
    assert!(rig.upgrades.is_open());
    rig.daemon.set_live(vec![]);
    rig.daemon.send(Ok(Some(exited("new", "carried", 7))));
    settle().await;
    assert_eq!(rig.census.revoked(), [("carried".to_string(), 7)]);
}

/// Most computers belong to no hub, so these modules have no hub entry in the census.
#[tokio::test(start_paused = true)]
async fn the_exit_of_a_hub_module_without_a_hub_entry_does_not_end_the_consumer() {
    let rig = Rig::start().await;
    assert!(cortexkit_bus_naming::federation::is_hub_module("cingulate"));
    rig.daemon.send(Ok(Some(exited("old", "cingulate", 3))));
    settle().await;
    rig.daemon.send(Ok(Some(exited("old", "stopped", 9))));
    settle().await;
    assert_eq!(rig.census.revoked(), [("stopped".to_string(), 9)]);
}
