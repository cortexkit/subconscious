//! A new version of the app that `ck upgrade` keeps and that `ck app
//! place-waiting` installs once the app is closed, run as real programs.

use super::*;
use std::{
    io::{BufRead as _, BufReader, Read as _},
    process::{Child, Stdio},
    time::Instant,
};

const NEW: &str = "1.3.0";
const STARTS: &str = "count-app-starts";
const BOUND: Duration = Duration::from_secs(120);
#[cfg(any(target_os = "linux", windows))]
const LAUNCHER: &str = if cfg!(windows) {
    "alfonso-launcher.exe"
} else {
    "alfonso-launcher"
};

/// Ends the process it holds, so a failed test leaves nothing running.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The app as far as `ck` is concerned: a process that holds its lock.
pub(super) struct OpenApp {
    process: Process,
    input: Option<std::process::ChildStdin>,
}

impl OpenApp {
    /// Open the app of the person whose home folder this is.
    pub(super) fn of(home: &Path) -> Self {
        let lock = app_lock(home);
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        Self::start(&lock)
    }

    fn start(lock: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_parked-app-fixture"))
            .env("CK_TEST_HOLD_APP_LOCK", lock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let process = Process(child);
        assert_eq!(line.trim(), "locked");
        Self { process, input }
    }

    /// The person closes the app.
    pub(super) fn close(mut self) {
        drop(self.input.take());
        assert!(self.process.0.wait().unwrap().success());
    }

    /// The app ends without a chance to clean up.
    fn kill(self) {
        drop(self.process);
    }
}

/// Where the released app has its lock.
pub(super) fn app_lock(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Alfonso/io.cortexkit.alfonso.desktop.lock")
    } else if cfg!(windows) {
        home.join(r"AppData\Roaming\Alfonso\running.lock")
    } else {
        home.join(".config/Alfonso/running.lock")
    }
}

/// An install with version 1.2.3 of the app and a release list with 1.3.0.
struct Install {
    fixture: SetupFixture,
    old: SignedIndex,
    new: SignedIndex,
    ck: PathBuf,
    ck_digest: String,
    main: Vec<u8>,
    before: BTreeMap<PathBuf, Vec<u8>>,
    /// The glibc that this computer seems to have, if a test cares.
    glibc: Option<&'static str>,
}

impl Install {
    fn new(name: &str) -> Self {
        Self::with_archives(name, |version, main| app_archive_of(version, Some(main)))
    }

    #[cfg(any(target_os = "linux", windows))]
    fn with_launcher(name: &str, changes: bool) -> Self {
        Self::with_archives(name, |version, main| {
            let mut app = main.to_vec();
            // These are still runnable with a version label appended. The
            // app changes even when both releases ship the same launcher.
            app.extend_from_slice(version.as_bytes());
            let mut launcher = main.to_vec();
            launcher.extend_from_slice(if changes { version } else { APP_VERSION }.as_bytes());
            setup_desktop_app::app_archive_with_launcher(version, Some(&app), Some(&launcher))
        })
    }

    fn with_archives(name: &str, archive: impl Fn(&str, &[u8]) -> Vec<u8>) -> Self {
        let (fixture, ck, ck_digest) = // An upgrade looks for its companions in the spelling that the running
            // `ck` sees.
            install_with_ck(name, |ck| fs::canonicalize(ck).unwrap());
        fs::write(fixture.home.join(STARTS), b"").unwrap();
        let main = fs::read(env!("CARGO_BIN_EXE_parked-app-fixture")).unwrap();
        let index = |version: &str| index_with_ck(version, &archive(version, &main), &ck_digest);
        let (old, new) = (index(APP_VERSION), index(NEW));
        record_as_current(&fixture, &old);
        let mut install = Self {
            fixture,
            old,
            new,
            ck,
            ck_digest,
            main,
            before: BTreeMap::new(),
            glibc: None,
        };
        for args in [&["setup"][..], &["setup", APP]] {
            assert_exit(
                &install.command_with(&install.old, args).output().unwrap(),
                0,
            );
        }
        install.before = install.app();
        install
    }

    fn command_with(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let mut command = self
            .fixture
            .command_from(Command::new(&self.ck), index, args);
        command
            .env("CK_TEST_MACOS_APP_FLOOR", "1.0.0")
            // On Linux the app has its lock below the home folder, wherever
            // this variable points.
            .env("XDG_CONFIG_HOME", &self.fixture.config_home);
        if let Some(glibc) = self.glibc {
            command.env("CK_TEST_GLIBC_VERSION", glibc);
        }
        #[cfg(target_os = "macos")]
        command.env("CK_TEST_MACOS_OPEN", self.recorder());
        command
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_with(&self.new, args)
    }

    /// Instead of opening the app, write down that it would have been.
    #[cfg(target_os = "macos")]
    fn recorder(&self) -> PathBuf {
        let program = self.fixture._root.path().join("record-open");
        if !program.exists() {
            let starts = self.fixture.home.join(STARTS);
            let script = format!("#!/bin/sh\necho started >> '{}'\n", starts.display());
            write_executable(&program, &script);
        }
        program
    }

    fn starts(&self) -> usize {
        let starts = fs::read_to_string(self.fixture.home.join(STARTS)).unwrap();
        starts.lines().count()
    }

    fn upgrade(&self) -> Output {
        let output = self.command(&["upgrade", "--no-backup"]).output().unwrap();
        assert_exit(&output, 0);
        output
    }

