use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, MutexGuard},
    time::Duration,
};

use super::*;
use crate::setup::test_downloads::{archive, send_file, Archive as TestArchive, Server};

const PROGRAMS: [&str; 2] = ["ck-mirror-first", "ck-mirror-second"];

fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn program_archives() -> (Vec<UpgradeTarget>, Vec<TestArchive>) {
    let targets: Vec<_> = [Component::Occipital, Component::Colliculus]
        .into_iter()
        .zip(PROGRAMS)
        .map(|(component, binary)| UpgradeTarget {
            component,
            binary,
            module_id: None,
        })
        .collect();
    let archives = targets
        .iter()
        .map(|target| {
            archive(
                target.component,
                target.binary,
                target.binary,
                &vec![7; 200_000],
            )
        })
        .collect();
    (targets, archives)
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
                name: format!("{}.zip", target.binary),
                url: asset.url.clone(),
                source_url: asset.source_url.clone(),
                sha256: asset.sha256.clone(),
                bytes: asset.bytes,
                required: true,
            }
        })
        .collect()
}

fn alternate_files(targets: &[UpgradeTarget], first: &Server, other: &Server) -> Vec<Asset> {
    let mut files = assets(targets, other);
    for (target, file) in targets.iter().zip(&mut files) {
        file.source_url = Some(std::mem::replace(
            &mut file.url,
            listed(first, target).url.clone(),
        ));
    }
    files
}

fn try_alternate(respond: impl Fn(&mut TcpStream, &str, &[u8]) + Sync + Send + 'static) {
    let _alone = alone();
    let (targets, archives) = program_archives();
    let first = Server::concurrent(&archives, respond);
    let other = Server::new(&archives, |_| ());
    let files = alternate_files(&targets[..1], &first, &other);
    let (_held, failed) = download_on(&files, false, false, &|| false, |_| 1, &mut |_, _| ());
    assert!(failed.is_none(), "{failed:?}");
    assert!(!first.asked().is_empty());
    assert_eq!(other.asked(), [PROGRAMS[0]]);
}

#[test]
fn archive_fallback_after_direct_connection_refusal() {
    let _alone = alone();
    let (targets, archives) = program_archives();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = listener.local_addr().unwrap();
    let other = Server::new(&archives, |_| ());
    let mut files = assets(&targets[..1], &other);
    files[0].source_url = Some(std::mem::replace(
        &mut files[0].url,
        format!("http://{dead}/archive"),
    ));
    drop(listener);
    let (_held, failed) = download_on(&files, false, false, &|| false, |_| 1, &mut |_, _| ());
    assert!(failed.is_none(), "{failed:?}");
    assert_eq!(other.asked(), [PROGRAMS[0]]);
}

