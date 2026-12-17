use super::*;
use cortexkit_test_support::ScratchDir;
use std::{
    io::{Read, Write},
    process,
};

fn probe() -> PathBuf {
    let probe = cortexkit_test_support::cargo_profile_bin("subc-os-isolation-probe");
    assert!(
        probe.is_file(),
        "build subc-os-isolation-probe with test-support before this test"
    );
    probe
}

/// What the probe reported about itself, one entry per `key=value` line.
struct Report(Vec<(String, String)>);

impl Report {
    fn get(&self, key: &str) -> &str {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("probe reported no {key}"))
    }
}

/// Run the probe to completion with `input` on its standard input.
fn run_probe(directory: &Path, input: &str) -> Report {
    let mut child = spawn_piped_isolated(&probe(), ["probe-arg"], directory).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(child.wait().unwrap().success(), "probe failed: {output}");
    Report(
        output
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    )
}

const ISOLATED: &str = "SUBC_TEST_ISOLATED_SPAWN_PIPED";

/// Rerun one test alone in a fresh copy of this test binary, so a descriptor
/// it deliberately leaves inheritable cannot reach children that tests on
/// other threads start. Returns the inner run's standard error.
fn rerun_alone(name: &str) -> Option<String> {
    if std::env::var_os(ISOLATED).is_some() {
        return None;
    }
    let result = crate::child_spawn::output(
        process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(ISOLATED, "1"),
    )
    .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(result.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}");
    Some(stderr)
}

/// Open `/dev/null` at a fixed descriptor number without close-on-exec, so a
/// child started without `POSIX_SPAWN_CLOEXEC_DEFAULT` would inherit it.
fn inheritable_descriptor() -> OwnedFd {
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: F_DUPFD returns a new descriptor owned by nobody else; F_GETFD
    // only reads its flags.
    unsafe {
        let raw = libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 40);
        assert!(raw >= 40);
        assert_eq!(libc::fcntl(raw, libc::F_GETFD), 0);
        OwnedFd::from_raw_fd(raw)
    }
}

#[test]
fn isolated_child_holds_only_its_two_pipes_and_dev_null() {
    if rerun_alone(
        "child_spawn::isolated::tests::isolated_child_holds_only_its_two_pipes_and_dev_null",
    )
    .is_some()
    {
        return;
    }
    let extra = inheritable_descriptor();
    let report = run_probe(Path::new("/"), "fd-check");
    assert_eq!(report.get("fds"), "0,1,2", "extra fd {}", extra.as_raw_fd());
    assert_eq!(report.get("pipes"), "true");
    assert_eq!(report.get("stderr_null"), "true");
    assert_eq!(report.get("input"), "fd-check");
}

#[test]
fn isolated_child_gets_an_empty_environment_and_the_given_directory() {
    assert!(std::env::vars_os().count() > 0);
    let scratch = ScratchDir::new("isolated-spawn-cwd");
    let directory = std::fs::canonicalize(&*scratch).unwrap();
    let report = run_probe(&directory, "env-check");
    assert_eq!(report.get("env"), "0");
    assert_eq!(report.get("cwd"), directory.to_str().unwrap());
}

#[test]
fn isolated_child_stderr_reaches_nobody() {
    // The inner run's standard error is a pipe this test reads, so a child
    // that inherited it would leave the probe's marker there.
    if let Some(stderr) =
        rerun_alone("child_spawn::isolated::tests::isolated_child_stderr_reaches_nobody")
    {
        assert!(
            !stderr.contains("isolation-probe-stderr-marker"),
            "{stderr}"
        );
        return;
    }
    let report = run_probe(Path::new("/"), "stderr-check");
    assert_eq!(report.get("stderr_null"), "true");
}

#[test]
fn isolated_child_starts_with_an_empty_mask_and_default_signal_actions() {
    if rerun_alone(
        "child_spawn::isolated::tests::isolated_child_starts_with_an_empty_mask_and_default_signal_actions",
    )
    .is_some()
    {
        return;
    }
    // posix_spawn copies the calling thread's mask, and an ignored signal
    // stays ignored across exec, so this parent passes on both unless the
    // launcher resets them. The Rust runtime already ignores SIGPIPE.
    // SAFETY: each call reads or writes only the live local signal sets.
    unsafe {
        let mut blocked: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut blocked);
        libc::sigaddset(&mut blocked, libc::SIGUSR1);
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, ptr::null_mut()),
            0
        );
        assert_ne!(libc::signal(libc::SIGINT, libc::SIG_IGN), libc::SIG_ERR);
        let mut pipe: libc::sigaction = std::mem::zeroed();
        assert_eq!(libc::sigaction(libc::SIGPIPE, ptr::null(), &mut pipe), 0);
        assert_eq!(pipe.sa_sigaction, libc::SIG_IGN);
    }
    let report = run_probe(Path::new("/"), "signal-check");
    assert_eq!(report.get("mask"), "0x0");
    assert_eq!(report.get("sigpipe"), "default");
    assert_eq!(report.get("sigint"), "default");
}

