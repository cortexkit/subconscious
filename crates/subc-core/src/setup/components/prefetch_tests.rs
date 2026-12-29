//! Setup can fetch programs together while still reporting them in list order.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

use super::*;
use crate::setup::{
    presentation::{with_test_listener, SetupEvent},
    test_downloads::{archive, send_file, Server},
};
use cortexkit_test_support::ScratchDir;

const PROGRAMS: [&str; 2] = ["ck-claustrum", "ck-auth"];

fn source(server: &Server) -> ReleaseArtifactSource {
    ReleaseArtifactSource::from_index(server.index.clone(), host_alpha_target())
}

/// Two programs. The first lies in its archive as `entry`.
fn server(entry: &str, on_request: impl Fn(&str) + Send + 'static) -> Server {
    let vault = Component::Claustrum;
    let archives = [
        archive(vault, PROGRAMS[0], entry, &[1; 60_000]),
        archive(vault, PROGRAMS[1], PROGRAMS[1], &[2; 40_000]),
    ];
    Server::new(&archives, on_request)
}

/// The result, and how many bytes were reported as done, in their order, without
/// the ones between, which depend on when somebody looked.
fn prefetch(source: &mut ReleaseArtifactSource, server: &Server) -> (Result<(), String>, Vec<u64>) {
    let whole = PROGRAMS.map(|binary| size(server, binary));
    let (result, mut reported) = prefetch_with(source, |_| ());
    reported.retain(|done| *done == 0 || whole.contains(done));
    reported.dedup();
    (result, reported)
}

fn prefetch_with(
    source: &mut ReleaseArtifactSource,
    on_progress: impl Fn(u64) + Send + Sync + 'static,
) -> (Result<(), String>, Vec<u64>) {
    let root = ScratchDir::new("setup-prefetch");
    let inventory = Inventory::load(
        root.join("installer-manifest.json"),
        host_alpha_target().label(),
    )
    .unwrap();
    let reported = Arc::new(Mutex::new(Vec::new()));
    let log = reported.clone();
    let listener = move |event| {
        if let SetupEvent::DownloadProgress { done_bytes, .. } = event {
            on_progress(done_bytes.unwrap());
            log.lock().unwrap().push(done_bytes.unwrap());
        }
    };
    let result = with_test_listener(Arc::new(listener), || {
        source
            .prefetch_install_on(
                [Component::Claustrum].into_iter(),
                root.path(),
                &inventory,
                &|| false,
                |_| (),
                |_| Some(4),
            )
            .map(|_| ())
    });
    let reported = reported.lock().unwrap().clone();
    (result, reported)
}

fn size(server: &Server, binary: &str) -> u64 {
    server.index.components["claustrum"].assets[host_alpha_target().label()][binary].bytes
}

#[test]
fn programs_are_reported_one_after_the_other_and_keep_no_archive() {
    let server = server(PROGRAMS[0], |_| ());
    let mut source = source(&server);
    let (result, reported) = prefetch(&mut source, &server);
    result.unwrap();
    let [first, second] = PROGRAMS.map(|binary| size(&server, binary));
    assert_eq!(reported, [0, first, 0, second]);
    let mut asked = server.asked();
    asked.sort_unstable();
    assert_eq!(asked, [PROGRAMS[1], PROGRAMS[0]]);
    for binary in PROGRAMS {
        let program = &source.prefetched[&Component::Claustrum][binary];
        assert!(program.candidate.is_file());
        assert!(!program.archive.exists());
    }
}

