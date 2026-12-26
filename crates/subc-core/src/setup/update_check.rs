use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::time;

use super::{
    components::upgrade_roster,
    model::{
        Component, PlatformObservation, ReleaseAvailability, UpgradeObserved, UpgradeState,
        UpgradeTarget,
    },
    release_index::{self, IndexRefusal, SignedIndex},
    update_cache::{CacheRead, CachedRelease, UpdateCache, UpdateMetadata},
};

pub const BARE_REFRESH_BUDGET: Duration = Duration::from_millis(800);
pub const TARGET_CHECK_BUDGET: Duration = Duration::from_secs(10);

/// How long `ck upgrade` waits for the one signed-index download that every
/// target's check reads. Callers hand that download `TARGET_CHECK_BUDGET` as
/// its own network deadline, and on Windows the download runs in
/// `powershell.exe`, where that deadline starts counting only once the
/// process has started. Hosted Windows runners have measured that start at 10 s, 22 s and
/// 67.4 s (recorded in `release_index.rs`,
/// `a_hanging_source_refuses_within_the_transport_deadline`), and that test
/// allows 120 s for it. This wait grants the same 120 s on top of the network
/// deadline. It is a backstop for a child that never finishes: the download's
/// own deadline normally ends a slow request first, which reports the index
/// as unreachable.
pub const INDEX_CHECK_BUDGET: Duration =
    Duration::from_secs(TARGET_CHECK_BUDGET.as_secs() + INDEX_TRANSPORT_START_ALLOWANCE_SECS);
const INDEX_TRANSPORT_START_ALLOWANCE_SECS: u64 = 120;

type SourceFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ReleaseEvidence, ReleaseSourceError>> + Send + 'a>>;
type PrepareFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// The release evidence needed to decide whether one managed artifact is current
/// and whether the signed index lists it for this host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseEvidence {
    /// Release version used to reject downgrades before comparing digests.
    pub version: String,
    pub sha256: Option<String>,
    /// Whether the inventory version is on the release's version scale. For
    /// binaries that report their own crate version, show only the release
    /// being installed rather than a transition between unrelated versions.
    pub reports_release_version: bool,
}

/// State read from one inventory-owned binary. Currency compares
/// `archive_sha256` (the zip the binary was extracted from) to the index asset
/// digest. `sha256` is the extracted binary — a different file — and is not a
/// currency input. Release versions additionally prevent downgrades.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstalledBinary {
    pub version: String,
    pub sha256: Option<String>,
    pub archive_sha256: Option<String>,
}

pub trait ReleaseSource: Send + Sync {
    /// Does the work every target's `fetch` shares, such as downloading the
    /// release index, so that an explicit check can wait for it under its own
    /// bound instead of charging it to whichever target is checked first.
    /// Failures are kept for `fetch` to report; this only finishes the work.
    fn prepare(&self) -> PrepareFuture<'_> {
        Box::pin(async {})
    }

    fn fetch<'a>(&'a self, target: UpgradeTarget) -> SourceFuture<'a>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleaseSourceError {
    Offline(String),
    InvalidResponse(String),
    IndexStale {
        url: String,
    },
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    KeyList(IndexRefusal),
}

impl fmt::Display for ReleaseSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline(reason) => write!(formatter, "release source unavailable: {reason}"),
            Self::InvalidResponse(reason) => {
                write!(formatter, "invalid release response: {reason}")
            }
            Self::IndexStale { url } => write!(formatter, "updates: index stale ({url})"),
            #[cfg(all(feature = "key-list", feature = "test-support"))]
            Self::KeyList(refusal) => fmt::Display::fmt(refusal, formatter),
        }
    }
}

impl Error for ReleaseSourceError {}

/// The explicit `upgrade --check` error surface. The expiry variant is separate
/// so callers can report exactly which release target consumed its full budget.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateCheckError {
    ExpiredTarget {
        target: UpgradeTarget,
    },
    Source {
        target: UpgradeTarget,
        source: ReleaseSourceError,
    },
    CacheWrite(String),
    IndexStale {
        url: String,
    },
    IndexUnreachable {
        reason: String,
    },
    #[cfg(all(feature = "key-list", feature = "test-support"))]
    KeyList(IndexRefusal),
}

impl fmt::Display for UpdateCheckError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExpiredTarget { target } => write!(
                formatter,
                "update check for {target} expired after {} seconds",
                TARGET_CHECK_BUDGET.as_secs()
            ),
            Self::Source { target, source } => {
                write!(formatter, "update check for {target} failed: {source}")
            }
            Self::CacheWrite(reason) => {
                write!(formatter, "could not save update metadata: {reason}")
            }
            Self::IndexStale { .. } => formatter.write_str("updates: index stale"),
            Self::IndexUnreachable { reason } => {
                write!(formatter, "updates: not checked ({reason})")
            }
            #[cfg(all(feature = "key-list", feature = "test-support"))]
            Self::KeyList(refusal) => fmt::Display::fmt(refusal, formatter),
        }
    }
}

impl Error for UpdateCheckError {}

type IndexObservation = Result<(SignedIndex, bool), IndexRefusal>;

/// Resolves installed-vs-available from one fetched signed index. Construction
/// does not touch the network; the first `fetch` downloads the document once
/// and every later target reads the cache.
pub struct IndexReleaseSource {
    url: String,
    /// The transport's own bound, so the fetch child dies with the budget
    /// instead of surviving a caller that stopped waiting.
    deadline: Duration,
    report_now_ms: Option<u64>,
    cached: std::sync::Mutex<Option<IndexObservation>>,
    /// When the list came from an earlier check instead of the network, the
    /// time of that check.
    checked_at_ms: Option<u64>,
}

impl IndexReleaseSource {
    /// `deadline` is the budget of the command that will drive this source:
    /// `BARE_REFRESH_BUDGET` for the dashboard, `TARGET_CHECK_BUDGET` for
    /// `ck upgrade --check`.
    pub fn from_environment(deadline: Duration) -> Self {
        Self {
            url: release_index::index_url(),
            deadline,
            report_now_ms: None,
            cached: std::sync::Mutex::new(None),
            checked_at_ms: None,
        }
    }

    /// The list of the last check while that is fresh, and a new one otherwise,
    /// for the review of an update in the install at `install`.
    #[doc(hidden)]
    pub fn for_review(cache: &UpdateCache, install: &std::path::Path) -> Self {
        let now_ms = super::upgrade_backup::now_ms();
        let source = Self::from_environment(TARGET_CHECK_BUDGET);
        match super::release_list_cache::read(cache, install, now_ms) {
            Some((index, checked_at_ms)) => Self {
                cached: std::sync::Mutex::new(Some(Ok((index, false)))),
                checked_at_ms: Some(checked_at_ms),
                ..source
            },
            None => source,
        }
    }

