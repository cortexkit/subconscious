use super::{super::index_publication, *};
use base64::Engine as _;
use cortexkit_release_index::kept;
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::{io::Write as _, process::Command};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const VERSION: &str = "1.2.3";
const TARGETS: [AlphaTarget; 4] = [
    AlphaTarget::DarwinArm64,
    AlphaTarget::DarwinX64,
    AlphaTarget::LinuxX64,
    AlphaTarget::WindowsX64,
];

/// One archive entry: its name, Unix mode and contents. A mode of the link
/// type makes a link, whose contents are where it points.
type Entry = (String, u32, Vec<u8>);

const LINK: u32 = 0o120_777;
const FOLDER: u32 = 0o040_755;

fn main_name(target: AlphaTarget) -> &'static str {
    super::super::desktop::main_program(target)
}

/// The files of a real release for `target`, relative to the app's folder.
fn layout(target: AlphaTarget) -> Vec<Entry> {
    let entry = |name: &str, mode| {
        let bytes = format!("{name} {VERSION}").repeat(3000).into_bytes();
        (name.to_owned(), mode, bytes)
    };
    match target {
        AlphaTarget::DarwinArm64 | AlphaTarget::DarwinX64 => {
            let mut files = vec![
                ("Contents".into(), FOLDER, Vec::new()),
                entry("Contents/Info.plist", 0o644),
                entry("Contents/MacOS/alfonso-desktop", 0o755),
                entry("Contents/Helpers/alfonso-desktop-pdf", 0o755),
                entry("Contents/Resources/A/notes", 0o644),
                ("Contents/Resources/empty".into(), FOLDER, Vec::new()),
            ];
            // Creating a link on Windows needs a privilege tests don't have.
            if cfg!(unix) {
                files.push(("Contents/Resources/Current".into(), LINK, b"A".to_vec()));
            }
            files
        }
        AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64 => vec![
            entry("Alfonso.exe", 0o644),
            entry("alfonso-launcher.exe", 0o644),
            entry("alfonso-desktop-pdf.exe", 0o644),
        ],
        _ => vec![
            entry("alfonso-desktop", 0o755),
            entry("alfonso-desktop-page-view", 0o755),
            entry("alfonso-desktop-pdf", 0o755),
            entry("alfonso-desktop-bus", 0o755),
        ],
    }
}

fn zip(target: AlphaTarget, entries: &[Entry]) -> Vec<u8> {
    let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let prefix = if target.is_macos() {
        // What the Mac archiver adds beside the app for extended attributes.
        zip.start_file("__MACOSX/._Alfonso.app", options).unwrap();
        zip.write_all(b"attributes").unwrap();
        "Alfonso.app/"
    } else {
        ""
    };
    for (name, mode, bytes) in entries {
        let name = format!("{prefix}{name}");
        let options = options.unix_permissions(mode & 0o777);
        match mode & 0o170_000 {
            0o120_000 => zip
                .add_symlink(name, String::from_utf8(bytes.clone()).unwrap(), options)
                .unwrap(),
            0o040_000 => zip.add_directory(name, options).unwrap(),
            _ => {
                zip.start_file(name, options).unwrap();
                zip.write_all(bytes).unwrap();
            }
        }
    }
    zip.finish().unwrap().into_inner()
}

fn install(folder: &Path, entries: &[Entry]) {
    fs::create_dir_all(folder).unwrap();
    for (name, mode, bytes) in entries {
        let path = folder.join(name);
        match mode & 0o170_000 {
            0o040_000 => {
                fs::create_dir_all(path).unwrap();
                continue;
            }
            0o120_000 => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(std::str::from_utf8(bytes).unwrap(), path).unwrap();
                continue;
            }
            _ => {}
        }
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o777)).unwrap();
        }
    }
}

struct Fixture {
    root: ScratchDir,
    target: AlphaTarget,
    entries: Vec<Entry>,
}