#[test]
fn archive_fallback_after_connection_refused_skips_that_origin_for_the_next_file() {
    let _alone = alone();
    let (targets, archives) = program_archives();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = listener.local_addr().unwrap();
    let primary = Server::concurrent(&archives, move |stream, _, _| {
        write!(stream, "HTTP/1.1 302 Found\r\nLocation: http://{dead}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let mirror = Server::new(&archives, |_| ());
    drop(listener);
    let files = alternate_files(&targets[..2], &primary, &mirror);
    let (_held, failed) = download_on(&files, false, false, &|| false, |_| 1, &mut |_, _| ());
    assert!(failed.is_none(), "{failed:?}");
    // PowerShell retries a refused connection; curl's retries do not cover it.
    let attempts = if cfg!(windows) {
        download_watch::RETRIES as usize + 1
    } else {
        1
    };
    assert_eq!(primary.asked(), vec![PROGRAMS[0]; attempts]);
    assert_eq!(mirror.asked(), PROGRAMS[..2]);
}

#[test]
fn archive_fallback_after_http_503() {
    try_alternate(|stream, _, _| {
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    });
}

#[test]
fn archive_fallback_after_wrong_bytes() {
    try_alternate(|stream, _, _| send_file(stream, b"other bytes", || ()));
}

#[test]
fn archive_fallback_after_an_incomplete_transfer() {
    try_alternate(|stream, _, body| {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(&body[..body.len() / 2]).unwrap();
    });
}

fn not_found(stream: &mut TcpStream) {
    write!(
        stream,
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
}

#[test]
fn archive_fallback_reports_the_first_failure_when_both_addresses_fail() {
    let _alone = alone();
    let (targets, archives) = program_archives();
    let primary = Server::concurrent(&archives, |stream, _, _| {
        send_file(stream, b"other bytes", || ())
    });
    let mirror = Server::concurrent(&archives, |stream, _, _| not_found(stream));
    let files = alternate_files(&targets[..1], &primary, &mirror);
    let (_held, failed) = download_on(&files, false, false, &|| false, |_| 1, &mut |_, _| ());
    assert!(matches!(
        failed,
        Some((_, UpgradeAssetError::DigestMismatch { .. }))
    ));
    assert_eq!(primary.asked(), [PROGRAMS[0]]);
    assert_eq!(mirror.asked(), [PROGRAMS[0]]);
}

#[test]
fn archive_fallback_reports_stop_during_the_other_download() {
    let (targets, archives) = program_archives();
    let primary = Server::concurrent(&archives, |stream, _, _| {
        send_file(stream, b"other bytes", || ())
    });
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop);
    let mirror = Server::concurrent(&archives, move |stream, _, body| {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        stopping.store(true, Ordering::SeqCst);
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let _ = stream.read(&mut [0]);
    });
    let files = alternate_files(&targets[..1], &primary, &mirror);
    let root = cortexkit_test_support::ScratchDir::new("archive-fallback-stop");
    let error = fetch(
        &files[0],
        &root.join("download"),
        None,
        &Run::default(),
        &stop,
        &mut |_| (),
    )
    .expect_err("the download must stop")
    .error
    .for_asset(&files[0]);
    assert!(error.to_string().contains("it was stopped"), "{error}");
    assert_eq!(mirror.asked(), [PROGRAMS[0]]);
}

#[test]
fn archive_fallback_does_not_retry_a_local_write_error_elsewhere() {
    let (targets, archives) = program_archives();
    let primary = Server::new(&archives, |_| ());
    let mirror = Server::new(&archives, |_| ());
    let files = alternate_files(&targets[..1], &primary, &mirror);
    let file = &files[0];
    let root = cortexkit_test_support::ScratchDir::new("archive-fallback-write-error");
    let destination = root.join("archive.zip");
    fs::create_dir(&destination).unwrap();
    let addresses = Addresses {
        primary: &file.url,
        alternate: file.source_url.as_deref(),
    };
    assert!(archive_source::download_file(
        &Run::default(),
        addresses,
        &file.sha256,
        &destination,
        None,
        &mut Vec::new()
    )
    .is_err());
    assert_eq!(primary.asked(), [PROGRAMS[0]]);
    assert!(mirror.asked().is_empty());
}

#[test]
fn archive_fallback_leaves_a_list_without_source_url_unchanged() {
    let _alone = alone();
    let (targets, archives) = program_archives();
    let primary = Server::concurrent(&archives, |stream, _, _| not_found(stream));
    let files = assets(&targets[..1], &primary);
    assert!(files[0].source_url.is_none());
    let (_held, failed) = download_on(&files, false, false, &|| false, |_| 1, &mut |_, _| ());
    assert!(
        matches!(failed, Some((_, UpgradeAssetError::Download { reason, .. })) if reason.contains("404") || reason.contains("Not Found"))
    );
    assert_eq!(primary.asked(), [PROGRAMS[0]]);
}

#[test]
fn archive_fallback_does_not_retry_proxy_sign_in_elsewhere() {
    let _alone = alone();
    let (targets, archives) = program_archives();
    let primary = Server::concurrent(&archives, |stream, _, _| {
        write!(stream, "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let mirror = Server::new(&archives, |_| ());
    let files = alternate_files(&targets[..1], &primary, &mirror);
    let (_held, failed) = download_on(&files, false, false, &|| false, |_| 1, &mut |_, _| ());
    assert!(
        matches!(failed, Some((_, UpgradeAssetError::Download { reason, .. })) if reason.contains("407"))
    );
    assert!(mirror.asked().is_empty());
}
