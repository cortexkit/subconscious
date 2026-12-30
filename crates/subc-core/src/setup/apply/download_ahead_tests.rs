use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex,
    },
    time::Duration,
};

use cortexkit_test_support::ScratchDir;

use super::*;
use crate::setup::{
    components::host_alpha_target,
    presentation::{with_test_listener, PartState, SetupEvent},
    test_downloads::{archive, send_file, Server},
    upgrade_workspace::with_download_space,
};

const FIRST: Component = Component::Occipital;
const SECOND: Component = Component::Colliculus;
const FIRST_PROGRAM: &[u8] = b"#!/bin/sh\necho 'ck-occipital 1.0.0'\n";
const SECOND_PROGRAM: &[u8] = b"#!/bin/sh\necho 'ck-colliculus 1.0.0'\n";

fn install(free: u64, expect_parallel: bool) -> Vec<(Component, String)> {
    let root = ScratchDir::new("ordinary-setup-downloads");
    let mut backend = super::super::tests::backend_without_user_manager(&root);
    let first = backend.paths.binary_home.join("ck-occipital");
    let second = backend.paths.binary_home.join("ck-colliculus");
    let (first_opened, wait_for_first) = mpsc::channel();
    let (second_opened, wait_for_second) = mpsc::channel();
    let wait_for_first = Mutex::new(wait_for_first);
    let wait_for_second = Mutex::new(wait_for_second);
    let overlapped = Arc::new(AtomicBool::new(false));
    let saw_overlap = overlapped.clone();
    let first_installed = Arc::new(AtomicBool::new(false));
    let saw_first_installed = first_installed.clone();
    let installed_path = first.clone();
    let server = Server::concurrent(
        &[
            archive(FIRST, "ck-occipital", "ck-occipital", FIRST_PROGRAM),
            archive(SECOND, "ck-colliculus", "ck-colliculus", SECOND_PROGRAM),
        ],
        move |stream, name, body| {
            if name == "ck-occipital" && expect_parallel {
                first_opened.send(()).unwrap();
                let both = wait_for_second
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(8));
                saw_overlap.store(both.is_ok(), Ordering::SeqCst);
            } else if name == "ck-colliculus" {
                saw_first_installed.store(installed_path.is_file(), Ordering::SeqCst);
                if expect_parallel {
                    wait_for_first
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                    second_opened.send(()).unwrap();
                }
            }
            send_file(stream, body, || ());
        },
    );
    backend.artifacts =
        ReleaseArtifactSource::from_index(server.index.clone(), host_alpha_target());
    let reports = Arc::new(Mutex::new(Vec::new()));
    let log = reports.clone();
    let listener = Arc::new(move |event| {
        if let SetupEvent::Part { component, state } = event {
            let phrase = match state {
                PartState::Working { phrase } => phrase,
                PartState::Done { result } => result,
                _ => return,
            };
            log.lock().unwrap().push((component, phrase));
        }
    });
    with_download_space(free, || {
        with_test_listener(listener, || {
            backend.execute_transactions(
                &SetupPlan {
                    operations: [FIRST, SECOND]
                        .map(|component| SetupOperation::InstallComponent { component })
                        .into(),
                    outcomes: Vec::new(),
                    validation: Vec::new(),
                    permission_repair: false,
                },
                false,
            )
        })
    })
    .unwrap();
    assert_eq!(overlapped.load(Ordering::SeqCst), expect_parallel);
    assert_eq!(first_installed.load(Ordering::SeqCst), !expect_parallel);
    assert_eq!(fs::read(first).unwrap(), FIRST_PROGRAM);
    assert_eq!(fs::read(second).unwrap(), SECOND_PROGRAM);
    let mut asked = server.asked();
    asked.sort_unstable();
    assert_eq!(asked, ["ck-colliculus", "ck-occipital"]);
    Arc::try_unwrap(reports).unwrap().into_inner().unwrap()
}

#[test]
fn fresh_setup_downloads_parts_together_then_installs_in_plan_order() {
    assert_eq!(
        install(1_000_000, true),
        [
            (FIRST, "downloading"),
            (SECOND, "downloading"),
            (FIRST, "starting"),
            (FIRST, "installed"),
            (SECOND, "starting"),
            (SECOND, "installed"),
        ]
        .map(|(component, phrase)| (component, phrase.to_owned()))
    );
}

#[test]
fn fresh_setup_with_little_room_downloads_each_part_at_its_install_step() {
    assert_eq!(
        install(1, false),
        [
            (FIRST, "checking program files"),
            (FIRST, "downloading"),
            (FIRST, "installed"),
            (SECOND, "checking program files"),
            (SECOND, "downloading"),
            (SECOND, "installed"),
        ]
        .map(|(component, phrase)| (component, phrase.to_owned()))
    );
}
