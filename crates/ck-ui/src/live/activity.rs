//! The activity ledger as the live layer holds it for the Activity screen
//! and Home: the entries loaded so far, how to load more, where the feed
//! resumes from, and the rows they make once merged with process exits.
//!
//! The ledger is read newest first, a page at a time, and then followed
//! with a subscription from the head the first page reported. Loaded
//! entries are one contiguous run of seqs, except where the daemon no
//! longer keeps the entries between two runs; a label row marks each such
//! place. At most [`CAP`] rows (entries and exits; labels don't count)
//! stay loaded: past that, the rows farthest from the view are dropped, so
//! the person's row always stays.
//!
//! Merging is by each entry's identity, (daemon incarnation, seq), so an
//! entry read twice (a page that overlaps the feed, a replay after a
//! resubscribe) shows once. Seq is one order across daemon incarnations:
//! a restarted daemon numbers on from the highest seq it could read. An
//! older version that couldn't read the newest entries has given their
//! seqs out again, so two entries can have the same one.

use std::collections::{BTreeSet, HashMap, HashSet};

use futures_util::future::BoxFuture;
use subc_control::{
    ActivityCursor, ActivityEntry as WireActivity, ActivityQueryResponse,
    ACTIVITY_CURSOR_INCARNATION_MISMATCH, ACTIVITY_CURSOR_TOO_OLD, ACTIVITY_SUBSCRIBER_LAGGED,
};

use super::{map, State};
use crate::model::{ActivityKey, ActivityLog, Fault, ProcessEvent};
use crate::time::Timestamp;

/// How many entries one `activity.query` page asks for.
pub const PAGE: u32 = 100;

/// The most rows (entries and exits, a restart pair as one) kept loaded.
pub const CAP: usize = 2_000;

/// How many of the newest entries Home's activity list is built from.
const HOME_ENTRIES: usize = 200;

/// Where older entries come from next.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Older {
    /// No page has been read yet.
    #[default]
    Unread,
    /// The next older page starts below this seq (`activity.query`'s
    /// exclusive `cursor`).
    From(u64),
    /// The oldest loaded entry is the start of retained history.
    Exhausted,
}

/// The ledger as loaded, and the feed's position.
#[derive(Clone, Debug, Default)]
pub struct ActivityLedger {
    /// Loaded entries, newest first: by seq, then by daemon incarnation.
    pub entries: Vec<WireActivity>,
    /// Seqs of loaded entries with a "no longer kept" gap directly below
    /// them: the entries between them and the next loaded one are gone.
    pub gaps: BTreeSet<u64>,
    pub older: Older,
    /// Whether newer entries than the first loaded one exist but were
    /// dropped while the person read older pages. While they are, live
    /// entries aren't added (the loaded rows stay one range); the newest
    /// are read again when the view returns to the top.
    pub newest_dropped: bool,
    /// The last position the feed reached, where a new subscription
    /// resumes.
    pub head: Option<ActivityCursor>,
    /// Whether a subscription is open now.
    pub open: bool,
    /// The row the Activity view is on (its selection); `None` for the top.
    pub anchor: Option<ActivityKey>,
    /// The view reached the oldest loaded row and wants the next older
    /// page.
    pub want_older: bool,
    /// A refill that hasn't read all it has to: the feed was closed, a page
    /// failed or the person's row had to stay. The next one takes it up, or
    /// what it left out would never be asked for.
    unfinished: Option<Refill>,
}

/// A refill from the top in progress: the newest pages, read until they
/// reach an entry already loaded, or through all of those when another daemon
/// incarnation answers.
#[derive(Clone, Debug, Default)]
pub struct Refill {
    /// The newest seq loaded when the refill began; `None` when nothing was
    /// loaded, and the first page is all there is to read.
    stop_at: Option<u64>,
    /// The lowest seq this refill added.
    lowest: Option<u64>,
    /// Whether this refill replaces the feed's head with the first page's
    /// (the old one was refused, or there was none).
    take_head: bool,
    /// Whether a page has been applied.
    started: bool,
    /// Whether a page has reached an entry already loaded.
    joined: bool,
    /// Whether the refill goes on through all that is loaded. Between the
    /// incarnation that wrote it and the one that answers now, another can
    /// have given loaded seqs out again, and only reading them again shows it.
    recheck: bool,
}

