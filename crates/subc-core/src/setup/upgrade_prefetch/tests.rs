use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, MutexGuard,
    },
    time::Duration,
};

use super::*;
use crate::setup::{
    test_downloads::{archive, send_file, size, Archive as TestArchive, Server},
    upgrade_assets::{prepare_upgrade_asset, ReleaseUpgradeAssetFetcher},
};

const SIZE: usize = 200_000;

fn target(component: Component, binary: &'static str) -> UpgradeTarget {
    UpgradeTarget {
        component,
        binary,
        module_id: None,
    }
}

const PROGRAMS: [&str; 4] = ["ck-occipital", "ck-colliculus", "ck-callosum", "ck-engram"];

/// These tests look at the folders of the same four programs.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// What the four programs take on the disk, their archives included.
fn space() -> u64 {
    let folders = upgrade_workspace::open_for(&PROGRAMS);
    folders.iter().map(|folder| size(folder)).sum()
}

/// Four programs. The one at `broken` isn't in its archive.
fn programs(broken: Option<usize>) -> (Vec<UpgradeTarget>, Server) {
    programs_seen(broken, |_| ())
}

fn programs_seen(
    broken: Option<usize>,
    on_request: impl Fn(&str) + Send + 'static,
) -> (Vec<UpgradeTarget>, Server) {
    let (targets, archives) = program_archives(broken);
    (targets, Server::new(&archives, on_request))
}

fn program_archives(broken: Option<usize>) -> (Vec<UpgradeTarget>, Vec<TestArchive>) {
    let targets = [
        target(Component::Occipital, PROGRAMS[0]),
        target(Component::Colliculus, PROGRAMS[1]),
        target(Component::Callosum, PROGRAMS[2]),
        target(Component::Engram, PROGRAMS[3]),
    ];
    let archives: Vec<_> = targets
        .iter()
        .enumerate()
        .map(|(at, target)| {
            let entry = if broken == Some(at) {
                "another-name"
            } else {
                target.binary
            };
            archive(target.component, target.binary, entry, &vec![7; SIZE])
        })
        .collect();
    (targets.to_vec(), archives)
}

fn listed<'a>(server: &'a Server, target: &UpgradeTarget) -> &'a IndexAsset {
    &server.index.components[target.component.label()].assets[host_alpha_target().label()]
        [target.binary]
}

fn assets(targets: &[UpgradeTarget], server: &Server) -> Vec<Asset> {
    targets
        .iter()
        .enumerate()
        .map(|(part, target)| {
            let asset = listed(server, target);
            Asset {
                target: *target,
                part,
                name: format!("{}-{}.zip", target.binary, host_alpha_target().label()),
                url: asset.url.clone(),
                source_url: asset.source_url.clone(),
                sha256: asset.sha256.clone(),
                bytes: asset.bytes,
                required: true,
            }
        })
        .collect()
}

/// What `prepare_upgrade_asset` says about a program without any of this.
fn words(target: UpgradeTarget, server: &Server) -> String {
    let mut fetcher = ReleaseUpgradeAssetFetcher::from_index(server.index.clone());
    prepare_upgrade_asset(&mut fetcher, target, host_alpha_target())
        .unwrap_err()
        .to_string()
}

fn workspace(asset: &IndexAsset) -> Option<PathBuf> {
    match ready().get(&asset.sha256.to_ascii_lowercase())? {
        Ready::Unpacked(Ok(program)) => Some(program.workspace.clone()),
        _ => None,
    }
}