impl Fixture {
    fn new(target: AlphaTarget) -> Self {
        let root = ScratchDir::new("first-app-compare");
        let entries = layout(target);
        install(&root.join("app"), &entries);
        Self {
            root,
            target,
            entries,
        }
    }

    fn compare_with(&self, archive: &[u8]) -> Result<Vec<String>, String> {
        let path = self.root.join("app.zip");
        fs::write(&path, archive).unwrap();
        let compared = compare_installed_app(
            &mut File::open(path).unwrap(),
            &self.root.join("app"),
            self.target,
        )?;
        Ok(match compared {
            Compared::Equal(_) => Vec::new(),
            Compared::Different(paths) => {
                assert!(!paths.is_empty());
                paths
            }
        })
    }

    fn differences(&self) -> Vec<String> {
        self.compare_with(&zip(self.target, &self.entries)).unwrap()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join("app").join(name)
    }
}

#[test]
fn first_app_comparison_does_not_expect_the_menu_icon_inside_the_app() {
    for (target, icon) in [
        (AlphaTarget::LinuxX64, "alfonso.png"),
        (AlphaTarget::WindowsX64, "Alfonso.ico"),
    ] {
        let app = Fixture::new(target);
        let mut entries = app.entries.clone();
        entries.push((icon.into(), 0o600, b"archive icon".to_vec()));
        let archive = zip(target, &entries);
        assert!(app.compare_with(&archive).unwrap().is_empty());
        fs::write(app.path(icon), b"unexpected file inside the app").unwrap();
        assert_eq!(app.compare_with(&archive).unwrap(), [icon]);
    }
}

#[test]
fn first_app_comparison_finds_every_kind_of_difference() {
    for target in TARGETS {
        let main = main_name(target);
        let last = layout(target)
            .into_iter()
            .rfind(|(name, _, _)| name.contains("pdf"))
            .unwrap()
            .0;
        assert_eq!(Fixture::new(target).differences(), [""; 0], "{target}");

        // The last byte, so a comparison that stops early misses it.
        let app = Fixture::new(target);
        let mut bytes = fs::read(app.path(main)).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(app.path(main), &bytes).unwrap();
        assert_eq!(app.differences(), [main], "{target}");
        bytes.pop();
        fs::write(app.path(main), &bytes).unwrap();
        assert_eq!(app.differences(), [main], "{target}");

        let app = Fixture::new(target);
        fs::remove_file(app.path(&last)).unwrap();
        assert_eq!(app.differences(), [last.as_str()], "{target}");

        let app = Fixture::new(target);
        fs::write(app.path("extra.txt"), b"").unwrap();
        assert_eq!(app.differences(), ["extra.txt"], "{target}");
        for index in 0..9 {
            fs::write(app.path(&format!("extra{index}")), b"").unwrap();
        }
        assert_eq!(app.differences().len(), 5, "{target}");

        // The main program where the helper belongs.
        let app = Fixture::new(target);
        fs::copy(app.path(main), app.path(&last)).unwrap();
        assert_eq!(app.differences(), [last.as_str()], "{target}");

        // Some file systems treat these as one name.
        let app = Fixture::new(target);
        let other = last.to_uppercase();
        let folder = Path::new(&last).parent().unwrap();
        let renamed = folder.join(Path::new(&other).file_name().unwrap());
        fs::rename(app.path(&last), app.path("aside")).unwrap();
        fs::rename(app.path("aside"), app.root.join("app").join(&renamed)).unwrap();
        let mut expected = [last.clone(), renamed.to_str().unwrap().replace('\\', "/")];
        expected.sort();
        assert_eq!(app.differences(), expected, "{target}");

        let app = Fixture::new(target);
        fs::remove_dir_all(app.root.join("app")).unwrap();
        assert!(!app.differences().is_empty(), "{target}");
    }
}

