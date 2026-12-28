use super::{GateError, Result};
use crate::config_gate::capture::CapturedFile;
use crate::config_gate::settings_fingerprint::ReadVersion;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{collections::BTreeSet, time::Duration};
use subc_config::{Digest, InputState};
use subc_control::config::ConfigControlResponse;
use tokio::time::Instant;

pub(crate) struct SettingsObservation {
    pub(crate) response: ConfigControlResponse,
    pub(crate) files: SettingsFiles,
}

#[derive(Default)]
pub(crate) struct SettingsFiles {
    // Keep only the identity and digest from each bounded read, never file bytes.
    observed: BTreeMap<PathBuf, std::result::Result<InputState, (String, String)>>,
    /// Raw digests of files a person declined at this computer. The refusal is
    /// about the file's contents, not its metadata or identity.
    contents: BTreeMap<PathBuf, InputState>,
    versions: std::sync::Mutex<BTreeMap<PathBuf, ReadVersion>>,
    /// What the running module of a file declares about it, and which program
    /// it is. Unknown while the module doesn't run.
    declared: BTreeMap<PathBuf, Digest>,
    pub(super) write_back_pending: bool,
    incomplete: bool,
}

impl SettingsFiles {
    pub(super) fn merge(&mut self, other: Self) {
        let versions = self.versions.get_mut().unwrap();
        for path in other.observed.keys() {
            versions.remove(path);
            self.contents.remove(path);
        }
        self.observed.extend(other.observed);
        self.contents.extend(other.contents);
        self.declared.extend(other.declared);
        versions.extend(other.versions.into_inner().unwrap());
        self.write_back_pending |= other.write_back_pending;
        self.incomplete |= other.incomplete;
    }

    /// Take in a file of which only the contents count, not when or how they were
    /// written. `Err` for one that can't be read now.
    pub(super) fn record_contents(&mut self, path: PathBuf, contents: Result<Option<Digest>>) {
        let state = contents
            .map(|contents| match contents {
                Some(digest) => InputState::Present { digest },
                None => InputState::Absent,
            })
            .map_err(|error| (error.code, error.detail));
        self.observed.insert(path, state);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.observed.is_empty()
    }

    /// Whether a change in this file would be noticed.
    pub(crate) fn watches(&self, path: &Path) -> bool {
        self.observed.get(path).is_some_and(|state| state.is_ok())
    }

    /// The files that are watched, unless some couldn't be looked for.
    pub(crate) fn all_paths(&self) -> Option<BTreeSet<PathBuf>> {
        (!self.incomplete).then(|| self.observed.keys().cloned().collect())
    }

    pub(super) fn declare(&mut self, path: PathBuf, declared: Digest) {
        self.declared.insert(path, declared);
    }

    pub(super) fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    #[cfg(test)]
    pub(crate) fn is_complete(&self) -> bool {
        !self.incomplete
    }