#[test]
fn a_second_update_only_requests_archives_not_verified_before_the_stop() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let mut assets = assets(&targets[..2], &server);
    let root = cortexkit_test_support::ScratchDir::new("upgrade-archive-retry");
    let manifest = root.join("installer-manifest.json");
    let acquire = || {
        crate::setup::install_lock::InstallLock::acquire_within(&manifest, "test", Duration::ZERO)
            .unwrap()
    };

    let good = std::mem::replace(&mut assets[1].sha256, "0".repeat(64));
    {
        let lock = acquire();
        let cache = lock.archive_cache().with_free(|_| Some(u64::MAX));
        let (staged, failed) = download_with_cache(
            &assets,
            false,
            false,
            &|| false,
            |_| 1,
            &mut |_, _| (),
            Some(&cache),
        );
        assert!(matches!(
            failed,
            Some((_, UpgradeAssetError::DigestMismatch { .. }))
        ));
        assert_eq!(server.asked(), [PROGRAMS[0], PROGRAMS[1]]);
        drop(staged);
    }

    assets[1].sha256 = good;
    let (_, mirror) = programs(None);
    assets[0].url = listed(&mirror, &targets[0]).url.clone();
    let lock = acquire();
    let cache = lock.archive_cache().with_free(|_| Some(u64::MAX));
    let mut reported = Vec::new();
    let (_staged, failed) = download_with_cache(
        &assets,
        false,
        false,
        &|| false,
        |_| 1,
        &mut |part, seen| reported.push((part, seen)),
        Some(&cache),
    );
    assert!(failed.is_none());
    assert!(
        mirror.asked().is_empty(),
        "the address changed, but the verified bytes were already kept"
    );
    assert_eq!(server.asked(), [PROGRAMS[0], PROGRAMS[1], PROGRAMS[1]]);
    assert!(
        reported.contains(&(0, Seen::Bytes(assets[0].bytes))),
        "a hit counts as downloaded"
    );
}

#[test]
fn a_full_disk_keeps_no_archives_but_the_update_download_succeeds() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let assets = assets(&targets[..1], &server);
    let root = cortexkit_test_support::ScratchDir::new("upgrade-archive-full");
    let lock = crate::setup::install_lock::InstallLock::acquire_within(
        &root.join("installer-manifest.json"),
        "test",
        Duration::ZERO,
    )
    .unwrap();
    let cache = lock.archive_cache().with_free(|_| Some(1));
    let (_staged, failed) = download_with_cache(
        &assets,
        true,
        false,
        &|| false,
        |_| 1,
        &mut |_, _| (),
        Some(&cache),
    );
    assert!(failed.is_none());
    assert_eq!(server.asked(), [PROGRAMS[0]]);
    assert!(workspace(listed(&server, &targets[0])).is_some());
    assert!(!root.join("release-archives").exists());
}

#[test]
fn unpacked_programs_wait_beside_two_archives_at_most() {
    let _alone = alone();
    let peak = Arc::new(AtomicU64::new(0));
    let seen = peak.clone();
    let look = move || seen.fetch_max(space(), Ordering::SeqCst);
    let at_request = look.clone();
    let (targets, server) = programs_seen(None, move |_| {
        at_request();
    });
    let assets = assets(&targets, &server);
    let archive = assets.iter().map(|asset| asset.bytes).max().unwrap();
    let mut reported = Vec::new();
    let low_space = |files: &[download_batch::File]| {
        upgrade_workspace::download_lanes_for(
            files.iter().map(|file| file.bytes),
            Some(4 * archive),
        )
    };
    let (downloads, failed) = download_on(
        &assets,
        true,
        false,
        &|| false,
        low_space,
        &mut |part, seen| {
            if let Seen::Bytes(bytes) = seen {
                reported.push((part, bytes));
            }
            look();
        },
    );
    look();
    assert!(failed.is_none());
    let whole = 4 * SIZE as u64;
    assert_eq!(space(), whole, "no archive is left");
    let peak = peak.load(Ordering::SeqCst);
    assert!((whole..=whole + 2 * archive).contains(&peak), "{peak}");

    // One part after the other, each from nothing to its size. Which sizes in
    // between are reported depends on how fast the download is.
    let ends: Vec<_> = (0..4)
        .flat_map(|part| [(part, 0), (part, assets[part].bytes)])
        .collect();
    reported.retain(|(part, bytes)| *bytes == 0 || *bytes == assets[*part].bytes);
    reported.dedup();
    assert_eq!(reported, ends);
    assert_eq!(server.asked(), PROGRAMS);

    // Each step takes its program and deletes it.
    let taken = take_unpacked(listed(&server, &targets[0]))
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(&taken.candidate).unwrap(), vec![7; SIZE]);
    let folders: Vec<_> = targets[1..]
        .iter()
        .map(|target| workspace(listed(&server, target)).unwrap())
        .chain([taken.workspace.clone()])
        .collect();
    taken.cleanup();
    drop(downloads);
    assert!(folders.iter().all(|folder| !folder.exists()));
}

