//! Placing the regular Alfonso app: where it goes, what setup records, and
//! what happens when the app is damaged, someone else's, or half installed.

use super::*;

#[cfg(target_os = "linux")]
#[path = "../fixtures/elf_needing.rs"]
pub(super) mod elf_needing;
#[path = "first_app.rs"]
mod first_app;
#[path = "waiting_app.rs"]
mod waiting_app;

pub(super) const APP: &str = "alfonso-desktop";
pub(super) const APP_VERSION: &str = "1.2.3";
#[cfg(not(target_os = "macos"))]
const ICON_BYTES: &[u8] = b"Alfonso release icon fixture";

#[cfg(not(target_os = "macos"))]
fn icon_path(fixture: &SetupFixture) -> PathBuf {
    fixture.data_home.join("Alfonso").join(if cfg!(windows) {
        "app-icon.ico"
    } else {
        "app-icon.png"
    })
}

/// The menu entry setup writes on Windows and Linux; macOS needs none.
fn menu_entry(home: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        Some(home.join(r"AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Alfonso.lnk"))
    } else if cfg!(target_os = "linux") {
        Some(home.join(".local/share/applications/io.cortexkit.alfonso-desktop.desktop"))
    } else {
        None
    }
}

/// The folder (on macOS the bundle) that holds the app.
fn app_folder(fixture: &SetupFixture) -> PathBuf {
    if cfg!(windows) {
        fixture.data_home.join("Programs").join("Alfonso")
    } else if cfg!(target_os = "macos") {
        fixture.home.join("Applications/Alfonso.app")
    } else {
        fixture.data_home.join("cortexkit/apps/alfonso-desktop")
    }
}

pub(super) fn programs() -> &'static [&'static str] {
    if cfg!(windows) {
        &[
            "Alfonso.exe",
            "alfonso-launcher.exe",
            "alfonso-desktop-pdf.exe",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "Contents/MacOS/alfonso-desktop",
            "Contents/Helpers/alfonso-desktop-pdf",
        ]
    } else {
        &[
            "alfonso-desktop",
            "alfonso-desktop-page-view",
            "alfonso-desktop-bus",
            "alfonso-desktop-pdf",
        ]
    }
}

/// A release archive with this system's real layout. The macOS bundle is
/// signed on this computer, without a certificate.
pub(super) fn app_archive() -> Vec<u8> {
    app_archive_with(None)
}

fn app_archive_with(main: Option<&[u8]>) -> Vec<u8> {
    app_archive_of(APP_VERSION, main)
}

