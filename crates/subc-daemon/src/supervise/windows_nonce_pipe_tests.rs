//! How long the daemon serves a Windows module's launch nonce pipe, and the
//! warning it logs when a running module never reads its nonce.

use super::spawn::serve_launch_nonce_pipe;
use super::DEFAULT_REGISTER_TIMEOUT;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;
use tokio::time::Instant;

const MODULE: &str = "nonce-pipe-probe";
const TARGET: &str = "subc_daemon::supervise::spawn";
const FIXTURE: &str = "supervise::windows_nonce_pipe_tests::nonce_pipe_child_fixture";
const MODE: &str = "SUBC_NONCE_PIPE_TEST_MODE";
const READ_DELAY_MS: &str = "SUBC_NONCE_PIPE_TEST_READ_DELAY_MS";
const STAY_MS: &str = "SUBC_NONCE_PIPE_TEST_STAY_MS";

fn millis(key: &str) -> Duration {
    Duration::from_millis(std::env::var(key).unwrap().parse().unwrap())
}

/// Child side. `read` mode waits, reads the nonce once through the process's
/// cached accessor, prints the outcome, then stays alive. `idle` mode never
/// reads and only stays alive.
#[test]
fn nonce_pipe_child_fixture() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    if mode == "read" {
        std::thread::sleep(millis(READ_DELAY_MS));
        match subc_os::launch_nonce() {
            Ok(Some(nonce)) if nonce.source() == subc_os::LaunchNonceSource::Pipe => {
                println!("nonce:{}", nonce.value());
            }
            other => println!("nonce-error:{other:?}"),
        }
        use std::io::Write;
        std::io::stdout().flush().unwrap();
    }
    std::thread::sleep(millis(STAY_MS));
}

fn spawn_child(
    handoff: &subc_os::LaunchNoncePipeHandoff,
    mode: &str,
    read_delay: Duration,
    stay: Duration,
) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([FIXTURE, "--exact", "--nocapture"])
        .env(MODE, mode)
        .env(READ_DELAY_MS, read_delay.as_millis().to_string())
        .env(STAY_MS, stay.as_millis().to_string())
        .env(subc_os::LAUNCH_NONCE_PIPE_ENV, handoff.name())
        .env_remove(subc_os::LAUNCH_NONCE_PIPE_FALLBACK_ENV)
        .env_remove(subc_protocol::SUBC_LAUNCH_NONCE_ENV)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish(mut child: Child, within: Duration) -> Output {
    let deadline = std::time::Instant::now() + within;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "pipe child did not finish: {}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn a_module_that_reads_its_nonce_seconds_after_spawn_still_gets_it() {
    let handoff = subc_os::LaunchNoncePipeHandoff::new("late-reader-secret").unwrap();
    let spawned_at = Instant::now();
    // Well past the one second the pipe used to be served for.
    let child = spawn_child(
        &handoff,
        "read",
        Duration::from_millis(2_500),
        Duration::ZERO,
    );
    let delivery = serve_launch_nonce_pipe(
        handoff,
        MODULE,
        child.id(),
        spawned_at + DEFAULT_REGISTER_TIMEOUT,
    )
    .unwrap();
    let output = finish(child, Duration::from_secs(30));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("nonce:late-reader-secret"), "{stdout}");
    assert!(delivery.consumed().get().is_some());
}

#[test]
fn an_unread_nonce_warns_once_when_the_register_window_ends() {
    let (captured, _guard) = crate::test_logs::start_capture(TARGET);
    let handoff = subc_os::LaunchNoncePipeHandoff::new("unread-secret").unwrap();
    let name = handoff.name().to_owned();
    let mut child = spawn_child(&handoff, "idle", Duration::ZERO, Duration::from_secs(30));
    let delivery = serve_launch_nonce_pipe(
        handoff,
        MODULE,
        child.id(),
        Instant::now() + Duration::from_millis(300),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while captured.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "no warning for an unread nonce"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // A second warning would have to come from the same, already finished,
    // serving thread; give it time to show up if it existed.
    std::thread::sleep(Duration::from_millis(200));
    let events = captured.lock().unwrap().clone();
    assert_eq!(events.len(), 1, "{events:?}");
    let (level, fields) = &events[0];
    assert_eq!(*level, tracing::Level::WARN);
    assert_eq!(fields.get("module_id").map(String::as_str), Some(MODULE));
    assert!(fields["message"].contains("never read"), "{fields:?}");
    let logged = format!("{fields:?}");
    assert!(!logged.contains("unread-secret") && !logged.contains(&name));
    assert!(delivery.consumed().get().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn a_delivered_nonce_does_not_warn_when_the_register_window_ends() {
    let (captured, _guard) = crate::test_logs::start_capture(TARGET);
    let handoff = subc_os::LaunchNoncePipeHandoff::new("read-secret").unwrap();
    // The child stays alive past the window, so only the delivery itself
    // keeps the warning away.
    let mut child = spawn_child(&handoff, "read", Duration::ZERO, Duration::from_secs(30));
    let window = Duration::from_secs(5);
    let served_at = std::time::Instant::now();
    let delivery =
        serve_launch_nonce_pipe(handoff, MODULE, child.id(), Instant::now() + window).unwrap();
    let consumed = delivery.consumed();
    while consumed.get().is_none() {
        assert!(
            served_at.elapsed() < window,
            "the child did not read its nonce inside the window"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep((window + Duration::from_millis(500)).saturating_sub(served_at.elapsed()));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the child must outlive the window"
    );
    assert!(captured.lock().unwrap().is_empty());
    child.kill().unwrap();
    child.wait().unwrap();
}
