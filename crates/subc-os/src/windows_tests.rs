#![cfg(windows)]

use crate::{ExecutableCapture, ImageAgreement, ImageUnavailable, Process, SpawnedImage};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

struct Fixture {
    child: Child,
    image: SpawnedImage,
    directory: PathBuf,
}

impl Fixture {
    fn spawn() -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "subc-os-image-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let executable = directory.join("child.exe");
        fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        let capture = ExecutableCapture::open(&executable).unwrap();
        // The test binary stays suspended: no recursive test run or helper child
        // can start. Its mapped image and creation time are already observable.
        let child = Command::new(capture.path())
            .creation_flags(CREATE_SUSPENDED)
            .spawn()
            .unwrap();
        let image = capture.bind(&child).unwrap();
        Self {
            child,
            image,
            directory,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn windows_open_by_pid_refuses_creation_time_mismatch() {
    let mut fixture = Fixture::spawn();
    let process = Process::open(fixture.child.id()).unwrap().unwrap();
    let actual = process.observe().unwrap().start_time;
    let error = process
        .force_stop(actual + 1, Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        fixture.child.try_wait().unwrap().is_none(),
        "mismatched process was killed"
    );
}

#[test]
fn windows_spawned_image_matches_then_detects_path_replacement() {
    let fixture = Fixture::spawn();
    let expected = fixture.image.start_time();
    assert_eq!(
        fixture.image.agreement(expected),
        ImageAgreement::Match(fixture.image.identity())
    );
    let path = fixture.image.path();
    fs::rename(path, fixture.directory.join("old.exe")).unwrap();
    fs::write(path, b"a different file object at the spawn path").unwrap();
    match fixture.image.agreement(expected) {
        ImageAgreement::Mismatch { running, disk } => {
            assert_eq!(running, fixture.image.identity());
            assert_ne!(running, disk);
        }
        other => panic!("replacement was not a mismatch: {other:?}"),
    }
}

#[test]
fn windows_exited_child_image_is_unavailable() {
    let mut fixture = Fixture::spawn();
    fixture.child.kill().unwrap();
    fixture.child.wait().unwrap();
    assert_eq!(
        fixture.image.agreement(fixture.image.start_time()),
        ImageAgreement::Unavailable(ImageUnavailable::ProcessExited)
    );
}

#[test]
fn windows_forced_stop_waits_for_exit() {
    let mut fixture = Fixture::spawn();
    let process = fixture.image.process();
    let waits_before = crate::windows::completed_bounded_waits();
    assert!(process
        .force_stop(fixture.image.start_time(), Duration::from_secs(5))
        .unwrap());
    assert_eq!(
        crate::windows::completed_bounded_waits(),
        waits_before + 1,
        "forced stop skipped the bounded exit wait"
    );
    assert!(
        process.wait_for_exit(Duration::ZERO).unwrap(),
        "forced stop returned before exit"
    );
    assert!(fixture.child.try_wait().unwrap().is_some());
}

#[test]
fn windows_termination_preserves_chosen_exit_code() {
    let mut fixture = Fixture::spawn();
    let process = fixture.image.process();
    let code = 0x434b_0001;
    assert!(process.terminate_with_exit_code(code).unwrap());
    assert!(process.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert_eq!(fixture.child.wait().unwrap().code(), Some(code as i32));
    assert!(!process.terminate_with_exit_code(code).unwrap());
}

#[test]
fn windows_capture_denies_rename_until_suspended_child_is_bound() {
    let directory =
        std::env::temp_dir().join(format!("subc-os-capture-lock-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let executable = directory.join("child.exe");
    fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
    let capture = ExecutableCapture::open(&executable).unwrap();
    assert!(
        fs::rename(&executable, directory.join("old.exe")).is_err(),
        "capture did not pin spawn path"
    );
    let child = Command::new(capture.path())
        .creation_flags(CREATE_SUSPENDED)
        .spawn()
        .unwrap();
    let image = capture.bind(&child).unwrap();
    let fixture = Fixture {
        child,
        image,
        directory,
    };
    fs::rename(&executable, fixture.directory.join("old.exe")).unwrap();
}

#[test]
fn windows_resources_are_working_set_and_cpu_not_unix_rss() {
    let process = Process::open(std::process::id()).unwrap().unwrap();
    let usage = process.resource_usage().unwrap();
    assert_eq!(usage.memory_kind, crate::MemoryKind::WindowsWorkingSet);
    assert!(usage.memory_bytes > 0);
    assert_eq!(usage.swap_bytes, None);
}

#[test]
fn windows_graceful_signal_is_not_a_forced_stop() {
    let mut fixture = Fixture::spawn();
    assert_eq!(
        fixture
            .image
            .process()
            .signal(crate::Signal::Terminate)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(fixture.child.try_wait().unwrap().is_none());
}

fn private_parent(name: &str) -> PathBuf {
    let parent = std::env::temp_dir().join(format!("subc-os-copy-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&parent);
    crate::windows_acl::create_private_dir(&parent).unwrap();
    parent
}

#[test]
fn windows_private_copy_holds_the_verified_bytes_and_is_the_launched_image() {
    // The launch runs a daemon-made copy, never the original path: the copy
    // has the source's bytes, cannot be written, renamed or deleted while
    // held, and a protected suspended spawn of it maps exactly that file.
    let parent = private_parent("image");
    let source = parent.join("source.exe");
    fs::copy(std::env::current_exe().unwrap(), &source).unwrap();
    let capture = ExecutableCapture::open_local_immutable(&source).unwrap();
    let copy = capture.copy_private(&parent, &parent, u64::MAX).unwrap();
    assert_ne!(copy.path(), capture.path());
    assert_eq!(fs::read(copy.path()).unwrap(), fs::read(&source).unwrap());
    assert!(fs::OpenOptions::new()
        .write(true)
        .open(copy.path())
        .is_err());
    assert!(fs::rename(copy.path(), copy.path().with_extension("moved")).is_err());
    assert!(fs::rename(copy.folder(), copy.folder().with_extension("moved")).is_err());
    let environment = crate::windows_spawn::Environment::from_entries([], []).unwrap();
    let child =
        crate::windows_spawn::spawn_app(copy.path(), [], &environment, copy.folder(), 0).unwrap();
    assert!(copy.is_image_of(&child).unwrap());
    drop(child);
    drop(copy);
    drop(capture);
    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn windows_private_copy_refuses_a_source_over_the_limit_and_leaves_nothing() {
    let parent = private_parent("limit");
    let source = parent.join("source.exe");
    fs::write(&source, vec![7u8; 4096]).unwrap();
    let capture = ExecutableCapture::open_local_immutable(&source).unwrap();
    let error = capture.copy_private(&parent, &parent, 4095).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    let left: Vec<_> = fs::read_dir(&parent)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .collect();
    assert!(left.is_empty(), "a refused copy leaves no folder: {left:?}");
    // Exactly at the limit is accepted.
    assert!(capture.copy_private(&parent, &parent, 4096).is_ok());
    drop(capture);
    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn windows_local_capture_refuses_a_path_through_a_junction() {
    let parent = private_parent("junction");
    let real = parent.join("real");
    fs::create_dir(&real).unwrap();
    fs::copy(std::env::current_exe().unwrap(), real.join("app.exe")).unwrap();
    let link = parent.join("link");
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    assert!(ExecutableCapture::open_local_immutable(&real.join("app.exe")).is_ok());
    let error = ExecutableCapture::open_local_immutable(&link.join("app.exe")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
    let _ = fs::remove_dir(&link);
    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn windows_private_copy_holds_its_ancestors_against_renaming() {
    // CreateProcessW and the image check both resolve the copy by path, so
    // while a copy is held no folder from the copies folder up to the held
    // ancestor may be renamed and replaced.
    let data = private_parent("ancestors");
    let launches = data.join("app-launch");
    crate::windows_acl::create_private_dir(&launches).unwrap();
    let source = data.join("source.exe");
    fs::copy(std::env::current_exe().unwrap(), &source).unwrap();
    let capture = ExecutableCapture::open_local_immutable(&source).unwrap();
    let copy = capture.copy_private(&launches, &data, u64::MAX).unwrap();
    assert!(fs::rename(&launches, data.join("moved")).is_err());
    assert!(fs::rename(&data, data.with_extension("moved")).is_err());
    drop(copy);
    drop(capture);
    assert!(
        fs::rename(&launches, data.join("moved")).is_ok(),
        "renaming is refused only while the copy is held"
    );
    let _ = fs::remove_dir_all(&data);
}

#[test]
fn windows_private_copy_is_not_the_image_of_another_program() {
    let parent = private_parent("other-image");
    let system = std::env::var("SystemRoot").unwrap();
    let tool = PathBuf::from(system).join("System32").join("whoami.exe");
    let capture = ExecutableCapture::open_local_immutable(&tool).unwrap();
    let copy = capture.copy_private(&parent, &parent, u64::MAX).unwrap();
    let environment = crate::windows_spawn::Environment::from_entries([], []).unwrap();
    let other = crate::windows_spawn::spawn_app(
        &std::env::current_exe().unwrap(),
        [],
        &environment,
        copy.folder(),
        0,
    )
    .unwrap();
    assert!(!copy.is_image_of(&other).unwrap());
    drop(other);
    drop(copy);
    let _ = fs::remove_dir_all(&parent);
}