/// [`app_archive`] with `main` as the main program, for tests that run it.
#[cfg(not(target_os = "macos"))]
pub(super) fn app_archive_of(version: &str, main: Option<&[u8]>) -> Vec<u8> {
    app_archive_with_launcher(version, main, None)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn app_archive_with_launcher(
    version: &str,
    main: Option<&[u8]>,
    launcher: Option<&[u8]>,
) -> Vec<u8> {
    let mut files = programs()
        .iter()
        .map(|name| (*name, format!("{name} {version}").into_bytes()))
        .collect::<Vec<_>>();
    if let Some(main) = main {
        // The PDF helper, always the last one, is a program that can run as well.
        files[0].1 = main.to_vec();
        files.last_mut().unwrap().1 = main.to_vec();
    }
    if let Some(launcher) = launcher {
        if cfg!(windows) {
            files[1].1 = launcher.to_vec();
        } else {
            files.push(("alfonso-launcher", launcher.to_vec()));
        }
    }
    files.push((
        if cfg!(windows) {
            "Alfonso.ico"
        } else {
            "alfonso.png"
        },
        ICON_BYTES.to_vec(),
    ));
    files.push(("THIRD-PARTY-NOTICES.md", b"licenses".to_vec()));
    let entries = files
        .iter()
        .map(|(name, bytes)| (*name, bytes.as_slice()))
        .collect::<Vec<_>>();
    stored_zip(&entries)
}

#[cfg(target_os = "macos")]
pub(super) fn app_archive_of(version: &str, main: Option<&[u8]>) -> Vec<u8> {
    let root = TempDir::new("alfonso-app-archive");
    let bundle = root.path().join("Alfonso.app");
    for (name, source) in programs().iter().zip(["/usr/bin/true", "/usr/bin/false"]) {
        let path = bundle.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(source, &path).unwrap();
    }
    if let Some(main) = main {
        // The check before opening wants one architecture in each program,
        // which the system's own programs don't have.
        for name in programs() {
            fs::write(bundle.join(name), main).unwrap();
        }
    }
    fs::create_dir(bundle.join("Contents/Resources")).unwrap();
    fs::write(bundle.join("Contents/Resources/notes.txt"), version).unwrap();
    std::os::unix::fs::symlink("notes.txt", bundle.join("Contents/Resources/latest.txt")).unwrap();
    fs::write(
        bundle.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.cortexkit.alfonso.desktop</string>
<key>CFBundleExecutable</key><string>alfonso-desktop</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
        ),
    )
    .unwrap();
    for path in [bundle.join(programs()[1]), bundle.clone()] {
        let signed = Command::new("/usr/bin/codesign")
            .args(["--force", "--options", "runtime", "--sign", "-"])
            .arg(path)
            .output()
            .unwrap();
        assert_exit(&signed, 0);
    }
    let archive = root.path().join("app.zip");
    let zipped = Command::new("/usr/bin/ditto")
        .args(["-c", "-k", "--keepParent"])
        .arg(&bundle)
        .arg(&archive)
        .output()
        .unwrap();
    assert_exit(&zipped, 0);
    fs::read(archive).unwrap()
}

/// The checksum of the main program in an app archive, which every release list
/// names.
pub(super) fn program_digest(archive: &[u8]) -> String {
    let path = if cfg!(target_os = "macos") {
        "Alfonso.app/Contents/MacOS/alfonso-desktop"
    } else if cfg!(windows) {
        "Alfonso.exe"
    } else {
        APP
    };
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(archive)).unwrap();
    let mut program = Vec::new();
    std::io::Read::read_to_end(&mut archive.by_name(path).unwrap(), &mut program).unwrap();
    sha256_hex(&program)
}

/// Lists the app in a signed release list fixture.
pub(super) fn add_app(
    document: &mut Value,
    assets: &mut BTreeMap<String, Vec<u8>>,
    base: &str,
    archive: &[u8],
) {
    add_app_version(document, assets, base, archive, APP_VERSION);
}

pub(super) fn add_app_version(
    document: &mut Value,
    assets: &mut BTreeMap<String, Vec<u8>>,
    base: &str,
    archive: &[u8],
    version: &str,
) {
    let mut asset = fixture_asset(
        format!("{base}/alfonso.zip"),
        sha256_hex(archive),
        archive.len() as u64,
        None,
    );
    asset["executable_sha256"] = json!(program_digest(archive));
    document["components"][APP] = index_component(
        &format!("v{version}"),
        Some(version),
        &host_target(),
        [(APP, asset)],
    );
    assets.insert("/alfonso.zip".into(), archive.to_vec());
}

pub(super) fn app_index() -> SignedIndex {
    let archive = app_archive();
    serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        add_app(&mut document, &mut assets, base, &archive);
        (document, assets)
    })
}

const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
const CK_ARCHIVE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A finished install that owns its `ck`, with that program's checksum. `spell`
/// gives the form of the program's path that is recorded.
pub(super) fn install_with_ck(
    name: &str,
    spell: impl FnOnce(PathBuf) -> PathBuf,
) -> (SetupFixture, PathBuf, String) {
    let fixture = SetupFixture::installed(name);
    #[cfg(unix)]
    set_setup_managed_modes(&fixture);
    let root = fixture.data_home.join("cortexkit");
    let ck = root.join("cmd").join(platform_binary("ck"));
    fs::create_dir_all(ck.parent().unwrap()).unwrap();
    common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &ck);
    let ck = spell(ck);
    let digest = sha256_hex(&fs::read(&ck).unwrap());
    let manifest_path = root.join("installer-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "managed-binary", "path": ck, "component": "core",
        "sha256": digest, "archive_sha256": CK_ARCHIVE, "version": CORE_VERSION,
    }));
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    (fixture, ck, digest)
}