    /// When the list was read, for a list that is there by now. A new one is
    /// kept for the next review.
    #[doc(hidden)]
    pub fn checked_at_ms(&self, cache: &UpdateCache) -> u64 {
        self.checked_at_ms.unwrap_or_else(|| {
            let now_ms = super::upgrade_backup::now_ms();
            if let Some(Ok(index)) = self.peek_index() {
                super::release_list_cache::write(cache, &index, now_ms);
            }
            now_ms
        })
    }

    pub(super) fn for_report(now_ms: u64) -> Self {
        Self {
            report_now_ms: Some(now_ms),
            ..Self::from_environment(TARGET_CHECK_BUDGET)
        }
    }

    #[cfg(all(feature = "key-list", feature = "test-support"))]
    pub fn for_status(deadline: Duration) -> Self {
        Self {
            report_now_ms: Some(super::upgrade_backup::now_ms()),
            ..Self::from_environment(deadline)
        }
    }

    #[cfg(all(feature = "key-list", feature = "test-support"))]
    pub fn key_list_refresh_failed(&self) -> bool {
        matches!(
            &*self.cached.lock().unwrap(),
            Some(Ok((_, true)) | Err(IndexRefusal::KeyListRefreshFailed))
        )
    }

    #[cfg(test)]
    pub fn from_index(index: release_index::ReleaseIndex) -> Self {
        Self {
            url: String::new(),
            deadline: Duration::ZERO,
            report_now_ms: None,
            cached: std::sync::Mutex::new(Some(Ok((SignedIndex::unsigned_fixture(index), false)))),
            checked_at_ms: None,
        }
    }

    pub fn cloned_index(&self) -> Result<SignedIndex, IndexRefusal> {
        self.cached
            .lock()
            .unwrap()
            .get_or_insert_with(|| {
                #[cfg(all(feature = "key-list", feature = "test-support"))]
                if let Some(now) = self.report_now_ms {
                    return release_index::fetch_index_for_report(&self.url, self.deadline, now);
                }
                release_index::fetch_index(&self.url, self.deadline).map(|index| (index, false))
            })
            .clone()
            .map(|(index, _)| index)
    }

    /// Reads the typed result without fetching, including after a timed-out check.
    pub(super) fn peek_index(&self) -> Option<Result<SignedIndex, IndexRefusal>> {
        self.cached
            .lock()
            .unwrap()
            .clone()
            .map(|result| result.map(|(index, _)| index))
    }
}

impl IndexReleaseSource {
    /// Downloads the index unless an earlier call already did, keeping the
    /// result (success or refusal) for every later reader.
    async fn ensure_index(&self) {
        if self.cached.lock().unwrap().is_some() {
            return;
        }
        let url = self.url.clone();
        let deadline = self.deadline;
        let result = if let Some(now_ms) = self.report_now_ms {
            tokio::task::spawn_blocking(move || {
                release_index::fetch_index_for_report(&url, deadline, now_ms)
            })
        } else {
            tokio::task::spawn_blocking(move || {
                release_index::fetch_index(&url, deadline).map(|index| (index, false))
            })
        }
        .await
        .unwrap_or_else(|error| {
            Err(IndexRefusal::Unreachable {
                url: self.url.clone(),
                reason: error.to_string(),
            })
        });
        self.cached.lock().unwrap().get_or_insert(result);
    }
}

impl ReleaseSource for IndexReleaseSource {
    fn prepare(&self) -> PrepareFuture<'_> {
        Box::pin(self.ensure_index())
    }

    fn fetch<'a>(&'a self, target: UpgradeTarget) -> SourceFuture<'a> {
        Box::pin(async move {
            self.ensure_index().await;
            let cached = self.cached.lock().unwrap();
            let result = cached
                .as_ref()
                .expect("ensure_index leaves the index result cached");
            evidence_from_index(result.as_ref().map(|(index, _)| index), target)
        })
    }
}

fn evidence_from_index(
    result: Result<&SignedIndex, &IndexRefusal>,
    target: UpgradeTarget,
) -> Result<ReleaseEvidence, ReleaseSourceError> {
    match result {
        Err(IndexRefusal::Unreachable { url, reason }) => {
            Err(ReleaseSourceError::Offline(format!("{url}: {reason}")))
        }
        Err(IndexRefusal::Stale { url, .. }) => {
            Err(ReleaseSourceError::IndexStale { url: url.clone() })
        }
        #[cfg(all(feature = "key-list", feature = "test-support"))]
        Err(
            refusal @ (IndexRefusal::KeyListRefreshFailed | IndexRefusal::SigningKeyUnrecognized),
        ) => Err(ReleaseSourceError::KeyList(refusal.clone())),
        Err(other) => Err(ReleaseSourceError::InvalidResponse(other.to_string())),
        Ok(index) => {
            let (component, binary) = upgrade_target_index_path(target);
            let Some(entry) = index.components.get(component) else {
                return Ok(ReleaseEvidence {
                    version: String::new(),
                    sha256: None,
                    reports_release_version: true,
                });
            };
            let version = entry
                .version
                .clone()
                .unwrap_or_else(|| entry.release.clone());
            let asset = match PlatformObservation::current() {
                PlatformObservation::Supported(platform) => entry
                    .assets
                    .get(platform.label())
                    .and_then(|binaries| binaries.get(binary)),
                PlatformObservation::Unsupported(_) => None,
            };
            Ok(ReleaseEvidence {
                version,
                sha256: asset.map(|asset| asset.sha256.clone()),
                // Desktop records the index version, and ck-menu always
                // reports the Core release version rather than its crate version.
                reports_release_version: target.component
                    == super::model::Component::AlfonsoDesktop
                    || target.binary == super::components::MENU_BINARY
                    || asset.is_none_or(|asset| asset.reports.is_some()),
            })
        }
    }
}

#[cfg(test)]
#[test]
fn train_release_metadata_names_the_release_tag() {
    let index: release_index::ReleaseIndex = serde_json::from_value(serde_json::json!({
        "schema":1, "channel":"alpha", "generated_at_ms":0,
        "components":{"mc":{"release":"ck-mc-deadbeef", "version":null}}
    }))
    .unwrap();
    // Built directly rather than taken from `upgrade_roster`: ck-mc has no
    // Windows binary, so the roster is empty there and this release-tag rule
    // would go untested on that platform.
    let target = super::model::UpgradeTarget {
        component: super::model::Component::Mc,
        binary: "ck-mc",
        module_id: super::components::supervised_module_id("ck-mc"),
    };
    assert_eq!(
        evidence_from_index(Ok(&SignedIndex::unsigned_fixture(index)), target)
            .unwrap()
            .version,
        "ck-mc-deadbeef"
    );
}

pub(super) fn upgrade_target_index_path(target: UpgradeTarget) -> (&'static str, &'static str) {
    (
        super::local_mcp::release_component(target.component, target.binary).label(),
        target.label(),
    )
}

