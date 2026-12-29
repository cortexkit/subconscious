//! Counts synchronous work on the calling thread, isolated from other tests.

use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    StoreOpen,
    StoreAccess,
    StoreRead,
    StoreHash,
    StoreParse,
    StoreEncode,
    StorePublish,
    StoreFlush,
    StoreReplace,
    ProgramHash,
    Schema,
    Admission,
    Projection,
    OwnerWait,
}

impl Stage {
    const ALL: [Self; 14] = [
        Self::StoreOpen,
        Self::StoreAccess,
        Self::StoreRead,
        Self::StoreHash,
        Self::StoreParse,
        Self::StoreEncode,
        Self::StorePublish,
        Self::StoreFlush,
        Self::StoreReplace,
        Self::ProgramHash,
        Self::Schema,
        Self::Admission,
        Self::Projection,
        Self::OwnerWait,
    ];
}

pub(crate) struct Timer(Stage, Option<Instant>);

pub(crate) fn time(stage: Stage) -> Timer {
    Timer(stage, measuring().then(Instant::now))
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(started) = self.1 {
            elapsed(self.0, started.elapsed());
        }
    }
}

pub(crate) fn elapsed(stage: Stage, duration: Duration) {
    count(|cost| cost.times[stage as usize] += duration);
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cost {
    pub store_reads: usize,
    pub store_bytes: u64,
    pub store_writes: usize,
    pub file_hashes: usize,
    pub access_checks: usize,
    pub schema_digests: usize,
    pub encodes: usize,
    pub projections: usize,
    pub admissions: usize,
    times: [Duration; Stage::ALL.len()],
}

thread_local! {
    static COST: RefCell<Cost> = RefCell::new(Cost::default());
    static MEASURING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct Measurement(bool);

pub(crate) fn measuring() -> bool {
    MEASURING.get()
}

pub(crate) fn begin() -> Measurement {
    Measurement(MEASURING.replace(true))
}

impl Drop for Measurement {
    fn drop(&mut self) {
        MEASURING.set(self.0);
    }
}

pub(crate) fn count(update: impl FnOnce(&mut Cost)) {
    if measuring() {
        COST.with(|slot| update(&mut slot.borrow_mut()));
    }
}

pub(crate) fn take() -> Cost {
    COST.take()
}

impl Cost {
    pub(crate) fn add(&mut self, one: Self) {
        self.store_reads += one.store_reads;
        self.store_bytes += one.store_bytes;
        self.store_writes += one.store_writes;
        self.file_hashes += one.file_hashes;
        self.access_checks += one.access_checks;
        self.schema_digests += one.schema_digests;
        self.encodes += one.encodes;
        self.projections += one.projections;
        self.admissions += one.admissions;
        for (total, duration) in self.times.iter_mut().zip(one.times) {
            *total += duration;
        }
    }

    pub(crate) fn print(self, name: &str, calls: usize, total: Duration) {
        println!("{name} ({calls}): {:.2} ms total; reads={} bytes={} writes={} file_hashes={} access_checks={} schema_digests={} encodes={} projections={} admissions={}",
            total.as_secs_f64() * 1e3, self.store_reads, self.store_bytes, self.store_writes,
            self.file_hashes, self.access_checks, self.schema_digests, self.encodes,
            self.projections, self.admissions);
        for (stage, duration) in Stage::ALL.into_iter().zip(self.times) {
            if !duration.is_zero() {
                println!("  {stage:?}: {:.2} ms", duration.as_secs_f64() * 1e3);
            }
        }
    }
}
