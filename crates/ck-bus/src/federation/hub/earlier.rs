//! The stored messages of an earlier time as the hub.
//!
//! A hub starts with empty account-wide streams, and every module on every computer fills
//! them again from its own store. A computer that was the hub before still has the streams of
//! that time. Before it serves as a new hub, they go to `nats-hub/earlier/<unix ms>/`, and a
//! week later they are deleted. A move inside one file system can't stop halfway through a
//! stream, and a person can still get at the files.
//!
//! The inboxes (`HUB_INBOX_*`) stay: they hold messages that a computer hasn't fetched yet,
//! and ck-bus drains and deletes them itself.
//!
//! NATS keeps a stream at `<store_dir>/jetstream/<account>/streams/<stream>/`. Everything
//! here refuses a layout that it doesn't know, because streams it doesn't see would come back
//! under the new hub's id.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use cortexkit_lease::sync_dir;
use nkeys::KeyPair;

/// How long the streams of an earlier hub are kept.
pub const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const EARLIER_DIR: &str = "earlier";
const INBOX_PREFIX: &str = "HUB_INBOX_";
/// NATS puts this folder under its `store_dir`.
const NATS_JETSTREAM: &str = "jetstream";
/// Where NATS keeps certificate status answers, beside its streams. It makes the folder when
/// it reads changed settings for the first time, so nearly every hub has it.
const NATS_CERTIFICATE_STATUS: &str = "ocsp";
/// Where NATS prepares a snapshot, beside the accounts. It empties the folder at each start.
const NATS_SNAPSHOT_STAGING: &str = ".snap-staging";
const NATS_STREAMS: &str = "streams";
/// Where NATS unpacks a restored snapshot, beside `streams`.
const NATS_SNAPSHOTS: &str = "snapshots";

/// A durable request uses the same archive after resuming, so start with an unused name.
pub(super) fn unused_archive_time(hub_dir: &Path, mut at_ms: u64) -> Result<u64, String> {
    loop {
        let target = hub_dir.join(EARLIER_DIR).join(at_ms.to_string());
        if !target.try_exists().map_err(at(&target))? {
            return Ok(at_ms);
        }
        at_ms = at_ms
            .checked_add(1)
            .ok_or("no unused hub archive timestamp")?;
    }
}

pub(super) fn archive_count(hub_dir: &Path, at_ms: u64) -> Result<usize, String> {
    let target = hub_dir.join(EARLIER_DIR).join(at_ms.to_string());
    if target.try_exists().map_err(at(&target))? {
        folders(&target).map(|streams| streams.len())
    } else {
        Ok(0)
    }
}

/// Moves every stream of `hub_account` except the inboxes out of the server's store at
/// `js_dir`, and says how many it moved. No server may run on that store. A move that stopped
/// halfway goes on with the next call.
pub fn set_aside_streams(
    hub_dir: &Path,
    js_dir: &Path,
    hub_account: &str,
    now_ms: u64,
) -> Result<usize, String> {
    let Some(streams) = streams_dir(js_dir, hub_account)? else {
        return Ok(0);
    };
    let leaving: Vec<_> = folders(&streams)?
        .into_iter()
        .filter(|name| !is_inbox(name))
        .collect();
    let earlier = hub_dir.join(EARLIER_DIR);
    let target = earlier.join(now_ms.to_string());
    if !leaving.is_empty() {
        fs::create_dir_all(&target).map_err(at(&target))?;
        for name in &leaving {
            let from = streams.join(name);
            fs::rename(&from, target.join(name)).map_err(at(&from))?;
        }
    }
    // A resumed move may have no files left but still need to flush its destination.
    if target.try_exists().map_err(at(&target))? {
        for dir in [&target, &earlier, hub_dir] {
            sync_dir(dir).map_err(at(dir))?;
        }
    }
    // Also when nothing was left to move: an earlier call can have moved the streams and
    // stopped before this. Without it a power cut could bring them back later.
    sync_dir(&streams).map_err(at(&streams))?;
    Ok(leaving.len())
}