/// The state shown by bare `ck`. A failed refresh deliberately does not turn a
/// stale observation into an update claim, even if that stale cache contained a
/// newer version before the release source became unavailable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DashboardDelta {
    pub target: UpgradeTarget,
    pub from: String,
    pub to: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DashboardUpdate {
    Current {
        cache_age: Duration,
    },
    Available {
        updates: Vec<DashboardDelta>,
        cache_age: Duration,
    },
    NotChecked {
        cache_age: Option<Duration>,
    },
    IndexStale,
}

impl DashboardUpdate {
    pub fn render(&self) -> String {
        match self {
            Self::Current { cache_age } => {
                format!(
                    "updates: current (cache {} old)",
                    format_cache_age(*cache_age)
                )
            }
            Self::Available { updates, cache_age } => {
                let updates = updates
                    .iter()
                    .map(|update| match &update.reason {
                        Some(reason) => format!("{} {reason}", update.target),
                        None => super::model::version_transition(
                            &update.target.to_string(),
                            &update.from,
                            &update.to,
                        ),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "updates: {updates} (cache {} old)",
                    format_cache_age(*cache_age)
                )
            }
            Self::NotChecked {
                cache_age: Some(cache_age),
            } => format!(
                "updates: not checked (cache {} old)",
                format_cache_age(*cache_age)
            ),
            Self::NotChecked { cache_age: None } => {
                "updates: not checked (cache unavailable)".to_string()
            }
            Self::IndexStale => "updates: index stale".to_string(),
        }
    }
}

/// Preserves a cached age in the fallback rendered when the release client
/// cannot even be constructed before a bare dashboard refresh begins.
pub fn not_checked_from_cache(cache: &UpdateCache) -> DashboardUpdate {
    let now_unix_secs = unix_now_secs();
    let cache_age = match cache.load() {
        CacheRead::Present(metadata) => metadata.age_at(now_unix_secs),
        CacheRead::Absent | CacheRead::Malformed | CacheRead::Unreadable(_) => None,
    };
    DashboardUpdate::NotChecked { cache_age }
}

/// Reads fresh metadata without a request; otherwise attempts one complete
/// refresh within `budget`, which is [`BARE_REFRESH_BUDGET`] for shipped bare
/// `ck`. Any failure returns normally with the stale `not checked` form rather
/// than blocking dashboard completion.
pub async fn dashboard_update<S: ReleaseSource>(
    cache: &UpdateCache,
    source: &S,
    installed: &BTreeMap<String, InstalledBinary>,
    budget: Duration,
) -> DashboardUpdate {
    dashboard_update_at(cache, source, installed, unix_now_secs(), budget).await
}

pub async fn dashboard_update_at<S: ReleaseSource>(
    cache: &UpdateCache,
    source: &S,
    installed: &BTreeMap<String, InstalledBinary>,
    now_unix_secs: u64,
    budget: Duration,
) -> DashboardUpdate {
    let cached = match cache.load() {
        CacheRead::Present(metadata) => Some(metadata),
        CacheRead::Absent | CacheRead::Malformed | CacheRead::Unreadable(_) => None,
    };
    if let Some(metadata) = &cached {
        // An explicit check may have cached only the then-installed roster.
        // Freshness alone cannot establish currency for a later installation:
        // an older release also means this cache predates an installed build.
        if metadata.is_fresh_at(now_unix_secs)
            && roster_for_installed(installed)
                .iter()
                .all(|target| metadata.targets.contains_key(target.label()))
            && roster_for_installed(installed)
                .iter()
                .all(|&target| release_can_replace(target, metadata, installed))
        {
            return dashboard_state(metadata, installed, now_unix_secs);
        }
    }

    let refresh_roster = upgrade_roster(Component::ALL);
    let refreshed =
        time::timeout(budget, refresh_all(source, &refresh_roster, now_unix_secs)).await;
    match refreshed {
        Ok(Ok(metadata)) => {
            if cache.write(&metadata).is_err() {
                DashboardUpdate::NotChecked {
                    cache_age: cached.and_then(|metadata| metadata.age_at(now_unix_secs)),
                }
            } else {
                dashboard_state(&metadata, installed, now_unix_secs)
            }
        }
        Ok(Err(ReleaseSourceError::IndexStale { .. })) => DashboardUpdate::IndexStale,
        _ => DashboardUpdate::NotChecked {
            cache_age: cached.and_then(|metadata| metadata.age_at(now_unix_secs)),
        },
    }
}

/// Waits for the shared release index under `INDEX_CHECK_BUDGET`, then checks
/// each installed roster target under its own ten-second deadline.
/// This is called by `ck upgrade`, including `--check`; bare `ck` uses the shared 800 ms
/// deadline above and never acquires a per-target wait.
pub async fn check_update_metadata<S: ReleaseSource>(
    cache: &UpdateCache,
    source: &S,
    roster: &[UpgradeTarget],
) -> Result<UpdateMetadata, UpdateCheckError> {
    let metadata = collect_update_metadata(source, roster, unix_now_secs()).await?;
    cache
        .write(&metadata)
        .map_err(UpdateCheckError::CacheWrite)?;
    Ok(metadata)
}

/// A report needs the live observation even when the dashboard cache is unwritable.
pub(super) async fn check_report_metadata(
    cache: &UpdateCache,
    source: &IndexReleaseSource,
    roster: &[UpgradeTarget],
    now_ms: u64,
) -> Result<UpdateMetadata, UpdateCheckError> {
    let metadata = collect_update_metadata(source, roster, now_ms / 1000).await?;
    if !roster.is_empty() {
        let _ = cache.write(&metadata);
    }
    Ok(metadata)
}

async fn collect_update_metadata<S: ReleaseSource>(
    source: &S,
    roster: &[UpgradeTarget],
    now_unix_secs: u64,
) -> Result<UpdateMetadata, UpdateCheckError> {
    let mut targets = BTreeMap::new();
    // The shared work (the signed-index download) gets its own bound. Inside
    // the per-target loop it would be charged to the first target, whose
    // ten-second budget it can outgrow on a cold Windows host.
    if !roster.is_empty()
        && time::timeout(INDEX_CHECK_BUDGET, source.prepare())
            .await
            .is_err()
    {
        return Err(UpdateCheckError::IndexUnreachable {
            reason: format!(
                "the release index did not arrive within {} seconds",
                INDEX_CHECK_BUDGET.as_secs()
            ),
        });
    }
    for &target in roster {
        let evidence = match time::timeout(TARGET_CHECK_BUDGET, source.fetch(target)).await {
            Ok(Ok(evidence)) => evidence,
            Ok(Err(ReleaseSourceError::IndexStale { url })) => {
                return Err(UpdateCheckError::IndexStale { url })
            }
            Ok(Err(ReleaseSourceError::Offline(reason))) => {
                return Err(UpdateCheckError::IndexUnreachable { reason })
            }
            #[cfg(all(feature = "key-list", feature = "test-support"))]
            Ok(Err(ReleaseSourceError::KeyList(refusal))) => {
                return Err(UpdateCheckError::KeyList(refusal))
            }
            Ok(Err(source)) => return Err(UpdateCheckError::Source { target, source }),
            Err(_) => return Err(UpdateCheckError::ExpiredTarget { target }),
        };
        targets.insert(
            target.label().to_string(),
            CachedRelease {
                version: evidence.version,
                sha256: evidence.sha256,
                reports_release_version: evidence.reports_release_version,
            },
        );
    }
    Ok(UpdateMetadata {
        format_version: super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
        checked_at_unix_secs: now_unix_secs,
        targets,
    })
}

#[cfg(test)]
fn observed_without_first_placements(
    metadata: &UpdateMetadata,
    installed: &BTreeMap<String, InstalledBinary>,
) -> UpgradeObserved {
    observed_from_metadata(metadata, installed, &BTreeSet::new())
}

/// Applies host-specific release digests to the explicit upgrade planner state.
/// Release versions reject downgrades; archive digests decide whether an eligible
/// release needs a replacement, including repairs of the same release.
pub(super) fn observed_from_metadata(
    metadata: &UpdateMetadata,
    installed: &BTreeMap<String, InstalledBinary>,
    first_placements: &BTreeSet<UpgradeTarget>,
) -> UpgradeObserved {
    let roster = upgrade_roster(Component::ALL)
        .into_iter()
        .filter(|target| {
            installed.contains_key(target.label())
                || (first_placements.contains(target)
                    && metadata
                        .targets
                        .get(target.label())
                        .is_some_and(|release| release.sha256.is_some())
                    && release_can_replace(*target, metadata, installed))
        })
        .collect();
    let mut observed = UpgradeObserved::for_roster(roster);
    let platform = observed.platform.clone();
    for target in observed.roster.clone() {
        let Some(release) = metadata.targets.get(target.label()) else {
            continue;
        };
        if !release_can_replace(target, metadata, installed) {
            continue;
        }
        let Some(release_digest) = release.sha256.as_deref() else {
            if target.is_local_mcp() {
                // A CortexKit release without these programs changes nothing.
                continue;
            }
            if super::components::is_optional_companion(target.component, target.binary) {
                observed
                    .releases
                    .insert(target.label().into(), ReleaseAvailability::NotRequired);
                if installed.get(target.label()).is_some_and(|installed| {
                    installed.archive_sha256.is_some() || !installed.version.is_empty()
                }) {
                    observed.targets.insert(
                        target.label().into(),
                        UpgradeState::UpdateAvailable {
                            from: String::new(),
                            to: release.version.clone(),
                            reason: Some(
                                "release no longer lists this optional companion; removing it with its module"
                                    .into(),
                            ),
                        },
                    );
                }
                continue;
            }
            if let Some(expected_asset) = expected_asset_name(target, &platform) {
                observed.releases.insert(
                    target.label().to_string(),
                    ReleaseAvailability::Incomplete {
                        missing_asset: expected_asset,
                    },
                );
            }
            continue;
        };
        let Some(installed) = installed.get(target.label()) else {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::FirstPlacement {
                    to: release.version.clone(),
                },
            );
            continue;
        };
        let (needs_replacement, reason) = match installed.archive_sha256.as_deref() {
            Some(digest) if digest == release_digest => (false, None),
            Some(_) => (true, None),
            None if target.is_local_mcp() && installed.version.is_empty() => {
                (true, Some("adds local MCP servers".to_string()))
            }
            None => (
                true,
                Some("no recorded digest; replacing to establish one".to_string()),
            ),
        };
        if needs_replacement {
            // A binary that prints its own crate version cannot be placed on
            // the release axis: "0.1.0 → 0.17.34" would compare two numbering
            // schemes. Leave `from` empty and the renderers name the release
            // it moves to without an arrow.
            let from = if release.reports_release_version {
                installed.version.clone()
            } else {
                String::new()
            };
            observed.targets.insert(
                target.label().to_string(),
                UpgradeState::UpdateAvailable {
                    from,
                    to: release.version.clone(),
                    reason,
                },
            );
        }
    }
    observed
}

