//! Which processes a walk must examine, and sharing one walk between
//! declarations that wait for it.
//!
//! Collect the accounting queries before a walk and check coverage against
//! the state afterward, so widening or narrowing the walk preserves the
//! answers needed to commit the declaration.

use super::*;
use std::sync::Condvar;

impl Module {
    /// Every pid this module's accounting may ask a process table about:
    /// liveness checks, trees rooted at it (sessions included) and member
    /// lookups. Ancestors need no entry: a narrowed walk covers the ancestors
    /// of everything it examines.
    pub(super) fn interest(&self, pids: &mut BTreeSet<u32>) {
        self.accounting_pids(pids);
        self.declaration_loss.root_pids(pids);
    }

    fn accounting_pids(&self, pids: &mut BTreeSet<u32>) {
        pids.extend(self.pid);
        for (root, command) in &self.roots {
            pids.insert(root.pid);
            pids.extend(command.members.iter().map(|(pid, _)| *pid));
            pids.extend(command.previous_inside.iter().map(|(pid, _)| *pid));
            pids.extend(command.cpu_floor.identities().map(|(pid, _)| pid));
            #[cfg(windows)]
            {
                pids.extend(command.fixed_inside.iter().map(|(pid, _)| *pid));
                pids.extend(command.fixed_outside.iter().map(|(pid, _)| *pid));
                pids.extend(command.member_handles.keys().map(|(pid, _)| *pid));
                pids.extend(command.pinned_cpu.iter().map(|((pid, _), _)| *pid));
                pids.extend(command.exited_at.keys().map(|(pid, _)| *pid));
            }
        }
        self.pending_pids(pids);
        pids.extend(self.omitted.keys().map(|root| root.pid));
        pids.extend(self.finished_live.keys().map(|root| root.pid));
        pids.extend(self.cpu_floor.identities().map(|(pid, _)| pid));
        pids.extend(self.cpu_model.identities().map(|(pid, _)| pid));
        pids.extend(self.group_credit.identities().map(|(pid, _)| pid));
    }

    pub(super) fn declaration_interest(&self, interest: &mut ProcessTableInterest) {
        self.accounting_pids(&mut interest.pids);
        interest
            .sessions
            .extend(self.roots.keys().map(|root| root.pid));
        // A live member can still own descendants after the command root exits.
        interest.descendants.extend(
            self.roots
                .values()
                .flat_map(|command| command.members.iter().map(|(pid, _)| *pid)),
        );
    }
}

impl Tracker {
    /// The pids every module's accounting may ask about, or `None` when the
    /// state is busy, in which case only a full walk is safe.
    pub(super) fn interest(&self) -> Option<BTreeSet<u32>> {
        let state = self.state.try_lock().ok()?;
        let pids = self.state_interest(&state);
        Some(pids)
    }

    /// The pids `state`'s modules and every module's lost roots may be
    /// asked about.
    pub(super) fn state_interest(&self, state: &State) -> BTreeSet<u32> {
        let mut pids = BTreeSet::new();
        for module in state.modules.values() {
            module.interest(&mut pids);
        }
        for losses in self
            .declaration_losses
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            losses.root_pids(&mut pids);
        }
        pids
    }
}

/// Container members are read before the walk so it examines them. A process
/// that joins the container during the walk can still be missing; its tree
/// reading is then unavailable, as when it joins after a full walk.
pub(super) fn container_pids(target: &crate::subtree_resources::Target, pids: &mut BTreeSet<u32>) {
    if target.has_container() {
        pids.extend(target.process_ids().into_iter().flatten());
    }
}

/// The pids a declaration's validation asks about beyond its module's state.
pub(super) fn declaration_interest(
    module_pid: u32,
    batch: &Declaration,
    target: &crate::subtree_resources::Target,
) -> ProcessTableInterest {
    let mut interest = ProcessTableInterest::default();
    if target.has_container() {
        interest.pids.insert(module_pid);
    } else {
        // Non-container accounting funds finishes and baselines from the
        // module's entire descendant tree, never its whole session.
        interest.descendants.insert(module_pid);
    }
    interest
        .pids
        .extend(batch.finished.iter().map(|root| root.pid));
    interest.sessions.extend(
        batch
            .started
            .iter()
            .chain(batch.known.iter().flatten())
            .map(|root| root.pid)
            .filter(|pid| *pid != module_pid),
    );
    interest
}

