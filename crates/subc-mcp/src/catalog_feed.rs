//! One reader of the service's catalog, shared by every MCP session.
//!
//! The catalog holds every module's full manifest and is large, while a change
//! of it is rare. So a single task follows `catalog.watch`, which sends only
//! the catalog's generation, and fetches the catalog when that number has
//! moved. Every session gets the same fetched copy and filters it for itself.
//!
//! The task runs only while a session is subscribed.

use super::*;
use std::sync::Mutex as StdMutex;
use subc_control::{CatalogWatchRequest, CatalogWatchResponse};
use tokio::{runtime::Handle, task::AbortHandle};

/// Shortest time from the start of one fetch to the start of the next. The
/// first change after a quiet time is fetched at once. The changes that follow
/// it closely, as when all modules start together, share the next fetch.
const FETCH_SPACING: Duration = Duration::from_millis(500);
/// Pause between two fetches from a service without `catalog.watch`.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How long the catalog is polled before `catalog.watch` is tried again. A
/// refusal can be temporary, for example while settings need an approval.
const WATCH_RETRY: Duration = Duration::from_secs(60);
const RETRY_PAUSE_INITIAL: Duration = Duration::from_millis(500);
const RETRY_PAUSE_MAX: Duration = Duration::from_secs(10);

/// Identifies one state of the catalog, ordered from older to newer. A
/// restarted service counts its generations from the beginning again, so they
/// compare only within one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct CatalogVersion {
    pub(super) connection_token: u64,
    pub(super) generation: u64,
}

/// A pause that doubles with every failure in a row.
#[derive(Debug)]
pub(super) struct RetryPause(Duration);

impl RetryPause {
    pub(super) fn new() -> Self {
        Self(RETRY_PAUSE_INITIAL)
    }

    pub(super) fn next(&mut self) -> Duration {
        let pause = self.0;
        self.0 = (pause * 2).min(RETRY_PAUSE_MAX);
        pause
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }
}

/// The newest catalog the shared reader has fetched, and who wants it.
#[derive(Default)]
pub(super) struct CatalogFeed {
    latest: watch::Sender<Option<Arc<CatalogSnapshot>>>,
    readers: StdMutex<FeedReaders>,
}

#[derive(Default)]
struct FeedReaders {
    subscriptions: usize,
    task: Option<AbortHandle>,
}

impl CatalogFeed {
    fn readers(&self) -> std::sync::MutexGuard<'_, FeedReaders> {
        self.readers.lock().unwrap_or_else(|poisoned| {
            tracing::warn!(target: "catalog", "recovering from poisoned catalog feed lock");
            poisoned.into_inner()
        })
    }

    /// The newest catalog, while a session is subscribed and one was fetched.
    pub(super) fn latest(&self) -> Option<Arc<CatalogSnapshot>> {
        self.latest.borrow().clone()
    }

    fn publish(&self, catalog: Arc<CatalogSnapshot>) {
        self.latest.send_if_modified(|latest| {
            let newer = latest
                .as_ref()
                .is_none_or(|current| current.version < catalog.version);
            if newer {
                *latest = Some(catalog);
            }
            newer
        });
    }
}

/// A session's share in the catalog feed. The first one starts the reader and
/// dropping the last one stops it.
pub(super) struct CatalogSubscription {
    feed: Arc<CatalogFeed>,
    latest: watch::Receiver<Option<Arc<CatalogSnapshot>>>,
}

impl CatalogSubscription {
    /// The next catalog this session hasn't been given. The first call returns
    /// one that was fetched before the session subscribed, if there is one.
    pub(super) async fn changed(&mut self) -> Arc<CatalogSnapshot> {
        loop {
            if self.latest.changed().await.is_err() {
                // The feed lives as long as this subscription.
                std::future::pending::<()>().await;
            }
            if let Some(catalog) = self.latest.borrow_and_update().clone() {
                return catalog;
            }
        }
    }
}

impl Drop for CatalogSubscription {
    fn drop(&mut self) {
        let mut readers = self.feed.readers();
        readers.subscriptions -= 1;
        if readers.subscriptions == 0 {
            if let Some(task) = readers.task.take() {
                task.abort();
            }
            // Nobody keeps it current from here on.
            self.feed.latest.send_replace(None);
        }
    }
}

