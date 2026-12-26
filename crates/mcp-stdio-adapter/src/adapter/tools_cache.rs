//! The answers to `tools/list` that a server is not asked for again. Their JSON
//! text has a limited size for each server and for all servers together. A page
//! that doesn't fit is not kept, and the next request for it goes to the server.
//! The pages are kept as decoded values, so they take more memory than that.

use std::{
    collections::BTreeMap,
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use serde_json::Value;

use super::{CachedTools, ForwardedResponse};
use crate::constants::{SERVER_TOOLS_CACHE_BYTES, TOOLS_CACHE_BYTES};

/// Counted for every page on top of its text, so that very many small pages
/// have a limit too.
const PAGE_OVERHEAD: usize = 512;

/// The JSON text that the pages of all servers have at the moment, in bytes.
#[derive(Clone, Default)]
pub(super) struct CacheBytes(Arc<AtomicUsize>);

impl CacheBytes {
    /// `None` if so many don't fit any more.
    fn take(&self, bytes: usize) -> Option<TakenBytes> {
        // A loop, because `fetch_update` is deprecated since Rust 1.99, and
        // older versions don't have its replacement.
        let mut taken = self.0.load(Ordering::Acquire);
        loop {
            let next = taken
                .checked_add(bytes)
                .filter(|next| *next <= TOOLS_CACHE_BYTES)?;
            match self
                .0
                .compare_exchange_weak(taken, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(now) => taken = now,
            }
        }
        Some(TakenBytes {
            all: self.clone(),
            bytes,
        })
    }
}

/// A page's share. It is free again once the page is gone, whether another one
/// replaced it or changed settings ended the use of its server's entry.
struct TakenBytes {
    all: CacheBytes,
    bytes: usize,
}

impl Drop for TakenBytes {
    fn drop(&mut self) {
        self.all.0.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

struct Page {
    tools: CachedTools,
    taken: TakenBytes,
}

/// One server's pages by the cursor of the request.
#[derive(Default)]
pub(super) struct ToolsCache(BTreeMap<Option<String>, Page>);

impl ToolsCache {
    pub(super) fn get(&self, cursor: &Option<String>) -> Option<&CachedTools> {
        self.0.get(cursor).map(|page| &page.tools)
    }

    /// Keeps `answer` in place of an older one, if it fits. Returns whether
    /// anything has changed.
    pub(super) fn keep(
        &mut self,
        cursor: Option<String>,
        answer: &ForwardedResponse,
        all: &CacheBytes,
    ) -> bool {
        let had_one = self.0.remove(&cursor).is_some();
        let bytes = PAGE_OVERHEAD + cursor.as_ref().map_or(0, String::len) + size(&answer.payload);
        let taken = self.0.values().map(|page| page.taken.bytes).sum::<usize>();
        if taken + bytes > SERVER_TOOLS_CACHE_BYTES {
            return had_one;
        }
        let Some(taken) = all.take(bytes) else {
            return had_one;
        };
        let tools = CachedTools {
            kind: answer.kind,
            payload: answer.payload.clone(),
            observed_at_ms: answer.observed_at_ms,
        };
        self.0.insert(cursor, Page { tools, taken });
        true
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

/// How many bytes `value` has as JSON.
fn size(value: &Value) -> usize {
    struct Count(usize);

    impl io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut count = Count(0);
    // Neither the counting nor the writing of a JSON value can fail.
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}
