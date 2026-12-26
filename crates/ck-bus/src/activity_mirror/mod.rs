//! The ledger is authoritative; bus outages only delay this at-least-once projection.

use crate::bootstrap::Ready;
use async_trait::async_trait;
use cortexkit_bus_naming::AccountNames;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use subc_client_rs::{ActivityCursor, ActivityEntry};
use tokio::sync::watch;

pub mod cursor;
pub mod feed;
pub mod source;
use cursor::{Checkpoints, CursorRead, CursorStore};
pub use feed::{Feed, FeedEnd, Source};

const PAGE_SIZE: u32 = 256;

#[async_trait]
pub trait Publisher: Send + Sync {
    /// Success means the broker stored the entry, not merely queued a socket write.
    async fn publish(&self, entry: &ActivityEntry) -> Result<(), String>;
}

pub trait Journal: Send + Sync {
    fn event(&self, name: &str, fields: Value);
}
struct StderrJournal;
impl Journal for StderrJournal {
    fn event(&self, name: &str, mut fields: Value) {
        fields["event"] = json!(name);
        eprintln!("{fields}");
    }
}

pub struct Mirror {
    source: Arc<dyn Source>,
    publisher: Arc<dyn Publisher>,
    cursors: Arc<dyn Checkpoints>,
    journal: Arc<dyn Journal>,
    retry: Duration,
    #[cfg(test)]
    completed_checkpoints: watch::Sender<Option<ActivityCursor>>,
}
impl Mirror {
    pub fn new(
        source: Arc<dyn Source>,
        publisher: Arc<dyn Publisher>,
        root: &Path,
        retry: Duration,
    ) -> Self {
        Self {
            source,
            publisher,
            cursors: Arc::new(CursorStore::new(root)),
            journal: Arc::new(StderrJournal),
            retry,
            #[cfg(test)]
            completed_checkpoints: watch::channel(None).0,
        }
    }
    /// Observe completed durable writes in tests without opening the cursor file
    /// while it may be replaced.
    #[cfg(test)]
    pub fn checkpoint_updates(&self) -> watch::Receiver<Option<ActivityCursor>> {
        self.completed_checkpoints.subscribe()
    }
    async fn checkpoint(&self, cursor: ActivityCursor) -> Result<(), String> {
        #[cfg(test)]
        let completed = cursor.clone();
        let store = self.cursors.clone();
        tokio::task::spawn_blocking(move || store.write(&cursor))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| format!("activity checkpoint: {err}"))?;
        #[cfg(test)]
        let _ = self.completed_checkpoints.send_replace(Some(completed));
        Ok(())
    }
    async fn load(&self) -> Result<ActivityCursor, String> {
        let store = self.cursors.clone();
        let saved = tokio::task::spawn_blocking(move || {
            store.remove_stale_tmp();
            store.read()
        })
        .await
        .map_err(|err| err.to_string())?;
        match saved {
            CursorRead::Present(cursor) => Ok(cursor),
            other => {
                if let CursorRead::Damaged(reason) = other {
                    self.journal.event("ckbus.activity.cursor_damaged", json!({"reason": reason, "path": self.cursors.path().display().to_string()}));
                }
                let head = self.source.query(None, 1).await?.head;
                // This baseline deliberately skips history on first installation or damage.
                self.checkpoint(head.clone()).await?;
                Ok(head)
            }
        }
    }
    async fn publish(&self, entry: &ActivityEntry) -> Result<(), String> {
        self.publisher.publish(entry).await?;
        self.checkpoint(ActivityCursor {
            daemon_incarnation: entry.daemon_incarnation.clone(),
            seq: entry.seq,
        })
        .await
    }
    async fn follow(&self, since: ActivityCursor) -> Result<(), FeedEnd> {
        let mut feed = self.source.subscribe(since).await?;
        while let Some(entry) = feed.next().await? {
            self.publish(&entry).await.map_err(FeedEnd::Failed)?;
        }
        Err(FeedEnd::Failed("activity feed ended".into()))
    }
    fn lost(&self, first: u64, last: u64) {
        if first <= last {
            self.journal.event("ckbus.activity.entries_lost", json!({"first_seq": first, "last_seq": last, "reason": "no longer retained by the ledger"}));
        }
    }
    /// Publishes what the ledger holds after `checkpoint`, and returns its head.
    ///
    /// Numbers normally rise throughout the ledger. An older daemon version that couldn't
    /// read the newest entries has given their numbers out again, though. Then the checkpoint's
    /// number doesn't tell which of two entries were published, so both are: one that comes
    /// twice does no harm, because consumers tell entries apart by incarnation and number.
    async fn recover(&self, checkpoint: ActivityCursor) -> Result<ActivityCursor, String> {
        let mut page = self.source.query(None, PAGE_SIZE).await?;
        let head = page.head.clone();
        // A daemon that gives numbers out again can have its head below the checkpoint.
        let floor = checkpoint.seq.min(head.seq);
        let mut entries = Vec::new();
        // Entries up to the checkpoint's number that may not have been published.
        let mut again = Vec::new();
        // The checkpoint is from before this daemon started, so none of its entries has been
        // published, whatever their numbers.
        let restarted = head.daemon_incarnation != checkpoint.daemon_incarnation;
        loop {
            if page.head.daemon_incarnation != head.daemon_incarnation {
                return Err("daemon restarted during activity recovery".into());
            }
            // All entries with one number come on the same page.
            let mut numbers = HashSet::new();
            let mut open: HashSet<u64> = page
                .entries
                .iter()
                .map(|entry| entry.seq)
                .filter(|seq| !numbers.insert(*seq))
                .collect();
            for entry in page.entries {
                let running = entry.daemon_incarnation == head.daemon_incarnation;
                if entry.seq > checkpoint.seq {
                    // The feed brings what was appended after the first page.
                    if !running || entry.seq <= head.seq {
                        entries.push(entry);
                    }
                    continue;
                }
                if running && restarted {
                    open.insert(entry.seq);
                }
                if open.contains(&entry.seq)
                    && entry.daemon_incarnation != checkpoint.daemon_incarnation
                {
                    again.push(entry);
                }
            }
            let done = numbers
                .iter()
                .min()
                .is_some_and(|lowest| *lowest <= floor && !open.contains(lowest));
            match page.cursor {
                Some(before) if !done => {
                    page = self.source.query(Some(before), PAGE_SIZE).await?;
                    if page.cursor.is_some_and(|next| next >= before) {
                        return Err("activity query continuation did not advance".into());
                    }
                }
                _ => break,
            }
        }
        let repeated = again.iter().map(|entry| entry.seq);
        if let (Some(first), Some(last)) = (repeated.clone().min(), repeated.max()) {
            self.journal.event("ckbus.activity.numbers_repeated", json!({"first_seq": first, "last_seq": last, "reason": "an older daemon version gave these numbers out again; publishing every entry with them"}));
        }
        entries.append(&mut again);
        // The running daemon's entries come last, also when their numbers are lower. Once
        // the checkpoint names this daemon, its feed resumes there without another recovery.
        entries.sort_by_key(|entry| {
            (
                entry.daemon_incarnation == head.daemon_incarnation,
                entry.seq,
            )
        });
        let mut next = checkpoint.seq.saturating_add(1);
        for entry in entries {
            if entry.seq > next {
                self.lost(next, entry.seq - 1);
            }
            self.publish(&entry).await?;
            next = next.max(entry.seq.saturating_add(1));
        }
        self.lost(next, head.seq);
        // Retained entries can name older incarnations. Only the query head is a
        // valid live cursor after recovery; also advance over logged pruning gaps.
        self.checkpoint(head.clone()).await?;
        Ok(head)
    }
    pub async fn run(self) {
        loop {
            let result = async {
                let mut since = self.load().await?;
                loop {
                    match self.follow(since.clone()).await {
                        Err(FeedEnd::CursorRefused | FeedEnd::Lagged) => {
                            // Read the last successful publish, not the original subscription.
                            since = self.recover(self.load().await?).await?;
                        }
                        Err(FeedEnd::Failed(error)) => return Err(error),
                        Ok(()) => return Ok(()),
                    }
                }
            }
            .await;
            if let Err(error) = result {
                self.journal
                    .event("ckbus.activity.deferred", json!({"error": error}));
            }
            tokio::time::sleep(self.retry).await;
            self.journal.event(
                "ckbus.activity.retrying",
                json!({"checkpoint": self.cursors.path().display().to_string()}),
            );
        }
    }
}

