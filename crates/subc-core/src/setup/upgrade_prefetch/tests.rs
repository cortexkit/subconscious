use std::sync::{atomic::AtomicU64, Arc, MutexGuard};

use super::*;
use crate::setup::{
    test_downloads::{archive, size, Server},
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
    (targets.to_vec(), Server::new(&archives, on_request))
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
    match ready().get(&asset.url)? {
        Ready::Unpacked(Ok(program)) => Some(program.workspace.clone()),
        _ => None,
    }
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
    let (downloads, failed) = download(&assets, true, false, &mut |part, seen| {
        if let Seen::Bytes(bytes) = seen {
            reported.push((part, bytes));
        }
        look();
    });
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
    let (downloads, _) = download(&assets, false, false, &mut |_, _| ());
    let folder = downloads.folder.clone().unwrap();
    let whole = size(&folder);
    assert_eq!(whole, assets.iter().map(|asset| asset.bytes).sum::<u64>());
    let to = cortexkit_test_support::ScratchDir::new("upgrade-take");
    assert!(take(&assets[0].url, &to.join("archive.zip")));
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
    let (_downloads, failed) = download(&assets, true, false, &mut |_, _| ());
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
    // The one after it may have been on its way.
    let asked = server.asked();
    assert!(asked.len() <= 3, "{asked:?}");
    assert!(!asked.contains(&"ck-engram".to_owned()), "{asked:?}");
    assert_eq!(error.to_string(), words(targets[0], &server));
    drop(downloads);
}

#[test]
fn a_failed_download_ends_the_update_and_leaves_nothing() {
    let _alone = alone();
    let (targets, server) = programs(None);
    let mut assets = assets(&targets, &server);
    assets[2].sha256 = "0".repeat(64);
    let (downloads, failed) = download(&assets, true, false, &mut |_, _| ());
    let (asset, error) = failed.unwrap();
    assert_eq!(asset.target, targets[2]);
    assert!(matches!(error, UpgradeAssetError::DigestMismatch { .. }));
    assert_eq!(server.asked().len(), 3);
    let folders: Vec<_> = targets[..2]
        .iter()
        .map(|target| workspace(listed(&server, target)).unwrap())
        .collect();
    drop(downloads);
    assert!(folders.iter().all(|folder| !folder.exists()));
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