/// What a row of the list stands for, by its place in the ledger's entries or
/// in the process exits. Enough to count and place rows without writing them
/// out, which copies every entry's texts and details.
#[derive(Clone, Copy)]
enum Slot {
    Entry {
        entry: usize,
        /// The start entry a restart is read with.
        started: Option<usize>,
    },
    /// The label below this entry.
    Gap(usize),
    Exit(usize),
}

impl Slot {
    /// Whether the row counts toward [`CAP`], as its
    /// [`counts`](crate::model::ActivityRow::counts) says.
    fn counts(&self) -> bool {
        !matches!(self, Slot::Gap(_))
    }
}

impl ActivityLedger {
    fn order(e: &WireActivity) -> (std::cmp::Reverse<u64>, &str) {
        (std::cmp::Reverse(e.seq), e.daemon_incarnation.as_str())
    }

    /// Adds `e` where it belongs in seq order. Returns false when it was
    /// already loaded.
    fn insert(&mut self, e: WireActivity) -> bool {
        match self
            .entries
            .binary_search_by(|x| Self::order(x).cmp(&Self::order(&e)))
        {
            Ok(_) => false,
            Err(at) => {
                self.entries.insert(at, e);
                true
            }
        }
    }

    fn top_seq(&self) -> Option<u64> {
        self.entries.first().map(|e| e.seq)
    }

    fn oldest_seq(&self) -> Option<u64> {
        self.entries.last().map(|e| e.seq)
    }

    /// Whether an entry with this seq is loaded, of any daemon incarnation.
    fn has_seq(&self, seq: u64) -> bool {
        self.entries.binary_search_by(|e| seq.cmp(&e.seq)).is_ok()
    }

    /// Whether the feed has to start with a refill: nothing says where it
    /// resumes, or the last refill didn't finish.
    pub fn refill_due(&self) -> bool {
        self.head.is_none() || self.unfinished.is_some()
    }

    /// Starts a refill from the top: the newest page, then older ones until
    /// they reach what is loaded. After an unfinished refill that is what was
    /// loaded before it, as far as it still is.
    pub fn begin_refill(&self, take_head: bool) -> Refill {
        let unfinished = self.unfinished.clone().unwrap_or_default();
        Refill {
            stop_at: match unfinished.stop_at {
                Some(stop) => self.top_seq().map(|top| top.min(stop)),
                None => self.top_seq(),
            },
            lowest: unfinished.lowest,
            take_head: take_head || self.head.is_none(),
            started: false,
            joined: false,
            recheck: unfinished.recheck,
        }
    }

    /// Merges one page of a refill. Returns the cursor of the next page to
    /// read, or `None` when the refill is done: it reached a loaded entry
    /// (the oldest one when it rechecks them all), or history ended first
    /// (and a gap label now separates the ranges).
    fn refill_page(&mut self, refill: &mut Refill, page: ActivityQueryResponse) -> Option<u64> {
        if refill.take_head && !refill.started {
            let before = self.head.replace(page.head.clone());
            refill.recheck |= before
                .is_some_and(|before| before.daemon_incarnation != page.head.daemon_incarnation);
        }
        refill.started = true;
        refill.joined |= match refill.stop_at {
            None => true,
            Some(stop) => page.entries.iter().any(|e| e.seq <= stop),
        };
        let page_lowest = page.entries.iter().map(|e| e.seq).min();
        for e in page.entries {
            // Below the loaded top the loaded range already says what is
            // kept; adding there could fill a gap the label marks. Only
            // another incarnation's entry with a loaded seq is still missing.
            if refill.stop_at.is_some_and(|stop| e.seq <= stop) {
                if self.has_seq(e.seq) {
                    self.insert(e);
                }
                continue;
            }
            refill.lowest = Some(refill.lowest.map_or(e.seq, |l| l.min(e.seq)));
            self.insert(e);
        }
        if refill.stop_at.is_none() {
            self.older = page.cursor.map_or(Older::Exhausted, Older::From);
        }
        let ended = page.cursor.is_none();
        if !refill.joined && ended {
            if let Some(lowest) = refill.lowest {
                self.gaps.insert(lowest);
            }
        }
        let oldest = self.oldest_seq();
        let done = if refill.recheck {
            // The next page starts below the cursor, so below all of these.
            page.cursor <= oldest
        } else {
            refill.joined
        };
        if !done && !ended {
            self.unfinished = Some(refill.clone());
            return page.cursor;
        }
        if refill.recheck && self.older == Older::Exhausted {
            // Another incarnation can also have recorded entries below what
            // was the start of history. The older pages bring those.
            if let Some(oldest) = oldest {
                if !ended || page_lowest.is_some_and(|lowest| lowest < oldest) {
                    self.older = Older::From(oldest);
                }
            }
        }
        self.unfinished = None;
        self.newest_dropped = false;
        None
    }

