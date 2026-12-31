//! A bounded pipeline for release archives. Only the caller knows how to check
//! and unpack one, or what a failed file means to the rest of the operation.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use super::download_watch::{Seen, NOTICED};

pub(super) struct File {
    pub part: usize,
    pub bytes: u64,
    pub required: bool,
}

pub(super) struct Failure<E> {
    pub error: E,
    pub connecting: bool,
}

pub(super) struct Batch<'a> {
    pub files: &'a [File],
    pub lanes: usize,
    /// Setup hands candidates and their progress to the next step in list order.
    pub in_order: bool,
    pub stopping: &'a dyn Fn() -> bool,
}

pub(super) enum Report<T, E> {
    Started(usize),
    Bytes {
        index: usize,
        observed: Option<u64>,
        part_done: u64,
    },
    StandsStill,
    Finished(usize, T),
    Failed(usize, E),
}

enum Update<D, T, E> {
    Saw(usize, Seen),
    Fetched(usize, Result<D, Failure<E>>),
    Finished(usize, T, bool),
    Panicked(Box<dyn std::any::Any + Send>),
}

/// No more than `lanes` fetches, with one extra archive for the unpacker. A
/// completed download keeps its slot until there is room to hand it onward.
/// All fetch and unpack workers are joined. If the caller diagnoses a final
/// proxy error, the existing proxy probe can leave a system DNS lookup running
/// after its deadline; speculative failures do not start probes.
pub(super) fn run<D: Send, T: Send, E: Send>(
    batch: Batch<'_>,
    fetch: impl Fn(usize, &AtomicBool, &mut dyn FnMut(Seen)) -> Result<D, Failure<E>> + Sync,
    finish: impl Fn(usize, D) -> (T, bool) + Sync,
    mut report: impl FnMut(Report<T, E>),
) {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let _stop_on_exit = StopOnExit(&stop);
        let (send, receive) = mpsc::channel();
        let mut next_fetch = 0;
        let mut next_finish = 0;
        let mut lanes = batch.lanes;
        let mut fetching = 0;
        let mut finishing = false;
        let mut arrived = VecDeque::new();
        let mut fetched = BTreeMap::new();
        let mut retry: BTreeMap<usize, E> = BTreeMap::new();
        let mut remaining = VecDeque::new();
        let mut connected = false;
        let mut bytes = Bytes::new(batch.files);
        let mut motion = Motion::new();
        let mut stalled = BTreeSet::new();

        while !(batch.stopping)() {
            if !retry.is_empty() && fetching == 0 {
                if connected {
                    // A connection got through while another couldn't connect.
                    // Retain the successful files and give the rest the line to themselves.
                    lanes = 1;
                    remaining.extend(std::mem::take(&mut retry).into_keys());
                } else {
                    for (index, error) in std::mem::take(&mut retry) {
                        if !batch.in_order && batch.files[index].required {
                            report(Report::Failed(index, error));
                            return;
                        }
                        fetched.insert(index, Err(error));
                        if !batch.in_order {
                            arrived.push_back(index);
                        }
                    }
                }
            }

            while !finishing && !(batch.stopping)() {
                let index = if batch.in_order {
                    Some(next_finish)
                } else {
                    arrived.pop_front()
                };
                let Some((index, result)) = index.and_then(|i| fetched.remove(&i).map(|r| (i, r)))
                else {
                    break;
                };
                next_finish += 1;
                match result {
                    Ok(download) => {
                        finishing = true;
                        let (send, finish) = (send.clone(), &finish);
                        scope.spawn(move || {
                            let update = worker(|| {
                                let (output, stop) = finish(index, download);
                                Update::Finished(index, output, stop)
                            });
                            let _ = send.send(update);
                        });
                    }
                    Err(error) => {
                        if batch.files[index].required {
                            stop.store(true, Ordering::Relaxed);
                            report(Report::Failed(index, error));
                            return;
                        }
                        report(Report::Failed(index, error));
                    }
                }
            }

            while !(batch.stopping)()
                && retry.is_empty()
                && fetching < lanes
                && (fetching + fetched.len() + usize::from(finishing) <= lanes
                    // Ordered work can have later files waiting for a serial retry.
                    || (fetching == 0 && !remaining.is_empty()))
            {
                let index = if let Some(index) = remaining.pop_front() {
                    index
                } else if next_fetch < batch.files.len() {
                    let index = next_fetch;
                    next_fetch += 1;
                    report(Report::Started(index));
                    bytes.start(index, &mut report);
                    index
                } else {
                    break;
                };
                if fetching == 0 {
                    motion = Motion::new();
                }
                fetching += 1;
                let (send, fetch, stop) = (send.clone(), &fetch, &stop);
                scope.spawn(move || {
                    let update = worker(|| {
                        let result = fetch(index, stop, &mut |seen| {
                            let _ = send.send(Update::Saw(index, seen));
                        });
                        Update::Fetched(index, result)
                    });
                    let _ = send.send(update);
                });
            }

            if fetching == 0 && !finishing {
                break;
            }

            match receive.recv_timeout(Duration::from_millis(20)) {
                Ok(Update::Saw(index, Seen::Bytes(size))) => {
                    stalled.remove(&index);
                    motion.moved();
                    bytes.update(index, size, false, &mut report);
                }
                Ok(Update::Saw(index, Seen::StandsStill)) => {
                    stalled.insert(index);
                }
                Ok(Update::Fetched(index, result)) => {
                    fetching -= 1;
                    stalled.remove(&index);
                    let result = match result {
                        Ok(download) => {
                            connected = true;
                            motion.moved();
                            bytes.update(index, batch.files[index].bytes, true, &mut report);
                            Ok(download)
                        }
                        Err(failure) if lanes > 1 && failure.connecting => {
                            retry.insert(index, failure.error);
                            continue;
                        }
                        Err(failure) if !batch.in_order && batch.files[index].required => {
                            stop.store(true, Ordering::Relaxed);
                            report(Report::Failed(index, failure.error));
                            break;
                        }
                        Err(failure) => Err(failure.error),
                    };
                    fetched.insert(index, result);
                    if !batch.in_order {
                        arrived.push_back(index);
                    }
                }
                Ok(Update::Finished(index, output, stop_now)) => {
                    finishing = false;
                    report(Report::Finished(index, output));
                    if stop_now {
                        break;
                    }
                }
                Ok(Update::Panicked(panic)) => {
                    stop.store(true, Ordering::Relaxed);
                    std::panic::resume_unwind(panic);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => unreachable!("sender is in scope"),
            }
            if !stalled.is_empty() && motion.notice() {
                report(Report::StandsStill);
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
}

struct StopOnExit<'a>(&'a AtomicBool);

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn worker<D, T, E>(work: impl FnOnce() -> Update<D, T, E>) -> Update<D, T, E> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(Update::Panicked)
}

struct Bytes<'a> {
    files: &'a [File],
    high: Vec<u64>,
    parts: BTreeMap<usize, u64>,
}

