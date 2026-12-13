use std::{
    ffi::OsStr,
    fs, io,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use cortexkit_test_support::ScratchDir;
use subc_os::windows_spawn::{self, Environment};
use windows_sys::Win32::{
    Foundation::ERROR_ACCESS_DENIED, System::Threading::CREATE_BREAKAWAY_FROM_JOB,
};

use crate::{
    ensure_root_job, wait_for_process_exit, JobObject, CONTAINMENT_CREATION_FLAGS, ROOT_JOB,
};

const FIXTURE_DEADLINE: Duration = Duration::from_secs(10);

fn spawn_operator_app(flags: u32) -> io::Result<windows_spawn::Child> {
    // Use the same suspended, protected creation path as app.open. The child
    // never runs; the creation handle terminates it on drop.
    spawn_fixture(flags, [], [])
}

fn spawn_fixture<'a>(
    flags: u32,
    args: impl IntoIterator<Item = &'a OsStr>,
    changes: impl IntoIterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
) -> io::Result<windows_spawn::Child> {
    let exe = std::env::current_exe()?;
    let environment = Environment::from_entries(std::env::vars_os(), changes)?;
    windows_spawn::spawn_app(
        &exe,
        args,
        &environment,
        exe.parent().unwrap(),
        CONTAINMENT_CREATION_FLAGS | flags,
    )
}

#[test]
fn operator_app_can_break_away_from_daemon_root_job() {
    const FIXTURE: &str = "SUBC_TEST_OPERATOR_APP_ROOT_JOB";
    if std::env::var_os(FIXTURE).is_some() {
        ensure_root_job().expect("install the daemon root job");
        let root = ROOT_JOB.get().unwrap().as_ref().unwrap().lock().unwrap();
        let query = root.query().unwrap();

        let plain = spawn_operator_app(0).expect("ordinary spawn from the daemon root job");
        assert!(
            query
                .contains_process(&plain.process_handle().unwrap())
                .unwrap(),
            "a spawn without the explicit breakaway flag must still inherit the root job"
        );

        let operator_app = spawn_operator_app(CREATE_BREAKAWAY_FROM_JOB)
            .expect("app.open breakaway after daemon root job installation");
        assert!(
            !query.contains_process(&operator_app.process_handle().unwrap()).unwrap(),
            "the operator app must leave the daemon root job, even if a service job still contains it"
        );
        return;
    }

    // Root containment is process-lifetime; only a dedicated subprocess may
    // install it without changing job membership for the rest of the tests.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "root_job_tests::operator_app_can_break_away_from_daemon_root_job",
        ])
        .env(FIXTURE, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "root job fixture exited with {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn nested_module_blocks_breakaway_and_dies_when_root_closes() {
    const REPORT: &str = "SUBC_TEST_NESTED_JOB_REPORT";
    if let Some(report) = std::env::var_os(REPORT) {
        let error = spawn_operator_app(CREATE_BREAKAWAY_FROM_JOB)
            .map_or_else(|error| error.raw_os_error().unwrap_or(-1), |_| 0);
        let plain = spawn_operator_app(0).expect("ordinary spawn from the nested module job");
        fs::write(report, format!("{error} {}\n", plain.id().unwrap())).unwrap();
        loop {
            thread::park();
        }
    }

    let scratch = ScratchDir::new("nested-job-breakaway");
    let report = scratch.join("spawn-result");
    let root = JobObject::new_root().unwrap();
    let module = JobObject::new().unwrap();
    let mut fixture = spawn_fixture(
        0,
        [
            OsStr::new("--exact"),
            OsStr::new("root_job_tests::nested_module_blocks_breakaway_and_dies_when_root_closes"),
        ],
        [(OsStr::new(REPORT), Some(report.as_os_str()))],
    )
    .unwrap();
    // Assign outermost first so Windows nests the module job before the fixture runs.
    root.assign(&fixture).unwrap();
    module.assign(&fixture).unwrap();
    fixture.resume().unwrap();

    let (error, child_pid) = wait_for_spawn_report(&report, &mut fixture);
    assert_eq!(error, ERROR_ACCESS_DENIED as i32, "module breakaway result");
    let module_pid = fixture.id().unwrap();
    for job in [&root, &module] {
        let query = job.query().unwrap();
        assert!(query
            .contains_process(&fixture.process_handle().unwrap())
            .unwrap());
        let members = query
            .process_ids(Instant::now() + FIXTURE_DEADLINE)
            .unwrap();
        assert!(
            members.contains(&child_pid),
            "plain child {child_pid} not in {members:?}"
        );
    }

    // Keep the module job handle open so only closing the root can kill them.
    drop(root);
    for pid in [module_pid, child_pid] {
        assert!(
            wait_for_process_exit(pid, FIXTURE_DEADLINE),
            "pid {pid} survived root close"
        );
    }
    drop(module);
}

fn wait_for_spawn_report(path: &Path, fixture: &mut windows_spawn::Child) -> (i32, u32) {
    let deadline = Instant::now() + FIXTURE_DEADLINE;
    loop {
        if let Ok(report) = fs::read_to_string(path) {
            // Wait for the newline so a partial write never supplies a PID.
            if let Some((error, pid)) = report
                .strip_suffix('\n')
                .and_then(|line| line.split_once(' '))
            {
                return (error.parse().unwrap(), pid.parse().unwrap());
            }
        }
        assert!(
            fixture.try_wait().unwrap().is_none(),
            "module fixture exited before reporting its spawn results"
        );
        assert!(
            Instant::now() < deadline,
            "module fixture did not report its spawn results"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