/// Record every program as the one in `index`, so that an upgrade to a list with
/// the same programs only concerns the app.
fn record_as_current(fixture: &SetupFixture, index: &SignedIndex) {
    let list: Value = serde_json::from_slice(&index.body).unwrap();
    let path = fixture.data_home.join("cortexkit/installer-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for row in manifest["mutations"].as_array_mut().unwrap() {
        let Some(program) = row["path"]
            .as_str()
            .and_then(|path| Path::new(path).file_stem()?.to_str())
        else {
            continue;
        };
        let component = &list["components"][row["component"].as_str().unwrap_or_default()];
        let asset = &component["assets"][host_target()][program];
        if row["kind"] == "managed-binary" && asset.is_object() {
            row["archive_sha256"] = asset["sha256"].clone();
            row["version"] = component["version"].clone();
        }
    }
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

/// A release list with that `ck` and the app in `archive`.
fn index_with_ck(version: &str, archive: &[u8], ck_digest: &str) -> SignedIndex {
    index_with_modules(version, archive, ck_digest, None)
}

fn index_with_modules(
    version: &str,
    archive: &[u8],
    ck_digest: &str,
    mc: Option<&[u8]>,
) -> SignedIndex {
    serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, mc);
        add_app_version(&mut document, &mut assets, base, archive, version);
        let core = &mut document["components"]["core"];
        core["version"] = json!(CORE_VERSION);
        core["release"] = json!(format!("subc-core-v{CORE_VERSION}"));
        core["assets"][host_target()]["ck"] = json!({
            "url": format!("{base}/ck.zip"), "sha256": CK_ARCHIVE,
            "executable_sha256": ck_digest, "bytes": 1,
        });
        (document, assets)
    })
}

fn run(fixture: &SetupFixture, index: &SignedIndex, args: &[&str]) -> Output {
    fixture.command(index, args).output().unwrap()
}

/// Every file and link below `root` with its contents, apart from the parts of
/// the data folder that change on any run.
pub(super) fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let Ok(info) = fs::symlink_metadata(&path) else {
            continue;
        };
        if info.is_dir() {
            pending.extend(
                fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if info.is_file() {
            files.insert(path.clone(), fs::read(&path).unwrap());
        } else {
            let target = fs::read_link(&path).unwrap();
            files.insert(path, target.to_string_lossy().into_owned().into_bytes());
        }
    }
    files
}

fn assert_placed(fixture: &SetupFixture) {
    assert_placed_version(fixture, APP_VERSION);
}

fn assert_placed_version(fixture: &SetupFixture, version: &str) {
    let folder = app_folder(fixture);
    for name in programs() {
        assert!(folder.join(name).is_file(), "missing {name}");
    }
    let rows = manifest_rows(fixture, "managed-binary");
    let row = |name: &str| {
        let path = folder.join(name);
        rows.iter()
            .find(|row| Path::new(row["path"].as_str().unwrap()) == path)
            .unwrap_or_else(|| panic!("no manifest row for {}", path.display()))
    };
    let main = row(programs()[0]);
    assert_eq!(main["component"], APP);
    assert_eq!(main["version"], version);
    assert_eq!(
        main["sha256"],
        sha256_hex(&fs::read(folder.join(programs()[0])).unwrap())
    );
    if cfg!(target_os = "macos") {
        assert!(main["bundle_sha256"].is_string());
    } else {
        for helper in &programs()[1..] {
            assert_eq!(row(helper)["component"], APP);
        }
    }
    if let Some(entry) = menu_entry(&fixture.home) {
        assert!(entry.is_file(), "missing {}", entry.display());
        assert_eq!(manifest_rows(fixture, "desktop-launcher").len(), 1);
    }
    assert!(!fixture
        .data_home
        .join("cortexkit/installer.journal")
        .exists());
}