    /// Merges an older page, read with the previous reply's cursor.
    fn older_page(&mut self, page: ActivityQueryResponse) {
        for e in page.entries {
            self.insert(e);
        }
        self.older = page.cursor.map_or(Older::Exhausted, Older::From);
    }

    /// Takes one entry from the subscription. It moves the head; it is added
    /// unless the newest entries are dropped, when it will be read with them
    /// once the view returns to the top.
    fn live(&mut self, e: WireActivity) {
        self.head = Some(ActivityCursor {
            daemon_incarnation: e.daemon_incarnation.clone(),
            seq: e.seq,
        });
        if !self.newest_dropped {
            self.insert(e);
        }
    }

    /// The loaded rows, newest first: each contiguous run of entries (a
    /// restart and its start as one row), a label where entries are no
    /// longer kept, and the process exits that fall inside the loaded time.
    ///
    /// An exit older than the oldest loaded entry is held back until paging
    /// reaches its time or history is exhausted, so it never shows above
    /// entries not yet read. While the newest entries are dropped, exits
    /// newer than the newest loaded entry are held back the same way.
    pub fn rows(&self, exits: &[ProcessEvent], names: &HashMap<String, String>) -> ActivityLog {
        let row = |slot: Slot| match slot {
            Slot::Entry { entry, started } => {
                let started = started.map(|s| &self.entries[s]);
                map::ledger_row(&self.entries[entry], started, names)
            }
            Slot::Gap(entry) => map::gap_row(self.entries[entry].seq, self.entry_at(entry)),
            Slot::Exit(exit) => map::exit_row(&exits[exit]),
        };
        ActivityLog {
            rows: self.slots(exits).into_iter().map(row).collect(),
            history_exhausted: self.older == Older::Exhausted,
            newer_unloaded: self.newest_dropped,
        }
    }

    fn entry_at(&self, entry: usize) -> Timestamp {
        Timestamp::from_unix_millis(self.entries[entry].at_ms as i64)
    }

    /// What each of [`rows`](Self::rows) stands for, in their order.
    fn slots(&self, exits: &[ProcessEvent]) -> Vec<Slot> {
        // The rows of one contiguous run of entries.
        let run = |entries: std::ops::Range<usize>| {
            let start = entries.start;
            let (partner, taken) = map::restart_pairs(&self.entries[entries]);
            (0..taken.len())
                .filter(move |i| !taken[*i])
                .map(move |i| Slot::Entry {
                    entry: start + i,
                    started: partner.get(&i).map(|j| start + j),
                })
        };
        let mut ledger_slots = Vec::with_capacity(self.entries.len());
        let mut start = 0;
        for (i, e) in self.entries.iter().enumerate() {
            let ends_seq = self.entries.get(i + 1).is_some_and(|n| n.seq != e.seq);
            if self.gaps.contains(&e.seq) && ends_seq {
                ledger_slots.extend(run(start..i + 1));
                ledger_slots.push(Slot::Gap(i));
                start = i + 1;
            }
        }
        ledger_slots.extend(run(start..self.entries.len()));

        let exhausted = self.older == Older::Exhausted;
        let last = self.entries.len().checked_sub(1);
        let floor = last.map(|last| self.entry_at(last));
        let ceiling = last
            .filter(|_| self.newest_dropped)
            .map(|_| self.entry_at(0));
        let placed = exits.iter().enumerate().filter(|(_, x)| {
            let above_floor = exhausted || floor.is_some_and(|f| x.at >= f);
            above_floor && ceiling.is_none_or(|c| x.at <= c)
        });
        // Both lists run newest first: each exit goes above the first entry
        // row older than it.
        let mut placed = placed.peekable();
        let mut slots = Vec::with_capacity(ledger_slots.len());
        for slot in ledger_slots {
            if let Slot::Entry { entry, .. } | Slot::Gap(entry) = slot {
                let at = self.entry_at(entry);
                while let Some((exit, _)) = placed.next_if(|(_, x)| x.at > at) {
                    slots.push(Slot::Exit(exit));
                }
            }
            slots.push(slot);
        }
        slots.extend(placed.map(|(exit, _)| Slot::Exit(exit)));
        slots
    }

