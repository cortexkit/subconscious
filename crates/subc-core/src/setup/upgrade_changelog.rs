//! Best-effort release notes for read-only checks, separate from the upgrade plan.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cortexkit_release_index::changelog::{self, Asset, Changelog, MAX_BYTES};
use semver::Version;
use sha2::{Digest, Sha256};
use subc_control::{UpgradeChangelog, UpgradeChangelogEntry, UpgradeCheckRow};
use tokio::{sync::mpsc, time};

use super::{
    file_modes, local_mcp, release_index::key_list_http, Component, SignedIndex, UpgradeTarget,
};

const NOTES_WINDOW: Duration = Duration::from_secs(10);
const REPORT_SECTIONS: usize = 10;
const REPORT_NOTES_BYTES: usize = 384 * 1024;
const CORE: &str = Component::Core.label();

/// Local MCP programs share the Core changelog, not the Plexus changelog.
pub fn component_for(target: UpgradeTarget) -> Option<&'static str> {
    (!target.is_local_mcp()).then(|| target.component.label())
}

pub(super) async fn annotate_report(index: &SignedIndex, rows: &mut [UpgradeCheckRow]) {
    let shared = |id: &str| {
        id == local_mcp::MODULE
            || (id != CORE
                && index.components.get(id).is_some_and(|entry| {
                    entry.repository.as_deref() == Some("cortexkit/subconscious")
                        && index
                            .components
                            .get(CORE)
                            .is_some_and(|core| core.release == entry.release)
                }))
    };
    let mut notes = read(
        index,
        rows.iter()
            .filter(|row| !shared(&row.id))
            .map(|row| (row.id.as_str(), row.from.as_deref(), row.to.as_str())),
    )
    .await;
    for row in rows.iter_mut() {
        if shared(&row.id) {
            row.changelog_in = Some(CORE.into());
        } else {
            row.changelog = notes.remove(&row.id);
        }
    }
    fit_report(rows, REPORT_NOTES_BYTES);
}

/// Read changelogs for `(component, installed version, offered version)`.
/// More than one program can name a component; use its earliest reported version.
pub async fn read<'a>(
    index: &SignedIndex,
    updates: impl IntoIterator<Item = (&'a str, Option<&'a str>, &'a str)>,
) -> BTreeMap<String, UpgradeChangelog> {
    let declarations: BTreeMap<_, _> = index
        .components
        .iter()
        .filter_map(|(id, entry)| {
            Some((
                id.as_str(),
                (entry.version.as_deref()?, entry.changelog_asset()?),
            ))
        })
        .collect();
    let mut ranges: BTreeMap<_, (Option<Version>, Version)> = BTreeMap::new();
    let mut wanted = BTreeMap::new();
    for (id, from, to) in updates {
        let Some((version, asset)) = declarations.get(id) else {
            continue;
        };
        let Ok(to) = Version::parse(to) else { continue };
        let from = from
            .filter(|value| !value.is_empty())
            .and_then(|value| Version::parse(value).ok());
        if from
            .as_ref()
            .is_some_and(|from| !from.cmp_precedence(&to).is_lt())
        {
            continue;
        }
        ranges
            .entry(id)
            .and_modify(|(earliest, _)| {
                if from.as_ref().is_some_and(|from| {
                    earliest
                        .as_ref()
                        .is_none_or(|old| from.cmp_precedence(old).is_lt())
                }) {
                    earliest.clone_from(&from);
                }
            })
            .or_insert((from, to));
        wanted
            .entry(asset.sha256.clone())
            .or_insert_with(|| ((*version).to_owned(), asset.clone()));
    }
    let cache = super::data_directory()
        .ok()
        .map(|root| root.join("update-changelogs"));
    let kept = declarations
        .values()
        .map(|(_, asset)| asset.sha256.clone())
        .collect();
    let logs = load(wanted, cache, kept, NOTES_WINDOW, download).await;
    ranges
        .into_iter()
        .filter_map(|(id, (from, to))| {
            let log = logs.get(&declarations.get(id)?.1.sha256)?;
            let selected = log.select(from.as_ref(), &to);
            (!selected.entries.is_empty()).then(|| {
                (
                    id.into(),
                    UpgradeChangelog {
                        earlier_missing: selected.earlier_missing,
                        entries: selected
                            .entries
                            .into_iter()
                            .map(|section| UpgradeChangelogEntry {
                                version: section.version.to_string(),
                                changes: section.changes.clone(),
                            })
                            .collect(),
                    },
                )
            })
        })
        .collect()
}

