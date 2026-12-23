//! Giving memory that a program no longer uses back to the system.

/// Linux's standard allocator (glibc) keeps memory that a program has freed, in
/// case it needs it again. A program that once read a large file, such as the
/// whole model list, then holds hundreds of megabytes for as long as it runs.
/// This gives the free part back.
///
/// Call it after such a peak: after each time, not only the first. It works for
/// at most a few milliseconds, once in five seconds for the whole process; a
/// call in between, or beside another one, returns at once. If the peak comes
/// again and again, do the work on the same thread each time, because glibc
/// keeps a pool for each.
///
/// Does nothing on other systems, whose allocators do this by themselves.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn release_free_memory() {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    if last.is_some_and(|last| last.elapsed() < Duration::from_secs(5)) {
        return;
    }
    // SAFETY: malloc_trim takes no pointers, and glibc documents it as
    // thread-safe.
    unsafe { libc::malloc_trim(0) };
    *last = Some(Instant::now());
}

/// See the Linux version: other systems need no help.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn release_free_memory() {}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;

    fn anonymous_kib() -> usize {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .and_then(|rest| rest.trim().strip_suffix(" kB"))
            .unwrap()
            .parse()
            .unwrap()
    }

    /// The program's own blocks have to stay in place, or glibc would give the
    /// memory back by itself: one small block at the end keeps the rest.
    #[test]
    fn freed_memory_goes_back_to_the_system() {
        let mut blocks: Vec<Vec<u8>> = (0..60_000).map(|_| vec![1; 2_000]).collect();
        let full = anonymous_kib();
        let last = blocks.pop();
        drop(blocks);
        let kept = anonymous_kib();
        assert!(
            kept + 20_000 > full,
            "glibc gave it back already: {full} to {kept}"
        );
        release_free_memory();
        let after = anonymous_kib();
        assert!(
            after + 80_000 < kept,
            "{kept} KiB before, {after} KiB after"
        );
        drop(last);
    }
}
