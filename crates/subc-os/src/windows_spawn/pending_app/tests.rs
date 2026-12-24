use super::*;
use cortexkit_test_support::ScratchDir;
use std::fs;

const FIXTURE: &str = "windows_spawn::pending_app::tests::pending_app_child";

#[test]
#[ignore = "started as a child process by the pending app tests"]
fn pending_app_child() {
    std::thread::sleep(std::time::Duration::from_secs(90));
}

fn app() -> Option<(PendingApp, HeldImage, ScratchDir)> {
    let scratch = ScratchDir::new("pending-app-child");
    let exe = scratch.join("fixture.exe");
    fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let image = HeldImage::open(&exe).unwrap();
    let system = super::super::system_locations().unwrap();
    let env = Environment::from_entries(system, []).unwrap();
    let result = PendingApp::create(
        &image,
        ["--ignored", "--exact", FIXTURE].map(OsStr::new),
        &env,
        image.path().parent().unwrap(),
    );
    match result {
        Ok(app) => Some((app, image, scratch)),
        Err(error) if test_support::report_blocked_breakaway(&error) => None,
        Err(error) => panic!("could not create fixture app: {error}"),
    }
}

fn client(app: &PendingApp) -> (OwnedHandle, OwnedHandle) {
    // SAFETY: The pseudo-handle names the test process. Both returned handles
    // are therefore in this handle table and transfer ownership to the test.
    let (process, thread) = app
        .duplicate_to_process(unsafe { GetCurrentProcess() })
        .unwrap();
    (
        owned(process as usize as RawHandle).unwrap(),
        owned(thread as usize as RawHandle).unwrap(),
    )
}

#[test]
fn pending_app_client_handle_queries_the_mapped_file_with_minimum_rights() {
    use windows_sys::Win32::Foundation::STATUS_ACCESS_DENIED;

    let Some((app, image, scratch)) = app() else {
        return;
    };
    let (process, _thread) = client(&app);
    assert_eq!(mapped_image_status(process.as_raw_handle(), &image.file), 0);

    // Both access checks must pass before the kernel compares the two files.
    let read_only = File::open(image.path()).unwrap();
    assert_eq!(
        mapped_image_status(process.as_raw_handle(), &read_only),
        STATUS_ACCESS_DENIED
    );
    // SAFETY: Duplicate from the fixture's live creation handle into this process.
    let this = unsafe { GetCurrentProcess() };
    let limited = owned(
        duplicate(
            this,
            app.child.process.as_raw_handle(),
            this,
            PROCESS_RIGHTS,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        mapped_image_status(limited.as_raw_handle(), &image.file),
        STATUS_ACCESS_DENIED
    );

    let other_path = scratch.join("other.exe");
    fs::copy(image.path(), &other_path).unwrap();
    let wrong = HeldImage::open(&other_path).unwrap();
    let status = mapped_image_status(process.as_raw_handle(), &wrong.file);
    assert_ne!(status, 0, "a different executable must not match");
    assert_ne!(
        status, STATUS_ACCESS_DENIED,
        "the comparison must reach the file-identity check"
    );
}

#[test]
fn pending_app_job_kills_on_close_even_without_the_child_destructor() {
    let Some((mut app, _image, _scratch)) = app() else {
        return;
    };
    let (process, _thread) = client(&app);
    app.child.kill_on_drop = false;
    drop(app);
    assert!(exited(process.as_raw_handle(), 5_000).unwrap());
}

#[test]
fn pending_app_cleanup_terminates_only_the_initially_suspended_thread() {
    let Some((mut app, _image, _scratch)) = app() else {
        return;
    };
    let (process, _thread) = client(&app);
    assert_eq!(
        app.settle(true).unwrap(),
        None,
        "a resumed report may not publish a suspended app"
    );
    assert!(!exited(process.as_raw_handle(), 0).unwrap());
    assert_eq!(app.settle(false).unwrap(), Some(Disposition::Terminated));
    assert!(exited(process.as_raw_handle(), 0).unwrap());
}

#[test]
fn pending_app_resumed_survives_cleanup_and_job_close() {
    for explicit_settle in [true, false] {
        let Some((mut app, _image, _scratch)) = app() else {
            return;
        };
        let (process, thread) = client(&app);
        // SAFETY: The thread handle names the test fixture's primary thread.
        assert_eq!(unsafe { ResumeThread(thread.as_raw_handle()) }, 1);
        assert_eq!(
            app.settle(explicit_settle).unwrap(),
            Some(Disposition::Resumed)
        );
        drop(app);
        assert!(!exited(process.as_raw_handle(), 0).unwrap());
        // SAFETY: The handle targets the resumed fixture, not a process found by PID.
        assert_ne!(unsafe { TerminateProcess(process.as_raw_handle(), 0) }, 0);
        assert!(exited(process.as_raw_handle(), 5_000).unwrap());
    }
}

#[test]
fn pending_app_startup_sweep_distinguishes_protected_survivor_from_missing_process() {
    use super::super::tests::probe::unprivileged_pending_app_sweep;
    let Some((app, _image, _scratch)) = app() else {
        return;
    };
    let birth = app.birth();
    assert_eq!(
        unprivileged_pending_app_sweep(Birth {
            creation_time: birth.creation_time + 1,
            ..birth
        }),
        "Ok(NoMatchingProcess)"
    );
    // The test runner may have SeDebugPrivilege; the same-user probe strips
    // it so this observes the creator's real protective DACL.
    assert_eq!(unprivileged_pending_app_sweep(birth), "blocked:Some(5)");
    assert!(!exited(app.child.process.as_raw_handle(), 0).unwrap());
}

#[test]
fn pending_app_create_refuses_batch_and_mapped_image_mismatch() {
    let scratch = ScratchDir::new("pending-app-batch");
    let path = scratch.join("fixture.bat");
    fs::write(&path, b"@echo off\r\nexit /b 0\r\n").unwrap();
    let batch = HeldImage::open(&path).unwrap();
    let program = std::env::current_exe().unwrap();
    let env = Environment::from_entries(super::super::system_locations().unwrap(), []).unwrap();
    // Some Windows versions reject a batch file before the mapping check. Run
    // the same creation path with a known executable but keep the batch file
    // as the held image, so deleting the post-create refusal always goes red.
    let forced = PendingApp::create_at_path(
        &batch,
        &program,
        ["--ignored", "--exact", FIXTURE].map(OsStr::new),
        &env,
        &scratch,
    );
    let error = forced.err().expect("the wrong mapped image was accepted");
    if test_support::report_blocked_breakaway(&error) {
        return;
    }
    assert!(
        error
            .to_string()
            .contains("could not confirm the held file matches the mapped image"),
        "{error}"
    );
    assert!(PendingApp::create(&batch, std::iter::empty(), &env, &scratch).is_err());
}

#[test]
fn pending_app_held_image_refuses_both_names_of_a_hard_link() {
    let scratch = ScratchDir::new("pending-app-hard-link");
    let real = scratch.join("original.exe");
    let floor = scratch.join("floor");
    fs::create_dir(&floor).unwrap();
    let link = floor.join("link.exe");
    fs::write(&real, b"path check fixture").unwrap();
    fs::hard_link(&real, &link).unwrap();
    for path in [&real, &link] {
        let file = File::open(path).unwrap();
        eprintln!(
            "opened {path:?}, final name {:?}",
            final_path(&file, VOLUME_NAME_DOS).unwrap()
        );
        let error = HeldImage::open(path)
            .err()
            .expect("a multiply linked image was accepted");
        assert_eq!(error.to_string(), "hard-linked app images are not allowed");
    }
}

/// The names that Windows' own tool lists, without the drive letter.
fn listed_by_fsutil(path: &Path) -> Vec<String> {
    let output = std::process::Command::new("fsutil.exe")
        .args(["hardlink", "list"])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "fsutil failed: {output:?}");
    let mut names: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|line| !line.is_empty())
        .collect();
    names.sort();
    names
}