#[cfg(unix)]
#[test]
fn first_app_comparison_checks_executable_bits_and_links() {
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    for target in [AlphaTarget::DarwinArm64, AlphaTarget::LinuxX64] {
        let main = main_name(target);
        let app = Fixture::new(target);
        fs::set_permissions(app.path(main), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(app.differences(), [main], "{target}");

        // Setup makes the main program executable even if the archive doesn't.
        let mut app = Fixture::new(target);
        for (name, mode, _) in &mut app.entries {
            if name == main {
                *mode = 0o644;
            }
        }
        assert_eq!(app.differences(), [""; 0], "{target}");

        // A link to an identical file is still not the installed file.
        let app = Fixture::new(target);
        let aside = app.root.join("aside");
        fs::rename(app.path(main), &aside).unwrap();
        symlink(&aside, app.path(main)).unwrap();
        assert_eq!(app.differences(), [main], "{target}");
    }

    // The mode of any other file in the bundle comes from the archive.
    let helper = "Contents/Helpers/alfonso-desktop-pdf";
    let app = Fixture::new(AlphaTarget::DarwinArm64);
    fs::set_permissions(app.path(helper), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(app.differences(), [helper]);

    let link = "Contents/Resources/Current";
    let mut app = Fixture::new(AlphaTarget::DarwinArm64);
    fs::remove_file(app.path(link)).unwrap();
    symlink("empty", app.path(link)).unwrap();
    assert_eq!(app.differences(), [link]);

    // The archive and the folder agree here, but the link leaves the app.
    for outside in ["../../../aside", "/tmp"] {
        fs::remove_file(app.path(link)).unwrap();
        symlink(outside, app.path(link)).unwrap();
        app.entries.last_mut().unwrap().2 = outside.into();
        assert_eq!(app.differences(), [link], "{outside}");
    }
}

#[test]
fn first_app_comparison_refuses_an_archive_it_cannot_trust() {
    for target in TARGETS {
        let app = Fixture::new(target);
        let main = main_name(target);
        let folder = main.rsplit_once('/').map_or("", |(folder, _)| folder);
        let twin = format!("{folder}/{}", "x".repeat(20));
        let twin = twin.trim_start_matches('/');

        // Another entry whose name becomes the main program's after writing.
        let mut entries = app.entries.clone();
        let stand_in = format!("{}~", &main[..main.len() - 1]);
        entries.push((stand_in.clone(), 0o755, b"hidden".to_vec()));
        let mut archive = zip(target, &entries);
        let (from, to) = (stand_in.as_bytes(), main.as_bytes());
        let mut renamed = 0;
        for at in 0..archive.len() - from.len() {
            if &archive[at..at + from.len()] == from {
                archive[at..at + from.len()].copy_from_slice(to);
                renamed += 1;
            }
        }
        assert_eq!(renamed, 2, "the name is in both headers");
        let error = app.compare_with(&archive).unwrap_err();
        assert!(error.contains("twice"), "{target}: {error}");

        for name in ["../outside", "a//b", "a\\b"] {
            let mut entries = app.entries.clone();
            entries.push((twin.into(), 0o644, b"x".to_vec()));
            let mut archive = zip(target, &entries);
            // Same length, so only the name changes.
            let bad = format!("{name}{}", "x".repeat(20 - name.len()));
            for at in 0..archive.len() - 20 {
                if archive[at..at + 20] == [b'x'; 20] {
                    archive[at..at + 20].copy_from_slice(bad.as_bytes());
                }
            }
            let error = app.compare_with(&archive).unwrap_err();
            assert!(error.contains("invalid name"), "{target} {name}: {error}");
        }

        let archive = zip(target, &app.entries);
        assert!(app.compare_with(&archive[..archive.len() / 2]).is_err());
        let without_main = app
            .entries
            .iter()
            .filter(|(name, _, _)| name != main)
            .cloned()
            .collect::<Vec<_>>();
        assert!(app.compare_with(&zip(target, &without_main)).is_err());
    }
}

/// An app that only counts how often it was opened.
struct FakeApp<'a> {
    running: Vec<Running>,
    check: fn(&Path) -> Result<(), String>,
    before: Box<dyn FnMut() + 'a>,
    fails: bool,
    opened: usize,
}

impl FakeApp<'_> {
    fn new() -> Self {
        Self {
            running: vec![Running::No],
            check: |_| Ok(()),
            before: Box::new(|| {}),
            fails: false,
            opened: 0,
        }
    }
}