#[test]
fn without_unpacking_an_archive_moves_to_the_step_that_takes_it() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let assets = assets(&targets, &server);
    let (downloads, _) = download(&assets, false, false, &|| false, &mut |_, _| ());
    let folder = downloads.folder.clone().unwrap();
    let whole = size(&folder);
    assert_eq!(whole, assets.iter().map(|asset| asset.bytes).sum::<u64>());
    let to = cortexkit_test_support::ScratchDir::new("upgrade-take");
    assert!(take(&assets[0].sha256, &to.join("archive.zip")));
    assert_eq!(size(to.path()), assets[0].bytes);
    assert_eq!(size(&folder), whole - assets[0].bytes);
    drop(downloads);
    assert!(!folder.exists());
}

#[test]
fn an_update_reports_a_program_it_cant_unpack_when_its_turn_comes() {
    let _alone = alone();
    let (targets, server) = programs(Some(1));
    let assets = assets(&targets, &server);
    let (_downloads, failed) = download(&assets, true, false, &|| false, &mut |_, _| ());
    assert!(failed.is_none());
    assert_eq!(server.asked().len(), 4);
    assert!(workspace(listed(&server, &targets[0])).is_some());
    let broken = listed(&server, &targets[1]);
    let error = unpacked(broken).unwrap().unwrap_err();
    assert_eq!(error.to_string(), words(targets[1], &server));
    assert!(error.to_string().contains("did not contain"), "{error}");
}

#[test]
fn programs_that_are_needed_at_once_stop_at_the_first_failure() {
    let _alone = alone();
    let (targets, server) = programs(Some(0));
    let downloads = prepare(&assets(&targets, &server));
    let error = take_unpacked(listed(&server, &targets[0]))
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), words(targets[0], &server));
    drop(downloads);
}

#[test]
fn a_failed_download_ends_the_update_and_leaves_nothing() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let mut assets = assets(&targets, &server);
    assets[2].sha256 = "0".repeat(64);
    let (downloads, failed) = download_on(&assets, true, false, &|| false, |_| 1, &mut |_, _| ());
    let (asset, error) = failed.unwrap();
    assert_eq!(asset.target, targets[2]);
    assert!(matches!(error, UpgradeAssetError::DigestMismatch { .. }));
    assert_eq!(server.asked().len(), 3);
    drop(downloads);
    assert!(upgrade_workspace::open_for(&PROGRAMS).is_empty());
}