fn assert_absent(fixture: &SetupFixture) {
    for name in programs() {
        assert!(!app_folder(fixture).join(name).exists(), "{name} remains");
    }
    if let Some(entry) = menu_entry(&fixture.home) {
        assert!(!entry.exists(), "{} remains", entry.display());
    }
}

#[test]
fn setup_desktop_app_is_placed_repaired_left_by_upgrade_and_removed() {
    let fixture = SetupFixture::installed("desktop-app-lifecycle");
    let index = app_index();
    assert_exit(&run(&fixture, &index, &["setup"]), 0);
    assert_absent(&fixture);

    assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
    assert_placed(&fixture);
    let placed = snapshot(&app_folder(&fixture));
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(fs::read(icon_path(&fixture)).unwrap(), ICON_BYTES);
        fs::write(icon_path(&fixture), b"person's icon").unwrap();
    }

    // An intact app is not downloaded or replaced again.
    let downloads = || {
        let requests = index.requests.lock().unwrap();
        requests
            .iter()
            .filter(|path| *path == "/alfonso.zip")
            .count()
    };
    let before = downloads();
    assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
    assert_eq!(downloads(), before);

    // Damage in any program is repaired, not only in the main one.
    for name in programs() {
        fs::write(app_folder(&fixture).join(name), b"damaged").unwrap();
        assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
        assert_eq!(snapshot(&app_folder(&fixture)), placed, "{name}");
        assert_placed(&fixture);
    }
    #[cfg(not(target_os = "macos"))]
    assert_eq!(fs::read(icon_path(&fixture)).unwrap(), b"person's icon");

    // A check never touches the app, and the installed version is the listed one.
    let output = run(&fixture, &index, &["upgrade", "--check"]);
    assert!(
        !text(&output.stdout).contains("Alfonso"),
        "{}",
        text(&output.stdout)
    );
    assert_eq!(snapshot(&app_folder(&fixture)), placed);

    let removed = fixture
        .command(&index, &["setup", "--uninstall", "--yes"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .output()
        .unwrap();
    assert_exit(&removed, 0);
    assert_absent(&fixture);
    #[cfg(not(target_os = "macos"))]
    assert!(!icon_path(&fixture).parent().unwrap().exists());
}

#[test]
fn setup_says_that_an_app_it_could_not_repair_is_still_there() {
    let fixture = SetupFixture::installed("desktop-app-failed-repair");
    assert_exit(&run(&fixture, &app_index(), &["setup", APP]), 0);
    let program = app_folder(&fixture).join(programs()[0]);
    fs::write(&program, b"damaged").unwrap();

    let archive = app_archive();
    let bad = serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        add_app(&mut document, &mut assets, base, &archive);
        assets.insert("/alfonso.zip".into(), vec![0; archive.len()]);
        (document, assets)
    });
    // Setup would otherwise repair the app from the archive that it kept.
    let kept = fixture.data_home.join("cortexkit/release-archives");
    if kept.exists() {
        fs::remove_dir_all(kept).unwrap();
    }
    let output = run(&fixture, &bad, &["setup", APP]);
    let said = text(&output.stdout);
    assert_exit(&output, 0);
    assert!(
        said.contains("Alfonso couldn't be repaired and was left as it was."),
        "{said}"
    );
    assert_eq!(fs::read(&program).unwrap(), b"damaged");
}