impl<'a> Bytes<'a> {
    fn new(files: &'a [File]) -> Self {
        Self {
            files,
            high: vec![0; files.len()],
            parts: BTreeMap::new(),
        }
    }

    fn start<T, E>(&mut self, index: usize, report: &mut impl FnMut(Report<T, E>)) {
        self.parts.entry(self.files[index].part).or_insert_with(|| {
            report(Report::Bytes {
                index,
                observed: None,
                part_done: 0,
            });
            0
        });
    }

    fn update<T, E>(
        &mut self,
        index: usize,
        bytes: u64,
        verified: bool,
        report: &mut impl FnMut(Report<T, E>),
    ) {
        let file = &self.files[index];
        let counted = if verified {
            file.bytes
        } else {
            bytes.min(file.bytes.saturating_sub(1))
        };
        let high = &mut self.high[index];
        let part = self.parts.entry(file.part).or_default();
        *part = part.saturating_add(counted.saturating_sub(*high));
        *high = (*high).max(counted);
        report(Report::Bytes {
            index,
            observed: (!verified).then_some(bytes),
            part_done: *part,
        });
    }
}

struct Motion {
    last: Instant,
    said: bool,
}

impl Motion {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            said: false,
        }
    }

    fn moved(&mut self) {
        *self = Self::new();
    }

    fn notice(&mut self) -> bool {
        self.notice_at(Instant::now())
    }

    fn notice_at(&mut self, now: Instant) -> bool {
        if !self.said && now.duration_since(self.last) >= NOTICED {
            self.said = true;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_never_counts_a_file_twice_or_finishes_before_verification() {
        let files = [
            File {
                part: 0,
                bytes: 10,
                required: true,
            },
            File {
                part: 0,
                bytes: 20,
                required: true,
            },
        ];
        let mut bytes = Bytes::new(&files);
        let mut seen = Vec::new();
        let mut report = |event: Report<(), ()>| {
            if let Report::Bytes { part_done, .. } = event {
                seen.push(part_done);
            }
        };
        bytes.start(0, &mut report);
        bytes.start(1, &mut report);
        bytes.update(0, 7, false, &mut report);
        bytes.update(1, 15, false, &mut report);
        bytes.update(0, 0, false, &mut report);
        bytes.update(0, 6, false, &mut report);
        bytes.update(0, 10, false, &mut report);
        bytes.update(0, 10, true, &mut report);
        bytes.update(1, 20, true, &mut report);
        assert_eq!(seen, [0, 7, 22, 22, 22, 24, 25, 30]);
    }

    #[test]
    fn a_batch_announces_one_stall_only_after_all_files_stop_moving() {
        let mut motion = Motion::new();
        let early = motion.last;
        motion.last += NOTICED / 2;
        assert!(!motion.notice_at(early + NOTICED), "one file still moved");
        assert!(motion.notice_at(motion.last + NOTICED));
        assert!(!motion.notice_at(motion.last + 2 * NOTICED));
        motion.moved();
        assert!(motion.notice_at(motion.last + NOTICED));
    }
}