impl App for FakeApp<'_> {
    fn running(&mut self) -> Running {
        if self.running.len() > 1 {
            self.running.remove(0)
        } else {
            self.running[0]
        }
    }
    fn check(&self) -> fn(&Path) -> Result<(), String> {
        self.check
    }
    fn open(&mut self) -> Result<(), String> {
        if self.fails {
            return Err("fixture".into());
        }
        self.opened += 1;
        Ok(())
    }
    fn before_open(&mut self) {
        (self.before)();
    }
}

struct Installed {
    root: PathBuf,
    place: Place,
    pair: String,
}

impl Installed {
    /// An install as a first setup leaves it, in the folders this process uses.
    fn new() -> Self {
        let root = crate::setup::data_directory().unwrap();
        let place = Place::placement_default().unwrap();
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(place.folder());
        file_modes::ensure_private_parents(root.parent().unwrap()).unwrap();
        file_modes::ensure_owned_directory(&root, 0o700).unwrap();
        fs::write(root.join(super::super::install_lock::LOCK_NAME), b"").unwrap();

        let PlatformObservation::Supported(target) = PlatformObservation::current() else {
            panic!("tests run on a supported system")
        };
        let archive = zip(target, &layout(target));
        let archive_sha256 = format!("{:x}", Sha256::digest(&archive));
        let list = serde_json::to_vec(&json!({
            "schema": 1, "channel": "stable", "generated_at_ms": 0,
            "components": {APP: {"release": "v1.2.3", "version": VERSION, "assets": {
                (target.label()): {APP: {
                    "url": "https://example.com/app.zip", "sha256": archive_sha256,
                    "executable_sha256": "00",
                }}
            }}}
        }))
        .unwrap();
        let signature =
            base64::engine::general_purpose::STANDARD.encode(test_key().sign(&list).to_bytes());
        let lists = index_publication::root(&root.join("installer-manifest.json"));
        file_modes::ensure_owned_directory(&lists, 0o700).unwrap();
        let generation = kept::stage_generation(&lists, &list, &signature).unwrap();
        kept::swap_current(&lists, &generation).unwrap();
        let pair = pair_sha256(&list, &signature);

        let kept = folder(&root).join(&pair);
        file_modes::ensure_private_parents(&kept).unwrap();
        fs::write(kept.join(ARCHIVE), &archive).unwrap();
        fs::write(
            kept.join(RECORD),
            serde_json::to_vec(&json!({
                "version": VERSION, "target": target.label(), "archive_sha256": archive_sha256,
                "index_pair_sha256": pair, "app_path": place.app,
            }))
            .unwrap(),
        )
        .unwrap();
        install(place.folder(), &layout(target));
        Self { root, place, pair }
    }

    fn kept(&self, name: &str) -> PathBuf {
        folder(&self.root).join(&self.pair).join(name)
    }

    fn open(&self, app: &mut FakeApp) -> Result<(), Refusal> {
        self.open_within(app, Duration::from_secs(60))
    }

    fn open_within(&self, app: &mut FakeApp, checks: Duration) -> Result<(), Refusal> {
        let lock = Duration::ZERO;
        open_after_setup(&self.pair, app, &Limits { lock, checks })
    }

