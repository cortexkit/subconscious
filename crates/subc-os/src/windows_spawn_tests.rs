use super::*;
use cortexkit_test_support::ScratchDir;
use std::{
    ffi::OsString,
    fs::{self, File},
    future::Future,
    io::{Read, Write},
    os::windows::ffi::OsStrExt,
    task::{Context, Wake, Waker},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Security::TOKEN_QUERY,
    Storage::FileSystem::WRITE_DAC,
    System::Threading::{
        GetThreadId, OpenProcess, OpenThread, PROCESS_CREATE_THREAD, PROCESS_DUP_HANDLE,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ,
        PROCESS_VM_WRITE, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SET_CONTEXT,
        THREAD_SUSPEND_RESUME,
    },
};

const FIXTURE: &str = "windows_spawn::tests::windows_spawn_fixture";
const READY: &str = "SUBC_TEST_WINDOWS_SPAWN_READY";
const ARGV: &str = "SUBC_TEST_WINDOWS_SPAWN_ARGV";
const WAIT: Duration = Duration::from_secs(15);

#[path = "windows_spawn_probe_tests.rs"]
pub(super) mod probe;
use probe::{current_token, token_summary, unprivileged_probe, unprivileged_sealed_copy_probe};

#[test]
fn windows_spawn_fixture() {
    if let Some(path) = std::env::var_os(READY) {
        fs::write(path, b"ready").unwrap();
        thread::park();
    }
    if std::env::var_os(ARGV).is_none() {
        return;
    }
    // The test harness treats trailing arguments as additional filters; the
    // fixture records what Windows actually passed, beyond its exact filter.
    let args: Vec<Vec<u16>> = std::env::args_os()
        .skip_while(|arg| arg != FIXTURE)
        .skip(1)
        .map(|arg| arg.encode_wide().collect())
        .collect();
    assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0, "NUL stdin");
    println!("\nargv={args:?}");
    println!("env={:?}", std::env::var(ARGV).unwrap());
    assert_eq!(std::env::var("SUBC_TEST_WINDOWS_SPAWN_EMPTY").unwrap(), "");
    assert!(std::env::var_os("SUBC_TEST_WINDOWS_SPAWN_REMOVE").is_none());
    assert!(std::env::current_dir()
        .unwrap()
        .join("working-dir-marker")
        .exists());
    writeln!(std::io::stderr(), "child stderr is separate").unwrap();
}

fn fixture<'a>(
    changes: impl IntoIterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
    args: &'a [&str],
    directory: &Path,
) -> Child {
    let inherited = std::env::vars_os().chain([
        (OsString::from(ARGV), OsString::from("old value")),
        (
            OsString::from("SUBC_TEST_WINDOWS_SPAWN_REMOVE"),
            OsString::from("remove me"),
        ),
    ]);
    let env = Environment::from_entries(inherited, changes).unwrap();
    let args = ["--exact", "--nocapture", "--", FIXTURE]
        .into_iter()
        .chain(args.iter().copied())
        .map(OsStr::new);
    spawn(&std::env::current_exe().unwrap(), args, &env, directory).unwrap()
}

struct Unpark(thread::Thread);

impl Wake for Unpark {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.unpark();
    }
}

fn wait(child: &mut Child) -> ExitStatus {
    let waker = Waker::from(std::sync::Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut wait = std::pin::pin!(child.wait());
    let deadline = Instant::now() + WAIT;
    loop {
        if let Poll::Ready(status) = wait.as_mut().poll(&mut cx) {
            return status.unwrap();
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "child did not exit");
        thread::park_timeout(remaining);
    }
}

#[test]
fn windows_spawn_environment_names_preserve_effective_spelling() {
    let inherited = [("=C:", "C:\\work"), ("UPPER", "old"), ("Removed", "old")]
        .map(|(name, value)| (name.into(), value.into()));
    let changes = [
        ("upper", Some("new")),
        ("EMPTY", Some("")),
        ("removed", None),
    ]
    .map(|(name, value)| (OsStr::new(name), value.map(OsStr::new)));
    let env = Environment::from_entries(inherited, changes).unwrap();
    let names: Vec<_> = env.names().collect();
    assert_eq!(names, ["=C:", "EMPTY", "UPPER"]);
}

#[test]
fn windows_spawn_round_trips_argv_environment_and_pipes() {
    let dir = ScratchDir::new("windows-spawn-argv");
    fs::write(dir.join("working-dir-marker"), b"").unwrap();
    let args = [
        "two words",
        "tab\there",
        "say \"hello\"",
        r#"in\\\"side"#,
        "trailing space\\\\",
        "bare\\",
        "",
        "雪🍊",
    ];
    let value = "words=quoted \"雪\"\\";
    let mut child = fixture(
        [
            ("subc_test_windows_spawn_argv", Some(value)),
            ("SUBC_TEST_WINDOWS_SPAWN_EMPTY", Some("")),
            ("subc_test_windows_spawn_remove", None),
        ]
        .map(|(key, value)| (OsStr::new(key), value.map(OsStr::new))),
        &args,
        dir.path(),
    );
    assert!(child.try_wait().unwrap().is_none());
    // Cancel a pending wait while the process is suspended; the next waiter
    // must still learn about exit using the same registration.
    assert!(std::pin::pin!(child.wait())
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    child.resume().unwrap();
    let status = wait(&mut child);
    assert_eq!(child.try_wait().unwrap(), Some(status));
    let mut stdout = String::new();
    let mut stderr = String::new();
    File::from(child.take_stdout().unwrap())
        .read_to_string(&mut stdout)
        .unwrap();
    File::from(child.take_stderr().unwrap())
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(0), "stdout={stdout}\nstderr={stderr}");
    let expected: Vec<Vec<u16>> = args
        .iter()
        .map(|arg| arg.encode_utf16().collect())
        .collect();
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("argv={expected:?}")),
        "{stdout}"
    );
    assert!(
        stdout.lines().any(|line| line == format!("env={value:?}")),
        "{stdout}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line == "child stderr is separate"),
        "{stderr}"
    );
}

