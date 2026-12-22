use super::*;
use crate::setup::bootstrap_archive::ArchiveMetadata;
use crate::setup::install_journal::bootstrap::{desktop, recover_locked};
use std::{
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

fn helper(executable: &Path, name: &str) -> Command {
    let suite = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(executable);
    command.args([
        "--ignored",
        "--exact",
        &format!("{suite}::{name}"),
        "--nocapture",
    ]);
    command
}

fn installer(fixture: &Fixture) -> Command {
    let mut command = helper(&std::env::current_exe().unwrap(), "installer_child");
    command
        .env("CK_FRESHNESS_TEST_ROOT", &fixture.root)
        .env("CK_FRESHNESS_TEST_SOURCE", &fixture.source)
        .env_remove("CK_TEST_INSTALL_CRASH_POINT")
        .env_remove("CK_TEST_INSTALL_CRASH_MARKER");
    command
}

#[test]
#[ignore = "started by the isolated first-install process tests"]
fn installer_child() {
    let root = PathBuf::from(std::env::var_os("CK_FRESHNESS_TEST_ROOT").unwrap());
    let source = PathBuf::from(std::env::var_os("CK_FRESHNESS_TEST_SOURCE").unwrap());
    let acquire = if let Some(marker) = std::env::var_os("CK_FRESHNESS_TEST_PREFLIGHT") {
        preflight(&root).unwrap();
        fs::write(marker, b"preflight accepted").unwrap();
        FreshInstall::acquire_after_preflight(&root)
    } else {
        FreshInstall::acquire(&root)
    };
    let hold = match acquire {
        Ok(hold) => hold,
        Err(FreshInstallError::Refused(error)) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
        Err(error) => panic!("recovery failed: {error:?}"),
    };
    if let Some(marker) = std::env::var_os("CK_FRESHNESS_TEST_LOCKED") {
        fs::write(marker, b"locked before placement").unwrap();
        let resume = std::env::var_os("CK_FRESHNESS_TEST_RESUME").unwrap();
        wait_for_file(Path::new(&resume), || ());
    }
    let metadata = ArchiveMetadata {
        version: VERSION_TEXT.into(),
        root_name: if cfg!(windows) { "ck.exe" } else { "ck" },
        archive_sha256: "a".repeat(64),
        executable_sha256: files::digest(&source).unwrap().unwrap(),
        lists_app: false,
        preserve_test_source: false,
    };
    let target = desktop::place_locked(hold, &source, &metadata).unwrap();

    if let Some(marker) = std::env::var_os("CK_FRESHNESS_TEST_LAUNCH") {
        assert!(helper(&target, "launched_child")
            .env("CK_FRESHNESS_TEST_LAUNCH", marker)
            .status()
            .unwrap()
            .success());
    }
}

#[test]
#[ignore = "started only through a published fixture executable"]
fn launched_child() {
    let marker = std::env::var_os("CK_FRESHNESS_TEST_LAUNCH").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .unwrap()
        .write_all(b"launched once")
        .unwrap();
}

/// How long a started process may take before the test calls it stuck. Each one
/// runs a fresh copy of this large test program, which Windows scans before its
/// first start; on a busy machine that alone has taken more than 30 seconds.
const STUCK_AFTER: Duration = Duration::from_secs(180);

struct Process(Child);

impl Process {
    fn start(command: &mut Command) -> Self {
        Self(command.spawn().unwrap())
    }

    fn marker(&mut self, path: &Path) {
        wait_for_file(path, || {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "child exited before {}",
                path.display()
            );
        });
    }

    fn kill(&mut self) {
        self.0.kill().unwrap();
        assert!(!self.0.wait().unwrap().success());
    }

    fn finish(&mut self) -> ExitStatus {
        let deadline = Instant::now() + STUCK_AFTER;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "installer process did not finish"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_file(path: &Path, mut on_wait: impl FnMut()) {
    let deadline = Instant::now() + STUCK_AFTER;
    while !path.exists() {
        on_wait();
        assert!(
            Instant::now() < deadline,
            "{} did not arrive",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn interrupt(fixture: &Fixture, point: &str) {
    let marker = fixture.scratch.path().join(point);
    let mut process = Process::start(
        installer(fixture)
            .env("CK_TEST_INSTALL_CRASH_POINT", point)
            .env("CK_TEST_INSTALL_CRASH_MARKER", &marker),
    );
    process.marker(&marker);
    process.kill();
    assert_eq!(fs::read_to_string(marker).unwrap(), point);
    assert!(Journal::path(&fixture.manifest()).is_file());
}

fn kill_at(fixture: &Fixture, point: &str) {
    interrupt(fixture, point);
    assert!(!fixture.target().exists());
    assert!(!fixture.manifest().exists());
}

fn check_restart(fixture: &Fixture) {
    assert!(Process::start(&mut installer(fixture)).finish().success());
    assert!(!Journal::path(&fixture.manifest()).exists());
    assert_eq!(
        fs::read(fixture.target()).unwrap(),
        fs::read(&fixture.source).unwrap()
    );
    let inventory = super::super::super::read_inventory(&fixture.manifest()).unwrap();
    let row = inventory
        .entry_for_path("managed-binary", &fixture.target())
        .unwrap();
    assert_eq!(row["archive_sha256"], "a".repeat(64));
    assert_eq!(row["version"], VERSION_TEXT);
}

#[test]
fn next_bootstrap_installs_after_each_prepublication_kill() {
    for point in [
        "journal-before-begin",
        "desktop-after-journal-create",
        "bootstrap-write-ahead",
    ] {
        let fixture = Fixture::new();
        kill_at(&fixture, point);
        check_restart(&fixture);
    }
}

#[test]
fn installed_recovery_adopts_each_interrupted_desktop_publication() {
    for (point, inventory_published) in [
        ("bootstrap-act", false),
        ("desktop-after-bootstrap-done", false),
        ("file-write-ahead", false),
        ("file-act", true),
        ("bootstrap-before-commit", true),
    ] {
        let fixture = Fixture::new();
        let manifest = fixture.manifest();
        let target = fixture.target();
        interrupt(&fixture, point);
        assert_eq!(manifest.exists(), inventory_published, "{point}");
        let digest = files::digest(&fixture.source).unwrap().unwrap();
        assert_eq!(
            files::digest(&target).unwrap().as_deref(),
            Some(digest.as_str()),
            "{point}"
        );
        {
            let _hold =
                InstallHold::take(&manifest, "installed recovery fixture", install_lock::WAIT)
                    .unwrap();
            messages::keep(|| recover_locked(&manifest, &mut FileRecovery, false))
                .0
                .unwrap();
        }
        assert!(!Journal::path(&manifest).exists(), "{point}");
        assert_eq!(
            entries(target.parent().unwrap()).unwrap().count(),
            1,
            "{point}"
        );
        let inventory = super::super::super::read_inventory(&manifest).unwrap();
        assert_eq!(
            inventory.paths_for_kind("managed-binary"),
            std::slice::from_ref(&target)
        );
        let row = inventory.entry_for_path("managed-binary", &target).unwrap();
        assert_eq!(row["archive_sha256"], "a".repeat(64));
        assert_eq!(row["version"], VERSION_TEXT);
        assert_eq!(row["sha256"], digest);
        let before = fs::read(&manifest).unwrap();
        assert_eq!(
            Process::start(&mut installer(&fixture)).finish().code(),
            Some(2)
        );
        assert_eq!(
            files::digest(&target).unwrap().as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(fs::read(&manifest).unwrap(), before);
    }
}

#[test]
fn desktop_recovery_and_adoption_notices_stay_off_stdout() {
    let fixture = Fixture::new();
    kill_at(&fixture, "journal-before-begin");
    let output = installer(&fixture).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.contains("Recorded bootstrap executable"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("Recovered install transaction"),
        "{stdout}"
    );
    assert!(!stdout.contains("Placed ck"), "{stdout}");
}

#[test]
fn next_bootstrap_installs_after_kill_at_first_undo_record() {
    let fixture = Fixture::new();
    kill_at(&fixture, "bootstrap-write-ahead");
    kill_at(&fixture, "journal-after-first-undo");
    check_restart(&fixture);
}

#[test]
fn concurrent_first_installs_recheck_after_lock_and_only_the_winner_launches() {
    let fixture = Fixture::new();
    fs::copy(std::env::current_exe().unwrap(), &fixture.source).unwrap();
    let locked = fixture.scratch.path().join("locked");
    let resume = fixture.scratch.path().join("resume");
    let preflight = fixture.scratch.path().join("second-preflight");
    let launch = fixture.scratch.path().join("launch");
    let mut first = Process::start(
        installer(&fixture)
            .env("CK_FRESHNESS_TEST_LOCKED", &locked)
            .env("CK_FRESHNESS_TEST_RESUME", &resume)
            .env("CK_FRESHNESS_TEST_LAUNCH", &launch),
    );
    first.marker(&locked);
    let mut second = Process::start(
        installer(&fixture)
            .env("CK_FRESHNESS_TEST_PREFLIGHT", &preflight)
            .env("CK_FRESHNESS_TEST_LAUNCH", &launch),
    );
    second.marker(&preflight);
    fs::write(resume, b"place now").unwrap();

    assert!(first.finish().success());
    assert_eq!(second.finish().code(), Some(2));
    assert_eq!(fs::read(launch).unwrap(), b"launched once");
    assert_eq!(
        files::digest(&fixture.target()).unwrap(),
        files::digest(&fixture.source).unwrap()
    );
    assert!(!Journal::path(&fixture.manifest()).exists());
    let inventory = super::super::super::read_inventory(&fixture.manifest()).unwrap();
    assert!(inventory
        .entry_for_path("managed-binary", &fixture.target())
        .is_some());
}