    /// A refusal opens nothing, keeps the download and can be repeated.
    fn refuses(&self, mut app: FakeApp, expected: &str) -> Refusal {
        let before = fs::read(self.kept(ARCHIVE)).ok();
        let refusal = self.open(&mut app).unwrap_err();
        assert_eq!(refusal.reason(), expected);
        assert_eq!(app.opened, 0, "{expected}");
        assert_eq!(fs::read(self.kept(ARCHIVE)).ok(), before, "{expected}");
        refusal
    }
}

fn test_key() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 32])
}

#[test]
fn first_app_continue_checks_everything_before_it_opens() {
    const CHILD: &str = "CK_TEST_FIRST_APP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // The install's folders and the test key come from the environment.
        let root = ScratchDir::new("first-app-continue");
        let home = fs::canonicalize(root.path()).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "setup::first_app::tests::first_app_continue_checks_everything_before_it_opens",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", home.join("home"))
            .env("CK_TEST_MACOS_APPLICATIONS", home.join("home/Applications"))
            .env("USERPROFILE", home.join("home"))
            .env("LOCALAPPDATA", home.join("local"))
            .env("APPDATA", home.join("roaming"))
            .env("XDG_DATA_HOME", home.join("local"))
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                base64::engine::general_purpose::STANDARD.encode(test_key().verifying_key()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let main = main_name(match PlatformObservation::current() {
        PlatformObservation::Supported(target) => target,
        PlatformObservation::Unsupported(_) => unreachable!(),
    });

    // Opened once. The next Continue brings the running app forward, and one
    // after the person quit it says to open it by hand.
    let install = Installed::new();
    let mut app = FakeApp::new();
    install.open(&mut app).unwrap();
    assert_eq!(app.opened, 1);
    assert!(!install.kept(ARCHIVE).exists());
    app.running = vec![Running::Installed];
    install.open(&mut app).unwrap();
    assert_eq!(app.opened, 2);
    install.refuses(FakeApp::new(), "already_opened");

    // Damaged in every place at once: the first failed check answers.
    let install = Installed::new();
    fs::remove_dir_all(install.place.folder()).unwrap();
    fs::write(install.kept(ARCHIVE), b"changed").unwrap();
    let mut app = FakeApp::new();
    let other = "0".repeat(64);
    let limits = Limits::default();
    assert_eq!(
        open_after_setup(&other, &mut app, &limits).unwrap_err(),
        Refusal::NotThisInstall
    );
    install.refuses(FakeApp::new(), "download_changed");
    fs::remove_file(install.kept(ARCHIVE)).unwrap();
    install.refuses(FakeApp::new(), "download_missing");

    let install = Installed::new();
    let record = fs::read(install.kept(RECORD)).unwrap();
    for (field, value) in [
        ("version", "9.9.9"),
        ("target", "other"),
        ("archive_sha256", "00"),
        ("index_pair_sha256", "00"),
        ("app_path", "/elsewhere"),
    ] {
        let mut changed: Value = serde_json::from_slice(&record).unwrap();
        changed[field] = value.into();
        fs::write(install.kept(RECORD), changed.to_string()).unwrap();
        install.refuses(FakeApp::new(), "not_this_install");
    }
    fs::write(install.kept(RECORD), &record).unwrap();

    // Refusals leave the way open: after each of these the last one opens.
    let mut app = FakeApp::new();
    app.check = |_| Err("fixture".into());
    install.refuses(app, "signature_rejected");
    let mut app = FakeApp::new();
    app.check = |_| Err("fixture".into());
    app.running = vec![Running::Installed];
    install.refuses(app, "signature_rejected");
    for running in [
        vec![Running::Elsewhere],
        // It started while the files were compared.
        vec![Running::No, Running::Elsewhere],
    ] {
        let mut app = FakeApp::new();
        app.running = running;
        install.refuses(app, "other_copy_running");
    }
    let mut app = FakeApp::new();
    app.fails = true;
    install.refuses(app, "open_failed");
    let mut app = FakeApp::new();
    app.check = |_| {
        std::thread::sleep(Duration::from_secs(2));
        Ok(())
    };
    let late = install.open_within(&mut app, Duration::from_millis(50));
    assert_eq!(late.unwrap_err(), Refusal::TimedOut);
    assert_eq!(app.opened, 0);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(install.root.join(super::super::install_lock::LOCK_NAME))
        .unwrap();
    lock.lock().unwrap();
    install.refuses(FakeApp::new(), "busy");
    drop(lock);
    let mut app = FakeApp::new();
    install.open(&mut app).unwrap();
    assert_eq!(app.opened, 1);

    // The same bytes in another file, between the comparison and the opening.
    let install = Installed::new();
    let program = install.place.app.clone();
    let mut app = FakeApp::new();
    app.before = Box::new(move || {
        let twin = program.with_file_name("twin");
        fs::copy(&program, &twin).unwrap();
        fs::remove_file(&program).unwrap();
        fs::rename(twin, &program).unwrap();
    });
    let refusal = install.refuses(app, "files_differ");
    assert_eq!(refusal, Refusal::FilesDiffer(vec![main.into()]));

    // A later setup or update forgets the download.
    discard(&install.root);
    assert!(!install.root.join("setup").exists());
    install.refuses(FakeApp::new(), "download_missing");
}

#[test]
fn app_refusal_facts_do_not_expose_paths() {
    let path = "Contents/Info.plist";
    let answer = answer_on(&Err(Refusal::FilesDiffer(vec![path.into()])), "macos");
    let cause = crate::causes::tests::pin(&answer, "app_files_differ");
    assert_eq!(answer["files"], serde_json::json!([path]));
    assert_eq!(answer["reason"], "files_differ");
    assert_eq!(
        cause
            .started
            .as_ref()
            .map(cortexkit_causes::Started::as_str),
        Some("no")
    );
    assert!(cause.values.is_empty());
}

#[test]
fn first_app_answers_match_the_samples() {
    let directory =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-app-open-after-setup-v1");
    let main = "Contents/MacOS/alfonso-desktop";
    let mut samples = std::collections::BTreeMap::new();
    for result in [
        Ok(()),
        Err(Refusal::Busy),
        Err(Refusal::TimedOut),
        Err(Refusal::NotThisInstall),
        Err(Refusal::AlreadyOpened),
        Err(Refusal::DownloadMissing),
        Err(Refusal::DownloadChanged),
        Err(Refusal::FilesDiffer(vec![
            "Contents/Info.plist".into(),
            main.into(),
        ])),
        Err(Refusal::SignatureRejected),
        Err(Refusal::OtherCopyRunning),
        Err(Refusal::OpenFailed),
    ] {
        let name = match &result {
            Ok(()) => "opened",
            Err(refusal) => {
                assert!(refusal.sentence().ends_with(" Nothing was changed."));
                refusal.reason()
            }
        };
        let answers =
            ["macos", "windows", "linux"].map(|system| (system, answer_on(&result, system)));
        let by_system = answers.iter().any(|(_, answer)| *answer != answers[0].1);
        for (system, answer) in answers {
            let file = if by_system {
                format!("{name}-{system}.json")
            } else {
                format!("{name}.json")
            };
            samples.insert(file, format!("{answer}\n"));
        }
    }
    let sums = samples
        .iter()
        .map(|(name, body)| format!("{:x}  {name}\n", Sha256::digest(body)))
        .collect::<String>();
    samples.insert("SHA256SUMS".into(), sums);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::create_dir_all(&directory).unwrap();
        for (name, body) in &samples {
            fs::write(directory.join(name), body).unwrap();
        }
    }
    let mut files = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "README.md")
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(files, samples.keys().cloned().collect::<Vec<_>>());
    for (name, body) in samples {
        assert_eq!(fs::read_to_string(directory.join(&name)).unwrap(), body);
    }
}
