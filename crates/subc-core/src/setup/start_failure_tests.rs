use super::*;
use crate::setup::runtime::CommandResult;
use cortexkit_test_support::ScratchDir;
use std::fs;
use std::time::UNIX_EPOCH;

/// systemd and its journal, as far as a failed start asks them.
#[derive(Default)]
struct Manager {
    state: &'static str,
    journal: &'static str,
    calls: Vec<String>,
}

impl CommandRunner for Manager {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        self.calls.push(format!("{program} {}", args.join(" ")));
        let stdout = match program {
            "systemctl" => self.state,
            "timeout" => self.journal,
            _ => panic!("unexpected command: {program}"),
        };
        Ok(CommandResult {
            success: true,
            stdout: stdout.into(),
            ..CommandResult::default()
        })
    }
}

fn paths(root: &ScratchDir) -> RuntimePaths {
    RuntimePaths {
        definition: root.join("service"),
        daemon: root.join("bin/ck-subc"),
        config_store_root: root.join("config-store"),
    }
}

fn log(root: &ScratchDir, at: SystemTime, body: &str) {
    use std::io::Write;

    let logs = root.join("run/logs");
    fs::create_dir_all(&logs).unwrap();
    let stamp = chrono::DateTime::<chrono::Utc>::from(at).format("%Y-%m-%dT%H:%M:%S%.3fZ");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join(cortexkit_log::segment_name("subc", at)))
        .unwrap();
    writeln!(file, "{stamp} {body}").unwrap();
}

fn told(
    root: &ScratchDir,
    platform: RuntimePlatform,
    manager: &mut Manager,
    since: SystemTime,
) -> String {
    explain(platform, &paths(root), manager, since, "technical".into())
}

const BUSY: &str = "ERROR subc: subc-core failed error=\"port 8757 in use on loopback 127.0.0.1: Address already in use (os error 98); set the port in config\"";

#[test]
fn only_a_failed_unit_means_that_the_service_manager_gave_up() {
    for (platform, state, expected) in [
        (
            RuntimePlatform::Linux,
            "ActiveState=failed\nSubState=failed\nResult=exit-code\nNRestarts=5\n",
            true,
        ),
        (
            RuntimePlatform::Linux,
            "ActiveState=activating\nSubState=auto-restart\nResult=exit-code\nNRestarts=2\n",
            false,
        ),
        (
            RuntimePlatform::Linux,
            "ActiveState=active\nSubState=running\nResult=success\nNRestarts=0\n",
            false,
        ),
        (RuntimePlatform::Macos, "ActiveState=failed", false),
        (RuntimePlatform::Windows, "ActiveState=failed", false),
    ] {
        let mut manager = Manager {
            state,
            ..Manager::default()
        };
        assert_eq!(gave_up(platform, &mut manager), expected, "{state}");
    }
}

#[test]
fn a_busy_port_from_the_log_gets_its_own_sentence() {
    let root = ScratchDir::new("start-failure-port");
    let since = SystemTime::now();
    log(&root, since + Duration::from_millis(1), BUSY);
    log(
        &root,
        since + Duration::from_millis(2),
        "ERROR subc: a module failed error=other",
    );
    let mut manager = Manager::default();
    let error = told(&root, RuntimePlatform::Macos, &mut manager, since);
    assert_eq!(
        sentence(&error, "run ck setup again").unwrap(),
        "Another program uses port 8757, so the CortexKit service couldn't start. End that program or restart this computer, then run ck setup again."
    );
    assert!(error.ends_with("\ntechnical"), "{error}");
    assert!(manager.calls.is_empty());
}

#[test]
fn a_line_from_an_earlier_start_is_not_the_reason() {
    let root = ScratchDir::new("start-failure-old");
    let since = UNIX_EPOCH + Duration::from_micros(1_788_604_863_123_500);
    log(&root, since - Duration::from_micros(500), BUSY);
    log(&root, since - Duration::from_secs(5), BUSY);
    log(&root, since - Duration::from_secs(86_400), BUSY);
    let error = told(
        &root,
        RuntimePlatform::Windows,
        &mut Manager::default(),
        since,
    );
    assert_eq!(error, "technical");
    assert_eq!(sentence(&error, "try again"), None);
}

