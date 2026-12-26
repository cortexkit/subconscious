//! Watching a file grow while `curl` or PowerShell downloads it.
//!
//! These programs give up on a connection that delivers nothing, and try again.
//! They say nothing about it until the last try has failed, and that takes
//! minutes. So the person hears it from here.

use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

/// How long a download waits for a connection.
pub(super) const CONNECT: Duration = Duration::from_secs(30);
/// How long it waits for the next byte. A slow connection never meets this.
pub(super) const STILL: Duration = Duration::from_secs(60);
/// How often it tries again.
pub(super) const RETRIES: u32 = 3;
/// `curl` measures over the last seconds, so it gives up a little after
/// [`STILL`]. Whoever still runs after this time is trying again. The last try
/// has ended by then, and its failure says how the download ended.
const NOTICED: Duration = STILL.saturating_add(Duration::from_secs(10));
const LOOK_EVERY: Duration = Duration::from_millis(500);

pub(super) const STANDS_STILL: &str = "The download stands still. Trying again.";

/// What the watch sees.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Seen {
    /// The file has another size. A new try begins with an empty one.
    Bytes(u64),
    StandsStill,
}

/// Run `download` on a second thread and watch `file` on this one.
pub(super) fn watched<T: Send>(
    file: &Path,
    download: impl FnOnce() -> T + Send,
    seen: &mut dyn FnMut(Seen),
) -> thread::Result<T> {
    thread::scope(|scope| {
        let download = scope.spawn(download);
        follow(file, || download.is_finished(), seen);
        download.join()
    })
}

/// Watch `file` until the download of another thread has finished.
pub(super) fn follow(file: &Path, finished: impl Fn() -> bool, seen: &mut dyn FnMut(Seen)) {
    follow_for(file, NOTICED, LOOK_EVERY, finished, seen);
}

fn follow_for(
    file: &Path,
    noticed: Duration,
    look_every: Duration,
    finished: impl Fn() -> bool,
    seen: &mut dyn FnMut(Seen),
) {
    let mut size = 0;
    let mut changed = Instant::now();
    let mut looked = changed;
    let mut said = false;
    while !finished() {
        thread::sleep(Duration::from_millis(20).min(look_every));
        if looked.elapsed() < look_every {
            continue;
        }
        looked = Instant::now();
        let now = fs::metadata(file).map_or(0, |info| info.len());
        if now != size {
            (size, changed, said) = (now, looked, false);
            seen(Seen::Bytes(now));
        } else if !said && changed.elapsed() >= noticed {
            said = true;
            seen(Seen::StandsStill);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_that_stands_still_is_named_once_for_each_time() {
        let root = cortexkit_test_support::ScratchDir::new("download-watch");
        let file = root.join("part.zip");
        let mut seen = Vec::new();
        let short = Duration::from_millis(1);
        thread::scope(|scope| {
            let download = scope.spawn(|| {
                let wait = || thread::sleep(Duration::from_millis(400));
                fs::write(&file, "half").unwrap();
                wait();
                // The next try begins anew.
                fs::write(&file, "").unwrap();
                wait();
                fs::write(&file, "the whole file").unwrap();
                thread::sleep(Duration::from_millis(100));
            });
            let noticed = Duration::from_millis(200);
            follow_for(
                &file,
                noticed,
                short,
                || download.is_finished(),
                &mut |it| {
                    seen.push(it);
                },
            );
        });
        assert_eq!(
            seen,
            [
                Seen::Bytes(4),
                Seen::StandsStill,
                Seen::Bytes(0),
                Seen::StandsStill,
                Seen::Bytes(14),
            ]
        );
    }

    /// Otherwise the last try would be announced and then fail at once.
    #[test]
    fn the_last_try_has_ended_before_it_is_called_a_new_one() {
        assert!(NOTICED > STILL + Duration::from_secs(5));
        assert!(NOTICED > CONNECT);
    }
}