    /// Whether `key` names the row of `slot`, as its
    /// [`is`](crate::model::ActivityRow::is) says.
    fn slot_is(&self, slot: &Slot, exits: &[ProcessEvent], key: &ActivityKey) -> bool {
        let named = |entry: usize, incarnation: &str, seq: u64| {
            let e = &self.entries[entry];
            e.seq == seq && e.daemon_incarnation == incarnation
        };
        match (slot, key) {
            (Slot::Entry { entry, started }, ActivityKey::Entry { incarnation, seq }) => {
                named(*entry, incarnation, *seq)
                    || started.is_some_and(|started| named(started, incarnation, *seq))
            }
            (Slot::Entry { entry, .. }, ActivityKey::Group { incarnation, seq }) => {
                named(*entry, incarnation, *seq)
            }
            (Slot::Gap(entry), ActivityKey::Gap { below_seq }) => {
                self.entries[*entry].seq == *below_seq
            }
            (Slot::Exit(exit), ActivityKey::Exit { module, at }) => {
                exits[*exit].module == *module && exits[*exit].at == *at
            }
            _ => false,
        }
    }

    /// Drops rows past [`CAP`], keeping the ones nearest the anchor: the
    /// oldest go while the view is near the top, the newest while it is on
    /// older pages. Returns whether any of the newest went.
    fn trim(&mut self, exits: &[ProcessEvent]) -> bool {
        if self.entries.len() + exits.len() <= CAP {
            return false;
        }
        let mut counted = self.slots(exits);
        counted.retain(Slot::counts);
        let n = counted.len();
        if n <= CAP {
            return false;
        }
        let anchor = self
            .anchor
            .as_ref()
            .and_then(|k| counted.iter().position(|s| self.slot_is(s, exits, k)))
            .unwrap_or(0);
        let lo = anchor.saturating_sub(CAP / 2).min(n - CAP);
        let mut keep = vec![true; self.entries.len()];
        for slot in counted[..lo].iter().chain(&counted[lo + CAP..]) {
            if let Slot::Entry { entry, started } = *slot {
                keep[entry] = false;
                if let Some(started) = started {
                    keep[started] = false;
                }
            }
        }
        let mut marks = keep.into_iter();
        let mut gone_seqs = HashSet::new();
        self.entries.retain(|e| {
            let keep = marks.next().expect("one mark for each entry");
            if !keep {
                gone_seqs.insert(e.seq);
            }
            keep
        });
        let dropped_newest = lo > 0;
        if dropped_newest {
            self.newest_dropped = true;
        }
        if lo + CAP < n {
            if let Some(oldest) = self.oldest_seq() {
                // The next page starts below its cursor, so it has to include
                // the oldest loaded seq if another entry with it was dropped.
                let split = gone_seqs.contains(&oldest);
                self.older = Older::From(oldest + u64::from(split));
            }
        }
        // A label marks the place between two loaded ranges; one with no
        // loaded entry on either side marks nothing.
        let oldest = self.oldest_seq();
        let loaded: HashSet<u64> = self.entries.iter().map(|e| e.seq).collect();
        self.gaps
            .retain(|s| loaded.contains(s) && oldest.is_some_and(|o| o < *s));
        dropped_newest
    }
}

impl State {
    /// Process exits as the Activity list shows them: the spawn feed's and
    /// the retained ones, the same exit from both listed once.
    pub fn activity_exits(&self) -> Vec<ProcessEvent> {
        let retained: Vec<ProcessEvent> = self.terminals.values().flatten().cloned().collect();
        map::process_exits(&self.process_events, &retained)
    }

    /// The Activity list's rows as now loaded.
    pub fn activity_log(&self, names: &HashMap<String, String>) -> ActivityLog {
        self.ledger.rows(&self.activity_exits(), names)
    }

    /// Home's activity list: the newest loaded entries.
    pub fn home_activity(
        &self,
        names: &HashMap<String, String>,
    ) -> Vec<crate::model::ActivityEntry> {
        let n = self.ledger.entries.len().min(HOME_ENTRIES);
        map::activity_rows(&self.ledger.entries[..n], names)
    }

    fn activity_read(&mut self, at: Timestamp) {
        self.activity.set((), at);
    }