#[test]
fn windows_spawn_rejects_non_exe() {
    let env = Environment::from_entries(std::env::vars_os(), []).unwrap();
    let current = std::env::current_dir().unwrap();
    for path in ["module.cmd", "module.bat", "module.v2", "module."] {
        let error = spawn(Path::new(path), [], &env, &current).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{path}: {error}");
    }
}

fn run_fixture_from(program: &Path) -> ExitStatus {
    let env = Environment::from_entries(std::env::vars_os(), []).unwrap();
    let args = ["--exact", FIXTURE].map(OsStr::new);
    let mut child = spawn(program, args, &env, &std::env::current_dir().unwrap())
        .unwrap_or_else(|error| panic!("{}: {error}", program.display()));
    child.resume().unwrap();
    wait(&mut child)
}

/// std's `Command` accepted a program without an extension, so module configs
/// and tests that name one must keep working: the `.exe` sibling wins when it
/// exists, and otherwise the extensionless file itself is run.
#[test]
fn windows_spawn_resolves_extensionless_programs_like_std() {
    let exe = std::env::current_exe().unwrap();
    let sibling = exe.with_extension("");
    assert!(!sibling.exists(), "{}", sibling.display());
    assert_eq!(
        run_fixture_from(&sibling).code(),
        Some(0),
        "via .exe sibling"
    );

    let dir = ScratchDir::new("windows-spawn-extensionless");
    let copy = dir.join("helper");
    fs::copy(&exe, &copy).unwrap();
    assert_eq!(
        run_fixture_from(&copy).code(),
        Some(0),
        "extensionless file"
    );
}

struct HoldingChild {
    child: Child,
    readiness: ScratchDir,
}

impl HoldingChild {
    fn new() -> Self {
        let readiness = ScratchDir::new("windows-spawn-ready");
        let child = fixture(
            [(OsStr::new(READY), Some(readiness.join("ready").as_os_str()))],
            &[],
            readiness.path(),
        );
        Self { child, readiness }
    }

