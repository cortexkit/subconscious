//! Re-read the evidence for each unstamped spawn, never its executable.
//!
//! A recheck only withdraws an origin. The one exception is a spawn that
//! started before this computer had any kept release list: it gets its origin
//! when the first list appears.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use cortexkit_release_index::kept::{self, ReadError, SettledError};
use tokio::{sync::Notify, time::Instant};

#[cfg(feature = "dev-placement")]
use super::dev_placement::{read_development_record, DevelopmentEvidence};
use super::unstamped::{self, GenerationMatch, ReleaseMatch, ReleaseMatcher};
use crate::{
    config_gate::runtime::{DeliverySpawn, RuntimeOwner},
    spawn_authority::{CapturedProgram, SpawnAuthorityRecord},
};

const RECHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);

pub(crate) enum OriginInput {
    Release(CapturedProgram, ReleaseMatch),
    #[cfg(feature = "dev-placement")]
    Development(DevelopmentEvidence),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TransientError(io::ErrorKind, Option<i32>);

impl From<&io::Error> for TransientError {
    fn from(error: &io::Error) -> Self {
        Self(error.kind(), error.raw_os_error())
    }
}

pub(crate) enum Outcome<'a> {
    Release {
        generation: &'a Path,
        pair_digest: [u8; 32],
        qualifies: bool,
    },
    Failure(&'a ReadError),
    #[cfg(feature = "dev-placement")]
    Development(io::Result<bool>),
}

pub(crate) struct RecheckResult<'a> {
    pub(crate) sequence: u64,
    pub(crate) outcome: Outcome<'a>,
}

/// A withdrawal is sticky even if it arrives before admission or image proof.
#[derive(Debug)]
pub(crate) struct ReadState {
    sequence: u64,
    transient: Option<TransientError>,
    pub(crate) withdrawn: bool,
}

impl ReadState {
    pub(crate) fn new(sequence: u64) -> Self {
        Self {
            sequence,
            transient: None,
            withdrawn: false,
        }
    }

    pub(crate) fn due(&self, changed_at: u64, poll: bool, timer: bool) -> bool {
        timer || self.sequence < changed_at || (poll && self.transient.is_some())
    }

    /// Return true only for the first applied withdrawal.
    pub(crate) fn apply(&mut self, result: RecheckResult<'_>, timer: bool) -> bool {
        if result.sequence <= self.sequence {
            return false;
        }
        self.sequence = result.sequence;
        let rejects = match result.outcome {
            Outcome::Release {
                generation,
                pair_digest,
                qualifies,
            } => {
                self.transient = None;
                tracing::trace!(
                    ?generation,
                    ?pair_digest,
                    qualifies,
                    "rechecked unstamped release origin"
                );
                !qualifies
            }
            Outcome::Failure(ReadError::Settled(_)) => {
                self.transient = None;
                true
            }
            Outcome::Failure(ReadError::Transient(error)) => self.note_transient(error, timer),
            #[cfg(feature = "dev-placement")]
            Outcome::Development(Ok(qualifies)) => {
                self.transient = None;
                !qualifies
            }
            #[cfg(feature = "dev-placement")]
            Outcome::Development(Err(error)) => self.note_transient(&error, timer),
        };
        let first = !self.withdrawn && rejects;
        self.withdrawn |= rejects;
        first
    }

    fn note_transient(&mut self, error: &io::Error, timer: bool) -> bool {
        let error = error.into();
        let persisted = timer && self.transient.as_ref() == Some(&error);
        self.transient = Some(error);
        persisted
    }
}

#[derive(PartialEq, Eq)]
enum CurrentTarget {
    Named(PathBuf),
    Invalid,
    Unreadable(TransientError),
}

impl From<Result<PathBuf, ReadError>> for CurrentTarget {
    fn from(result: Result<PathBuf, ReadError>) -> Self {
        match result {
            Ok(name) => Self::Named(name),
            Err(ReadError::Settled(_)) => Self::Invalid,
            Err(ReadError::Transient(error)) => Self::Unreadable((&error).into()),
        }
    }
}