pub(super) fn covers(table: &ProcessTable, pids: &BTreeSet<u32>) -> bool {
    pids.iter().all(|pid| table.covers(*pid))
}

/// Share walks among callers that need the same kind of snapshot. A busy
/// state lock requires a full walk because we cannot inventory the module's
/// accounting queries. That walk must not widen requests that know their scope.
pub(super) struct SharedReads<T> {
    narrowed: ReadLane<T>,
    full: ReadLane<T>,
}

impl<T> Default for SharedReads<T> {
    fn default() -> Self {
        Self {
            narrowed: ReadLane::default(),
            full: ReadLane::default(),
        }
    }
}

impl<T> std::fmt::Debug for SharedReads<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedReads")
            .finish_non_exhaustive()
    }
}

impl<T: Clone + Default> SharedReads<T> {
    pub(super) fn read(
        &self,
        interest: Option<ProcessTableInterest>,
        read: impl FnOnce(Option<ProcessTableInterest>) -> T,
    ) -> T {
        if let Some(interest) = interest {
            self.narrowed
                .read(interest, |interest| read(Some(interest)))
        } else {
            self.full
                .read(ProcessTableInterest::default(), |_| read(None))
        }
    }
}

/// One walk per lane, shared by everyone who asked before it began.
///
/// A caller joins the next walk that has not started, so the table it gets
/// always began after it asked: a root started just before cannot be missing
/// because of an older walk. Callers that arrive while a walk runs wait for
/// it to finish, then share the following one, which reads the union of
/// their interests.
struct ReadLane<T> {
    queue: Mutex<ReadQueue<T>>,
    done: Condvar,
}

struct ReadQueue<T> {
    reading: bool,
    /// The walk the next caller joins.
    next: u64,
    /// Union of the joined callers' interests.
    wanted: ProcessTableInterest,
    waiting: BTreeMap<u64, usize>,
    results: BTreeMap<u64, T>,
}

impl<T> Default for ReadLane<T> {
    fn default() -> Self {
        Self {
            queue: Mutex::new(ReadQueue {
                reading: false,
                next: 0,
                wanted: ProcessTableInterest::default(),
                waiting: BTreeMap::new(),
                results: BTreeMap::new(),
            }),
            done: Condvar::new(),
        }
    }
}