    /// Records one page of a refill from the top, read at `at`, and returns
    /// the cursor of the next page to read, if the refill goes on. A refill
    /// stops early when keeping its rows would drop the person's row: the
    /// rest is read when the view returns to the top.
    pub fn record_refill_page(
        &mut self,
        refill: &mut Refill,
        page: ActivityQueryResponse,
        at: Timestamp,
    ) -> Option<u64> {
        let next = self.ledger.refill_page(refill, page);
        self.activity_read(at);
        let exits = self.activity_exits();
        if self.ledger.trim(&exits) {
            return None;
        }
        next
    }

    /// Records an older page, read at `at`.
    pub fn record_older_page(&mut self, page: ActivityQueryResponse, at: Timestamp) {
        self.ledger.older_page(page);
        self.activity_read(at);
        let exits = self.activity_exits();
        self.ledger.trim(&exits);
    }

    /// Records one entry from the subscription, received at `at`.
    pub fn record_live_activity(&mut self, e: WireActivity, at: Timestamp) {
        self.ledger.live(e);
        self.activity_read(at);
        let exits = self.activity_exits();
        self.ledger.trim(&exits);
    }

    /// Records that the subscription opened at `at`, which counts as hearing
    /// from the feed. An open feed never ages, however quiet.
    pub fn record_feed_open(&mut self, at: Timestamp) {
        self.ledger.open = true;
        self.activity.at = at;
        self.activity.error = None;
    }

    /// Where the Activity view is: the row it is on, and whether it reached
    /// the oldest loaded row and wants the next older page.
    pub fn set_activity_view(&mut self, anchor: Option<ActivityKey>, older: bool) {
        self.ledger.anchor = anchor;
        if older {
            self.ledger.want_older = true;
        }
    }

    /// The cursor of the older page the view asked for, if one is due: the
    /// view asked, a page has been read, and history goes on. Asking is
    /// answered once.
    pub fn take_older_wanted(&mut self) -> Option<u64> {
        if !std::mem::take(&mut self.ledger.want_older) {
            return None;
        }
        match self.ledger.older {
            Older::From(c) => Some(c),
            _ => None,
        }
    }

    /// Whether the newest entries were dropped and the view is back at the
    /// top, so they are due to be read again.
    pub fn top_refill_wanted(&self) -> bool {
        if !self.ledger.newest_dropped {
            return false;
        }
        let Some(anchor) = &self.ledger.anchor else {
            return true;
        };
        let exits = self.activity_exits();
        self.ledger
            .slots(&exits)
            .iter()
            .find(|slot| slot.counts())
            .is_some_and(|slot| self.ledger.slot_is(slot, &exits, anchor))
    }
}

// ---- the ledger's source ---------------------------------------------------------

/// Why a feed ended, or couldn't open.
#[derive(Debug)]
pub enum FeedEnd {
    /// The stream ended without an error, as it does when the connection
    /// goes away.
    Ended,
    /// The daemon dropped a subscriber that fell behind. Subscribing again
    /// from the last head replays what was missed.
    Lagged,
    /// The daemon refused the cursor: it belongs to another daemon
    /// incarnation, or entries after it have left the daemon's replay
    /// ring. The newest pages are read instead, down to what is loaded.
    CursorRefused,
    Failed(Fault),
}

impl FeedEnd {
    /// Sorts a failure by the daemon's refusal code; any other failure is
    /// `fault`.
    pub fn from_code(code: Option<&str>, fault: Fault) -> FeedEnd {
        match code {
            Some(ACTIVITY_CURSOR_TOO_OLD | ACTIVITY_CURSOR_INCARNATION_MISMATCH) => {
                FeedEnd::CursorRefused
            }
            Some(ACTIVITY_SUBSCRIBER_LAGGED) => FeedEnd::Lagged,
            _ => FeedEnd::Failed(fault),
        }
    }
}

/// Where ledger pages and the live feed come from: the daemon, or a
/// scripted ledger in tests.
pub trait LedgerSource: Send + Sync {
    /// One `activity.query` page of up to [`PAGE`] entries, newest first,
    /// below `cursor` when given.
    fn query(&self, cursor: Option<u64>) -> BoxFuture<'_, Result<ActivityQueryResponse, Fault>>;
    /// `activity.subscribe` from just after `since`.
    fn subscribe(
        &self,
        since: Option<ActivityCursor>,
    ) -> BoxFuture<'_, Result<Box<dyn LedgerFeed>, FeedEnd>>;
}

/// An open activity subscription.
pub trait LedgerFeed: Send {
    /// The next entry, or why the feed ended.
    fn next(&mut self) -> BoxFuture<'_, Result<WireActivity, FeedEnd>>;
}
