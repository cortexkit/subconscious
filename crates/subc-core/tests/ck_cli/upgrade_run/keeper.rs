use super::*;
use std::process::Child;
#[cfg(unix)]
use subc_os::process_identity::{liveness, Liveness};

pub(in super::super) fn keeper_pid(marker: &Path) -> u32 {
    let mut pid = None;
    until("the keeper started", || {
        pid = fs::read_to_string(marker)
            .ok()
            .and_then(|text| text.strip_suffix('\n')?.parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

pub(in super::super) fn keeper_ended(pid: u32) {
    until("the keeper exited", || {
        #[cfg(unix)]
        {
            liveness(pid, None) == Liveness::Dead
        }
        #[cfg(windows)]
        {
            subc_os::listed_start_time(pid).is_ok_and(|start| start.is_none())
        }
    });
}

fn terminal(install: &Install, index: &SignedIndex, pid: &Path) -> Command {
    let mut command = install.command(index, &["upgrade", "--no-backup"]);
    command
        .env("CK_TEST_KEEPER_PID", pid)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn command_at(template: &Command, ck: &Path) -> Command {
    let mut command = Command::new(ck);
    command.args(template.get_args());
    for (name, value) in template.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        } else {
            command.env_remove(name);
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(in super::super) fn crashed(ck: &mut Child, marker: &Path) {
    until("the installer reached the cut point", || {
        assert!(
            ck.try_wait().unwrap().is_none(),
            "installer exited before the cut point"
        );
        marker.exists()
    });
    // Child::kill is SIGKILL on Unix and TerminateProcess on Windows. The
    // test retains the parent handle even if ck limits opening new handles.
    ck.kill().unwrap();
    assert!(!ck.wait().unwrap().success());
}

#[test]
fn keeper_recovers_an_open_journal_without_another_command() {
    for point in ["journal-before-begin", "file-act"] {
        let install = Install::new();
        let ck = install.root.join("bin").join(platform_binary("ck"));
        recover_after_cut_off(&install, &ck, point);
    }
}

#[test]
fn keeper_recovers_with_ck_installed_in_cmd() {
    let install = Install::new();
    let name = platform_binary("ck");
    let legacy = install.root.join("bin").join(&name);
    let cmd = install.root.join("cmd");
    fs::create_dir(&cmd).unwrap();
    let ck = cmd.join(name);
    fs::rename(&legacy, &ck).unwrap();
    let manifest = install.root.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let row = inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["path"] == json!(legacy))
        .unwrap();
    row["kind"] = json!("binary-placement");
    row["path"] = json!(ck);
    fs::write(manifest, inventory.to_string()).unwrap();
    assert!(!legacy.exists());
    recover_after_cut_off(&install, &ck, "journal-before-begin");
}

fn recover_after_cut_off(install: &Install, executable: &Path, point: &str) {
    let index = release_with_app(false);
    let files = || {
        let mut files = installed(install);
        files.retain(|path, _| {
            path.starts_with(install.root.join("bin"))
                || path.starts_with(install.root.join("cmd"))
                || path == &install.root.join("installer-manifest.json")
        });
        files
    };
    let before = files();
    let scratch = &install.fixture._root;
    let marker = scratch.path().join("cut-off");
    let pid_marker = scratch.path().join("keeper-pid");
    let mut ck = command_at(&terminal(install, &index, &pid_marker), executable)
        .env("CK_TEST_INSTALL_CRASH_POINT", point)
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
        .spawn()
        .unwrap();
    until("the installer opened its journal", || marker.exists());
    let journal = install.root.join("installer.journal");
    assert!(journal.exists());
    crashed(&mut ck, &marker);
    keeper_ended(keeper_pid(&pid_marker));
    assert!(!journal.exists(), "{point}");
    assert_eq!(files(), before, "{point}");
    let id = install.runs().remove(0);
    let run = lines(&install.file(&id));
    assert_eq!(run.last().unwrap()["type"], "notice");
    assert!(run.last().unwrap()["text"]
        .as_str()
        .unwrap()
        .starts_with("The interrupted change was put back."));
    let record = update_runs::read(&install.root, &id).unwrap().unwrap();
    assert_eq!(record.run.state, subc_control::UpdateRunState::Interrupted);
}

#[test]
fn keeper_exits_without_changes_after_a_successful_upgrade() {
    let install = Install::new();
    let (index, new) = new_ck(&install);
    let pid_marker = install.fixture._root.path().join("keeper-pid");
    assert!(terminal(&install, &index, &pid_marker)
        .status()
        .unwrap()
        .success());
    keeper_ended(keeper_pid(&pid_marker));
    assert!(!install.root.join("installer.journal").exists());
    assert_eq!(
        fs::read(install.root.join("bin").join(platform_binary("ck"))).unwrap(),
        new
    );
    assert_eq!(install.runs().len(), 1);
    assert_eq!(install.last(&index)["state"], "succeeded");
}

#[test]
fn keeper_leaves_when_another_installer_has_the_lock() {
    let install = Install::new();
    let wait = Duration::from_millis(300);
    let (lock, gate, pid) = hold_lock_after_cut_off(&install, Some(wait));
    let journal = install.root.join("installer.journal");
    let before = fs::read(&journal).unwrap();
    let started_waiting = Instant::now();
    fs::write(gate.with_extension("go"), []).unwrap();
    keeper_ended(pid);
    assert!(
        started_waiting.elapsed() >= wait,
        "the keeper left without waiting for the lock"
    );
    assert_eq!(fs::read(journal).unwrap(), before);
    drop(lock);
}

#[test]
fn keeper_recovers_when_another_installer_frees_the_lock() {
    let install = Install::new();
    let (lock, gate, pid) = hold_lock_after_cut_off(&install, None);
    let journal = install.root.join("installer.journal");
    let before = fs::read(&journal).unwrap();
    fs::write(gate.with_extension("go"), []).unwrap();
    // Let the keeper contend for the lock before the other installer leaves it.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(fs::read(&journal).unwrap(), before);
    drop(lock);
    keeper_ended(pid);
    assert!(
        !journal.exists(),
        "the keeper didn't recover when the lock became free"
    );
    assert!(!install.companion().exists());
}

fn hold_lock_after_cut_off(install: &Install, wait: Option<Duration>) -> (fs::File, PathBuf, u32) {
    let index = release_with_app(false);
    let scratch = install.fixture._root.path();
    let marker = scratch.join("cut-off");
    let pid = scratch.join("keeper-pid");
    let gate = scratch.join("keeper-lock-gate");
    let mut command = terminal(install, &index, &pid);
    if let Some(wait) = wait {
        command.env("CK_TEST_KEEPER_LOCK_WAIT_MS", wait.as_millis().to_string());
    }
    let mut ck = command
        .env("CK_TEST_INSTALL_CRASH_POINT", "file-act")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
        .env("CK_TEST_KEEPER_LOCK_GATE", &gate)
        .spawn()
        .unwrap();
    crashed(&mut ck, &marker);
    until("the keeper reached the lock", || gate.exists());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(install.root.join("installer.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    (lock, gate, keeper_pid(&pid))
}

#[test]
fn keeper_does_not_wait_for_a_reused_pid() {
    let install = Install::new();
    let index = release_with_app(false);
    let token = "ab-123";
    let request = install.root.join(format!(".keeper-{token}.requested"));
    fs::write(
        &request,
        json!({
            "asker": {"pid": std::process::id(), "start": u64::MAX},
            "note": {"run": null, "connection": null},
        })
        .to_string(),
    )
    .unwrap();
    let template = install.command(&index, &[]);
    let mut command = Command::new(template.get_program());
    command.envs(
        template
            .get_envs()
            .filter_map(|(key, value)| Some((key, value?))),
    );
    let mut ck = command
        .args(["upgrade", "detached", token])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = ck.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            ck.kill().unwrap();
            ck.wait().unwrap();
            panic!("the keeper waited for a live process whose start time does not match");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success());
    assert!(!request.exists());
}