#[derive(Default)]
struct Enrollment {
    spawns: Vec<Weak<SpawnAuthorityRecord>>,
    current: Option<(CurrentTarget, u64)>,
    /// Spawns whose running image is proven, but that started before there was
    /// any kept list. Each one leaves when the first list was compared.
    awaiting_first_list: Vec<DeliverySpawn>,
    /// When the pointer was seen changing to a list that turned out damaged. It
    /// isn't read again until the pointer changes.
    damaged_since: Option<u64>,
}

#[derive(Clone, Copy)]
enum Trigger {
    Poll,
    Timer,
    Enrollment,
}

#[derive(Default)]
pub(crate) struct OriginRechecks {
    enrollment: Mutex<Enrollment>,
    catch_up: Notify,
    poll: Notify,
}

impl OriginRechecks {
    pub(crate) fn enroll(&self, spawn: &Arc<SpawnAuthorityRecord>, derived_at: u64) {
        let mut enrolled = self.enrollment.lock().unwrap();
        enrolled.spawns.push(Arc::downgrade(spawn));
        if enrolled
            .current
            .as_ref()
            .is_some_and(|(_, changed_at)| *changed_at > derived_at)
        {
            self.catch_up.notify_one();
        }
    }

    /// Compare the program of `spawn` with the first kept list that appears.
    /// The caller has proven which file the spawn runs.
    pub(crate) fn await_first_list(&self, spawn: &DeliverySpawn) {
        let mut enrolled = self.enrollment.lock().unwrap();
        enrolled.awaiting_first_list.push(spawn.clone());
        // The list may have appeared while the image was being proven.
        if matches!(enrolled.current, Some((CurrentTarget::Named(_), _))) {
            self.catch_up.notify_one();
        }
    }

    pub(crate) fn poll_settings_tick(&self) {
        self.poll.notify_one();
    }

    fn observe_current(&self, target: CurrentTarget, sequence: u64) -> bool {
        let mut enrolled = self.enrollment.lock().unwrap();
        if enrolled
            .current
            .as_ref()
            .is_some_and(|(previous, changed_at)| *previous == target || *changed_at >= sequence)
        {
            return false;
        }
        enrolled.current = Some((target, sequence));
        true
    }

    fn snapshot(&self) -> (Vec<Arc<SpawnAuthorityRecord>>, u64) {
        let mut enrolled = self.enrollment.lock().unwrap();
        let mut spawns = Vec::new();
        enrolled.spawns.retain(|spawn| {
            if let Some(spawn) = spawn.upgrade() {
                spawns.push(spawn);
                true
            } else {
                false
            }
        });
        let changed_at = enrolled
            .current
            .as_ref()
            .map_or(0, |(_, sequence)| *sequence);
        (spawns, changed_at)
    }

    pub(crate) async fn run(self: Arc<Self>, owner: Weak<RuntimeOwner>) {
        let root = unstamped::release_index_root();
        let mut timer =
            tokio::time::interval_at(Instant::now() + RECHECK_INTERVAL, RECHECK_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let trigger = tokio::select! {
                _ = self.poll.notified() => Trigger::Poll,
                _ = self.catch_up.notified() => Trigger::Enrollment,
                _ = timer.tick() => Trigger::Timer,
            };
            if owner.strong_count() == 0 {
                break;
            }
            let (rechecks, owner, root) = (self.clone(), owner.clone(), root.clone());
            if let Err(error) = tokio::task::spawn_blocking(move || {
                rechecks.pass(&owner, root.as_deref(), trigger);
            })
            .await
            {
                tracing::warn!(%error, "unstamped origin recheck stopped");
                break;
            }
        }
    }

    /// One settings poll, without the worker.
    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn poll_for_test(&self, owner: &Weak<RuntimeOwner>) {
        self.pass(
            owner,
            unstamped::release_index_root().as_deref(),
            Trigger::Poll,
        );
    }