async fn refresh_all<S: ReleaseSource>(
    source: &S,
    roster: &[UpgradeTarget],
    now_unix_secs: u64,
) -> Result<UpdateMetadata, ReleaseSourceError> {
    let mut targets = BTreeMap::new();
    for &target in roster {
        let evidence = source.fetch(target).await?;
        targets.insert(
            target.label().to_string(),
            CachedRelease {
                version: evidence.version,
                sha256: evidence.sha256,
                reports_release_version: evidence.reports_release_version,
            },
        );
    }
    Ok(UpdateMetadata {
        format_version: super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
        checked_at_unix_secs: now_unix_secs,
        targets,
    })
}

fn dashboard_state(
    metadata: &UpdateMetadata,
    installed: &BTreeMap<String, InstalledBinary>,
    now_unix_secs: u64,
) -> DashboardUpdate {
    let updates = roster_for_installed(installed)
        .into_iter()
        .filter_map(|target| {
            let release = metadata.targets.get(target.label())?;
            if !release_can_replace(target, metadata, installed) {
                return None;
            }
            let installed = installed.get(target.label())?;
            let release_digest = release.sha256.as_deref()?;
            let from = if release.reports_release_version {
                installed.version.clone()
            } else {
                String::new()
            };
            match installed.archive_sha256.as_deref() {
                Some(digest) if digest == release_digest => None,
                Some(_) => Some(DashboardDelta {
                    target,
                    from: from.clone(),
                    to: release.version.clone(),
                    reason: None,
                }),
                None => Some(DashboardDelta {
                    target,
                    from,
                    to: release.version.clone(),
                    reason: Some("no recorded digest; run ck upgrade to establish one".to_string()),
                }),
            }
        })
        .collect::<Vec<_>>();
    // Only a check that is fresh or was just made gets here, so it has an age.
    let cache_age = metadata.age_at(now_unix_secs).unwrap_or_default();
    if updates.is_empty() {
        DashboardUpdate::Current { cache_age }
    } else {
        DashboardUpdate::Available { updates, cache_age }
    }
}

/// A component's release-reporting siblings establish its installed release
/// floor. This also protects binaries that print an unrelated crate version
/// (for example ck-subc-mcp) from moving back to an older component release.
fn release_can_replace(
    target: UpgradeTarget,
    metadata: &UpdateMetadata,
    installed: &BTreeMap<String, InstalledBinary>,
) -> bool {
    let Some(release) = metadata
        .targets
        .get(target.label())
        .and_then(|release| semver::Version::parse(&release.version).ok())
    else {
        return true;
    };
    roster_for_installed(installed)
        .into_iter()
        .filter(|sibling| {
            upgrade_target_index_path(*sibling).0 == upgrade_target_index_path(target).0
        })
        .filter(|sibling| {
            metadata
                .targets
                .get(sibling.label())
                .is_some_and(|release| release.reports_release_version)
        })
        .filter_map(|sibling| semver::Version::parse(&installed[sibling.label()].version).ok())
        .all(|installed| release.cmp_precedence(&installed).is_ge())
}