#[test]
fn concurrent_isolated_children_each_see_only_their_own_pipes() {
    use std::{
        collections::BTreeSet,
        sync::{mpsc, Arc, Mutex},
        time::Duration,
    };

    let probe = probe();
    // Children whose output is still being read. A child that inherited a
    // sibling's pipe keeps that sibling's input or output open, and both
    // reads can then block forever; the watchdog below kills these children
    // so the test fails instead of hanging.
    let reading = Arc::new(Mutex::new(BTreeSet::new()));
    let (finished, done) = mpsc::channel();
    let threads: Vec<_> = (0..2)
        .map(|thread| {
            let (probe, reading, finished) = (probe.clone(), reading.clone(), finished.clone());
            std::thread::spawn(move || {
                for round in 0..200 {
                    let token = format!("thread-{thread}-round-{round}");
                    let mut child = spawn_piped_isolated(&probe, [&token], Path::new("/")).unwrap();
                    reading.lock().unwrap().insert(child.id());
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(token.as_bytes())
                        .unwrap();
                    let mut output = String::new();
                    let read = child.stdout.take().unwrap().read_to_string(&mut output);
                    // Leave the set before reaping, so the watchdog only ever
                    // signals a child that has not been reaped.
                    reading.lock().unwrap().remove(&child.id());
                    read.unwrap();
                    assert!(child.wait().unwrap().success(), "{token}: {output}");
                    assert!(output.contains("fds=0,1,2\n"), "{token}: {output}");
                    assert!(output.contains(&format!("input={token}\n")), "{output}");
                }
                finished.send(()).unwrap();
            })
        })
        .collect();
    drop(finished);
    // Every thread drops its sender when it ends, by finishing or by panicking.
    let mut stalled = false;
    loop {
        match done.recv_timeout(Duration::from_secs(30)) {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stalled = true;
                for &pid in reading.lock().unwrap().iter() {
                    // SAFETY: kill reads no memory; the pid is an unreaped child.
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                }
            }
        }
    }
    for thread in threads {
        thread.join().unwrap();
    }
    assert!(!stalled, "a child held a sibling's pipe open");
}

#[test]
fn relative_paths_are_refused_before_spawning() {
    // Enough parent steps to climb to `/` from any working directory, so this
    // path names /bin/sh and would start a shell if it were not refused.
    let relative = PathBuf::from(format!("{}bin/sh", "../".repeat(64)));
    let directory = Path::new("/");
    assert!(matches!(
        spawn_piped_isolated(&relative, ["-c", "exit 0"], directory),
        Err(IsolatedSpawnError::RelativeProgram(path)) if path == relative
    ));
    assert!(matches!(
        spawn_piped_isolated(Path::new("/bin/sh"), ["-c", "exit 0"], Path::new("tmp")),
        Err(IsolatedSpawnError::RelativeDirectory(path)) if path == Path::new("tmp")
    ));
}

#[test]
fn try_wait_sees_a_running_child_and_kill_then_wait_reaps_it() {
    // The probe blocks reading standard input until this test closes it.
    let mut child = spawn_piped_isolated(&probe(), [""; 0], Path::new("/")).unwrap();
    let pid = child.id();
    assert_eq!(child.try_wait().unwrap(), None);
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(child.try_wait().unwrap(), Some(status));
    child.kill().unwrap();
    assert!(
        crate::child_exit::observe(pid).is_err(),
        "a reaped child has no wait status left"
    );
}

#[test]
fn dropping_a_running_child_kills_and_reaps_it() {
    let child = spawn_piped_isolated(&probe(), [""; 0], Path::new("/")).unwrap();
    let pid = child.id();
    assert_eq!(crate::child_exit::observe(pid).unwrap(), None);
    drop(child);
    assert!(
        crate::child_exit::observe(pid).is_err(),
        "a dropped child is reaped"
    );
}