    fn pass(&self, owner: &Weak<RuntimeOwner>, root: Option<&Path>, trigger: Trigger) {
        let poll = matches!(trigger, Trigger::Poll);
        let timer = matches!(trigger, Trigger::Timer);
        if poll {
            if let Some(root) = root {
                let (sequence, target) = unstamped::read_current_target(root);
                self.observe_current(target.into(), sequence);
            }
        }

        if let Some(root) = root {
            self.compare_first_list(owner, root);
        }

        let (spawns, changed_at) = self.snapshot();
        let mut release = Vec::new();
        for spawn in spawns {
            match spawn.origin_recheck_input(changed_at, poll, timer) {
                Some(OriginInput::Release(program, matched)) => {
                    release.push((spawn, program, matched))
                }
                #[cfg(feature = "dev-placement")]
                Some(OriginInput::Development(start)) => {
                    let result = recheck_development(&start);
                    if let Some(owner) = owner.upgrade() {
                        owner.apply_origin_recheck(&spawn, result, timer);
                    }
                }
                None => (),
            }
        }
        if release.is_empty() {
            return;
        }

        // Read a fresh pair for this pass only; each spawn gets its own predicate.
        let (sequence, current) = root.map_or_else(
            || {
                (
                    unstamped::next_origin_read_sequence(),
                    Err(SettledError::CurrentAbsent.into()),
                )
            },
            unstamped::read_current,
        );
        let pair_digest = current.as_ref().ok().map(|pair| {
            if self.observe_current(CurrentTarget::Named(pair.generation.clone()), sequence) {
                // Current changed after the pointer probe. Catch spawns that
                // derived origin earlier but enrolled after the snapshot.
                self.catch_up.notify_one();
            }
            kept::pair_digest(&pair.bytes, pair.signature.as_bytes())
        });
        let Some(owner) = owner.upgrade() else { return };
        for (spawn, program, matched) in release {
            let outcome = match &current {
                Ok(pair) => Outcome::Release {
                    generation: &pair.generation,
                    pair_digest: pair_digest.expect("digest of verified pair"),
                    qualifies: release_still_qualifies(&pair.index, &program, &matched),
                },
                Err(error) => Outcome::Failure(error),
            };
            owner.apply_origin_recheck(&spawn, RecheckResult { sequence, outcome }, timer);
        }
    }
}

impl OriginRechecks {
    /// Give the spawns that started without any kept list their origin, once
    /// there is a list. It is compared with the hash taken at each launch.
    fn compare_first_list(&self, owner: &Weak<RuntimeOwner>, root: &Path) {
        let (waiting, changed_at) = {
            let mut enrolled = self.enrollment.lock().unwrap();
            let changed_at = match &enrolled.current {
                Some((CurrentTarget::Named(_), changed_at)) => Some(*changed_at),
                _ => None,
            };
            let waiting = std::mem::take(&mut enrolled.awaiting_first_list);
            (
                waiting,
                changed_at.filter(|at| enrolled.damaged_since != Some(*at)),
            )
        };
        let programs: Vec<_> = waiting
            .into_iter()
            .filter_map(|spawn| {
                let program = spawn.authority()?.program_awaiting_first_list()?;
                Some((spawn, program))
            })
            .collect();
        if programs.is_empty() {
            return;
        }
        let current = changed_at.map(|_| unstamped::read_current(root));
        let Some((sequence, Ok(current))) = current else {
            let mut enrolled = self.enrollment.lock().unwrap();
            if let Some((_, Err(ReadError::Settled(error)))) = current {
                if !matches!(error, SettledError::CurrentAbsent) {
                    enrolled.damaged_since = changed_at;
                }
            }
            let waiting = programs.into_iter().map(|(spawn, _)| spawn);
            enrolled.awaiting_first_list.extend(waiting);
            return;
        };
        let Some(owner) = owner.upgrade() else { return };
        for (spawn, program) in programs {
            let release = unstamped::match_release(root, &program, sequence, &current);
            owner.publish_first_list(&spawn, release);
        }
    }
}

fn release_still_qualifies(
    index: &cortexkit_release_index::ReleaseIndex,
    program: &CapturedProgram,
    matched: &ReleaseMatch,
) -> bool {
    unstamped::current_admits(index, matched)
        && ReleaseMatcher::for_program(program).is_some_and(|matcher| {
            match matcher.in_index(index) {
                GenerationMatch::None => true,
                GenerationMatch::One(found) => &found == matched,
                GenerationMatch::Rejected => false,
            }
        })
}

#[cfg(feature = "dev-placement")]
fn recheck_development(start: &DevelopmentEvidence) -> RecheckResult<'static> {
    let (sequence, current) = read_development_record(&start.path);
    RecheckResult {
        sequence,
        outcome: Outcome::Development(current.map(|record| record.as_ref() == Some(&start.record))),
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