#[test]
fn four_downloads_overlap_and_progress_sums_their_bytes_once() {
    let _alone = alone();
    let (targets, archives) = program_archives(None);
    let gate = Arc::new((Mutex::new((0, false)), Condvar::new()));
    let waiting = gate.clone();
    let server = Server::concurrent(&archives, move |stream, _, body| {
        send_file(stream, body, || {
            let (state, wake) = &*waiting;
            let mut state = state.lock().unwrap();
            state.0 += 1;
            let _waiting = wake.wait_timeout_while(state, Duration::from_secs(5), |state| !state.1);
        });
    });
    let mut assets = assets(&targets, &server);
    for asset in &mut assets {
        asset.part = 0;
    }
    let total: u64 = assets.iter().map(|a| a.bytes).sum();
    assets.push(assets[0].clone());
    let mut progress = Vec::new();
    let (downloads, failed) = download_on(
        &assets,
        false,
        false,
        &|| false,
        |_| 4,
        &mut |part, seen| {
            assert_eq!(part, 0);
            if let Seen::Bytes(bytes) = seen {
                progress.push(bytes);
                let (state, wake) = &*gate;
                let mut state = state.lock().unwrap();
                let three_halves = 3
                    * (archives
                        .iter()
                        .map(|archive| archive.bytes.len())
                        .max()
                        .unwrap()
                        / 2) as u64;
                if state.0 == 4 && bytes > three_halves && bytes < total {
                    state.1 = true;
                    wake.notify_all();
                }
            }
        },
    );
    assert!(failed.is_none());
    assert!(
        gate.0.lock().unwrap().1,
        "all four half-written files must be counted together: {progress:?}"
    );
    assert_eq!(
        server.asked().len(),
        4,
        "the repeated URL must not be fetched again"
    );
    assert_eq!(progress.first(), Some(&0));
    assert_eq!(progress.last(), Some(&total));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    drop(downloads);
}

#[test]
fn low_temporary_space_fetches_only_one_file_at_a_time() {
    let _alone = alone();
    let (targets, archives) = program_archives(None);
    let activity = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
    let server_activity = activity.clone();
    let server = Server::concurrent(&archives, move |stream, _, body| {
        let current = server_activity.0.fetch_add(1, Ordering::SeqCst) + 1;
        server_activity.1.fetch_max(current, Ordering::SeqCst);
        send_file(stream, body, || {
            // Hold each request through a watch poll so that other downloads
            // would reach the server before this one releases its connection.
            std::thread::sleep(Duration::from_millis(600));
            server_activity.0.fetch_sub(1, Ordering::SeqCst);
        });
    });
    let assets = assets(&targets, &server);
    let serial = |files: &[download_batch::File]| {
        let sizes = || files.iter().map(|file| file.bytes);
        upgrade_workspace::download_lanes_for(sizes(), Some(4 * sizes().sum::<u64>() - 1))
    };
    let (downloads, failed) = download_on(&assets, true, false, &|| false, serial, &mut |_, _| ());
    assert!(failed.is_none());
    assert_eq!(activity.1.load(Ordering::SeqCst), 1);
    assert_eq!(server.asked(), PROGRAMS);
    drop(downloads);
}

#[test]
fn a_required_network_failure_cancels_an_active_download_and_removes_files() {
    let _alone = alone();
    let (targets, archives) = program_archives(None);
    let (server, stopped) = one_waits_for_cancellation(&archives[..2], |stream, _| {
        write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    });
    let assets = assets(&targets[..2], &server);
    let (downloads, failed) = download_on(&assets, true, false, &|| false, |_| 4, &mut |_, _| ());
    let (asset, error) = failed.unwrap();
    assert_eq!(asset.target, targets[1]);
    assert!(matches!(error, UpgradeAssetError::Download { reason, .. } if reason.contains("404")));
    drop(downloads);
    drop(server);
    assert!(
        stopped.load(Ordering::SeqCst),
        "the other downloader must close its connection"
    );
    assert!(upgrade_workspace::open_for(&PROGRAMS).is_empty());
}

#[test]
fn an_unpack_failure_cancels_other_downloads_when_stopping_early() {
    let _alone = alone();
    let (targets, archives) = program_archives(Some(1));
    let (server, stopped) = one_waits_for_cancellation(&archives[..2], |stream, body| {
        send_file(stream, body, || ());
    });
    let assets = assets(&targets[..2], &server);
    let (downloads, failed) = download_on(&assets, true, true, &|| false, |_| 4, &mut |_, _| ());
    assert!(failed.is_none(), "the failed archive downloaded correctly");
    assert!(matches!(
        unpacked(listed(&server, &targets[1])),
        Some(Err(UpgradeAssetError::Extraction { .. }))
    ));
    drop(downloads);
    drop(server);
    assert!(
        stopped.load(Ordering::SeqCst),
        "unpacking must stop the other downloader"
    );
    assert!(upgrade_workspace::open_for(&PROGRAMS).is_empty());
}