#[test]
fn pending_app_names_match_the_names_that_windows_lists() {
    let scratch = ScratchDir::new("pending-app-names");
    let one = scratch.join("one.exe");
    fs::write(&one, b"name check fixture").unwrap();
    fs::create_dir(scratch.join("A Folder")).unwrap();
    let two = scratch.join("two.exe");
    fs::write(&two, b"name check fixture").unwrap();
    fs::hard_link(&two, scratch.join("A Folder").join("Another Name.exe")).unwrap();
    fs::hard_link(&two, scratch.join("A Folder").join("n")).unwrap();
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let own: Vec<_> = ["notepad.exe", "mspaint.exe", "cmd.exe", "whoami.exe"]
        .iter()
        .map(|name| system.join(name))
        .filter(|path| path.exists())
        .collect();

    let mut with_several = 0;
    for (path, count) in [(&one, Some(1)), (&two, Some(3))]
        .into_iter()
        .chain(own.iter().map(|path| (path, None)))
    {
        let image = HeldImage::open_with_any_names(path).unwrap();
        // An NT path starts with the volume, `\Device\HarddiskVolume3`.
        let mut names: Vec<_> = image
            .names()
            .unwrap()
            .0
            .iter()
            .map(|name| {
                let name = name.to_str().unwrap().to_lowercase();
                let rest = name.strip_prefix(r"\device\").unwrap();
                rest[rest.find('\\').unwrap()..].to_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, listed_by_fsutil(path));
        if let Some(count) = count {
            assert_eq!(names.len(), count, "{names:?}");
        } else if names.len() > 1 {
            eprintln!("{} has the names {names:?}", path.display());
            with_several += 1;
        }
    }
    assert!(
        with_several > 0,
        "none of these programs has a second name: {own:?}"
    );
}

#[test]
fn pending_app_names_refuse_a_folder_that_cannot_be_opened() {
    let scratch = ScratchDir::new("pending-app-unknown-folder");
    let path = scratch.join("app.exe");
    fs::write(&path, b"name check fixture").unwrap();
    let image = HeldImage::open_with_any_names(&path).unwrap();
    let missing = LinkName {
        parent: i64::MAX,
        leaf: "app.exe".encode_utf16().collect(),
    };
    assert!(image.link_path(&missing).is_err());
}