impl SubcClient {
    pub(super) fn subscribe_catalog(&self) -> CatalogSubscription {
        let feed = Arc::clone(&self.catalog_feed);
        let mut latest = feed.latest.subscribe();
        latest.mark_changed();
        let mut readers = feed.readers();
        readers.subscriptions += 1;
        if readers.task.as_ref().is_none_or(AbortHandle::is_finished) {
            readers.task = Some(tokio::spawn(read_catalog(self.clone())).abort_handle());
        }
        drop(readers);
        CatalogSubscription { feed, latest }
    }

    /// The current connection once it is open, however long that takes.
    pub(super) async fn open_connection(&self) -> Arc<SubcConnection> {
        let mut updates = self.current.subscribe();
        loop {
            let connection = Arc::clone(&updates.borrow_and_update());
            if !connection.is_closed() {
                return connection;
            }
            if updates.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

async fn read_catalog(subc: SubcClient) {
    let mut reader = CatalogReader {
        subc,
        known: None,
        next_fetch: time::Instant::now(),
    };
    let mut pause = RetryPause::new();
    let mut refused_by = None;
    loop {
        // While the service is away this waits for the relay's reconnect.
        let connection = reader.subc.open_connection().await;
        if reader
            .known
            .is_none_or(|known| known.connection_token != connection.connection_token)
        {
            reader.next_fetch = time::Instant::now();
        }
        let started = time::Instant::now();
        let ended = match CatalogWatch::open(&reader.subc, &connection).await {
            Ok((watch, generation)) => reader.follow(&connection, watch, generation).await,
            Err(WatchEnd::Refused(reason)) => {
                if refused_by.replace(connection.connection_token)
                    != Some(connection.connection_token)
                {
                    tracing::info!(target: "catalog", "the service doesn't offer catalog.watch, polling the catalog instead: {reason}");
                }
                reader.poll(&connection).await;
                continue;
            }
            Err(ended) => ended,
        };
        if connection.is_closed() {
            pause.reset();
            continue;
        }
        if started.elapsed() >= WATCH_RETRY {
            pause.reset();
        }
        let pause = pause.next();
        tracing::warn!(target: "catalog", "catalog.watch ended, opening it again in {pause:?}: {ended}");
        time::sleep(pause).await;
    }
}

struct CatalogReader {
    subc: SubcClient,
    /// The catalog last published.
    known: Option<CatalogVersion>,
    next_fetch: time::Instant,
}

impl CatalogReader {
    fn publish(&mut self, catalog: CatalogSnapshot) {
        if self.known.is_none_or(|known| known < catalog.version) {
            self.known = Some(catalog.version);
            self.subc.catalog_feed.publish(Arc::new(catalog));
        }
    }

    /// Fetches the catalog whenever `watch` reports a generation that is newer
    /// than the one published, until the watch ends. The watch is read all the
    /// time, also during a fetch, so its events never pile up.
    async fn follow(
        &mut self,
        connection: &SubcConnection,
        mut watch: CatalogWatch,
        mut generation: u64,
    ) -> WatchEnd {
        let mut retry = RetryPause::new();
        loop {
            let wanted = CatalogVersion {
                connection_token: connection.connection_token,
                generation,
            };
            let up_to_date = self.known.is_some_and(|known| known >= wanted);
            tokio::select! {
                biased;
                next = watch.next() => {
                    match next {
                        Ok(next) => generation = next,
                        Err(ended) => return ended,
                    }
                    continue;
                }
                () = time::sleep_until(self.next_fetch), if !up_to_date => {}
            }

            self.next_fetch = time::Instant::now() + FETCH_SPACING;
            let subc = self.subc.clone();
            let mut fetch = std::pin::pin!(catalog_list_on(&subc, connection));
            let fetched = loop {
                tokio::select! {
                    biased;
                    next = watch.next() => match next {
                        Ok(next) => generation = next,
                        Err(ended) => return ended,
                    },
                    fetched = &mut fetch => break fetched,
                }
            };
            match fetched {
                Ok(catalog) => {
                    retry.reset();
                    self.publish(catalog);
                }
                Err(error) => {
                    let pause = retry.next();
                    self.next_fetch = time::Instant::now() + pause;
                    tracing::warn!(target: "catalog", "failed to fetch the changed catalog, trying again in {pause:?}: {error}");
                }
            }
        }
    }

    /// Fetches the catalog at an interval, until the connection is replaced or
    /// `catalog.watch` is worth another try.
    async fn poll(&mut self, connection: &SubcConnection) {
        let retry_watch = time::Instant::now() + WATCH_RETRY;
        let mut replaced = self.subc.current.subscribe();
        let mut retry = RetryPause::new();
        while !connection.is_closed()
            && replaced.borrow_and_update().connection_token == connection.connection_token
            && time::Instant::now() < retry_watch
        {
            tokio::select! {
                _ = replaced.changed() => continue,
                () = time::sleep_until(self.next_fetch) => {}
            }
            let fetched = catalog_list_on(&self.subc, connection).await;
            let mut pause = POLL_INTERVAL;
            match fetched {
                Ok(catalog) => {
                    retry.reset();
                    self.publish(catalog);
                }
                Err(error) => {
                    pause = pause.max(retry.next());
                    tracing::warn!(target: "catalog", "catalog poll failed, trying again in {pause:?}: {error}");
                }
            }
            self.next_fetch = time::Instant::now() + pause;
        }
    }
}

/// Why a `catalog.watch` stream gives no more generations.
#[derive(Debug)]
enum WatchEnd {
    /// The connection ended, or the request never left this process.
    Lost(String),
    /// The service answered with something else than a generation, or not at all.
    Refused(String),
}

impl std::fmt::Display for WatchEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Lost(reason) | Self::Refused(reason)) = self;
        f.write_str(reason)
    }
}