fn roster_for_installed(installed: &BTreeMap<String, InstalledBinary>) -> Vec<UpgradeTarget> {
    upgrade_roster(Component::ALL)
        .into_iter()
        .filter(|target| installed.contains_key(target.label()))
        .collect()
}

fn expected_asset_name(target: UpgradeTarget, platform: &PlatformObservation) -> Option<String> {
    let PlatformObservation::Supported(platform) = platform else {
        return None;
    };
    Some(format!("{}-{}.zip", target.label(), platform.label()))
}

fn format_cache_age(age: Duration) -> String {
    let seconds = age.as_secs();
    if seconds >= 24 * 60 * 60 {
        format!("{}d", seconds / (24 * 60 * 60))
    } else if seconds >= 60 * 60 {
        format!("{}h", seconds / (60 * 60))
    } else if seconds >= 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}s", seconds)
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future,
        sync::{Arc, Mutex},
    };

    use super::*;
    use cortexkit_test_support::ScratchDir;

    // A build that reads the signing key list would refresh it here from the real
    // address and write it into the data folder of whoever runs the tests.
    #[cfg(not(feature = "key-list"))]
    #[test]
    fn cloned_index_caches_the_first_fetch_even_without_a_target_check() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/index.json", server.local_addr().unwrap());
        let once = std::thread::spawn(move || {
            let (mut client, _) = server.accept().unwrap();
            let _ = client.read(&mut [0; 4096]).unwrap();
            client
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
        });
        let source = IndexReleaseSource {
            url,
            deadline: Duration::from_secs(10),
            report_now_ms: None,
            checked_at_ms: None,
            cached: Mutex::new(None),
        };
        let refusal = source.cloned_index().unwrap_err();
        assert!(matches!(refusal, IndexRefusal::SignatureInvalid { .. }));
        once.join().unwrap();
        assert_eq!(source.cloned_index().unwrap_err(), refusal);
    }

    fn upgrade_target(binary: &str) -> UpgradeTarget {
        upgrade_roster(Component::ALL)
            .into_iter()
            .find(|target| target.label() == binary)
            .unwrap_or_else(|| panic!("missing upgrade target {binary}"))
    }

    #[derive(Clone)]
    struct StaticSource {
        results: Arc<Vec<(UpgradeTarget, Result<ReleaseEvidence, ReleaseSourceError>)>>,
        calls: Arc<Mutex<Vec<UpgradeTarget>>>,
    }

    impl StaticSource {
        fn successful(version: &str) -> Self {
            let results = upgrade_roster(Component::ALL)
                .into_iter()
                .map(|target| {
                    (
                        target,
                        Ok(ReleaseEvidence {
                            version: version.to_string(),
                            sha256: Some(digest(target, version)),
                            reports_release_version: true,
                        }),
                    )
                })
                .collect();
            Self {
                results: Arc::new(results),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn failing(error: ReleaseSourceError) -> Self {
            let results = upgrade_roster(Component::ALL)
                .into_iter()
                .map(|target| (target, Err(error.clone())))
                .collect();
            Self {
                results: Arc::new(results),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<UpgradeTarget> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ReleaseSource for StaticSource {
        fn fetch<'a>(&'a self, target: UpgradeTarget) -> SourceFuture<'a> {
            self.calls.lock().unwrap().push(target);
            let result = self
                .results
                .iter()
                .find(|(candidate, _)| *candidate == target)
                .map(|(_, result)| result.clone())
                .unwrap_or_else(|| {
                    Err(ReleaseSourceError::InvalidResponse(
                        "missing target".to_string(),
                    ))
                });
            Box::pin(async move { result })
        }
    }

    struct HangingSource {
        immediate_before: UpgradeTarget,
    }

    impl ReleaseSource for HangingSource {
        fn fetch<'a>(&'a self, target: UpgradeTarget) -> SourceFuture<'a> {
            if target == self.immediate_before {
                Box::pin(async move {
                    Ok(ReleaseEvidence {
                        version: "0.12.0".to_string(),
                        sha256: Some(digest(target, "0.12.0")),
                        reports_release_version: true,
                    })
                })
            } else {
                Box::pin(future::pending())
            }
        }
    }

    fn digest(target: UpgradeTarget, version: &str) -> String {
        let seed = format!("{}-{version}", target.label());
        format!("{seed:0<64}")
    }

    fn metadata(checked_at_unix_secs: u64, version: &str) -> UpdateMetadata {
        UpdateMetadata {
            format_version: super::super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
            checked_at_unix_secs,
            targets: upgrade_roster(Component::ALL)
                .into_iter()
                .map(|target| {
                    (
                        target.label().to_string(),
                        CachedRelease {
                            version: version.to_string(),
                            sha256: Some(digest(target, version)),
                            reports_release_version: true,
                        },
                    )
                })
                .collect(),
        }
    }

    fn cache(name: &str) -> (ScratchDir, UpdateCache) {
        let dir = ScratchDir::new(name);
        let cache = UpdateCache::new(dir.path().join("update-metadata.json"));
        (dir, cache)
    }

    fn installed(version: &str) -> BTreeMap<String, InstalledBinary> {
        upgrade_roster(Component::ALL)
            .into_iter()
            .map(|target| {
                (
                    target.label().to_string(),
                    InstalledBinary {
                        version: version.to_string(),
                        sha256: Some(format!("binary-{}", digest(target, version))),
                        archive_sha256: Some(digest(target, version)),
                    },
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn a_fresh_cache_without_a_newly_installed_target_is_refreshed() {
        let (_dir, cache) = cache("partial-roster");
        let mut partial = metadata(10_000, "0.12.0");
        partial.targets.remove("ck-aft");
        cache.write(&partial).unwrap();
        let source = StaticSource::successful("0.13.0");
        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            10_030,
            Duration::from_millis(100),
        )
        .await;
        assert!(
            matches!(update, DashboardUpdate::Available { ref updates, .. } if updates.iter().any(|delta| delta.target.label() == "ck-aft")),
            "{update:?}"
        );
        assert!(!source.calls().is_empty());
        cache.write(&partial).unwrap();
        let offline = StaticSource::failing(ReleaseSourceError::Offline("offline".into()));
        let update = dashboard_update_at(
            &cache,
            &offline,
            &installed("0.12.0"),
            10_030,
            Duration::from_millis(100),
        )
        .await;
        assert!(
            matches!(update, DashboardUpdate::NotChecked { .. }),
            "{update:?}"
        );
    }

    #[tokio::test]
    async fn fresh_cache_is_consumed_without_a_release_request() {
        let (_dir, cache) = cache("fresh");
        cache.write(&metadata(10_000, "0.12.0")).unwrap();
        let source = StaticSource::failing(ReleaseSourceError::Offline("must not run".to_string()));

        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            10_000 + 30,
            Duration::from_millis(10),
        )
        .await;

        assert_eq!(
            update,
            DashboardUpdate::Current {
                cache_age: Duration::from_secs(30)
            }
        );
        assert!(source.calls().is_empty());
    }

    fn old_install_cache() -> UpdateMetadata {
        let mut cached = metadata(10_000, "0.20.41");
        cached
            .targets
            .get_mut("ck-subc-mcp")
            .unwrap()
            .reports_release_version = false;
        cached
    }

    #[tokio::test]
    async fn newer_install_refetches_a_fresh_0_20_41_cache_without_offering_a_downgrade() {
        let (_dir, cache) = cache("cache-predates-install");
        let cached = old_install_cache();
        cache.write(&cached).unwrap();
        let mut installed = installed("0.20.83");
        installed.get_mut("ck-subc-mcp").unwrap().version = "0.1.0".into();
        for (source, refreshed) in [
            (StaticSource::successful("0.20.83"), true),
            (
                StaticSource::failing(ReleaseSourceError::Offline("offline".into())),
                false,
            ),
        ] {
            cache.write(&cached).unwrap();
            let update = dashboard_update_at(
                &cache,
                &source,
                &installed,
                10_030,
                Duration::from_millis(100),
            )
            .await;
            if refreshed {
                assert!(
                    matches!(update, DashboardUpdate::Current { .. }),
                    "{update:?}"
                );
                assert_eq!(
                    cache.load(),
                    CacheRead::Present(metadata(10_030, "0.20.83"))
                );
            } else {
                assert!(
                    matches!(update, DashboardUpdate::NotChecked { .. }),
                    "{update:?}"
                );
                assert_eq!(cache.load(), CacheRead::Present(cached.clone()));
            }
            assert!(
                !source.calls().is_empty(),
                "older cache must trigger a fetch"
            );
        }
    }

    #[test]
    fn older_release_is_neither_a_dashboard_update_nor_an_upgrade_even_without_a_digest() {
        let cached = old_install_cache();
        let mut installed = installed("0.20.83");
        installed.get_mut("ck-subc-mcp").unwrap().version = "0.1.0".into();
        for recorded_digest in [true, false] {
            if !recorded_digest {
                for binary in installed.values_mut() {
                    binary.archive_sha256 = None;
                }
            }
            assert!(matches!(
                dashboard_state(&cached, &installed, 10_030),
                DashboardUpdate::Current { .. }
            ));
            let observed = observed_without_first_placements(&cached, &installed);
            for target in observed.roster.iter().copied() {
                assert_eq!(
                    observed.target_state(target),
                    UpgradeState::Current,
                    "{target}"
                );
            }
        }
    }

    #[test]
    fn strictly_newer_release_is_still_offered_by_dashboard_and_upgrade() {
        let cached = metadata(10_000, "0.20.84");
        let installed = installed("0.20.83");
        let DashboardUpdate::Available { updates, .. } =
            dashboard_state(&cached, &installed, 10_030)
        else {
            panic!("newer release must be offered");
        };
        assert_eq!(updates.len(), upgrade_roster(Component::ALL).len());
        let observed = observed_without_first_placements(&cached, &installed);
        for target in observed.roster.iter().copied() {
            assert!(
                matches!(
                    observed.target_state(target),
                    UpgradeState::UpdateAvailable { .. }
                ),
                "{target}"
            );
        }
    }

    #[test]
    fn release_order_uses_semver_precedence_not_lexical_order_or_build_metadata() {
        for (release, installed_version, allowed) in [
            ("0.20.9", "0.20.83", false),
            ("0.20.100", "0.20.83", true),
            ("0.20.83-alpha.2", "0.20.83-alpha.10", false),
            ("0.20.83-alpha.10", "0.20.83", false),
            ("0.20.83", "0.20.83-alpha.10", true),
            ("0.20.83+old", "0.20.83+new", true),
        ] {
            assert_eq!(
                release_can_replace(
                    upgrade_target("ck"),
                    &metadata(100, release),
                    &installed(installed_version)
                ),
                allowed,
                "{installed_version} -> {release}"
            );
        }
    }

    #[tokio::test]
    async fn expired_cache_refreshes_and_reports_newer_artifacts() {
        let (_dir, cache) = cache("expired");
        cache.write(&metadata(1, "0.12.0")).unwrap();
        let source = StaticSource::successful("0.13.0");
        let now = 1 + super::super::update_cache::UPDATE_CACHE_TTL.as_secs();

        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            now,
            Duration::from_millis(20),
        )
        .await;

        assert!(
            matches!(update, DashboardUpdate::Available { ref updates, cache_age }
                if updates.len() == upgrade_roster(Component::ALL).len() && cache_age.is_zero())
        );
        assert_eq!(cache.load(), CacheRead::Present(metadata(now, "0.13.0")));
        assert_eq!(source.calls(), upgrade_roster(Component::ALL).to_vec());
    }

    /// The clock was ahead during the last check and was corrected since.
    #[tokio::test]
    async fn a_check_from_the_future_is_made_again() {
        let (_dir, cache) = cache("future");
        let now = 10_000;
        let ahead = metadata(now + 7 * 24 * 60 * 60, "0.12.0");
        for (source, expected) in [
            (StaticSource::successful("0.13.0"), None),
            (
                StaticSource::failing(ReleaseSourceError::Offline("offline".into())),
                Some("updates: not checked (cache unavailable)"),
            ),
        ] {
            cache.write(&ahead).unwrap();
            let update = dashboard_update_at(
                &cache,
                &source,
                &installed("0.12.0"),
                now,
                Duration::from_millis(100),
            )
            .await;
            match expected {
                Some(line) => assert_eq!(update.render(), line),
                None => {
                    assert!(
                        matches!(update, DashboardUpdate::Available { .. }),
                        "{update:?}"
                    );
                    assert_eq!(cache.load(), CacheRead::Present(metadata(now, "0.13.0")));
                }
            }
        }
    }

    #[tokio::test]
    async fn absent_cache_is_populated_by_a_successful_user_check() {
        let (_dir, cache) = cache("absent");
        let source = StaticSource::successful("0.13.0");

        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            500,
            Duration::from_millis(20),
        )
        .await;

        assert!(matches!(update, DashboardUpdate::Available { .. }));
        assert!(matches!(cache.load(), CacheRead::Present(_)));
    }

    #[tokio::test]
    async fn malformed_cache_does_not_block_a_failed_refresh() {
        let (_dir, cache) = cache("malformed");
        std::fs::write(cache.path(), b"malformed").unwrap();
        let source = StaticSource::failing(ReleaseSourceError::Offline("network down".to_string()));

        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            500,
            Duration::from_millis(20),
        )
        .await;

        assert_eq!(update, DashboardUpdate::NotChecked { cache_age: None });
        assert_eq!(update.render(), "updates: not checked (cache unavailable)");
    }

    #[tokio::test]
    async fn offline_refresh_renders_the_stale_not_checked_form() {
        let (_dir, cache) = cache("failed-refresh");
        cache.write(&metadata(100, "0.13.0")).unwrap();
        let source = StaticSource::failing(ReleaseSourceError::Offline("offline".to_string()));
        let now = 100 + super::super::update_cache::UPDATE_CACHE_TTL.as_secs() + 3 * 24 * 60 * 60;

        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            now,
            Duration::from_millis(20),
        )
        .await;

        assert_eq!(
            update,
            DashboardUpdate::NotChecked {
                cache_age: Some(Duration::from_secs(
                    super::super::update_cache::UPDATE_CACHE_TTL.as_secs() + 3 * 24 * 60 * 60
                )),
            }
        );
        assert!(update
            .render()
            .starts_with("updates: not checked (cache 4d old)"));
    }

    #[tokio::test]
    async fn stale_index_renders_the_index_stale_form() {
        let (_dir, cache) = cache("index-stale");
        let source = StaticSource::failing(ReleaseSourceError::IndexStale {
            url: "https://cortexkit.io/releases/v1/index.json".to_string(),
        });
        let update = dashboard_update_at(
            &cache,
            &source,
            &installed("0.12.0"),
            500,
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(update, DashboardUpdate::IndexStale);
        assert_eq!(update.render(), "updates: index stale");
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_bare_refresh_returns_stale_output_inside_its_budget() {
        assert_eq!(BARE_REFRESH_BUDGET, Duration::from_millis(800));
        let (_dir, cache) = cache("hanging-bare");
        cache.write(&metadata(100, "0.13.0")).unwrap();
        let source = HangingSource {
            immediate_before: upgrade_roster(Component::ALL)[0],
        };
        let started = time::Instant::now();

        let update = time::timeout(
            Duration::from_secs(1),
            dashboard_update(&cache, &source, &installed("0.12.0"), BARE_REFRESH_BUDGET),
        )
        .await
        .expect("bare refresh must finish within its 800 ms budget");

        assert_eq!(started.elapsed(), BARE_REFRESH_BUDGET);
        assert!(matches!(update, DashboardUpdate::NotChecked { .. }));
        assert!(update.render().starts_with("updates: not checked (cache "));
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_check_times_out_each_target_independently_and_names_the_expired_target() {
        assert_eq!(TARGET_CHECK_BUDGET, Duration::from_secs(10));
        let (_dir, cache) = cache("check-timeout");
        // The first target on the ladder answers at once; the second hangs,
        // and it is the second that must be named, not the first.
        let roster = upgrade_roster(Component::ALL);
        let source = HangingSource {
            immediate_before: roster[0],
        };
        let hanging = roster[1];
        let task =
            tokio::spawn(async move { check_update_metadata(&cache, &source, &roster).await });
        tokio::task::yield_now().await;
        time::advance(Duration::from_secs(10)).await;

        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error, UpdateCheckError::ExpiredTarget { target: hanging });
        assert!(error.to_string().contains(hanging.label()));
    }

    /// Stands in for the signed-index download: the first caller pays
    /// `download` (or waits forever when it is `None`), later callers read the
    /// result at once.
    struct SlowIndexSource {
        download: Option<Duration>,
        loaded: Mutex<bool>,
        downloads: Mutex<u32>,
    }

    impl SlowIndexSource {
        fn new(download: Option<Duration>) -> Self {
            Self {
                download,
                loaded: Mutex::new(false),
                downloads: Mutex::new(0),
            }
        }

        async fn ensure_downloaded(&self) {
            if *self.loaded.lock().unwrap() {
                return;
            }
            *self.downloads.lock().unwrap() += 1;
            match self.download {
                Some(duration) => time::sleep(duration).await,
                None => future::pending::<()>().await,
            }
            *self.loaded.lock().unwrap() = true;
        }
    }

    impl ReleaseSource for SlowIndexSource {
        fn prepare(&self) -> PrepareFuture<'_> {
            Box::pin(self.ensure_downloaded())
        }

        fn fetch<'a>(&'a self, target: UpgradeTarget) -> SourceFuture<'a> {
            Box::pin(async move {
                self.ensure_downloaded().await;
                Ok(ReleaseEvidence {
                    version: "0.13.0".to_string(),
                    sha256: Some(digest(target, "0.13.0")),
                    reports_release_version: true,
                })
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_shared_index_download_does_not_expire_the_first_target() {
        let (_dir, cache) = cache("slow-index");
        // Longer than one target's budget, as a cold powershell.exe start plus
        // the request can be on Windows. The download is shared by every
        // target, so it must not count against the first one checked.
        let source = SlowIndexSource::new(Some(TARGET_CHECK_BUDGET + Duration::from_secs(5)));
        let roster = upgrade_roster(Component::ALL);

        let metadata = check_update_metadata(&cache, &source, &roster)
            .await
            .expect("a slow index download inside its own bound is not a target expiry");

        assert_eq!(metadata.targets.len(), roster.len());
        assert_eq!(*source.downloads.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_index_download_past_its_bound_reports_the_index_unreachable_not_a_target() {
        let (_dir, cache) = cache("hanging-index");
        let source = SlowIndexSource::new(None);
        let roster = upgrade_roster(Component::ALL);
        let started = time::Instant::now();

        let error = check_update_metadata(&cache, &source, &roster)
            .await
            .unwrap_err();

        assert_eq!(started.elapsed(), INDEX_CHECK_BUDGET);
        assert!(
            matches!(error, UpdateCheckError::IndexUnreachable { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn metadata_maps_digest_deltas_and_missing_archives_into_the_upgrade_planner() {
        let mut metadata = metadata(100, "0.13.0");
        metadata
            .targets
            .get_mut(upgrade_target("ck-aft").label())
            .unwrap()
            .sha256 = None;
        let observed = observed_without_first_placements(&metadata, &installed("0.12.0"));

        assert!(matches!(
            observed.target_state(upgrade_target("ck")),
            UpgradeState::UpdateAvailable { ref from, ref to, .. } if from == "0.12.0" && to == "0.13.0"
        ));
        assert!(matches!(
            observed.release(upgrade_target("ck-aft")),
            ReleaseAvailability::Incomplete { .. }
        ));
    }

    /// ck-subc-mcp prints its own crate version (0.1.0) while the release is
    /// 0.17.x; the index marks its asset `reports: null`. An update for it
    /// must not render "0.1.0 → 0.17.34" — two numbering schemes on one
    /// arrow — and a binary the index says DOES report keeps the arrow.
    #[test]
    fn dashboard_does_not_compare_crate_versions_to_release_versions() {
        let target = upgrade_target("ck-subc-mcp");
        let mut metadata = metadata(100, "0.17.34");
        metadata
            .targets
            .get_mut(target.label())
            .unwrap()
            .reports_release_version = false;
        let mut installed = installed("0.1.0");
        installed.retain(|key, _| key == target.label());
        let state = dashboard_state(&metadata, &installed, 100);
        assert_eq!(
            state.render(),
            "updates: ck-subc-mcp → release 0.17.34 (cache 0s old)"
        );
    }

    #[test]
    fn version_exempt_binary_names_the_release_without_an_installed_from() {
        let exempt = upgrade_target("ck-subc-mcp");
        let reporting = upgrade_target("ck-subc");
        let mut metadata = metadata(100, "0.17.34");
        for (target, reports) in [(exempt, false), (reporting, true)] {
            let release = metadata.targets.get_mut(target.label()).unwrap();
            release.sha256 = Some("ee".repeat(32));
            release.reports_release_version = reports;
        }
        let installed = BTreeMap::from([
            (
                exempt.label().to_string(),
                InstalledBinary {
                    version: "0.1.0".to_string(),
                    sha256: Some("11".repeat(32)),
                    archive_sha256: Some("22".repeat(32)),
                },
            ),
            (
                reporting.label().to_string(),
                InstalledBinary {
                    version: "0.17.33".to_string(),
                    sha256: Some("33".repeat(32)),
                    archive_sha256: Some("44".repeat(32)),
                },
            ),
        ]);

        let observed = observed_without_first_placements(&metadata, &installed);

        let UpgradeState::UpdateAvailable { from, to, .. } = observed.target_state(exempt) else {
            panic!("exempt binary must still be an update");
        };
        assert_eq!(from, "", "no installed version on the release axis");
        assert_eq!(to, "0.17.34");
        assert_eq!(
            super::super::model::version_transition("ck-subc-mcp", &from, &to),
            "ck-subc-mcp → release 0.17.34"
        );
        let UpgradeState::UpdateAvailable { from, to, .. } = observed.target_state(reporting)
        else {
            panic!("reporting binary must be an update");
        };
        assert_eq!(
            super::super::model::version_transition("ck-subc", &from, &to),
            "ck-subc 0.17.33 → 0.17.34"
        );
    }

    #[test]
    fn release_placed_binary_is_current_when_archive_digest_matches_index() {
        let target = upgrade_target("ck-subc-mcp");
        let binary_digest = "ab".repeat(32);
        let archive_digest = "cd".repeat(32);
        assert_ne!(
            binary_digest, archive_digest,
            "fixture must keep the two hashes distinct so currency cannot silently read the binary digest"
        );
        let mut metadata = metadata(100, "0.16.2");
        metadata.targets.get_mut(target.label()).unwrap().sha256 = Some(archive_digest.clone());
        let installed = BTreeMap::from([(
            target.label().to_string(),
            InstalledBinary {
                // ck-subc-mcp reports its own crate version, not core's release
                // version. Equal archive bytes must still be current even when
                // the extracted binary hashes to something else.
                version: "0.1.0".to_string(),
                sha256: Some(binary_digest),
                archive_sha256: Some(archive_digest),
            },
        )]);

        let observed = observed_without_first_placements(&metadata, &installed);

        assert_eq!(observed.target_state(target), UpgradeState::Current);
    }

    #[test]
    fn changed_sibling_digest_plans_a_replacement() {
        let target = upgrade_target("ck-subc-mcp");
        let mut metadata = metadata(100, "0.16.2");
        metadata.targets.get_mut(target.label()).unwrap().sha256 = Some("ab".repeat(32));
        let installed = BTreeMap::from([(
            target.label().to_string(),
            InstalledBinary {
                version: "0.1.0".to_string(),
                sha256: Some("ab".repeat(32)),
                archive_sha256: Some("cd".repeat(32)),
            },
        )]);

        let observed = observed_without_first_placements(&metadata, &installed);

        assert!(matches!(
            observed.target_state(target),
            UpgradeState::UpdateAvailable { reason: None, .. }
        ));
    }

    #[test]
    fn sibling_without_a_recorded_digest_plans_one_replacement_to_establish_it() {
        let target = upgrade_target("ck-subc-mcp");
        let mut metadata = metadata(100, "0.16.2");
        metadata.targets.get_mut(target.label()).unwrap().sha256 = Some("ab".repeat(32));
        let installed = BTreeMap::from([(
            target.label().to_string(),
            InstalledBinary {
                version: "0.1.0".to_string(),
                sha256: Some("ab".repeat(32)),
                archive_sha256: None,
            },
        )]);

        let observed = observed_without_first_placements(&metadata, &installed);

        assert!(matches!(
            observed.target_state(target),
            UpgradeState::UpdateAvailable {
                reason: Some(ref reason),
                ..
            } if reason == "no recorded digest; replacing to establish one"
        ));
    }

    #[tokio::test]
    async fn check_from_a_shared_index_writes_the_cache_once() {
        use super::super::release_index::fixture_component;

        let sha = "ab".repeat(32);
        let asset = super::super::release_index::IndexAsset {
            url: "http://127.0.0.1/a.zip".to_string(),
            sha256: sha,
            bytes: 99,
            reports: Some("0.99.0".to_string()),
            executable_sha256: None,
        };
        let mut binaries = std::collections::BTreeMap::new();
        binaries.insert("ck".to_string(), asset.clone());
        binaries.insert("ck-subc".to_string(), asset.clone());
        binaries.insert("ck-subc-mcp".to_string(), asset.clone());
        let mut aft = std::collections::BTreeMap::new();
        aft.insert("ck-aft".to_string(), asset);
        let mut core_targets = std::collections::BTreeMap::new();
        let mut aft_targets = std::collections::BTreeMap::new();
        for platform in ["darwin-arm64", "linux-x64", "windows-x64"] {
            core_targets.insert(platform.to_string(), binaries.clone());
            aft_targets.insert(platform.to_string(), aft.clone());
        }
        let mut components = std::collections::BTreeMap::new();
        components.insert(
            "core".to_string(),
            fixture_component("subc-core-v0.99.0", "0.99.0", core_targets),
        );
        components.insert(
            "aft".to_string(),
            fixture_component("v0.99.0", "0.99.0", aft_targets),
        );
        let index = super::super::release_index::ReleaseIndex {
            schema: 1,
            channel: "alpha".to_string(),
            generated_at_ms: 1_788_425_000_000,
            components,
        };
        let (_dir, cache) = cache("from-index");
        let source = IndexReleaseSource::from_index(index);
        let roster = upgrade_roster([Component::Core, Component::Aft]);
        let metadata = check_update_metadata(&cache, &source, &roster)
            .await
            .unwrap();
        assert_eq!(
            metadata.format_version,
            super::super::update_cache::UPDATE_CACHE_FORMAT_VERSION
        );
        assert!(matches!(cache.load(), CacheRead::Present(_)));
    }
}