#[test]
fn later_components_download_ahead_but_report_in_order_and_damage_retries_only_its_file() {
    let vault = Component::Claustrum;
    let browsing = Component::Occipital;
    let browser = "ck-occipital";
    let archives = [
        archive(vault, PROGRAMS[0], PROGRAMS[0], &[1; 60_000]),
        archive(vault, PROGRAMS[1], PROGRAMS[1], &[2; 40_000]),
        archive(browsing, browser, browser, &[3; 50_000]),
    ];
    let (arrived, wait_for_later) = mpsc::channel();
    let wait = Mutex::new(wait_for_later);
    let tries = AtomicUsize::new(0);
    let server = Server::concurrent(&archives, move |stream, name, body| {
        if name == PROGRAMS[0] && tries.fetch_add(1, Ordering::SeqCst) == 0 {
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .expect("the later component downloads ahead");
            let mut damaged = body.to_vec();
            damaged[0] ^= 1;
            send_file(stream, &damaged, || ());
        } else {
            send_file(stream, body, || ());
            if name == browser {
                arrived.send(()).unwrap();
            }
        }
    });
    let mut source = source(&server);
    let root = ScratchDir::new("setup-parallel-components");
    let inventory = Inventory::load(
        root.join("installer-manifest.json"),
        host_alpha_target().label(),
    )
    .unwrap();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let log = reports.clone();
    let listener = move |event| match event {
        SetupEvent::Part { component, .. } => log.lock().unwrap().push((component, None)),
        SetupEvent::DownloadProgress {
            component,
            done_bytes: Some(done),
            total_bytes: Some(total),
            ..
        } if done == 0 || done == total => log.lock().unwrap().push((component, Some(done))),
        _ => {}
    };
    with_test_listener(Arc::new(listener), || {
        source.prefetch_install_on(
            [vault, browsing].into_iter(),
            root.path(),
            &inventory,
            &|| false,
            |component| crate::setup::presentation::working(component, "downloading"),
            |_| Some(4),
        )
    })
    .unwrap();
    let [first, second, third] = archives.map(|archive| archive.bytes.len() as u64);
    assert_eq!(
        *reports.lock().unwrap(),
        [
            (vault, None),
            (vault, Some(0)),
            (vault, Some(0)),
            (vault, Some(first)),
            (vault, Some(0)),
            (vault, Some(second)),
            (browsing, None),
            (browsing, Some(0)),
            (browsing, Some(third)),
        ]
    );
    let mut asked = server.asked();
    asked.sort_unstable();
    assert_eq!(asked, [PROGRAMS[1], PROGRAMS[0], PROGRAMS[0], browser]);
    assert!(source.prefetched[&browsing][browser].candidate.is_file());
}

/// Over a slow connection a large part takes minutes.
#[test]
fn a_running_download_says_how_far_it_is() {
    let (seen, wait) = mpsc::channel();
    let server = Server::pausing(
        &[archive(
            Component::Claustrum,
            PROGRAMS[0],
            PROGRAMS[0],
            &[1; 60_000],
        )],
        |_| (),
        // Without a report the rest comes after a while, so that the test ends.
        move |_| {
            let _ = wait.recv_timeout(std::time::Duration::from_secs(20));
        },
    );
    let whole = size(&server, PROGRAMS[0]);
    let mut source = source(&server);
    let (_, reported) = prefetch_with(&mut source, move |done| {
        if (1..whole).contains(&done) {
            let _ = seen.send(());
        }
    });
    assert_eq!((reported[0], *reported.last().unwrap()), (0, whole));
    assert!(
        reported.iter().any(|done| (1..whole).contains(done)),
        "{reported:?}"
    );
}

/// A program that can't be unpacked ends setup with the words and the progress
/// that it has without a second download.
#[test]
fn a_program_that_cant_be_unpacked_ends_setup_as_before() {
    let server = server("another-name", |_| ());
    let mut source = source(&server);
    let (result, reported) = prefetch(&mut source, &server);
    let Err(words) = source.fetch_candidate(Component::Claustrum, PROGRAMS[0]) else {
        panic!("the archive has no such program")
    };
    assert!(words.contains("did not contain ck-claustrum"), "{words}");
    assert_eq!(result.unwrap_err(), words);
    assert_eq!(reported, [0, size(&server, PROGRAMS[0])]);
    assert!(source.prefetched.is_empty());
}

/// The other work gets its turn while the server still holds the answer back.
#[test]
fn a_download_runs_beside_other_work_and_ends_when_that_fails() {
    let (arrived, request) = mpsc::channel();
    let (answer, held_back) = mpsc::channel::<()>();
    let server = server(PROGRAMS[0], move |_| {
        arrived.send(()).unwrap();
        let _ = held_back.recv();
    });
    let mut source = source(&server);
    let wait = std::time::Duration::from_secs(60);
    let vault = Component::Claustrum;
    let answered = source.download_candidate(vault, PROGRAMS[1], false, |_| {
        request.recv_timeout(wait).expect("the download has begun");
        answer.send(()).unwrap();
        Ok(())
    });
    assert!(answered.is_ok());

    let failed = source.download_candidate(vault, PROGRAMS[1], false, |_| {
        request.recv_timeout(wait).expect("the download has begun");
        Err("it can't be unpacked".into())
    });
    // The server has sent nothing, so only ending the download gets here.
    assert_eq!(failed.err().unwrap(), "it can't be unpacked");
    drop(answer);
}