/// Deletes the streams that were set aside more than [`KEPT_FOR`] ago. Only folders with
/// exactly the names that [`set_aside_streams`] gives are touched. Returns what couldn't be
/// deleted, which the next call tries again.
pub fn delete_old(hub_dir: &Path, now_ms: u64) -> Vec<String> {
    let earlier = hub_dir.join(EARLIER_DIR);
    let names = match folders(&earlier) {
        Ok(names) => names,
        Err(_) if !earlier.exists() => return Vec::new(),
        Err(error) => return vec![error],
    };
    let kept_for = u64::try_from(KEPT_FOR.as_millis()).unwrap_or(u64::MAX);
    names
        .iter()
        .filter_map(|name| name.to_str())
        .filter(|name| {
            name.parse::<u64>().is_ok_and(|set_aside| {
                // `+5` and `005` are numbers too, but no names that were given here.
                set_aside.to_string() == **name && set_aside.saturating_add(kept_for) < now_ms
            })
        })
        .filter_map(|name| {
            let path = earlier.join(name);
            fs::remove_dir_all(&path).map_err(at(&path)).err()
        })
        .collect()
}

/// The folder with the hub account's streams, or `None` when no server ever stored any.
fn streams_dir(js_dir: &Path, hub_account: &str) -> Result<Option<PathBuf>, String> {
    let unknown = |dir: &Path, what: String| format!("{}: {what}", dir.display());
    if !js_dir.exists() {
        return Ok(None);
    }
    let mut found = false;
    for name in folders(js_dir)? {
        if name != NATS_JETSTREAM && name != NATS_CERTIFICATE_STATUS {
            return Err(unknown(js_dir, format!("unexpected folder {name:?}")));
        }
        found |= name == NATS_JETSTREAM;
    }
    if !found {
        return Ok(None);
    }
    let accounts = js_dir.join(NATS_JETSTREAM);
    let mut found = false;
    for name in folders(&accounts)? {
        let is_account = name.to_str().is_some_and(is_account_key);
        if !is_account && name != NATS_SNAPSHOT_STAGING {
            return Err(unknown(&accounts, format!("unexpected folder {name:?}")));
        }
        // Another account's streams stay. This hub's server doesn't know that account, so
        // nobody can read them.
        found |= name == hub_account;
    }
    if !found {
        return Ok(None);
    }
    let account = accounts.join(hub_account);
    let mut found = false;
    for name in folders(&account)? {
        if name != NATS_STREAMS && name != NATS_SNAPSHOTS {
            return Err(unknown(&account, format!("unexpected folder {name:?}")));
        }
        found |= name == NATS_STREAMS;
    }
    Ok(found.then(|| account.join(NATS_STREAMS)))
}

fn is_inbox(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(INBOX_PREFIX))
}

fn is_account_key(name: &str) -> bool {
    name.starts_with('A') && KeyPair::from_public_key(name).is_ok()
}

/// The names of the folders in `dir`. Files are skipped, because a stream is always a folder
/// and a file manager leaves files of its own. A link is refused: what it leads to may be on
/// another disk or belong to somebody else.
fn folders(dir: &Path) -> Result<Vec<std::ffi::OsString>, String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(at(dir))? {
        let entry = entry.map_err(at(dir))?;
        let kind = entry.file_type().map_err(at(dir))?;
        if kind.is_symlink() {
            return Err(format!("{} is a link", entry.path().display()));
        }
        if kind.is_dir() {
            names.push(entry.file_name());
        }
    }
    Ok(names)
}