/// An open `catalog.watch` stream. Dropping it cancels it at the service.
struct CatalogWatch {
    connection: Arc<SubcConnection>,
    corr: u64,
    replies: mpsc::Receiver<SubcReply>,
    ended: bool,
}

impl CatalogWatch {
    /// Opens the stream and waits for its first event, the current generation.
    async fn open(
        subc: &SubcClient,
        connection: &Arc<SubcConnection>,
    ) -> std::result::Result<(Self, u64), WatchEnd> {
        let not_sent = |error: BoxError| WatchEnd::Lost(error.to_string());
        let body = serde_json::to_vec(&CatalogWatchRequest::new())
            .map_err(|error| not_sent(error.into()))?;
        let corr = subc.next_corr().map_err(not_sent)?;
        let frame =
            build_frame(FrameType::Request, control_flags(), 0, 0, corr, body).map_err(not_sent)?;
        let deadline = time::Instant::now() + SUBC_RESPONSE_TIMEOUT;
        let (replies, slow_request) = connection
            .register_and_send(frame, None, deadline)
            .await
            .map_err(not_sent)?;
        let mut watch = Self {
            connection: Arc::clone(connection),
            corr,
            replies,
            ended: false,
        };
        let answer = time::timeout_at(deadline, watch.next()).await;
        drop(slow_request);
        let Ok(generation) = answer else {
            connection.probe();
            return Err(WatchEnd::Refused("no answer to catalog.watch".to_owned()));
        };
        Ok((watch, generation?))
    }

    async fn next(&mut self) -> std::result::Result<u64, WatchEnd> {
        let Some(reply) = self.replies.recv().await else {
            self.ended = true;
            return Err(WatchEnd::Lost("the reply queue closed".to_owned()));
        };
        if reply.header.ty == FrameType::StreamData {
            return serde_json::from_slice::<CatalogWatchResponse>(&reply.body)
                .map(|event| event.generation)
                .map_err(|error| {
                    WatchEnd::Refused(format!("unreadable catalog.watch event: {error}"))
                });
        }
        self.ended = true;
        if reply.gateway_outcome_unknown {
            return Err(WatchEnd::Lost("the subc connection closed".to_owned()));
        }
        Err(WatchEnd::Refused(match reply.header.ty {
            FrameType::Error => {
                error_response("subc refused catalog.watch", &reply.body).to_string()
            }
            ty => format!("subc answered catalog.watch with {ty:?}"),
        }))
    }
}

impl Drop for CatalogWatch {
    fn drop(&mut self) {
        if self.ended || self.connection.is_closed() {
            return;
        }
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let connection = Arc::clone(&self.connection);
        let corr = self.corr;
        runtime.spawn(async move {
            // The service doesn't answer a cancel, so the entry goes here.
            connection.pending.lock().await.remove(&(0, 0, corr));
            match build_frame(FrameType::Cancel, control_flags(), 0, 0, corr, Vec::new()) {
                Ok(frame) => {
                    connection.relay.queue_frame(frame);
                }
                Err(error) => {
                    tracing::error!(target: "catalog", "failed to cancel catalog.watch: {error}");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;