    #[cfg(test)]
    pub(crate) fn confirmed_paths(&self) -> std::collections::BTreeSet<PathBuf> {
        self.observed
            .iter()
            .filter(|(_, state)| state.is_ok())
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub(crate) fn witnesses(&self, paths: &BTreeSet<PathBuf>) -> BTreeMap<PathBuf, InputState> {
        paths
            .iter()
            .filter_map(|path| {
                Some((
                    path.clone(),
                    self.observed.get(path)?.as_ref().ok()?.clone(),
                ))
            })
            .collect()
    }

    pub(crate) fn agrees_on(&self, previous: &Self, required: &[PathBuf]) -> bool {
        required.iter().all(|path| {
            matches!((self.observed.get(path), previous.observed.get(path)),
            (Some(Ok(current)), Some(Ok(before))) if current == before)
        })
    }

    /// Keep a refusal until we can confirm the file changed or is no longer watched.
    pub(super) fn unchanged_paths(
        &self,
        declined: &mut BTreeMap<PathBuf, InputState>,
    ) -> BTreeSet<PathBuf> {
        let mut unchanged = BTreeSet::new();
        declined.retain(|path, declined| match self.contents.get(path) {
            Some(current) if current == declined => unchanged.insert(path.clone()),
            Some(_) => false,
            None => self.incomplete || self.observed.contains_key(path),
        });
        unchanged
    }

    pub(super) fn record_declined_contents(&mut self, path: &Path, file: &Result<CapturedFile>) {
        if let Ok(file) = file {
            let contents = match file.bytes.as_deref() {
                Some(bytes) => InputState::Present {
                    digest: subc_config::raw_digest(bytes),
                },
                None => InputState::Absent,
            };
            self.contents.insert(path.to_owned(), contents);
        }
    }

    #[cfg(test)]
    pub(crate) fn observed_path_count(&self) -> usize {
        self.observed.len()
    }

    pub(super) fn capture(&mut self, path: &Path) -> Result<CapturedFile> {
        let (file, version) = ReadVersion::observe(path, || CapturedFile::open(path));
        self.record(path, &file);
        if let (Ok(_), Some(version)) = (&file, version) {
            self.versions
                .get_mut()
                .unwrap()
                .insert(path.to_owned(), version);
        }
        file
    }

    pub(super) fn record(&mut self, path: &Path, file: &Result<CapturedFile>) {
        self.observed.insert(path.to_owned(), fingerprint(file));
        self.versions.get_mut().unwrap().remove(path);
    }

    pub(crate) fn needs_observation(&self) -> bool {
        // Retry outstanding write-backs even when the file looks unchanged.
        // Only a full observation can write, with freshly verified authority.
        self.write_back_pending
            || self.observed.iter().any(|(path, previous)| {
                let mut versions = self.versions.lock().unwrap();
                if versions
                    .get(path)
                    .is_some_and(|version| version.matches(path))
                {
                    return false;
                }
                let (current, version) = ReadVersion::observe(path, || CapturedFile::open(path));
                if current.as_ref().is_err_and(GateError::is_capture_race)
                    || fingerprint(&current) != *previous
                {
                    return true;
                }
                if let (Ok(_), Some(version)) = (current, version) {
                    versions.insert(path.clone(), version);
                }
                false
            })
    }
}

/// A file that changes again and again gets a card at the latest this long
/// after its first change that isn't on one yet.
const LONGEST_QUIET_WAIT: Duration = Duration::from_secs(300);

/// Settings files that differ from what was approved, and what each waits for.
#[derive(Default)]
pub(crate) struct SettingsHistory {
    files: BTreeMap<PathBuf, SettingsRecord>,
    /// One quiet time for all files, so that changes that belong together are
    /// on one card. Set while a change waits for it.
    quiet: Option<QuietTime>,
    /// Whether a file was looked at before. What the first look finds may have
    /// changed at any time, also before the service started.
    seen: bool,
    /// The approved state that the files were compared with last.
    base: Option<u64>,
}

struct QuietTime {
    first_change: Instant,
    last_change: Instant,
}

struct SettingsRecord {
    fingerprint: InputState,
    phase: SettingsPhase,
    failures: usize,
    times: ChangeTimes,
    /// What the file's module declared when it was looked at last.
    declared: Option<Digest>,
}

/// When the service saw the first and the last change that isn't approved yet,
/// in milliseconds since the Unix epoch. `None` where it can't know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChangeTimes {
    pub(crate) first_ms: Option<u64>,
    pub(crate) last_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SettingsPhase {
    /// Changed, and the common quiet time isn't over.
    Changed,
    /// The change waits for the given time after a failure. None waits for
    /// another edit, another approved state or another declaration of the module.
    /// That is so after a refusal or a decision, and if nothing had changed.
    Quiet(Option<Instant>),
    Ready,
    /// Doesn't fit on a card with the others. Its turn comes when that card is
    /// decided.
    Held,
    Reviewing {
        base: u64,
        group: Option<DeviceWait>,
    },
    WaitingForDevice(DeviceWait),
    /// Needs an approval on this computer, for the given reason.
    WaitingForDesktop(&'static str),
    Open {
        digest: subc_config::Digest,
        base: u64,
    },
    /// The card ended without an answer on a surface that can't keep it. It
    /// joins the next card, or gets one when a surface connects anew.
    Unanswered,
    /// A person said no or the plan had no rows to show. Only another edit is
    /// a new question.
    Kept(Option<subc_config::Digest>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeviceWait {
    order: u64,
    retry_at: Instant,
}

#[derive(Clone)]
pub(crate) enum SettingsEvent {
    Edit {
        fingerprint: InputState,
        seen_ms: Option<u64>,
    },
    QuietElapsed,
    RetryElapsed(Instant),
    ReviewStarted {
        base: u64,
    },
    Capture {
        covered: bool,
    },
    ReviewResult {
        base: u64,
        current_base: u64,
        result: SettingsReviewResult,
    },
    SurfaceConnected(Instant),
    /// Another card left the surface, which shows only a few at once.
    PlaceFreed(Instant),
    OthersDecided,
    DeclinedHere,
    CardFiled {
        digest: subc_config::Digest,
        base: u64,
    },
    CardDecided {
        digest: subc_config::Digest,
        result: SettingsCardResult,
    },
    BaseChanged(u64),
    /// What the file is compared with changed: the approved settings, or what
    /// its module declares.
    LookAgain,
}

#[derive(Clone)]
pub(crate) enum SettingsReviewResult {
    Ready,
    Unfinished,
    Settled,
    Kept,
    Held,
    Retry(Instant),
    WaitForDevice { order: u64, retry_at: Instant },
    WaitForDesktop(&'static str),
}

#[derive(Clone)]
pub(crate) enum SettingsCardResult {
    Settled,
    Kept,
    Withdrawn,
    Held,
    Unanswered,
    Retry(Instant),
    WaitForDevice { order: u64, retry_at: Instant },
    WaitForDesktop(&'static str),
}

impl SettingsHistory {
    pub(crate) fn apply(&mut self, path: PathBuf, event: SettingsEvent) {
        use SettingsEvent as Event;
        use SettingsPhase as Phase;
        if let Event::Edit {
            fingerprint,
            seen_ms,
        } = event
        {
            let previous = self.files.get(&path);
            if previous.is_none_or(|record| record.fingerprint != fingerprint) {
                // A second edit before an approval belongs to the same change.
                let first_ms = match previous.filter(|record| record.waits()) {
                    Some(record) => record.times.first_ms,
                    None => seen_ms,
                };
                self.files.insert(
                    path,
                    SettingsRecord {
                        fingerprint,
                        phase: Phase::Changed,
                        failures: 0,
                        times: ChangeTimes {
                            first_ms,
                            last_ms: seen_ms,
                        },
                        declared: None,
                    },
                );
            }
            return;
        }
        let Some(record) = self.files.get_mut(&path) else {
            return;
        };
        let retry = |record: &mut SettingsRecord, now| {
            // A module that starts together with the service answers within the
            // first tries, while a surface still keeps the card from before.
            let delays = [30, 30, 120, 600];
            let delay = delays[record.failures.min(delays.len() - 1)];
            record.failures += 1;
            now + Duration::from_secs(delay)
        };
        let phase = record.phase.clone();
        record.phase = match (phase, event) {
            (_, Event::DeclinedHere) => Phase::Kept(None),
            (Phase::Changed, Event::QuietElapsed) => Phase::Ready,
            (Phase::Quiet(Some(until)), Event::RetryElapsed(now)) if now >= until => Phase::Ready,
            (Phase::Ready | Phase::Unanswered, Event::ReviewStarted { base }) => {
                Phase::Reviewing { base, group: None }
            }
            (Phase::WaitingForDevice(group), Event::ReviewStarted { base }) => Phase::Reviewing {
                base,
                group: Some(group),
            },
            (
                Phase::WaitingForDevice(group),
                Event::SurfaceConnected(now) | Event::PlaceFreed(now),
            ) => Phase::WaitingForDevice(DeviceWait {
                retry_at: group.retry_at.min(now),
                ..group
            }),
            (Phase::Unanswered, Event::SurfaceConnected(_)) => Phase::Ready,
            (Phase::Held, Event::OthersDecided) => Phase::Ready,
            (Phase::Reviewing { .. }, Event::Capture { covered: false }) => Phase::Ready,
            (
                Phase::Reviewing {
                    base: active,
                    group,
                },
                Event::ReviewResult {
                    base,
                    current_base,
                    result,
                },
            ) if active == base => {
                if base != current_base {
                    Phase::Ready
                } else {
                    match result {
                        SettingsReviewResult::Ready => Phase::Ready,
                        SettingsReviewResult::Unfinished => {
                            group.map_or(Phase::Ready, Phase::WaitingForDevice)
                        }
                        SettingsReviewResult::Settled => Phase::Quiet(None),
                        SettingsReviewResult::Kept => Phase::Kept(None),
                        SettingsReviewResult::Held => Phase::Held,
                        SettingsReviewResult::Retry(now) => {
                            let retry_at = retry(record, now);
                            match group {
                                Some(group) => {
                                    Phase::WaitingForDevice(DeviceWait { retry_at, ..group })
                                }
                                None => Phase::Quiet(Some(retry_at)),
                            }
                        }
                        SettingsReviewResult::WaitForDevice { order, retry_at } => {
                            Phase::WaitingForDevice(DeviceWait {
                                order: group.map_or(order, |group| group.order),
                                retry_at,
                            })
                        }
                        SettingsReviewResult::WaitForDesktop(reason) => {
                            Phase::WaitingForDesktop(reason)
                        }
                    }
                }
            }
            (Phase::Reviewing { base: active, .. }, Event::CardFiled { digest, base })
                if active == base =>
            {
                Phase::Open { digest, base }
            }
            (
                Phase::Open {
                    digest: current, ..
                },
                Event::CardDecided { digest, result },
            ) if current == digest => match result {
                SettingsCardResult::Settled => Phase::Quiet(None),
                SettingsCardResult::Kept => Phase::Kept(Some(digest)),
                SettingsCardResult::Withdrawn => Phase::Ready,
                SettingsCardResult::Held => Phase::Held,
                SettingsCardResult::Unanswered => Phase::Unanswered,
                SettingsCardResult::Retry(now) => Phase::Quiet(Some(retry(record, now))),
                SettingsCardResult::WaitForDevice { order, retry_at } => {
                    Phase::WaitingForDevice(DeviceWait { order, retry_at })
                }
                SettingsCardResult::WaitForDesktop(reason) => Phase::WaitingForDesktop(reason),
            },
            (
                Phase::Kept(current),
                Event::CardDecided {
                    digest,
                    result: SettingsCardResult::Settled,
                },
            ) if current.as_ref() == Some(&digest) => Phase::Quiet(None),
            (
                Phase::Reviewing { base, .. } | Phase::Open { base, .. },
                Event::BaseChanged(current),
            ) if base != current => Phase::Ready,
            (
                Phase::Quiet(_)
                | Phase::Held
                | Phase::WaitingForDevice(_)
                | Phase::WaitingForDesktop(_)
                | Phase::Unanswered,
                Event::LookAgain,
            ) => {
                record.failures = 0;
                Phase::Ready
            }
            (phase, _) => phase,
        };
    }

    /// Take in what the files are now. Every change starts the common quiet
    /// time again.
    pub(crate) fn observe(
        &mut self,
        files: &SettingsFiles,
        now: Instant,
        now_ms: u64,
    ) -> BTreeSet<PathBuf> {
        let mut changed = BTreeSet::new();
        for (path, fingerprint) in &files.observed {
            let Ok(fingerprint) = fingerprint else {
                continue;
            };
            if self
                .files
                .get(path)
                .is_none_or(|record| &record.fingerprint != fingerprint)
            {
                changed.insert(path.clone());
                self.apply(
                    path.clone(),
                    SettingsEvent::Edit {
                        fingerprint: fingerprint.clone(),
                        seen_ms: self.seen.then_some(now_ms),
                    },
                );
            }
        }
        self.seen = true;
        if !changed.is_empty() {
            let first_change = self.quiet.as_ref().map_or(now, |quiet| quiet.first_change);
            self.quiet = Some(QuietTime {
                first_change,
                last_change: now,
            });
        }
        changed
    }

    /// Forget all files but these.
    pub(crate) fn keep_only(&mut self, files: &SettingsFiles) {
        self.files
            .retain(|path, _| files.observed.contains_key(path));
    }

    /// Take in the approved state that the files are compared with now, and what
    /// their modules declare. Only a change in either of them leads to another
    /// review of the files. A review approves nothing, so it never leads to the
    /// next one by itself.
    pub(crate) fn compare_with(&mut self, base: u64, files: &SettingsFiles) {
        self.all(SettingsEvent::BaseChanged(base));
        if self.base.replace(base).is_some_and(|before| before != base) {
            self.all(SettingsEvent::LookAgain);
        }
        let mut declared_anew = Vec::new();
        for (path, declared) in &files.declared {
            if let Some(record) = self.files.get_mut(path) {
                let before = record.declared.replace(declared.clone());
                if before.is_some_and(|before| before != *declared) {
                    declared_anew.push(path.clone());
                }
            }
        }
        self.each(declared_anew, SettingsEvent::LookAgain);
    }

    /// End the common quiet time and the waits after failures that are over.
    pub(crate) fn elapse(&mut self, now: Instant, quiet: Duration) {
        self.elapse_with_cap(now, quiet, Some(LONGEST_QUIET_WAIT));
    }

    /// A program that keeps writing must leave the entire quiet interval free.
    /// Returns whether that wait is still in effect.
    pub(crate) fn elapse_after_many_writes(&mut self, now: Instant, quiet: Duration) -> bool {
        self.elapse_with_cap(now, quiet, None);
        self.quiet.is_some()
    }

    fn elapse_with_cap(&mut self, now: Instant, quiet: Duration, cap: Option<Duration>) {
        if self.quiet.as_ref().is_some_and(|waiting| {
            now >= waiting.last_change + quiet
                || cap.is_some_and(|cap| now >= waiting.first_change + cap)
        }) {
            self.quiet = None;
            self.all(SettingsEvent::QuietElapsed);
        }
        self.all(SettingsEvent::RetryElapsed(now));
    }

    pub(crate) fn all(&mut self, event: SettingsEvent) {
        let paths = self.files.keys().cloned().collect::<Vec<_>>();
        for path in paths {
            self.apply(path, event.clone());
        }
    }

    pub(crate) fn each(&mut self, paths: impl IntoIterator<Item = PathBuf>, event: SettingsEvent) {
        for path in paths {
            self.apply(path, event.clone());
        }
    }

    /// The files that a card should be filed for now, beside those on the open
    /// card. Nothing while a change waits for its quiet time: it will be on the
    /// same card.
    pub(crate) fn due(
        &mut self,
        files: &SettingsFiles,
        now: Instant,
        surface: bool,
        card_open: bool,
    ) -> BTreeSet<PathBuf> {
        if self.quiet.is_some() {
            return BTreeSet::new();
        }
        let due = |history: &Self, joins: bool| {
            history.select(files, |phase| match phase {
                SettingsPhase::Ready => true,
                SettingsPhase::WaitingForDevice(wait) if surface => joins || wait.retry_at <= now,
                // Without a device, one plan for this computer has everything.
                SettingsPhase::WaitingForDevice(_) | SettingsPhase::WaitingForDesktop(_) => {
                    joins && !surface
                }
                SettingsPhase::Unanswered => surface && joins,
                _ => false,
            })
        };
        if due(self, false).is_empty() {
            if card_open {
                return BTreeSet::new();
            }
            self.all(SettingsEvent::OthersDecided);
            if due(self, false).is_empty() {
                return BTreeSet::new();
            }
        }
        // A card holds everything that waits, also what would not have
        // started one by itself.
        due(self, true)
    }

    /// Whether nobody but the person at this computer can approve these files now.
    pub(crate) fn waits_here(&self, files: &[PathBuf]) -> bool {
        !files.is_empty()
            && files.iter().all(|path| {
                self.files.get(path).is_some_and(|record| {
                    matches!(
                        record.phase,
                        SettingsPhase::WaitingForDevice(_) | SettingsPhase::WaitingForDesktop(_)
                    )
                })
            })
    }

    fn select(
        &self,
        files: &SettingsFiles,
        wanted: impl Fn(&SettingsPhase) -> bool,
    ) -> BTreeSet<PathBuf> {
        self.files
            .iter()
            .filter(|(path, record)| {
                wanted(&record.phase)
                    && files.observed.get(*path).is_some_and(|state| state.is_ok())
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// The order in which files get a turn if they don't fit on one card:
    /// those that already waited for a device first.
    pub(crate) fn turn(&self, path: &Path) -> u64 {
        match self.files.get(path).map(|record| &record.phase) {
            Some(
                SettingsPhase::WaitingForDevice(wait)
                | SettingsPhase::Reviewing {
                    group: Some(wait), ..
                },
            ) => wait.order,
            _ => u64::MAX,
        }
    }

    pub(crate) fn has_device_wait(&self) -> bool {
        self.files.values().any(|record| {
            matches!(
                record.phase,
                SettingsPhase::WaitingForDevice(_) | SettingsPhase::Unanswered
            )
        })
    }

    /// Why a change needs an approval on this computer, if one does.
    pub(crate) fn desktop_reason(&self) -> Option<&'static str> {
        self.files.values().find_map(|record| match record.phase {
            SettingsPhase::WaitingForDesktop(reason) => Some(reason),
            _ => None,
        })
    }

    /// The first and last change that the service saw in these files.
    pub(crate) fn times(&self, paths: &[PathBuf]) -> ChangeTimes {
        let times = || {
            paths
                .iter()
                .filter_map(|path| Some(self.files.get(path)?.times))
        };
        ChangeTimes {
            first_ms: times()
                .map(|times| times.first_ms)
                .collect::<Option<Vec<_>>>()
                .and_then(|known| known.into_iter().min()),
            // An unknown time lies before every known one.
            last_ms: times().filter_map(|times| times.last_ms).max(),
        }
    }
}

impl SettingsRecord {
    /// Whether an earlier change of this file still waits for a decision.
    fn waits(&self) -> bool {
        !matches!(
            self.phase,
            SettingsPhase::Quiet(None) | SettingsPhase::Kept(_)
        )
    }
}

fn fingerprint(file: &Result<CapturedFile>) -> std::result::Result<InputState, (String, String)> {
    file.as_ref()
        .map(|file| file.state.clone())
        .map_err(|error| (error.code.clone(), error.detail.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review_pair() -> (SettingsHistory, PathBuf, PathBuf, Instant) {
        let a = PathBuf::from("/A/a.jsonc");
        let b = PathBuf::from("/B/b.jsonc");
        let now = Instant::now();
        let mut history = SettingsHistory::default();
        for path in [&a, &b] {
            history.apply(
                path.clone(),
                SettingsEvent::Edit {
                    fingerprint: InputState::Absent,
                    seen_ms: None,
                },
            );
        }
        history.all(SettingsEvent::QuietElapsed);
        history.all(SettingsEvent::ReviewStarted { base: 7 });
        (history, a, b, now)
    }

    #[test]
    fn config_pending_settings_capture_omitting_a_path_makes_only_it_ready() {
        let (mut history, a, b, _) = review_pair();
        history.apply(a.clone(), SettingsEvent::Capture { covered: false });
        history.apply(b.clone(), SettingsEvent::Capture { covered: true });
        history.apply(
            b.clone(),
            SettingsEvent::ReviewResult {
                base: 7,
                current_base: 7,
                result: SettingsReviewResult::WaitForDesktop("on this computer"),
            },
        );
        assert_eq!(history.files[&a].phase, SettingsPhase::Ready);
        assert_eq!(
            history.files[&b].phase,
            SettingsPhase::WaitingForDesktop("on this computer")
        );
    }

    #[test]
    fn config_pending_settings_stale_refusal_requeues_at_the_new_base() {
        let (mut history, a, b, _) = review_pair();
        history.apply(
            a.clone(),
            SettingsEvent::ReviewResult {
                base: 7,
                current_base: 8,
                result: SettingsReviewResult::Settled,
            },
        );
        assert_eq!(history.files[&a].phase, SettingsPhase::Ready);
        assert_eq!(
            history.files[&b].phase,
            SettingsPhase::Reviewing {
                base: 7,
                group: None
            }
        );
        history.apply(a.clone(), SettingsEvent::ReviewStarted { base: 8 });
        history.apply(
            a.clone(),
            SettingsEvent::ReviewResult {
                base: 7,
                current_base: 8,
                result: SettingsReviewResult::Settled,
            },
        );
        assert_eq!(
            history.files[&a].phase,
            SettingsPhase::Reviewing {
                base: 8,
                group: None
            }
        );
    }

    #[test]
    fn config_pending_settings_refusal_leaves_the_other_paths_device_wait_intact() {
        let (mut history, a, b, now) = review_pair();
        history.apply(
            a.clone(),
            SettingsEvent::ReviewResult {
                base: 7,
                current_base: 7,
                result: SettingsReviewResult::WaitForDevice {
                    order: 1,
                    retry_at: now,
                },
            },
        );
        history.apply(
            b.clone(),
            SettingsEvent::ReviewResult {
                base: 7,
                current_base: 7,
                result: SettingsReviewResult::Settled,
            },
        );
        assert!(
            matches!(&history.files[&a].phase, SettingsPhase::WaitingForDevice(wait) if wait.order == 1)
        );
        assert_eq!(history.files[&b].phase, SettingsPhase::Quiet(None));
    }

    #[test]
    fn config_pending_settings_another_approved_state_ends_every_wait_but_a_no_and_an_edit() {
        let now = Instant::now();
        let wait = DeviceWait {
            order: 1,
            retry_at: now,
        };
        let digest = subc_config::raw_digest(b"plan");
        let path = PathBuf::from("/A/a.jsonc");
        let after = |phase: &SettingsPhase, look: &dyn Fn(&mut SettingsHistory)| {
            let mut history = SettingsHistory::default();
            history.apply(
                path.clone(),
                SettingsEvent::Edit {
                    fingerprint: InputState::Absent,
                    seen_ms: None,
                },
            );
            history.compare_with(7, &SettingsFiles::default());
            history.files.get_mut(&path).unwrap().phase = phase.clone();
            look(&mut history);
            history.files[&path].phase.clone()
        };
        let another_base = |history: &mut SettingsHistory| {
            history.compare_with(8, &SettingsFiles::default());
        };
        let same_base = |history: &mut SettingsHistory| {
            for _ in 0..3 {
                history.compare_with(7, &SettingsFiles::default());
            }
        };
        for phase in [
            SettingsPhase::Quiet(None),
            SettingsPhase::Quiet(Some(now + HOUR)),
            SettingsPhase::Held,
            SettingsPhase::WaitingForDevice(wait),
            SettingsPhase::WaitingForDesktop("on this computer"),
            SettingsPhase::Unanswered,
            SettingsPhase::Open {
                digest: digest.clone(),
                base: 7,
            },
        ] {
            assert_eq!(after(&phase, &another_base), SettingsPhase::Ready);
            assert_eq!(after(&phase, &same_base), phase);
        }
        for phase in [
            SettingsPhase::Changed,
            SettingsPhase::Kept(Some(digest)),
            SettingsPhase::Kept(None),
        ] {
            assert_eq!(after(&phase, &another_base), phase);
        }
    }

    #[test]
    fn config_pending_settings_only_another_declaration_ends_a_refusal() {
        let (mut history, a, b, _) = review_pair();
        for path in [&a, &b] {
            history.files.get_mut(path).unwrap().phase = SettingsPhase::Quiet(None);
        }
        let declares = |a_declares: Option<&[u8]>| SettingsFiles {
            declared: a_declares
                .map(|bytes| (a.clone(), subc_config::raw_digest(bytes)))
                .into_iter()
                .chain([(b.clone(), subc_config::raw_digest(b"b"))])
                .collect(),
            ..SettingsFiles::default()
        };
        // The module stops and comes back as it was.
        for declared in [Some(b"one".as_slice()), None, Some(b"one")] {
            history.compare_with(7, &declares(declared));
            assert_eq!(history.files[&a].phase, SettingsPhase::Quiet(None));
        }
        history.compare_with(7, &declares(Some(b"two")));
        assert_eq!(history.files[&a].phase, SettingsPhase::Ready);
        assert_eq!(history.files[&b].phase, SettingsPhase::Quiet(None));
        history.files.get_mut(&a).unwrap().phase = SettingsPhase::Quiet(None);
        history.compare_with(7, &declares(Some(b"two")));
        assert_eq!(history.files[&a].phase, SettingsPhase::Quiet(None));
    }

    fn state(bytes: &[u8]) -> std::result::Result<InputState, (String, String)> {
        Ok(InputState::Present {
            digest: subc_config::raw_digest(bytes),
        })
    }

    const QUIET: Duration = Duration::from_secs(30);
    const HOUR: Duration = Duration::from_secs(3600);

    fn after(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn config_pending_settings_a_device_wait_lasts_until_other_edits_are_quiet() {
        let start = Instant::now();
        let a = PathBuf::from("/A/settings.jsonc");
        let b = PathBuf::from("/B/settings.jsonc");
        let mut files = SettingsFiles {
            observed: BTreeMap::from([(a.clone(), state(b"A"))]),
            ..Default::default()
        };
        let mut history = SettingsHistory::default();
        history.observe(&files, start, 1);
        history.elapse(start + QUIET, QUIET);
        history.apply(a.clone(), SettingsEvent::ReviewStarted { base: 1 });
        history.apply(
            a.clone(),
            SettingsEvent::ReviewResult {
                base: 1,
                current_base: 1,
                result: SettingsReviewResult::WaitForDevice {
                    order: 1,
                    retry_at: start + QUIET,
                },
            },
        );
        let on_a = BTreeSet::from([a.clone()]);
        assert_eq!(history.due(&files, after(start, 30), true, false), on_a);
        assert!(history
            .due(&files, after(start, 30), false, false)
            .is_empty());
        for step in 31..=60 {
            files.observed.insert(b.clone(), state(&[step]));
            let now = after(start, step.into());
            history.observe(&files, now, 2);
            history.elapse(now, QUIET);
            assert!(
                history.due(&files, now, true, false).is_empty(),
                "B's change belongs on the same card"
            );
        }
        history.elapse(after(start, 90), QUIET);
        assert_eq!(
            history.due(&files, after(start, 90), true, false),
            BTreeSet::from([a, b])
        );
    }

    #[test]
    fn config_pending_settings_one_quiet_time_counts_from_the_last_change_in_any_file() {
        let start = Instant::now();
        let paths: Vec<_> = (0..3)
            .map(|index| PathBuf::from(format!("/{index}.jsonc")))
            .collect();
        let mut files = SettingsFiles::default();
        let mut history = SettingsHistory::default();
        history.observe(&files, start, 1);
        for (index, path) in (0..3).zip(&paths) {
            files.observed.insert(path.clone(), state(b"changed"));
            history.observe(&files, after(start, 10 * index), 1_000 * (index + 1));
        }
        history.elapse(after(start, 49), QUIET);
        assert!(history
            .due(&files, after(start, 49), true, false)
            .is_empty());
        history.elapse(after(start, 50), QUIET);
        assert_eq!(
            history.due(&files, after(start, 50), true, false),
            paths.iter().cloned().collect()
        );
        assert_eq!(
            history.times(&paths),
            ChangeTimes {
                first_ms: Some(1_000),
                last_ms: Some(3_000)
            }
        );
    }

    #[test]
    fn config_pending_settings_constant_changes_wait_at_most_five_minutes() {
        let start = Instant::now();
        let path = PathBuf::from("/busy.jsonc");
        let mut files = SettingsFiles::default();
        let mut history = SettingsHistory::default();
        let mut first_due = None;
        for step in 0..=30u8 {
            let now = after(start, u64::from(step) * 20);
            files.observed.insert(path.clone(), state(&[step]));
            history.observe(&files, now, 1);
            history.elapse(now, QUIET);
            if !history.due(&files, now, true, false).is_empty() {
                first_due.get_or_insert(now);
            }
        }
        assert_eq!(first_due, Some(after(start, 300)));
    }

    #[test]
    fn config_pending_settings_times_are_absent_for_changes_from_before_the_start() {
        let start = Instant::now();
        let (old, new) = (PathBuf::from("/old.jsonc"), PathBuf::from("/new.jsonc"));
        let mut files = SettingsFiles {
            observed: BTreeMap::from([(old.clone(), state(b"before the start"))]),
            ..Default::default()
        };
        let mut history = SettingsHistory::default();
        history.observe(&files, start, 100);
        let paths = [old, new.clone()];
        assert_eq!(history.times(&paths), ChangeTimes::default());
        files.observed.insert(new.clone(), state(b"seen"));
        history.observe(&files, after(start, 1), 200);
        files.observed.insert(new.clone(), state(b"seen again"));
        history.observe(&files, after(start, 2), 300);
        assert_eq!(
            history.times(&[new]),
            ChangeTimes {
                first_ms: Some(200),
                last_ms: Some(300)
            }
        );
        assert_eq!(
            history.times(&paths),
            ChangeTimes {
                first_ms: None,
                last_ms: Some(300)
            }
        );
    }

    #[test]
    fn config_pending_settings_an_unanswered_change_waits_for_a_new_surface_or_another_change() {
        let (mut history, a, b, now) = review_pair();
        let files = SettingsFiles {
            observed: BTreeMap::from([
                (a.clone(), Ok(InputState::Absent)),
                (b.clone(), Ok(InputState::Absent)),
            ]),
            ..Default::default()
        };
        let digest = subc_config::raw_digest(b"plan");
        for path in [&a, &b] {
            history.apply(
                path.clone(),
                SettingsEvent::CardFiled {
                    digest: digest.clone(),
                    base: 7,
                },
            );
        }
        for path in [&a, &b] {
            history.apply(
                path.clone(),
                SettingsEvent::CardDecided {
                    digest: digest.clone(),
                    result: SettingsCardResult::Unanswered,
                },
            );
        }
        let much_later = after(now, 24 * 60 * 60);
        assert!(history.due(&files, much_later, true, false).is_empty());
        assert!(history.has_device_wait(), "status goes on saying it waits");
        history.apply(
            b.clone(),
            SettingsEvent::Edit {
                fingerprint: state(b"another change").unwrap(),
                seen_ms: None,
            },
        );
        history.all(SettingsEvent::QuietElapsed);
        assert_eq!(
            history.due(&files, much_later, true, false),
            BTreeSet::from([a.clone(), b]),
            "the next card holds everything that waits"
        );
        history.all(SettingsEvent::SurfaceConnected(much_later));
        assert_eq!(history.files[&a].phase, SettingsPhase::Ready);
    }

    #[test]
    fn config_pending_settings_unrelated_root_errors_do_not_reset_the_quiet_time() {
        let start = Instant::now();
        let a = PathBuf::from("/healthy/settings.jsonc");
        let b = PathBuf::from("/other/settings.jsonc");
        let mut history = SettingsHistory::default();
        let mut files = SettingsFiles {
            observed: BTreeMap::from([
                (a.clone(), state(b"healthy")),
                (
                    b.clone(),
                    Err(("layer_unavailable".into(), "unreadable".into())),
                ),
            ]),
            ..SettingsFiles::default()
        };
        assert_eq!(
            history.observe(&files, start, 1),
            BTreeSet::from([a.clone()])
        );
        files.observed.remove(&b);
        files.mark_incomplete();
        assert!(history.observe(&files, after(start, 15), 1).is_empty());
        let now = start + QUIET;
        history.elapse(now, QUIET);
        assert_eq!(
            history.due(&files, now, true, false),
            BTreeSet::from([a.clone()])
        );

        let current = SettingsFiles {
            observed: BTreeMap::from([
                (a.clone(), state(b"healthy")),
                (b.clone(), state(b"new sibling edit")),
            ]),
            ..SettingsFiles::default()
        };
        assert!(current.agrees_on(&files, &[a]));
        assert!(!current.agrees_on(&files, &[b]));
    }
}