    fn resume(&mut self) {
        self.child.resume().unwrap();
        let deadline = Instant::now() + WAIT;
        while !self.readiness.join("ready").is_file() {
            assert!(
                Instant::now() < deadline && self.child.try_wait().unwrap().is_none(),
                "resumed helper never reached its entry point"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn open_error(handle: HANDLE) -> Option<i32> {
    if handle.is_null() {
        return Some(io::Error::last_os_error().raw_os_error().unwrap());
    }
    // SAFETY: The successful open transferred a new handle to the test.
    drop(unsafe { OwnedHandle::from_raw_handle(handle) });
    None
}

type Probe = (&'static str, Option<i32>);

fn process_probe(pid: u32) -> [Probe; 6] {
    [
        ("PROCESS_VM_READ", PROCESS_VM_READ),
        ("PROCESS_VM_WRITE", PROCESS_VM_WRITE),
        ("PROCESS_CREATE_THREAD", PROCESS_CREATE_THREAD),
        ("PROCESS_DUP_HANDLE", PROCESS_DUP_HANDLE),
        ("WRITE_DAC", WRITE_DAC),
        (
            "daemon rights",
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
        ),
    ]
    .map(|(name, mask)| {
        // SAFETY: OpenProcess takes only values and is checked immediately.
        (name, open_error(unsafe { OpenProcess(mask, 0, pid) }))
    })
}

fn thread_probe(tid: u32) -> [Probe; 5] {
    [
        ("THREAD_SET_CONTEXT", THREAD_SET_CONTEXT),
        ("THREAD_SUSPEND_RESUME", THREAD_SUSPEND_RESUME),
        (
            "THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME",
            THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME,
        ),
        ("WRITE_DAC", WRITE_DAC),
        (
            "query and synchronize",
            THREAD_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
        ),
    ]
    .map(|(name, mask)| {
        // SAFETY: OpenThread takes only values and is checked immediately.
        (name, open_error(unsafe { OpenThread(mask, 0, tid) }))
    })
}

/// What the test process's own opens return. An enabled SeDebugPrivilege (an
/// elevated administrator, as on hosted CI runners) opens any process or
/// thread whatever its DACL; without it the test process is an ordinary
/// same-user program and sees the DACL's answers.
fn direct_expectation<const N: usize>(expected: [Probe; N], tester: &str) -> [Probe; N] {
    if tester.contains("\"SeDebugPrivilege\"") {
        expected.map(|(name, _)| (name, None))
    } else {
        expected
    }
}

#[test]
fn windows_spawn_denies_process_access_before_and_after_resume() {
    let mut helper = HoldingChild::new();
    let pid = helper.child.id().unwrap();
    let suspended = unprivileged_probe("process", pid);
    helper.resume();
    let resumed = unprivileged_probe("process", pid);
    let denied = Some(ERROR_ACCESS_DENIED as i32);
    let expected = [
        ("PROCESS_VM_READ", denied),
        ("PROCESS_VM_WRITE", denied),
        ("PROCESS_CREATE_THREAD", denied),
        ("PROCESS_DUP_HANDLE", denied),
        ("WRITE_DAC", denied),
        ("daemon rights", None),
    ];
    let tester = token_summary(&current_token(TOKEN_QUERY));
    assert_eq!(
        [&suspended.results, &resumed.results],
        [&format!("{expected:?}"); 2],
        "fresh process opens by an unprivileged same-user program (suspended, resumed)\n\
         probe token: {}\ntest token: {tester}",
        suspended.token
    );
    assert_eq!(
        process_probe(pid),
        direct_expectation(expected, &tester),
        "the test process's own opens must follow its privileges\ntest token: {tester}"
    );
}

#[test]
fn windows_spawn_denies_thread_access_before_and_after_resume() {
    let mut helper = HoldingChild::new();
    // SAFETY: The child still owns its original primary-thread handle.
    let tid = unsafe {
        GetThreadId(
            helper
                .child
                .primary_thread
                .as_ref()
                .unwrap()
                .as_raw_handle(),
        )
    };
    assert_ne!(tid, 0);
    let suspended = unprivileged_probe("thread", tid);
    helper.resume();
    let resumed = unprivileged_probe("thread", tid);
    let denied = Some(ERROR_ACCESS_DENIED as i32);
    let expected = [
        ("THREAD_SET_CONTEXT", denied),
        ("THREAD_SUSPEND_RESUME", denied),
        ("THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME", denied),
        ("WRITE_DAC", denied),
        ("query and synchronize", None),
    ];
    let tester = token_summary(&current_token(TOKEN_QUERY));
    assert_eq!(
        [&suspended.results, &resumed.results],
        [&format!("{expected:?}"); 2],
        "fresh primary-thread opens by an unprivileged same-user program (suspended, resumed)\n\
         probe token: {}\ntest token: {tester}",
        suspended.token
    );
    assert_eq!(
        thread_probe(tid),
        direct_expectation(expected, &tester),
        "the test process's own opens must follow its privileges\ntest token: {tester}"
    );
}

#[test]
fn windows_spawn_app_denies_same_user_tampering_while_suspended() {
    // The desktop app launch must get the same protection as a module: a
    // same-user program may not open the suspended process to write memory,
    // start a thread, duplicate handles or rewrite its DACL. The child is
    // never resumed (it would run every test in this binary) and is
    // terminated when dropped.
    let dir = ScratchDir::new("windows-spawn-app");
    let env = Environment::from_entries([], []).unwrap();
    let child = spawn_app(&std::env::current_exe().unwrap(), [], &env, dir.path(), 0).unwrap();
    child.verify_protection().unwrap();
    child.verify_app_mitigations().unwrap();
    assert_eq!(
        fs::canonicalize(child.image_path().unwrap()).unwrap(),
        fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
    );
    let pid = child.id().unwrap();
    let suspended = unprivileged_probe("process", pid);
    let denied = Some(ERROR_ACCESS_DENIED as i32);
    let expected = [
        ("PROCESS_VM_READ", denied),
        ("PROCESS_VM_WRITE", denied),
        ("PROCESS_CREATE_THREAD", denied),
        ("PROCESS_DUP_HANDLE", denied),
        ("WRITE_DAC", denied),
        ("daemon rights", None),
    ];
    assert_eq!(
        suspended.results,
        format!("{expected:?}"),
        "suspended app opens by an unprivileged same-user program\nprobe token: {}",
        suspended.token
    );
    drop(child);
}

#[test]
fn windows_spawn_drop_terminates_a_suspended_child() {
    let helper = HoldingChild::new();
    let process = crate::Process::open(helper.child.id().unwrap())
        .unwrap()
        .unwrap();
    drop(helper);
    assert!(
        process.wait_for_exit(WAIT).unwrap(),
        "dropped suspended child survived"
    );
}

#[test]
fn windows_spawn_disarmed_child_survives_drop_after_resume() {
    let mut helper = HoldingChild::new();
    helper.resume();
    let process = crate::Process::open(helper.child.id().unwrap())
        .unwrap()
        .unwrap();
    let start_time = process.observe().unwrap().start_time;
    helper.child.disarm_kill_on_drop();
    drop(helper);
    let survived = !process.wait_for_exit(Duration::from_millis(250)).unwrap();
    let stopped = process.force_stop(start_time, WAIT).unwrap();
    assert!(survived, "disarmed resumed child was terminated on drop");
    assert!(
        stopped,
        "the alternative teardown owner could not terminate the child"
    );
}

#[test]
fn windows_child_security_check_refuses_an_unprotected_child() {
    // A child created without the protected DACLs (plain std spawn, default
    // token DACL) must fail the same check the app launch relies on. The
    // process DACL is checked first and already fails, so the process handle
    // also stands in for the thread handle std does not expose here.
    use std::os::windows::process::CommandExt as _;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let verdict =
        crate::windows_acl::verify_child_security(child.as_raw_handle(), child.as_raw_handle());
    let _ = child.kill();
    let _ = child.wait();
    let error = verdict.expect_err("an unprotected child passed");
    assert!(error.to_string().starts_with("process DACL:"), "{error}");
}

#[test]
fn windows_system_locations_come_from_the_system() {
    let locations = system_locations().unwrap();
    let value = |name: &str| {
        locations
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| PathBuf::from(value))
            .unwrap_or_else(|| panic!("{name} missing from {locations:?}"))
    };
    let windows = value("SystemRoot");
    assert!(windows.join("System32").join("kernel32.dll").is_file());
    assert_eq!(value("windir"), windows);
    assert!(value("ComSpec").is_file());
    assert!(value("ProgramFiles").is_dir());
    assert!(value("ProgramData").is_dir());
}

#[test]
fn windows_private_copy_seals_the_copy_and_its_folder_against_the_same_user() {
    // The copy's folder is the app's DLL folder, and the copy is what runs.
    // Once sealed, an ordinary same-user program can neither add a file or a
    // folder beside the copy nor open the copy for writing, even after the
    // daemon's own handles are gone. The daemon can still clean it up. The
    // changes are tried from an unprivileged child: an elevated test process
    // may hold restore privilege, which bypasses the DACL for folder creation.
    let parent = std::env::temp_dir().join(format!("subc-os-sealed-{}", std::process::id()));
    let _ = fs::remove_dir_all(&parent);
    crate::windows_acl::create_private_dir(&parent).unwrap();
    let source = parent.join("source.exe");
    fs::copy(std::env::current_exe().unwrap(), &source).unwrap();
    let capture = crate::ExecutableCapture::open_local_immutable(&source).unwrap();
    let copy = capture.copy_private(&parent, &parent, u64::MAX).unwrap();
    let folder = copy.folder().to_owned();
    let path = copy.path().to_owned();
    drop(copy);
    drop(capture);
    let probe = unprivileged_sealed_copy_probe(&path);
    let denied = Some(ERROR_ACCESS_DENIED as i32);
    assert_eq!(
        probe.results,
        format!(
            "{:?}",
            [
                ("add file", denied),
                ("add folder", denied),
                ("write copy", denied)
            ]
        ),
        "same-user changes to a sealed copy\nprobe token: {}",
        probe.token
    );
    assert_eq!(fs::read(&path).unwrap(), fs::read(&source).unwrap());
    crate::remove_stale_private_copies(&parent, Duration::ZERO);
    assert!(!folder.exists(), "the daemon removes a sealed copy folder");
    let _ = fs::remove_dir_all(&parent);
}