fn at(path: &Path) -> impl Fn(io::Error) -> String + '_ {
    move |error| format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    struct Hub {
        dir: tempfile::TempDir,
        account: String,
    }

    impl Hub {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                account: KeyPair::new_account().public_key(),
            }
        }

        fn hub_dir(&self) -> &Path {
            self.dir.path()
        }

        fn js_dir(&self) -> PathBuf {
            self.hub_dir().join("js")
        }

        fn streams(&self) -> PathBuf {
            self.js_dir()
                .join("jetstream")
                .join(&self.account)
                .join("streams")
        }

        fn stream(&self, name: &str) {
            let msgs = self.streams().join(name).join("msgs");
            fs::create_dir_all(&msgs).unwrap();
            fs::write(msgs.join("1.blk"), name).unwrap();
            // As a real server leaves it.
            fs::create_dir_all(self.js_dir().join("ocsp")).unwrap();
        }

        fn set_aside(&self) -> Result<usize, String> {
            set_aside_streams(self.hub_dir(), &self.js_dir(), &self.account, NOW)
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn every_stream_but_the_inboxes_is_set_aside_with_its_messages() {
        let hub = Hub::new();
        let inboxes = [
            "HUB_INBOX_0123456789abcdef0123456789abcdef",
            "HUB_INBOX_0123456789abcdef0123456789abcdef_0f1e2d3c4b5a6978",
        ];
        for name in ["HUB_IDLOG", "KV_residence", "A_LATER_VERSIONS_STREAM"] {
            hub.stream(name);
        }
        for name in inboxes {
            hub.stream(name);
        }
        // Another account's streams, which no server of this hub serves.
        let other = hub
            .js_dir()
            .join("jetstream")
            .join(KeyPair::new_account().public_key())
            .join("streams/HUB_IDLOG");
        fs::create_dir_all(&other).unwrap();

        assert_eq!(hub.set_aside(), Ok(3));
        assert_eq!(names(&hub.streams()), inboxes);
        let earlier = hub.hub_dir().join("earlier").join(NOW.to_string());
        assert_eq!(
            names(&earlier),
            ["A_LATER_VERSIONS_STREAM", "HUB_IDLOG", "KV_residence"]
        );
        assert_eq!(
            fs::read_to_string(earlier.join("HUB_IDLOG/msgs/1.blk")).unwrap(),
            "HUB_IDLOG"
        );
        assert!(other.is_dir());
        // A repeated call finds nothing left and makes no second folder.
        assert_eq!(hub.set_aside(), Ok(0));
        assert_eq!(names(&hub.hub_dir().join("earlier")).len(), 1);
    }

    #[test]
    fn a_hub_that_never_stored_anything_has_nothing_to_set_aside() {
        let hub = Hub::new();
        assert_eq!(hub.set_aside(), Ok(0));
        for dir in [hub.js_dir(), hub.js_dir().join("ocsp")] {
            fs::create_dir_all(dir).unwrap();
            assert_eq!(hub.set_aside(), Ok(0));
        }
        assert!(!hub.hub_dir().join("earlier").exists());
    }

    #[test]
    fn a_layout_that_is_not_known_is_refused_and_nothing_moves() {
        let account = "jetstream/ACCOUNT";
        for unexpected in ["ACCOUNT", "jetstream/streams", &format!("{account}/v2")] {
            let hub = Hub::new();
            hub.stream("HUB_IDLOG");
            let path = unexpected.replace("ACCOUNT", &hub.account);
            fs::create_dir_all(hub.js_dir().join(&path)).unwrap();
            let refusal = hub.set_aside().unwrap_err();
            assert!(refusal.contains("unexpected folder"), "{path}: {refusal}");
            assert_eq!(names(&hub.streams()), ["HUB_IDLOG"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_among_the_streams_is_refused() {
        let hub = Hub::new();
        hub.stream("HUB_IDLOG");
        std::os::unix::fs::symlink(hub.hub_dir(), hub.streams().join("KV_residence")).unwrap();
        assert!(hub.set_aside().unwrap_err().ends_with("is a link"));
        assert_eq!(names(&hub.streams()), ["HUB_IDLOG", "KV_residence"]);
    }

    #[test]
    fn only_folders_with_an_exact_old_time_as_their_name_are_deleted() {
        let hub = Hub::new();
        let week = 7 * 24 * 60 * 60 * 1000;
        assert!(delete_old(hub.hub_dir(), NOW).is_empty());
        let earlier = hub.hub_dir().join("earlier");
        let old = (NOW - week - 1).to_string();
        let kept = [
            (NOW - week).to_string(),
            NOW.to_string(),
            format!("0{old}"),
            format!("+{old}"),
            format!("{old}.bak"),
            "notes".to_string(),
        ];
        for name in kept.iter().chain([&old]) {
            fs::create_dir_all(earlier.join(name).join("HUB_IDLOG")).unwrap();
        }
        fs::write(earlier.join("5"), "a file").unwrap();
        assert!(delete_old(hub.hub_dir(), NOW).is_empty());
        let mut expected = kept.to_vec();
        expected.push("5".to_string());
        expected.sort();
        assert_eq!(names(&earlier), expected);
    }
}