fn one_waits_for_cancellation(
    archives: &[TestArchive],
    respond: impl Fn(&mut TcpStream, &[u8]) + Sync + Send + 'static,
) -> (Server, Arc<AtomicBool>) {
    let (started, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let stopped = Arc::new(AtomicBool::new(false));
    let closed = stopped.clone();
    let server = Server::concurrent(archives, move |stream, name, body| {
        if name == PROGRAMS[0] {
            started.send(()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            match stream.read(&mut [0]) {
                Ok(0) => closed.store(true, Ordering::SeqCst),
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {
                    closed.store(true, Ordering::SeqCst)
                }
                // Let the test fail its assertion instead of leaving curl waiting for a reply.
                _ => send_file(stream, body, || ()),
            }
        } else {
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .unwrap();
            respond(stream, body);
        }
    });
    (server, stopped)
}

#[test]
fn an_optional_failure_does_not_stop_other_downloads() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let mut assets = assets(&targets, &server);
    assets[1].required = false;
    assets[1].sha256 = "0".repeat(64);
    let (downloads, failed) = download_on(&assets, true, false, &|| false, |_| 4, &mut |_, _| ());
    assert!(failed.is_none());
    assert_eq!(server.asked().len(), 4);
    assert!(workspace(listed(&server, &targets[1])).is_none());
    assert!(workspace(listed(&server, &targets[3])).is_some());
    drop(downloads);
}

#[test]
fn a_server_that_allows_one_connection_gets_serial_retries() {
    let _alone = alone();
    let (targets, archives) = program_archives(None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let refused = listener.local_addr().unwrap();
    let state = Arc::new((Mutex::new((false, 0)), Condvar::new()));
    let connections = state.clone();
    let server = Server::concurrent(&archives, move |stream, _, body| {
        let (state, wake) = &*connections;
        let mut current = state.lock().unwrap();
        if current.0 {
            current.1 += 1;
            wake.notify_all();
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: http://{refused}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            return;
        }
        current.0 = true;
        drop(current);
        send_file(stream, body, || {
            let current = state.lock().unwrap();
            drop(wake.wait_timeout_while(current, Duration::from_secs(5), |state| state.1 < 3));
            state.lock().unwrap().0 = false;
        });
    });
    drop(listener);
    let assets = assets(&targets, &server);
    let (downloads, failed) = download_on(&assets, false, false, &|| false, |_| 4, &mut |_, _| ());
    assert!(failed.is_none(), "{failed:?}");
    assert_eq!(state.0.lock().unwrap().1, 3);
    assert_eq!(server.asked().len(), 7);
    assert_eq!(downloads.digests.len(), 4);
}

/// The step for local MCP servers takes the program that the service was asked
/// about.
#[test]
fn a_kept_program_goes_to_the_step_that_needs_it_once() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let server = Arc::new(server);
    let asset = listed(&server, &targets[0]).clone();
    let mut fetcher = ReleaseUpgradeAssetFetcher::from_index(server.index.clone());
    let program = prepare_upgrade_asset(&mut fetcher, targets[0], host_alpha_target()).unwrap();
    let _held = keep(&asset, program);
    let file = unpacked(&asset).unwrap().unwrap();
    assert!(file.is_file());
    let mut source = crate::setup::components::ReleaseArtifactSource::from_index(
        server.index.clone(),
        host_alpha_target(),
    );
    let fetched = source
        .fetch_candidate(targets[0].component, targets[0].binary)
        .unwrap();
    assert_eq!(fetched.candidate, file);
    assert_eq!(server.asked().len(), 1);
    assert!(unpacked(&asset).is_none());
    drop(fetched);
    assert!(!file.exists());
}