/// The clock is shared by all files, including fallbacks and cache reads. An
/// optional downloader can't keep the command open while its thread winds down.
async fn load(
    wanted: BTreeMap<String, (String, Asset)>,
    cache: Option<PathBuf>,
    kept: BTreeSet<String>,
    limit: Duration,
    fetch: impl Fn(&str, Instant) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> BTreeMap<String, Changelog> {
    let stop = time::Instant::now() + limit;
    let deadline = stop.into_std();
    let (send, mut replies) = mpsc::unbounded_channel();
    let fetch = std::sync::Arc::new(fetch);
    for (digest, (version, asset)) in wanted {
        let send = send.clone();
        let cache = cache.clone();
        let fetch = fetch.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            if let Some(log) = read_one(&asset, &version, cache.as_deref(), deadline, &*fetch) {
                if Instant::now() < deadline {
                    let _ = send.send((digest, log));
                }
            }
        });
    }
    if let Some(cache) = cache {
        let _ = std::thread::Builder::new().spawn(move || {
            prune(&cache, &kept, deadline);
            drop(send);
        });
    } else {
        drop(send);
    }
    let mut logs = BTreeMap::new();
    while let Ok(Some((digest, log))) = time::timeout_at(stop, replies.recv()).await {
        logs.insert(digest, log);
    }
    logs
}

fn read_one(
    asset: &Asset,
    version: &str,
    cache: Option<&Path>,
    deadline: Instant,
    fetch: &dyn Fn(&str, Instant) -> Option<Vec<u8>>,
) -> Option<Changelog> {
    let from_bytes = |bytes: &[u8]| {
        (bytes.len() <= MAX_BYTES
            && bytes.len() == asset.bytes
            && format!("{:x}", Sha256::digest(bytes)) == asset.sha256)
            .then(|| changelog::parse(bytes, version).ok())
            .flatten()
    };
    let path = cache.map(|dir| dir.join(&asset.sha256));
    if let Some(path) = &path {
        let mut bytes = Vec::new();
        if fs::File::open(path)
            .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes))
            .is_ok()
        {
            if let Some(log) = from_bytes(&bytes) {
                return Some(log);
            }
        }
    }
    for url in std::iter::once(asset.url.as_str())
        .chain(asset.source_url.as_deref().filter(|url| *url != asset.url))
    {
        if Instant::now() >= deadline {
            break;
        }
        let Some(bytes) = fetch(url, deadline) else {
            continue;
        };
        let Some(log) = from_bytes(&bytes) else {
            continue;
        };
        if let (Some(dir), Some(path)) = (cache, &path) {
            if file_modes::ensure_owned_directory(dir, 0o700).is_ok() {
                let _ = file_modes::write_atomic(path, &bytes, 0o600, 0o600);
            }
        }
        return Some(log);
    }
    None
}

fn download(url: &str, deadline: Instant) -> Option<Vec<u8>> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    key_list_http::get_notes(
        url,
        remaining.min(super::TARGET_CHECK_BUDGET),
        MAX_BYTES,
        &|| Instant::now() >= deadline,
    )
}

fn prune(cache: &Path, kept: &BTreeSet<String>, deadline: Instant) {
    let Ok(files) = fs::read_dir(cache) else {
        return;
    };
    for file in files.flatten() {
        if Instant::now() >= deadline {
            break;
        }
        let name = file.file_name();
        if name.to_str().is_some_and(|name| {
            name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) && !kept.contains(name)
        }) {
            let _ = fs::remove_file(file.path());
        }
    }
}

fn fit_report(rows: &mut [UpgradeCheckRow], budget: usize) {
    let size = |notes: &UpgradeChangelog| {
        b",\"changelog\":".len()
            + serde_json::to_vec(notes)
                .expect("notes are plain data")
                .len()
    };
    let mut sizes: Vec<_> = rows
        .iter_mut()
        .map(|row| {
            row.changelog.as_mut().map_or(0, |notes| {
                if notes.entries.len() > REPORT_SECTIONS {
                    notes.entries.truncate(REPORT_SECTIONS);
                    notes.earlier_missing = true;
                }
                size(notes)
            })
        })
        .collect();
    let references: usize = rows
        .iter()
        .filter_map(|row| row.changelog_in.as_ref())
        .map(|id| b",\"changelog_in\":".len() + id.len() + 2)
        .sum();
    let mut total = sizes.iter().sum::<usize>() + references;
    while total > budget {
        let largest = |can_trim: bool| {
            // Equal sizes choose the first row in report order.
            (0..rows.len())
                .rev()
                .filter(|&i| {
                    rows[i]
                        .changelog
                        .as_ref()
                        .is_some_and(|notes| !can_trim || notes.entries.len() > 1)
                })
                .max_by_key(|&i| sizes[i])
        };
        let Some(i) = largest(true).or_else(|| largest(false)) else {
            break;
        };
        total -= sizes[i];
        let notes = rows[i]
            .changelog
            .as_mut()
            .expect("only rows with notes are ranked");
        if notes.entries.len() > 1 {
            notes.entries.pop();
            notes.earlier_missing = true;
            sizes[i] = size(notes);
            total += sizes[i];
        } else {
            rows[i].changelog = None;
            sizes[i] = 0;
        }
    }
}

#[cfg(test)]
mod tests;