    /// Keep version 1.3.0 while somebody has the app open.
    fn keep(&self) {
        let app = self.open();
        let output = self.upgrade();
        assert!(
            self.waits(),
            "{}{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        app.close();
    }

    fn lock(&self) -> PathBuf {
        app_lock(&self.fixture.home)
    }

    fn open(&self) -> OpenApp {
        OpenApp::of(&self.fixture.home)
    }

    fn app(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        snapshot(&app_folder(&self.fixture))
    }

    fn root(&self) -> PathBuf {
        self.fixture.data_home.join("cortexkit")
    }

    fn waits(&self) -> bool {
        let list: Value = serde_json::from_slice(&self.new.body).unwrap();
        let asset = &list["components"][APP]["assets"][host_target()][APP];
        let sha256 = asset["sha256"].as_str().unwrap();
        let folder = self.root().join("setup/app-next").join(sha256);
        folder.join("app.zip").is_file() && folder.join("app.json").is_file()
    }

    fn assert_new(&self) {
        self.assert_placed();
        let marked = if cfg!(target_os = "macos") {
            "Contents/Resources/notes.txt"
        } else {
            programs()[1]
        };
        let bytes = fs::read(app_folder(&self.fixture).join(marked)).unwrap();
        assert!(bytes.ends_with(NEW.as_bytes()), "{marked} was not replaced");
        self.assert_no_stage();
    }

    fn assert_placed(&self) {
        let version = manifest_rows(&self.fixture, "managed-binary")
            .into_iter()
            .find(|row| {
                Path::new(row["path"].as_str().unwrap())
                    == app_folder(&self.fixture).join(programs()[0])
            })
            .unwrap()["version"]
            .clone();
        assert_eq!(version, NEW);
        assert!(!self.root().join("setup/app-next").exists());
        assert!(!self.root().join("installer.journal").exists());
    }

    fn assert_no_stage(&self) {
        assert!(!self
            .app()
            .keys()
            .any(|path| path.to_string_lossy().contains(".ck-install-")));
    }

    fn assert_old(&self) {
        assert_eq!(self.app(), self.before);
    }

    /// Run the PDF helper from the app in `folder`.
    fn helper_at(&self, folder: &Path) -> Process {
        self.park(&folder.join(programs().last().unwrap()))
    }

    fn park(&self, path: &Path) -> Process {
        let mut process = Process(
            self.fixture
                .command_from(Command::new(path), &self.new, &["--park"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(process.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "parked");
        process
    }

    fn report(&self) -> Value {
        let output = self
            .command(&["--json", "upgrade", "--check", "--report"])
            .output()
            .unwrap();
        assert_exit(&output, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn place(&self) -> Value {
        answered(
            self.command(&["app", "place-waiting", "--json"])
                .output()
                .unwrap(),
        )
    }
}

fn downloads(index: &SignedIndex) -> usize {
    let requests = index.requests.lock().unwrap();
    requests
        .iter()
        .filter(|path| *path == "/alfonso.zip")
        .count()
}

#[cfg(target_os = "macos")]
impl Install {
    fn system_applications(&self) -> PathBuf {
        let folder = self.fixture._root.path().join("System Applications");
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn check_moved_app(&self, system: &Path, old_inode: u64) {
        use std::os::unix::fs::MetadataExt;
        let old = app_folder(&self.fixture);
        let new = system.join("Alfonso.app");
        assert!(!old.exists(), "the home copy stayed behind");
        assert_eq!(fs::metadata(&new).unwrap().ino(), old_inode);
        assert_eq!(
            fs::read_to_string(new.join("Contents/Resources/notes.txt")).unwrap(),
            NEW
        );
        let rows = manifest_rows(&self.fixture, "managed-binary");
        assert!(rows
            .iter()
            .any(|row| row["path"] == json!(new.join(programs()[0]))));
        assert!(!rows
            .iter()
            .any(|row| row["path"] == json!(old.join(programs()[0]))));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_app_upgrade_moves_the_bundle_only_when_it_places_a_new_version() {
    use std::os::unix::fs::MetadataExt;
    let install = Install::new("upgrade-app-location");
    let legacy = app_folder(&install.fixture);
    let inode = fs::metadata(&legacy).unwrap().ino();
    let system = install.system_applications();
    let run = |index| {
        install
            .command_with(index, &["upgrade", "--no-backup"])
            .env("CK_TEST_MACOS_APPLICATIONS", &system)
            .output()
            .inspect(|o| eprintln!("--- out\n{}\n--- err\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
            .unwrap()
    };
    assert_exit(&run(&install.old), 0);
    assert!(legacy.is_dir());
    assert!(!system.join("Alfonso.app").exists());
    assert_exit(&run(&install.new), 0);
    install.check_moved_app(&system, inode);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_place_waiting_moves_the_bundle_after_alfonso_closes() {
    use std::os::unix::fs::MetadataExt;
    let install = Install::new("waiting-app-location");
    let inode = fs::metadata(app_folder(&install.fixture)).unwrap().ino();
    let system = install.system_applications();
    let running = install.open();
    assert_exit(
        &install
            .command(&["upgrade", "--no-backup"])
            .env("CK_TEST_MACOS_APPLICATIONS", &system)
            .output()
            .inspect(|o| eprintln!("--- out\n{}\n--- err\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
            .unwrap(),
        0,
    );
    assert!(install.waits());
    assert!(!system.join("Alfonso.app").exists());
    running.close();
    let placed = answered(
        install
            .command(&["app", "place-waiting", "--json"])
            .env("CK_TEST_MACOS_APPLICATIONS", &system)
            .output()
            .inspect(|o| eprintln!("--- out\n{}\n--- err\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
            .unwrap(),
    );
    assert_eq!(placed["state"], "placed", "{placed}");
    install.check_moved_app(&system, inode);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_explicit_setup_moves_the_bundle_and_uninstall_uses_its_receipt() {
    use std::os::unix::fs::MetadataExt;
    let install = Install::new("setup-app-location");
    let inode = fs::metadata(app_folder(&install.fixture)).unwrap().ino();
    let system = install.system_applications();
    let output = install
        .command(&["setup", APP])
        .env("CK_TEST_MACOS_APPLICATIONS", &system)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(
        text(&output.stdout).contains("Alfonso is in your Applications folder."),
        "{output:?}"
    );
    install.check_moved_app(&system, inode);
    // The receipt, not any app in the home folder, decides what is removed.
    let foreign = app_folder(&install.fixture).join("foreign");
    fs::create_dir_all(foreign.parent().unwrap()).unwrap();
    fs::write(&foreign, "not installed by Setup").unwrap();
    assert_exit(
        &install
            .command(&["setup", "--uninstall", APP, "--yes"])
            .env("CK_TEST_MACOS_APPLICATIONS", &system)
            .output()
            .inspect(|o| eprintln!("--- out\n{}\n--- err\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
            .unwrap(),
        0,
    );
    assert!(!system.join("Alfonso.app").exists());
    assert_eq!(
        fs::read_to_string(foreign).unwrap(),
        "not installed by Setup"
    );
}

fn sign_index(body: &[u8]) -> String {
    let key = SigningKey::from_bytes(&[0x42; 32]);
    base64::engine::general_purpose::STANDARD.encode(key.sign(body).to_bytes())
}

fn answered(output: Output) -> Value {
    let stdout = text(&output.stdout);
    let answer: Value =
        serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(answer["schema"], "ck.app.place/v1");
    assert_eq!(stdout.lines().count(), 1);
    let failed = answer["state"] == "failed";
    assert_eq!(output.status.code(), Some(i32::from(failed)), "{output:?}");
    eprintln!("{answer} {}", text(&output.stderr));
    answer
}

fn outcome(answer: &Value) -> (&str, &str) {
    (
        answer["state"].as_str().unwrap(),
        answer["reason"].as_str().unwrap_or_default(),
    )
}

#[test]
fn waiting_app_is_kept_while_the_app_runs_and_placed_when_it_is_closed() {
    let install = Install::new("wa-run");
    assert_eq!(outcome(&install.place()), ("nothing", ""));
    let app = install.open();
    let output = install.upgrade();
    let ready = format!("Alfonso {NEW} is ready. It is installed as soon as you close Alfonso.");
    assert!(
        text(&output.stdout).lines().any(|line| line == ready),
        "{}",
        text(&output.stdout)
    );
    install.assert_old();
    assert!(install.waits());
    let report = install.report();
    assert_eq!(report["app"]["installed"], APP_VERSION);
    assert_eq!(report["app"]["staged"]["version"], NEW);
    assert_eq!(report["app"]["restart_needed"], true);
    assert_eq!(report["app_placement"]["state"], "waiting");
    assert_eq!(report["app_placement"]["reason"], "app_running");
    assert_eq!(report["updates"], json!([]));

    // The same list has nothing more to download.
    let before = downloads(&install.new);
    install.upgrade();
    assert_eq!(downloads(&install.new), before);
    let answer = install.place();
    assert_eq!(outcome(&answer), ("waiting", "app_running"));
    assert_eq!(answer["version"], NEW);
    install.assert_old();

    app.close();
    // The report knows that the app was closed, although nobody has tried to
    // place the version since.
    assert_eq!(install.report()["app_placement"]["reason"], Value::Null);
    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_new();
    let report = install.report();
    assert_eq!(report["app_placement"]["reason"], Value::Null);
    assert_eq!(report["app"]["installed"], NEW);
    assert_eq!(report["app"]["staged"], Value::Null);
    assert_eq!(report["app"]["restart_needed"], false);
    assert_eq!(report["app_placement"]["state"], "placed");
    assert_eq!(outcome(&install.place()), ("nothing", ""));
    assert_eq!(install.starts(), 0);
}

#[test]
fn waiting_app_upgrade_check_and_retry_say_which_version_is_ready() {
    let install = Install::new("wa-upgrade-ready");
    install.keep();
    let app = install.open();
    let pin = include_str!("../golden/piped/upgrade-check.waiting.txt").trim_end();
    let says_ready = |output: &str| {
        assert!(
            output.lines().any(|line| line.trim_end() == pin),
            "{output}"
        );
        assert!(!output.contains("Everything is up to date"), "{output}");
        assert!(
            !output.contains("No updates found for the programs that could be checked"),
            "{output}"
        );
    };
    for args in [["upgrade", "--check"], ["upgrade", "--no-backup"]] {
        let output = install.command(&args).output().unwrap();
        assert_exit(&output, 0);
        says_ready(&text(&output.stdout));
        let terminal = common::terminal::screen(&install.command(&args));
        says_ready(&terminal.screen().contents());
    }
    assert!(install.waits());
    app.close();
}

#[test]
fn waiting_app_upgrade_without_an_open_app_installs_at_once() {
    let install = Install::new("wa-once");
    // The app never ran here, so its folder isn't there and stays away.
    assert!(!install.lock().parent().unwrap().exists());
    // Another copy of the app, open from another folder, isn't this one.
    let other = install.fixture._root.path().join("Other/Alfonso.app");
    copy_app(&app_folder(&install.fixture), &other);
    let copy = snapshot(&other);
    let _other = install.helper_at(&other);
    let output = install.upgrade();
    let done = format!("Alfonso {NEW} is installed.");
    assert!(
        text(&output.stdout).lines().any(|line| line == done),
        "{}",
        text(&output.stdout)
    );
    install.assert_new();
    assert_eq!(snapshot(&other), copy);
    assert!(!install.lock().parent().unwrap().exists());
}

fn copy_app(from: &Path, to: &Path) {
    for (path, bytes) in snapshot(from) {
        let target = to.join(path.strip_prefix(from).unwrap());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        if fs::symlink_metadata(&path).unwrap().is_file() {
            fs::write(&target, bytes).unwrap();
            fs::set_permissions(&target, fs::metadata(&path).unwrap().permissions()).unwrap();
        } else {
            #[cfg(unix)]
            std::os::unix::fs::symlink(text(&bytes), &target).unwrap();
        }
    }
}

fn try_lock(path: &Path) -> Result<(), fs::TryLockError> {
    fs::File::open(path).unwrap().try_lock()
}

/// While the files are being swapped, `ck` has the app's lock, so nobody can
/// open an app that is half replaced. It creates the file if the app hasn't.
#[test]
fn waiting_app_holds_the_lock_of_the_app_until_it_is_complete() {
    let install = Install::new("wa-hold");
    install.keep();
    fs::remove_file(install.lock()).unwrap();
    let during = [
        "app-swapped",
        // The record of the new app is written after its files.
        "file-act",
    ];
    for (point, taken) in during
        .iter()
        .map(|point| (*point, true))
        .chain([("waiting-app-moved-aside", false)])
    {
        let marker = install.fixture._root.path().join(point);
        let placing = Process(
            install
                .command(&["app", "place-waiting", "--json"])
                .env("CK_TEST_INSTALL_CRASH_POINT", point)
                .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        until(point, || marker.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(install.lock()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let free = try_lock(&install.lock());
        assert_eq!(
            matches!(free, Err(fs::TryLockError::WouldBlock)),
            taken,
            "{point}: {free:?}"
        );
        drop(placing);
        try_lock(&install.lock()).unwrap();
        if point == "file-act" {
            break;
        }
    }
}

/// The app has a crash, and later only its PDF helper is left.
#[test]
fn waiting_app_waits_for_a_helper_and_not_for_an_app_that_was_killed() {
    let install = Install::new("wa-rest");
    install.keep();
    let app = install.open();
    assert_eq!(outcome(&install.place()), ("waiting", "app_running"));
    app.kill();
    let helper = install.helper_at(&app_folder(&install.fixture));
    assert_eq!(outcome(&install.place()), ("waiting", "app_running"));
    install.assert_old();
    drop(helper);
    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_new();
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn waiting_app_places_with_two_launchers_but_not_with_the_pdf_helper() {
    let install = Install::with_launcher("wa-launchers", true);
    install.keep();
    let folder = app_folder(&install.fixture);
    let launcher = folder.join(LAUNCHER);
    let mut launchers = [install.park(&launcher), install.park(&launcher)];
    let pdf = install.helper_at(&folder);
    assert_eq!(outcome(&install.place()), ("waiting", "app_running"));
    install.assert_old();
    drop(pdf);

    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_placed();
    assert!(fs::read(&launcher).unwrap().ends_with(NEW.as_bytes()));
    for launcher in &mut launchers {
        assert!(launcher.0.try_wait().unwrap().is_none());
    }
    #[cfg(windows)]
    assert_retired_launcher_reporting(&install);

    drop(launchers);
    #[cfg(windows)]
    {
        // A no-op upgrade after the old processes end must sweep their retired image.
        let before = downloads(&install.new);
        let output = install.upgrade();
        assert_eq!(downloads(&install.new), before);
        assert!(!text(&output.stdout).contains("installer.retired"));
        assert!(!text(&output.stderr).contains("installer.retired"));
        assert_eq!(
            fs::read_dir(install.root().join("installer.retired"))
                .unwrap()
                .count(),
            0
        );
    }
    install.assert_new();
}

#[cfg(windows)]
fn assert_retired_launcher_reporting(install: &Install) {
    let retired = install.root().join("installer.retired");
    assert_eq!(fs::read_dir(&retired).unwrap().count(), 1);
    let pin = include_str!("../golden/piped/upgrade-check.retired.verbose.txt").trim_end();
    for verbose in [false, true] {
        let mut args = vec!["upgrade", "--check"];
        if verbose {
            args.push("--verbose");
        }
        let output = install.command(&args).output().unwrap();
        assert_exit(&output, 0);
        let stdout = text(&output.stdout).replace(&retired.display().to_string(), "<retired>");
        assert_eq!(stdout.lines().any(|line| line == pin), verbose, "{stdout}");
        assert!(!text(&output.stderr).contains("leftovers listed"));
        let terminal = common::terminal::screen(&install.command(&args));
        // The Windows pseudo-terminal wraps the path. Check the text before it.
        let screen = terminal.screen().contents();
        let notice = pin.trim_end_matches(" <retired>.");
        assert_eq!(screen.contains(notice), verbose, "{screen}");
    }
    // Checks must not sweep, and both old launchers still map the same image.
    assert_eq!(fs::read_dir(retired).unwrap().count(), 1);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn waiting_app_does_not_replace_an_identical_running_launcher() {
    let install = Install::with_launcher("wa-same-launcher", false);
    install.keep();
    let path = app_folder(&install.fixture).join(LAUNCHER);
    let launcher = install.park(&path);
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::MetadataExt as _;
    #[cfg(target_os = "linux")]
    let inode = fs::metadata(&path).unwrap().ino();

    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_placed();
    // Windows would have retained the old mapped image if it had been replaced.
    install.assert_no_stage();
    #[cfg(target_os = "linux")]
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    assert!(fs::read(&path).unwrap().ends_with(APP_VERSION.as_bytes()));
    drop(launcher);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn waiting_app_restores_the_running_launcher_after_an_interruption() {
    let install = Install::with_launcher("wa-crashed-launcher", true);
    install.keep();
    let path = app_folder(&install.fixture).join(LAUNCHER);
    let mut launcher = install.park(&path);
    install_crashes::kill_at(
        install.command(&["app", "place-waiting", "--json"]),
        &install.fixture._root.path().join("app-swapped"),
        "app-swapped",
    );
    assert!(fs::read(&path).unwrap().ends_with(NEW.as_bytes()));

    // Holding the app lock keeps recovery from retrying placement before we can
    // check that it put back the whole previous app, including the mapped image.
    let app = install.open();
    assert_eq!(outcome(&install.place()), ("waiting", "app_running"));
    install.assert_old();
    assert!(install.waits());
    assert!(!install.root().join("installer.journal").exists());
    assert!(launcher.0.try_wait().unwrap().is_none());
    app.close();
    drop(launcher);
    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_new();
}

/// Something else in the place of the lock says nothing about the app, so the
/// version waits, also in an upgrade.
#[test]
fn waiting_app_waits_while_nobody_can_tell_whether_the_app_runs() {
    let install = Install::new("wa-unknown");
    install.keep();
    fs::remove_file(install.lock()).unwrap();
    #[cfg(unix)]
    {
        let target = install.fixture._root.path().join("somewhere");
        fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(target, install.lock()).unwrap();
    }
    #[cfg(windows)]
    fs::create_dir(install.lock()).unwrap();
    assert_eq!(outcome(&install.place()), ("waiting", "app_state_unknown"));
    let placement = &install.report()["app_placement"];
    assert_eq!(placement["state"], "waiting");
    assert_eq!(placement["reason"], "app_state_unknown");
    assert_eq!(placement["error"], Value::Null);
    install.upgrade();
    install.assert_old();
    assert!(install.waits());
}

/// A changed download and a withdrawn version are deleted, and the app stays.
#[test]
fn waiting_app_is_deleted_when_it_no_longer_matches_a_release_list() {
    let install = Install::new("wa-changed");
    install.keep();
    let folder = fs::read_dir(install.root().join("setup/app-next"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut archive = fs::read(folder.join("app.zip")).unwrap();
    *archive.last_mut().unwrap() ^= 1;
    fs::write(folder.join("app.zip"), archive).unwrap();
    assert_eq!(outcome(&install.place()), ("failed", "download_changed"));
    install.assert_old();
    assert!(!install.root().join("setup/app-next").exists());
    let report = install.report();
    assert_eq!(report["app"]["staged"], Value::Null);
    assert_eq!(report["app_placement"]["error"]["code"], "download_changed");
    assert_eq!(report["updates"][0]["id"], APP);
    assert_eq!(report["updates"][0]["name"], "Alfonso");
    assert_eq!(report["updates"][0]["finish"], "app_restart");

    install.keep();
    publish(&install, |component| {
        component["min_version"] = json!("1.4.0")
    });
    assert_eq!(outcome(&install.place()), ("failed", "withdrawn"));
    install.assert_old();
    assert!(!install.root().join("setup/app-next").exists());
}

/// An update to a version that can't run here leaves the installed one, is
/// downloaded once, and is installed after the person has updated the system.
#[cfg(target_os = "linux")]
#[test]
fn waiting_app_that_needs_a_newer_system_is_refused_until_the_system_is_new_enough() {
    let mut install = Install::new("wa-glibc");
    // The first upgrade also finishes other settings, which counts as a change.
    let upgrade = ["upgrade", "--no-backup"];
    let settled = install.command_with(&install.old, &upgrade).output();
    assert_exit(&settled.unwrap(), 0);
    let main = elf_needing::elf_needing(&[("GLIBC_2.34", false), ("GLIBC_2.38", true)]);
    let archive = app_archive_of(NEW, Some(&main));
    install.new = index_with_ck(NEW, &archive, &install.ck_digest);
    install.glibc = Some("2.35");
    let sentence = format!("Alfonso {NEW} needs a newer Linux than this one (glibc 2.38 or newer, this computer has 2.35), so the Alfonso you have stays installed.");
    let last = |install: &Install| -> Value {
        let output = install
            .command(&["--json", "upgrade", "--last"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["run"].clone()
    };
    let assert_refused = |install: &Install| {
        install.assert_old();
        assert_placed(&install.fixture);
        assert!(!install.waits());
        assert!(!install.root().join("setup/app-next").exists());
        let report = install.report();
        let placement = &report["app_placement"];
        assert_eq!(placement["state"], "failed");
        assert_eq!(placement["version"], NEW);
        assert_eq!(placement["error"]["code"], "app_needs_newer_system");
        assert_eq!(placement["error"]["message"], sentence);
        assert_eq!(placement["error"]["needs_glibc"], "2.38");
        assert_eq!(report["app"]["installed"], APP_VERSION);
        assert_eq!(report["app"]["staged"], Value::Null);
        // It isn't offered again on this system.
        assert_eq!(report["updates"], json!([]));
        let held = report["held"].as_array().unwrap();
        let app = held.iter().find(|part| part["id"] == APP).unwrap();
        assert_eq!(app["code"], "app_needs_newer_system");
    };

    // The first update downloads the version to look at it, the second doesn't.
    for lines in [
        &["part", "nothing_changed"][..],
        &["notice", "nothing_changed"],
    ] {
        let output = install.upgrade();
        let said = text(&output.stdout);
        assert_eq!(said.matches(&sentence).count(), 1, "{said}");
        assert_eq!(downloads(&install.new), 1);
        assert_refused(&install);
        let run = last(&install);
        assert_eq!(run["state"], "succeeded");
        assert_eq!(run["result"], "nothing_changed");
        assert_eq!(run["reason"], "app_needs_newer_system");
        let id = run["run_id"].as_str().unwrap();
        let output = install
            .command(&["upgrade", "--follow", id])
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let stream = text(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| lines.contains(&line["type"].as_str().unwrap()))
            .filter(|line| line["state"] != "working")
            .collect::<Vec<_>>();
        assert_eq!(stream.len(), 2, "{stream:?}");
        assert_eq!(stream[0]["type"], lines[0]);
        assert_eq!(stream[0]["text"], sentence);
        if lines[0] == "part" {
            assert_eq!(stream[0]["state"], "skipped");
            assert_eq!(stream[0]["reason"], "app_needs_newer_system");
        }
        assert_eq!(stream[1]["reason"], "app_needs_newer_system");
    }
    assert_eq!(outcome(&install.place()), ("nothing", ""));

    // A version that waits already isn't installed either.
    install.glibc = Some("2.38");
    install.keep();
    install.glibc = Some("2.35");
    let answer = install.place();
    assert_eq!(outcome(&answer), ("failed", "app_needs_newer_system"));
    assert_eq!(answer["sentence"], sentence);
    assert_refused(&install);

    install.glibc = Some("2.38");
    install.upgrade();
    install.assert_new();
    assert_eq!(install.report()["app_placement"]["state"], "placed");
}

/// Make a changed copy of the new release list the current one.
fn publish(install: &Install, change: impl FnOnce(&mut Value)) {
    use cortexkit_release_index::kept;
    let mut document: Value = serde_json::from_slice(&install.new.body).unwrap();
    change(&mut document["components"][APP]);
    let body = serde_json::to_vec(&document).unwrap();
    let signature = sign_index(&body);
    let lists = install.root().join("release-index");
    let generation = kept::stage_generation(&lists, &body, &signature).unwrap();
    kept::swap_current(&lists, &generation).unwrap();
}

/// A newer version replaces the one that waits. It is placed with the release list
/// it came from, also when another list is the current one by then.
#[test]
fn waiting_app_is_replaced_by_a_newer_version() {
    let install = Install::new("wa-newer");
    install.keep();
    let next = "1.4.0";
    let archive = app_archive_of(next, Some(&install.main));
    let newer = index_with_ck(next, &archive, &install.ck_digest);
    let app = install.open();
    let output = install
        .command_with(&newer, &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let waiting = fs::read_dir(install.root().join("setup/app-next"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(waiting, [sha256_hex(&archive)]);
    let last = index_with_ck(next, &archive, &install.ck_digest);
    assert_ne!(last.body, newer.body);
    let again = install
        .command_with(&last, &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&again, 0);
    assert_eq!(downloads(&last), 0);
    app.close();
    assert_eq!(outcome(&install.place()), ("placed", ""));
}

/// An update that brought only the app: undoing it deletes the download and
/// touches nothing else.
#[test]
fn waiting_app_alone_is_undone_without_touching_anything_else() {
    let install = Install::new("wa-undo");
    let undo = |args: &[&str]| {
        let args = [&["upgrade", "--undo"], args].concat();
        install.command(&args).output().unwrap()
    };
    let open = install.open();
    let update = install
        .command(&["upgrade", "--backup"])
        .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
        .output()
        .unwrap();
    assert_exit(&update, 0);
    assert!(install.waits());
    assert!(!fs::read_dir(install.root().join("windows"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.path().is_dir()));
    let list = undo(&["--list"]);
    assert_exit(&list, 0);
    assert_eq!(
        text(&list.stdout),
        format!("Alfonso {NEW} is downloaded and is installed when Alfonso closes.\n")
    );
    let list: Value = serde_json::from_slice(&undo(&["--list", "--json"]).stdout).unwrap();
    assert_eq!(
        list,
        json!({"schema": "ck.upgrade.undo/v1", "action": "list", "updates": [],
            "restored": [], "error": null, "waiting_app": NEW})
    );

    let undone = undo(&[]);
    assert_exit(&undone, 0);
    assert_eq!(
        text(&undone.stdout),
        format!("Alfonso {NEW} won't be installed. Nothing else changed. The next update offers it again.\n")
    );
    install.assert_old();
    let report = install.report();
    assert_eq!(report["app"]["staged"], Value::Null);
    assert!(report.get("app_placement").is_none());
    assert_eq!(report["updates"][0]["id"], APP);
    open.close();

    install.keep();
    let undone = undo(&["--json"]);
    assert_exit(&undone, 0);
    let undone: Value = serde_json::from_slice(&undone.stdout).unwrap();
    assert_eq!(
        undone,
        json!({"schema": "ck.upgrade.undo/v1", "action": "undo", "updates": [],
            "restored": [], "error": null, "waiting_app_removed": NEW})
    );
    let nothing = undo(&["--json"]);
    assert_exit(&nothing, 2);
    let nothing: Value = serde_json::from_slice(&nothing.stdout).unwrap();
    assert_eq!(nothing["error"]["code"], "none_open");
    assert_eq!(outcome(&install.place()), ("nothing", ""));
}

/// The version was put in place while undo waited for its turn.
#[test]
fn waiting_app_that_was_placed_meanwhile_is_not_undone() {
    let install = Install::new("wa-undo-late");
    install.keep();
    let kept = install.root().join("setup/app-next");
    let aside = install.fixture._root.path().join("aside");
    copy_app(&kept, &aside);
    assert_eq!(outcome(&install.place()), ("placed", ""));
    copy_app(&aside, &kept);
    let undone = install.command(&["upgrade", "--undo"]).output().unwrap();
    assert_exit(&undone, 0);
    assert_eq!(
        text(&undone.stdout),
        format!("Alfonso stays at {NEW}. An undo doesn't change it.\n")
    );
    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_new();
}

#[test]
fn waiting_app_never_replaces_an_app_that_setup_did_not_install() {
    let install = Install::new("wa-other");
    install.keep();
    // Another build in the same place.
    let main = app_folder(&install.fixture).join(programs()[0]);
    fs::write(&main, b"a build from somewhere else").unwrap();
    let changed = install.app();
    assert_eq!(outcome(&install.place()), ("failed", "not_managed"));
    assert_eq!(install.app(), changed);
    assert!(install.waits());
    let output = install.upgrade();
    let note = "Alfonso was changed outside CortexKit, so it isn't updated.";
    let said = text(&output.stdout);
    assert_eq!(
        said.lines().filter(|line| *line == note).count(),
        1,
        "{said}"
    );
    assert_eq!(install.app(), changed);
    assert!(!install.root().join("setup/app-next").exists());
    let report = install.report();
    assert_eq!(report["index"]["state"], "ok");
    assert_eq!(report["updates"], json!([]));
    assert_eq!(
        report["unmanaged"],
        json!([{"id": APP, "name": "Alfonso", "version": null}])
    );

    // A removed app is left out without a word, and the rest still works.
    fs::remove_dir_all(app_folder(&install.fixture)).unwrap();
    let output = install.upgrade();
    assert!(
        !text(&output.stdout).contains("Alfonso"),
        "{}",
        text(&output.stdout)
    );
    assert!(install.app().is_empty());
    let report = install.report();
    assert_eq!(report["index"]["state"], "ok");
    assert_eq!(report["updates"], json!([]));
    assert_eq!(report["unmanaged"], json!([]));
    assert!(report.get("app_placement").is_none());
}

/// Wherever `ck` stops, the next one leaves the whole old app with its new
/// version still waiting, or the whole new app.
#[test]
fn waiting_app_survives_a_crash_at_every_step() {
    // At the later points everything is in place, so the next `ck` finishes the
    // placement instead of undoing it. On macOS the first single file comes
    // after the whole bundle and is setup's own record.
    let (undone, finished): (&[&str], &[&str]) = if cfg!(target_os = "macos") {
        (
            &[
                "journal-before-begin",
                "bundle-write-ahead",
                "bundle-act",
                "app-swapped",
            ],
            &["file-write-ahead", "file-act", "waiting-app-moved-aside"],
        )
    } else if cfg!(windows) {
        (
            &[
                "journal-before-begin",
                "file-write-ahead",
                "windows-replacement-gap",
                "file-act",
                "app-swapped",
            ],
            &["waiting-app-moved-aside"],
        )
    } else {
        (
            &[
                "journal-before-begin",
                "file-write-ahead",
                "file-act",
                "app-swapped",
            ],
            &["waiting-app-moved-aside"],
        )
    };
    let points = undone.iter().chain(finished);
    for (number, point) in points.enumerate() {
        let install = Install::new(&format!("wa-crash{number}"));
        install.keep();
        let marker = install.fixture._root.path().join(point);
        install_crashes::kill_at(
            install.command(&["app", "place-waiting", "--json"]),
            &marker,
            point,
        );
        // Now the app is open. The next `ck` may only clean up.
        let app = install.open();
        let answer = install.place();
        app.close();
        if finished.contains(point) {
            let cleaned = *point == "waiting-app-moved-aside";
            let state = if cleaned { "nothing" } else { "placed" };
            assert_eq!(outcome(&answer), (state, ""), "{point}");
            install.assert_new();
            continue;
        }
        assert_eq!(outcome(&answer), ("waiting", "app_running"), "{point}");
        install.assert_old();
        assert!(install.waits(), "{point}");
        assert!(
            !install.root().join("installer.journal").exists(),
            "{point}"
        );
        assert_eq!(outcome(&install.place()), ("placed", ""), "{point}");
        install.assert_new();
    }
}

/// The transaction was closed, but its archive is still there.
#[test]
fn waiting_app_that_is_already_installed_is_only_cleaned_up() {
    let install = Install::new("wa-sealed");
    install.keep();
    let kept = install.root().join("setup/app-next");
    let aside = install.fixture._root.path().join("aside");
    copy_app(&kept, &aside);
    assert_eq!(outcome(&install.place()), ("placed", ""));
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    copy_app(&aside, &kept);
    let _app = install.open();
    let answer = install.place();
    assert_eq!(outcome(&answer), ("placed", ""));
    install.assert_new();
}

#[test]
fn waiting_app_is_placed_by_one_ck_at_a_time() {
    let install = Install::new("wa-two");
    install.keep();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(install.root().join("installer.lock"))
        .unwrap();
    lock.lock().unwrap();
    let holder = install.root().join("installer.lock.holder");
    fs::write(&holder, "pid 1, ck setup\n").unwrap();
    assert_eq!(outcome(&install.place()), ("waiting", "busy"));
    assert_eq!(install.report()["app_placement"]["reason"], "busy");
    drop(lock);
    fs::remove_file(holder).unwrap();

    // One stops in the middle of its placement; the other one answers.
    let marker = install.fixture._root.path().join("first");
    let _first = Process(
        install
            .command(&["app", "place-waiting", "--json"])
            .env("CK_TEST_INSTALL_CRASH_POINT", "app-swapped")
            .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until("the first placement", || marker.exists());
    assert_eq!(outcome(&install.place()), ("waiting", "placing"));
    assert_eq!(install.report()["app_placement"]["reason"], "placing");
    drop(_first);
    assert_eq!(outcome(&install.place()), ("placed", ""));
    install.assert_new();
}

/// Start `ck app place-waiting --wait` the way the app does and return its
/// answer. The pipes end only when nobody holds them any more.
fn start_helper(command: &mut Command) -> Value {
    // The job that a build server runs tests in can forbid its processes to
    // leave it, and the helper has to. The job entered here allows that.
    #[cfg(windows)]
    subc_jobobject::ensure_root_job().unwrap();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut answer = String::new();
    lines.read_line(&mut answer).unwrap();
    let mut rest = String::new();
    lines.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "");
    let mut errors = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    assert!(child.wait().unwrap().success(), "{answer}{errors}");
    serde_json::from_str(&answer).unwrap_or_else(|error| panic!("{error}: {answer}{errors}"))
}

const STAND_IN: &str = "CK_TEST_APP_STAND_IN";
const STAND_IN_NAME: &str =
    "setup_desktop_app::waiting_app::waiting_app_helper_outlives_the_app_that_started_it";

/// In the place of the app: join the job that ends with this process, start the
/// `ck` that the test named, pass on its answer and stay.
fn stand_in(ck: &std::ffi::OsStr) {
    let answer = start_helper(Command::new(ck).args(["app", "place-waiting", "--wait", "--json"]));
    println!("answer {answer}");
    std::thread::sleep(BOUND);
}

/// Everything the app belongs to ends right after `started`: its whole process
/// group on Unix, its whole job on Windows.
#[test]
fn waiting_app_helper_outlives_the_app_that_started_it() {
    if let Some(ck) = std::env::var_os(STAND_IN) {
        return stand_in(&ck);
    }
    let install = Install::new("wa-helper");
    install.keep();
    let app = install.open();
    let template = install.command(&[]);
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", STAND_IN_NAME, "--nocapture"])
        .envs(
            template
                .get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .env(STAND_IN, &install.ck)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut starter = Process(command.spawn().unwrap());
    let answer: Value = BufReader::new(starter.0.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .find_map(|line| {
            // The test runner prints the test's name before it, on one line.
            let (_, answer) = line.split_once("answer ")?;
            Some(serde_json::from_str(answer).unwrap())
        })
        .expect("the stand-in ended without an answer");
    assert_eq!(outcome(&answer), ("started", ""));
    assert_eq!(answer["version"], NEW);
    #[cfg(unix)]
    {
        let killed = Command::new("/bin/kill")
            .args(["-9", "--", &format!("-{}", starter.0.id())])
            .status()
            .unwrap();
        assert!(killed.success());
    }
    drop(starter);
    install.assert_old();
    assert!(install.waits());
    app.close();
    until("the helper never placed the version", || {
        !install.root().join("setup/app-next").exists()
    });
    until("the helper noted no result", || {
        install.report()["app_placement"]["state"] == "placed"
    });
    install.assert_new();
}

/// The helper gives up after its time, and the version goes on waiting.
#[test]
fn waiting_app_helper_gives_up_and_leaves_the_version() {
    let install = Install::new("wa-giveup");
    install.keep();
    let _app = install.open();
    let answer = start_helper(
        install
            .command(&["app", "place-waiting", "--wait", "--json"])
            .env("CK_TEST_APP_PLACE_LIMIT_MS", "300"),
    );
    assert_eq!(outcome(&answer), ("started", ""));
    until("the helper noted no attempt", || {
        !install.root().join("installer.lock.holder").exists()
            && install.report()["app_placement"]["state"] == "waiting"
    });
    install.assert_old();
    assert!(install.waits());
}

/// With `--reopen` the app is opened after every outcome, but never twice.
#[cfg(target_os = "macos")]
#[test]
fn waiting_app_reopens_the_app_after_every_outcome() {
    let install = Install::new("wa-reopen");
    let reopen = || {
        answered(
            install
                .command(&["app", "place-waiting", "--reopen", "--json"])
                .output()
                .unwrap(),
        )
    };
    let answer = reopen();
    assert_eq!(
        (outcome(&answer), &answer["reopened"]),
        (("nothing", ""), &json!(true))
    );
    assert_eq!(install.starts(), 1);
    install.keep();
    // Still open: it is left alone.
    let app = install.open();
    let answer = reopen();
    assert_eq!(answer["reopened"], false);
    assert_eq!(install.starts(), 1);
    app.close();

    let answer = start_helper(&mut install.command(&[
        "app",
        "place-waiting",
        "--wait",
        "--reopen",
        "--json",
    ]));
    assert_eq!(outcome(&answer), ("started", ""));
    assert_eq!(answer["reopened"], false);
    until("the helper never opened the app", || install.starts() == 2);
    install.assert_new();
}

/// An upgrade that was cut off while it replaced the service is left to the
/// next setup or upgrade. The person still gets the app back.
#[cfg(target_os = "macos")]
#[test]
fn waiting_app_leaves_an_unfinished_service_upgrade_alone_and_reopens() {
    let install = Install::new("wa-service");
    install.keep();
    let journal = install.root().join("installer.journal");
    let records = [
        json!({"record": "begin", "version": 1, "id": "1-1"}),
        json!({"record": "step", "step": {"target": install.ck, "action": {
            "kind": "activation", "module": "aft", "before": null, "after": null}}}),
    ];
    let lines = records.map(|record| format!("{record}\n")).concat();
    let mut file = create_private_journal(&journal);
    std::io::Write::write_all(&mut file, lines.as_bytes()).unwrap();
    let answer = answered(
        install
            .command(&["app", "place-waiting", "--reopen", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(outcome(&answer), ("waiting", "busy"));
    assert_eq!(answer["reopened"], true);
    assert_eq!(fs::read_to_string(&journal).unwrap(), lines);
    install.assert_old();
    assert!(install.waits());
}

#[test]
fn waiting_app_is_placed_by_setup_and_removed_with_the_app() {
    let install = Install::new("wa-setup");
    install.keep();
    assert_exit(&install.command(&["setup"]).output().unwrap(), 0);
    install.assert_new();

    let other = Install::new("wa-remove");
    other.keep();
    let app = other.open();
    let removed = other
        .command(&["setup", "--uninstall", "--yes"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .output()
        .unwrap();
    app.close();
    assert_exit(&removed, 0);
    assert_absent(&other.fixture);
    for name in ["setup/app-next", "setup/app-placement.json"] {
        assert!(!other.root().join(name).exists(), "{name} remains");
    }
}