#[test]
fn the_journal_is_asked_only_when_the_log_has_nothing() {
    let root = ScratchDir::new("start-failure-journal");
    let since = UNIX_EPOCH + Duration::from_millis(1_788_604_863_123);
    let mut manager = Manager {
        journal: "subc-core: the first try\n\
                  ck-subc: refusing to start: the data home is relative\n\
                  Run ck-subc --help for accepted arguments.\n\
                  ck-subc: could not read daemon logging config from /x: y; using defaults\n",
        ..Manager::default()
    };
    let error = told(&root, RuntimePlatform::Linux, &mut manager, since);
    assert_eq!(
        sentence(&error, "try again").unwrap(),
        "The CortexKit service couldn't start: the data home is relative"
    );
    assert_eq!(
        manager.calls,
        ["timeout 5 journalctl --user -u cortexkit-subc.service -t ck-subc --since=2026-09-05 10:41:03.123000 UTC -n 20 -o cat --no-pager"]
    );

    let root = ScratchDir::new("start-failure-log-first");
    let since = SystemTime::now();
    log(&root, since + Duration::from_millis(1), BUSY);
    let error = told(&root, RuntimePlatform::Linux, &mut manager, since);
    assert!(error.contains("port 8757"), "{error}");
    assert_eq!(manager.calls.len(), 1);
}

/// The service clears its own log of credentials, but not its error output.
#[test]
fn a_credential_in_the_journal_is_not_repeated() {
    let root = ScratchDir::new("start-failure-journal-secret");
    let mut manager = Manager {
        journal: "ck-subc: refusing to start: bad setting Authorization: Bearer made-up-example-1234567890\n",
        ..Manager::default()
    };
    let since = SystemTime::now();
    let error = told(&root, RuntimePlatform::Linux, &mut manager, since);
    let words = error.lines().next().unwrap();
    assert!(
        words.starts_with("The CortexKit service couldn't start: bad setting Authorization: "),
        "{words}"
    );
    assert!(!words.contains("made-up-example"), "{words}");
}

#[test]
fn the_reason_is_one_clean_short_line_without_credentials() {
    let root = ScratchDir::new("start-failure-clean");
    let since = SystemTime::now();
    let long = "x".repeat(400);
    log(
        &root,
        since + Duration::from_millis(1),
        &format!(
            r#"ERROR subc: ck-subc: refusing to start error="a \"b\"\nc\u001b https://me:hunter2@example.com/p?key=1 {long}""#
        ),
    );
    let error = told(
        &root,
        RuntimePlatform::Macos,
        &mut Manager::default(),
        since,
    );
    let words = error
        .lines()
        .next()
        .unwrap()
        .strip_prefix(COULD_NOT_START)
        .unwrap();
    assert!(
        words.starts_with("a \"b\" c https://example.com/p xxx"),
        "{words}"
    );
    assert_eq!(words.chars().count(), 300);
}

#[test]
fn the_report_names_the_folder_that_other_users_can_write_to() {
    let root = ScratchDir::new("start-failure-folder");
    let since = SystemTime::now();
    log(
        &root,
        since + Duration::from_millis(1),
        r#"ERROR subc: subc-core failed error="failed to publish connection file /Users/test/.local/share/cortexkit/run/subc.json: refusing to publish the connection file: ancestor /Users/test/.local/share is mode 0o777, which lets another user replace the file regardless of its own 0600 mode; this is a misconfiguration check, not a defence against a same-uid caller""#,
    );
    let error = told(
        &root,
        RuntimePlatform::Macos,
        &mut Manager::default(),
        since,
    );
    assert_eq!(
        sentence(&error, "run ck setup again").as_deref(),
        Some("Another user can change files in /Users/test/.local/share, so the CortexKit service couldn't start. Restrict its permissions, then run ck setup again.")
    );
}

#[test]
fn a_program_that_the_system_cannot_load_is_named_by_the_loader() {
    let daemon = Path::new("/home/me/bin/ck-subc");
    let missing = "error while loading shared libraries: libz.so.1: cannot open shared object file";
    assert_eq!(
        error_output(&format!("/home/me/bin/ck-subc: {missing}"), daemon).as_deref(),
        Some(missing)
    );
    assert_eq!(error_output("Started the unit.", daemon), None);
}