pub fn subject(account: &str) -> Result<String, String> {
    AccountNames::derive(account)
        .and_then(|names| names.event_subject("subc", "activity", 1))
        .map_err(|err| err.to_string())
}

pub struct BusPublisher {
    pub ready: watch::Receiver<Option<Arc<Ready>>>,
    pub timeout: Duration,
}
#[async_trait]
impl Publisher for BusPublisher {
    async fn publish(&self, entry: &ActivityEntry) -> Result<(), String> {
        let ready = self.ready.borrow().clone().ok_or("bus is not ready")?;
        let topic = subject(&ready.account.acct)?;
        let payload = serde_json::to_vec(entry).map_err(|err| err.to_string())?;
        tokio::time::timeout(
            self.timeout,
            ready.box_plane.publish_stored(&topic, payload),
        )
        .await
        .map_err(|_| "activity publish timed out".to_string())?
        .map_err(|err| err.to_string())
    }
}

pub fn wire(
    connection_file: PathBuf,
    root: &Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
    retry: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(connected_mirror(connection_file, root, ready, retry).run())
}

fn connected_mirror(
    connection_file: PathBuf,
    root: &Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
    retry: Duration,
) -> Mirror {
    Mirror::new(
        Arc::new(source::DaemonSource::new(connection_file)),
        Arc::new(BusPublisher {
            ready,
            timeout: retry,
        }),
        root,
        retry,
    )
}

#[cfg(test)]
pub fn wire_with_checkpoints(
    connection_file: PathBuf,
    root: &Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
    retry: Duration,
) -> (
    tokio::task::JoinHandle<()>,
    watch::Receiver<Option<ActivityCursor>>,
) {
    let mirror = connected_mirror(connection_file, root, ready, retry);
    let updates = mirror.checkpoint_updates();
    (tokio::spawn(mirror.run()), updates)
}

#[cfg(test)]
mod identity_tests;
#[cfg(test)]
pub(crate) mod tests;