impl<T: Clone + Default> ReadLane<T> {
    /// Join the next walk not yet begun; whoever finds no walk running starts
    /// it with `read`. A walk that panics yields `T::default()` to its waiters.
    fn read(
        &self,
        interest: ProcessTableInterest,
        read: impl FnOnce(ProcessTableInterest) -> T,
    ) -> T {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        let id = queue.next;
        queue.wanted.merge(interest);
        *queue.waiting.entry(id).or_default() += 1;
        let mut read = Some(read);
        loop {
            if let Some(result) = queue.results.get(&id).cloned() {
                let waiting = queue.waiting.entry(id).or_default();
                *waiting -= 1;
                if *waiting == 0 {
                    queue.waiting.remove(&id);
                    queue.results.remove(&id);
                }
                return result;
            }
            if !queue.reading && queue.next == id {
                queue.reading = true;
                queue.next += 1;
                let wanted = std::mem::take(&mut queue.wanted);
                drop(queue);
                let mut finish = Finish {
                    reads: self,
                    id,
                    result: None,
                };
                let walk = read.take().expect("a caller starts at most one walk");
                finish.result = Some(walk(wanted));
                drop(finish);
                queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
                continue;
            }
            queue = self.done.wait(queue).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// Publishes a walk's result, or the default when the walk unwinds, so
/// waiters never wait for a walk that will not finish.
struct Finish<'a, T: Default> {
    reads: &'a ReadLane<T>,
    id: u64,
    result: Option<T>,
}

impl<T: Default> Drop for Finish<'_, T> {
    fn drop(&mut self) {
        let mut queue = self.reads.queue.lock().unwrap_or_else(|p| p.into_inner());
        queue.reading = false;
        match self.result.take() {
            Some(result) => {
                queue.results.insert(self.id, result);
            }
            None => {
                // The walk unwound, and its caller with it: release the
                // caller's place and give everyone else the default.
                let waiting = queue.waiting.entry(self.id).or_default();
                *waiting = waiting.saturating_sub(1);
                if *waiting == 0 {
                    queue.waiting.remove(&self.id);
                } else {
                    queue.results.insert(self.id, T::default());
                }
            }
        }
        drop(queue);
        self.reads.done.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn points(pids: impl IntoIterator<Item = u32>) -> Option<ProcessTableInterest> {
        Some(ProcessTableInterest {
            pids: pids.into_iter().collect(),
            ..ProcessTableInterest::default()
        })
    }

    /// A walk that reports when it starts and waits to be released.
    fn held(
        started: mpsc::Sender<Option<ProcessTableInterest>>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
        result: u32,
    ) -> impl FnOnce(Option<ProcessTableInterest>) -> u32 {
        move |interest| {
            started.send(interest).unwrap();
            release.lock().unwrap().recv().unwrap();
            result
        }
    }

    #[cfg(unix)]
    #[test]
    fn declaration_probes_stay_with_its_module_among_thousands_of_processes() {
        use subc_os::{MemoryKind, ProcessMember, ResourceUsage};

        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let spawn = || {
            Child(
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap(),
            )
        };
        let started_child = spawn();
        let known_child = spawn();
        let root = |pid| AgentCommandRoot {
            pid,
            start_time_ms: subc_os::process_start_time_ms(pid).unwrap(),
        };
        let started = root(started_child.0.id());
        let known = root(known_child.0.id());
        let native_started = subc_os::start_time(started.pid).unwrap();
        let native_known = subc_os::start_time(known.pid).unwrap();
        let module_pid = std::process::id();
        let module_start = subc_os::start_time(module_pid).unwrap();
        const PARENT: u32 = 1 << 31;
        const FINISHED: u32 = PARENT + 1;
        const NEIGHBOR: u32 = PARENT + 2;
        let member = |pid, parent_pid, session, start_time| ProcessMember {
            pid,
            parent_pid,
            session_id: Some(session),
            start_time,
            start_time_ms: 0,
            name: "shell".to_owned(),
            resources: Some(ResourceUsage {
                cpu_user: Duration::ZERO,
                cpu_system: Duration::ZERO,
                memory_bytes: 1,
                memory_kind: MemoryKind::ResidentSet,
                swap_bytes: None,
            }),
            own_cpu_ms: Some(0),
            reaped_cpu_ms: Some(0),
        };
        for (host, shells) in [(2_000, 2), (1_500, 10), (1_500, 40)] {
            let tracker = Tracker::default();
            let mut listing = vec![
                member(PARENT, 0, PARENT, 1),
                // The module leads a session but only its descendants fund CPU.
                member(module_pid, PARENT, module_pid, module_start),
                member(started.pid, module_pid, module_pid, native_started),
                member(known.pid, module_pid, module_pid, native_known),
                // A finished entry names one identity, never its session.
                member(FINISHED, PARENT, FINISHED, native_started),
                member(NEIGHBOR, PARENT, module_pid, native_started),
            ];
            let command = |root: AgentCommandRoot, native_start| Command {
                native_start,
                members: BTreeSet::from([(root.pid, native_start)]),
                accepted_generation: 1,
                last_seen_ms: now_ms(),
                live: true,
                ..Command::default()
            };
            let mut module = Module {
                pid: Some(module_pid),
                generation: 1,
                ..Module::default()
            };
            module.roots.insert(known, command(known, native_known));
            for pid in (NEIGHBOR + 1)..(NEIGHBOR + shells - 1) {
                let accepted = AgentCommandRoot {
                    pid,
                    start_time_ms: known.start_time_ms,
                };
                module
                    .roots
                    .insert(accepted, command(accepted, native_known));
                listing.push(member(pid, module_pid, module_pid, native_known));
            }
            while listing.len() < host {
                let pid = PARENT + 100 + listing.len() as u32;
                listing.push(member(pid, NEIGHBOR, module_pid, native_started));
            }
            tracker.state.lock().unwrap().modules.extend([
                ("module".to_owned(), module),
                (
                    "neighbor".to_owned(),
                    Module {
                        pid: Some(NEIGHBOR),
                        ..Module::default()
                    },
                ),
            ]);
            let batch = Declaration {
                started: vec![started],
                known: Some(vec![known, started]),
                finished: vec![AgentCommandFinished {
                    pid: FINISHED,
                    start_time_ms: 1,
                    cpu_ms: None,
                }],
            };
            let mut old = tracker.interest().unwrap();
            old.extend([started.pid, known.pid, FINISHED]);
            let (_, old_sessions, old_resources) = ProcessTable::from_test_listing(
                &listing,
                Some(&ProcessTableInterest {
                    sessions: old,
                    ..ProcessTableInterest::default()
                }),
            );
            assert_eq!((old_sessions, old_resources), (host, host));

            let counts = Arc::new(Mutex::new(None));
            *tracker.validation_table.lock().unwrap() = Some(ValidationTable {
                input: Arc::new(ValidationInput::Listing(listing, Arc::clone(&counts))),
                first_delay: None,
                reads: Arc::default(),
            });
            let prepared = tracker
                .prepare(
                    "module",
                    1,
                    module_pid,
                    crate::subtree_resources::Target::Unavailable("no_container"),
                    batch,
                    &mut Receipt::default(),
                )
                .unwrap();
            assert!(prepared.rejected.is_empty());
            assert!(prepared.module.roots.contains_key(&started));
            assert!(prepared.module.roots.contains_key(&known));
            let probed = shells as usize + 3; // shells, module, its parent, finished PID
            assert_eq!(
                *counts.lock().unwrap(),
                Some((probed, probed)),
                "{host} listed, {shells} live shells"
            );
        }
    }

    #[test]
    fn a_retry_after_busy_state_reuses_the_walk_and_a_retry_after_a_prepared_attempt_reads_again() {
        let tracker = Tracker::default();
        let reads = tracker.inject_validation_table_for_test(
            ProcessTable::from_test_members(3, 60_000, Vec::new(), Vec::new()),
            Duration::ZERO,
        );
        let mut receipt = Receipt::default();
        let prepare = |receipt: &mut Receipt| {
            tracker.prepare(
                "busy",
                1,
                std::process::id(),
                crate::subtree_resources::Target::Unavailable("no_container"),
                Declaration::default(),
                receipt,
            )
        };
        {
            let _busy = tracker.state.lock().unwrap();
            assert!(prepare(&mut receipt).is_none());
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(prepare(&mut receipt).is_some());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the attempt after busy state reused the first walk"
        );
        assert!(prepare(&mut receipt).is_some());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "an attempt after a prepared one, as after a commit conflict, walks again"
        );
        assert_eq!(receipt.finish_until, Some(3));
    }

    #[test]
    fn arrivals_during_a_walk_share_the_next_walk_and_never_the_running_one() {
        let reads = Arc::new(SharedReads::<u32>::default());
        let (started, starts) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Arc::new(Mutex::new(wait));
        let first = {
            let reads = Arc::clone(&reads);
            let walk = held(started.clone(), Arc::clone(&wait), 1);
            std::thread::spawn(move || reads.read(points([1]), walk))
        };
        assert_eq!(starts.recv().unwrap(), points([1]));
        // Three callers arrive while the first walk runs.
        let late: Vec<_> = [2, 3, 4]
            .into_iter()
            .map(|pid| {
                let reads = Arc::clone(&reads);
                let walk = held(started.clone(), Arc::clone(&wait), 2);
                std::thread::spawn(move || reads.read(points([pid]), walk))
            })
            .collect();
        while reads
            .narrowed
            .queue
            .lock()
            .unwrap()
            .waiting
            .get(&1)
            .copied()
            != Some(3)
        {
            std::thread::yield_now();
        }
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), 1);
        assert_eq!(
            starts.recv().unwrap(),
            points([2, 3, 4]),
            "one walk reads the union of every waiting caller's interest"
        );
        release.send(()).unwrap();
        for caller in late {
            assert_eq!(
                caller.join().unwrap(),
                2,
                "no caller used the walk that began before it arrived"
            );
        }
        assert!(
            starts.try_recv().is_err(),
            "the waiting callers started only one more walk"
        );
        let queue = reads.narrowed.queue.lock().unwrap();
        assert!(queue.results.is_empty() && queue.waiting.is_empty());
    }

    #[test]
    fn a_full_walk_neither_waits_for_nor_widens_queued_narrowed_walks() {
        let reads = Arc::new(SharedReads::<u32>::default());
        let (started, starts) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Arc::new(Mutex::new(wait));
        std::thread::scope(|scope| {
            let first = scope
                .spawn(|| reads.read(points([1]), held(started.clone(), Arc::clone(&wait), 1)));
            let first_interest = starts.recv().unwrap();
            let queued = scope.spawn(|| {
                reads.read(points([2]), |interest| {
                    started.send(interest).unwrap();
                    2
                })
            });
            while reads
                .narrowed
                .queue
                .lock()
                .unwrap()
                .waiting
                .get(&1)
                .copied()
                != Some(1)
            {
                std::thread::yield_now();
            }
            let (full_started, full_starts) = mpsc::channel();
            let full_reads = &reads;
            let full = scope.spawn(move || {
                full_reads.read(None, |interest| {
                    full_started.send(interest).unwrap();
                    3
                })
            });
            let full_interest = full_starts.recv_timeout(Duration::from_secs(2));
            release.send(()).unwrap();
            assert_eq!(first.join().unwrap(), 1);
            assert_eq!(queued.join().unwrap(), 2);
            assert_eq!(first_interest, points([1]));
            assert_eq!(starts.recv().unwrap(), points([2]));
            assert_eq!(
                full_interest.unwrap(),
                None,
                "full reads run in a separate lane"
            );
            assert_eq!(full.join().unwrap(), 3);
        });
    }

    #[test]
    fn a_panicking_walk_releases_waiters_in_its_lane() {
        let reads = Arc::new(SharedReads::<Option<u32>>::default());
        let (started, starts) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let first = {
            let reads = Arc::clone(&reads);
            let started = started.clone();
            let wait = Arc::clone(&wait);
            std::thread::spawn(move || {
                reads.read(points([1]), move |interest| {
                    started.send(interest).unwrap();
                    wait.lock().unwrap().recv().unwrap();
                    Some(1)
                })
            })
        };
        starts.recv().unwrap();
        let callers: Vec<_> = [points([2]), points([3])]
            .into_iter()
            .map(|interest| {
                let reads = Arc::clone(&reads);
                let started = started.clone();
                std::thread::spawn(move || {
                    reads.read(interest, move |interest| {
                        started.send(interest).unwrap();
                        panic!("walk failed");
                    })
                })
            })
            .collect();
        while reads
            .narrowed
            .queue
            .lock()
            .unwrap()
            .waiting
            .get(&1)
            .copied()
            != Some(2)
        {
            std::thread::yield_now();
        }
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Some(1));
        assert_eq!(starts.recv().unwrap(), points([2, 3]));
        let outcomes: Vec<_> = callers.into_iter().map(|caller| caller.join()).collect();
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_err()).count(),
            1,
            "only the caller whose walk panicked unwinds"
        );
        assert!(outcomes
            .into_iter()
            .flatten()
            .all(|result| result.is_none()));
        let queue = reads.narrowed.queue.lock().unwrap();
        assert!(queue.results.is_empty() && queue.waiting.is_empty() && !queue.reading);
    }
}