/// Before Setup existed, people wrote the entries of `subc.jsonc` by hand, with
/// members that say what holds anyway and arguments of their own.
#[test]
fn setup_desktop_app_is_placed_beside_entries_that_are_older_than_setup() {
    let fixture = SetupFixture::installed("desktop-app-older-entries");
    let index = app_index();
    assert_exit(&run(&fixture, &index, &["setup"]), 0);
    let path = fixture.config_home.join("cortexkit/subc.jsonc");
    let read = || -> Value { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
    let mut config = read();
    config["modules"]["subc-mcp"]["args"] = json!([
        "module",
        "--connection-file",
        fixture.data_home.join("mcp.json")
    ]);
    for id in ["subc-mcp", "claustrum"] {
        config["modules"][id]["env"] = json!({});
        config["modules"][id]["enabled"] = json!(true);
    }
    config["modules"]["claustrum"]["args"] = json!([]);
    fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let output = run(&fixture, &index, &["setup", APP]);
    assert_exit(&output, 0);
    assert_placed(&fixture);
    let after = read();
    for id in ["subc-mcp", "claustrum"] {
        assert_eq!(after["modules"][id], config["modules"][id], "{id}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn setup_desktop_app_repairs_bytes_named_only_by_its_receipt() {
    let fixture = SetupFixture::installed("desktop-app-receipt-only");
    let index = app_index();
    assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
    let main = app_folder(&fixture).join(APP);
    let from_release = fs::read(&main).unwrap();
    let changed = b"A local build that no signed list or trusted-build record names";
    fs::write(&main, changed).unwrap();
    let receipt_path = fixture.data_home.join("cortexkit/installer-manifest.json");
    let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    let row = receipt["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["path"].as_str().map(Path::new) == Some(main.as_path()))
        .unwrap();
    row["sha256"] = json!(sha256_hex(changed));
    fs::write(receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();

    let output = run(&fixture, &index, &["setup", APP]);
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("parts are installed and healthy"));
    assert_eq!(
        fs::read(main).unwrap(),
        from_release,
        "Setup kept an app that app.open would refuse"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn setup_desktop_app_keeps_an_admitted_older_release_with_a_damaged_companion() {
    let fixture = SetupFixture::installed("desktop-app-older-companion");
    assert_exit(&run(&fixture, &app_index(), &["setup", APP]), 0);
    let main = app_folder(&fixture).join(APP);
    let from_release = fs::read(&main).unwrap();
    fs::write(app_folder(&fixture).join("alfonso-desktop-pdf"), b"damaged").unwrap();
    let newer = serve_signed_index(|base| {
        let version = "1.2.4";
        let archive = app_archive_of(version, None);
        let (mut document, mut assets) = setup_index(base, None);
        add_app_version(&mut document, &mut assets, base, &archive, version);
        (document, assets)
    });

    let output = run(&fixture, &newer, &["setup", APP]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("alfonso-desktop-pdf is missing or changed"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Run ck upgrade to install a complete version"),
        "{stdout}"
    );
    assert_eq!(fs::read(main).unwrap(), from_release);
    assert!(!newer
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|path| path == "/alfonso.zip"));
}

#[test]
fn setup_uninstall_names_the_changed_alfonso_app_in_the_summary() {
    let fixture = SetupFixture::installed("desktop-app-uninstall-kept");
    let index = app_index();
    assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
    let app = app_folder(&fixture);
    let edited = if cfg!(target_os = "macos") {
        app.join("Contents/Info.plist")
    } else {
        app.join(programs()[0])
    };
    let mut changed = fs::read(&edited).unwrap();
    changed.extend(b"\n");
    fs::write(&edited, &changed).unwrap();

    let output = fixture
        .command(&index, &["setup", "--uninstall", "--yes"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let shown = text(&output.stdout);
    let (_, summary) = shown
        .split_once("parts were removed.")
        .expect("removal summary");
    let kept = if cfg!(target_os = "macos") {
        &app
    } else {
        &edited
    };
    let path = Path::new("~").join(kept.strip_prefix(&fixture.home).unwrap());
    assert!(
        summary.contains(&format!(
            "Kept Alfonso because it was changed: {}",
            path.display()
        )),
        "{shown}"
    );
    assert_eq!(fs::read(edited).unwrap(), changed);
}

/// The service recognises the app by its program's checksum. A release list
/// without one would install an app that nobody can open.
#[test]
fn setup_desktop_app_without_a_listed_program_checksum_changes_nothing() {
    let archive = app_archive();
    let index = serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        add_app(&mut document, &mut assets, base, &archive);
        document["components"][APP]["assets"][host_target()][APP]
            .as_object_mut()
            .unwrap()
            .remove("executable_sha256");
        (document, assets)
    });
    let fixture = SetupFixture::installed("desktop-app-no-checksum");
    let before = snapshot(&fixture.home);
    let output = run(&fixture, &index, &["setup", APP]);
    assert_ne!(output.status.code(), Some(0));
    let said = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(
        said.contains("no usable checksum") && said.contains("nothing was installed"),
        "{said}"
    );
    assert_absent(&fixture);
    let mut after = snapshot(&fixture.home);
    after.retain(|path, _| before.contains_key(path));
    assert_eq!(after, before);
    let requests = index.requests.lock().unwrap();
    assert!(!requests.iter().any(|path| path == "/alfonso.zip"));
}

#[test]
fn setup_desktop_app_from_elsewhere_stops_setup_before_anything_changes() {
    // Linux compares and adopts identical bytes on an explicit request; its
    // first-install check is covered with the setup stream.
    if cfg!(target_os = "linux") {
        return;
    }
    let index = app_index();
    let places: &[fn(&SetupFixture) -> PathBuf] = &[
        |fixture| app_folder(fixture).join("someone-elses-file"),
        |fixture| menu_entry(&fixture.home).unwrap(),
    ];
    let places = if cfg!(windows) { places } else { &places[..1] };
    for place in places {
        let fixture = SetupFixture::installed("desktop-app-unowned");
        let path = place(&fixture);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"someone else's Alfonso").unwrap();
        let before = snapshot(&fixture.home);
        let output = run(&fixture, &index, &["setup", APP]);
        assert_exit(&output, 1);
        let said = format!("{}{}", text(&output.stdout), text(&output.stderr));
        assert!(
            said.contains("Move it aside") && said.contains("Nothing was changed."),
            "{said}"
        );
        let mut after = snapshot(&fixture.home);
        after.retain(|path, _| before.contains_key(path));
        assert_eq!(after, before);
        assert_eq!(fs::read(path).unwrap(), b"someone else's Alfonso");
        assert!(manifest_rows(&fixture, "desktop-launcher").is_empty());

        // `ck upgrade` doesn't touch the app here, so someone's own copy must
        // not stop it from updating everything else.
        let upgrade = run(&fixture, &index, &["upgrade", "--check"]);
        let said = format!("{}{}", text(&upgrade.stdout), text(&upgrade.stderr));
        assert!(!said.contains("Alfonso"), "{said}");
    }
}

#[test]
fn setup_desktop_app_recovers_from_a_crash_at_each_step() {
    let points = if cfg!(target_os = "macos") {
        ["bundle-write-ahead", "bundle-act"]
    } else {
        ["file-write-ahead", "file-act"]
    };
    let index = app_index();
    for point in points {
        let fixture = SetupFixture::installed("desktop-app-crash");
        // Finish the ordinary setup first, so the app is the only change left.
        assert_exit(&run(&fixture, &index, &["setup"]), 0);
        let manifest = fixture.data_home.join("cortexkit/installer-manifest.json");
        let before = fs::read(&manifest).unwrap();
        install_crashes::kill_at(
            fixture.command(&index, &["setup", APP]),
            &fixture._root.path().join(point),
            point,
        );
        assert_eq!(fs::read(&manifest).unwrap(), before, "{point}");

        // Recovery runs before the release list is read, so a run that can't
        // reach the list shows what recovery alone leaves behind.
        let recovered = fixture
            .command(&index, &["setup", APP])
            .env("CK_RELEASE_INDEX_URL", "http://127.0.0.1:0/index.json")
            .output()
            .unwrap();
        assert!(!recovered.status.success(), "{point}");
        assert_absent(&fixture);
        assert_eq!(fs::read(&manifest).unwrap(), before, "{point}");

        assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
        assert_placed(&fixture);
    }
}

/// Windows opens the shortcut itself, not a copy of setup's idea of it.
#[cfg(windows)]
#[test]
fn setup_desktop_app_start_menu_entry_opens_the_launcher() {
    let root = TempDir::new("desktop app entry ü");
    let fixture = SetupFixture::installed("desktop-app-shortcut");
    let index = app_index();
    assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
    let local = root.path().join("Local ü");
    let folder = local.join("Programs").join("Alfonso");
    fs::create_dir_all(&folder).unwrap();
    // This fixture needs an installation beside it and panics without one, so
    // Rust's panic status shows that the shortcut started exactly this file.
    fs::copy(
        env!("CARGO_BIN_EXE_setup-handoff-probe"),
        folder.join("alfonso-launcher.exe"),
    )
    .unwrap();
    let entry = root.path().join("Alfonso.lnk");
    fs::copy(menu_entry(&fixture.home).unwrap(), &entry).unwrap();
    // The app gives its windows the same name, so they share the button.
    let named = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$folder = (New-Object -ComObject Shell.Application).NameSpace((Split-Path $env:ALFONSO_ENTRY)); $folder.ParseName('Alfonso.lnk').ExtendedProperty('System.AppUserModel.ID')",
        ])
        .env("ALFONSO_ENTRY", &entry)
        .output()
        .unwrap();
    assert_exit(&named, 0);
    assert_eq!(text(&named.stdout).trim(), "dev.cortexkit.alfonso");
    let opened = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "exit (Start-Process -FilePath $env:ALFONSO_ENTRY -PassThru -Wait).ExitCode",
        ])
        .env("ALFONSO_ENTRY", &entry)
        .env("LOCALAPPDATA", &local)
        .env_remove("CK_HANDOFF_PROBE_DIR")
        .output()
        .unwrap();
    assert_exit(&opened, 101);
}

#[cfg(windows)]
#[test]
fn setup_desktop_app_shell_reads_the_icon_location() {
    let fixture = SetupFixture::installed("desktop-app-shell-icon");
    let index = app_index();
    assert_exit(&run(&fixture, &index, &["setup", APP]), 0);
    let script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text;

[ComImport, Guid("00021401-0000-0000-C000-000000000046")]
class ShellLink {}

[ComImport, Guid("000214F9-0000-0000-C000-000000000046")]
[InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IShellLinkW {
    // Unused slots still precede GetIconLocation in the native vtable.
    void GetPath();
    void GetIDList();
    void SetIDList();
    void GetDescription();
    void SetDescription();
    void GetWorkingDirectory();
    void SetWorkingDirectory();
    void GetArguments();
    void SetArguments();
    void GetHotkey();
    void SetHotkey();
    void GetShowCmd();
    void SetShowCmd();
    void GetIconLocation([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder path,
                         int capacity, out int index);
}

public static class ReadShellLink {
    public static string Icon(string filename) {
        object link = new ShellLink();
        ((IPersistFile)link).Load(filename, 0);
        var path = new StringBuilder(1024);
        int index;
        ((IShellLinkW)link).GetIconLocation(path, path.Capacity, out index);
        return index + "|" + path;
    }
}
'@
[ReadShellLink]::Icon($env:ALFONSO_ENTRY)
"#;
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("ALFONSO_ENTRY", menu_entry(&fixture.home).unwrap())
        .env("LOCALAPPDATA", &fixture.data_home)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let actual = text(&output.stdout);
    println!("IShellLinkW::GetIconLocation returned {}", actual.trim());
    assert!(
        actual.trim() == r"0|%LOCALAPPDATA%\Alfonso\app-icon.ico"
            || actual.trim() == format!("0|{}", icon_path(&fixture).display()),
        "{actual}"
    );
}
