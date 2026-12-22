//! Placing the regular Alfonso app: where it goes, what setup records, and
//! what happens when the app is damaged, someone else's, or half installed.

use super::*;

#[path = "first_app.rs"]
mod first_app;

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

fn programs() -> &'static [&'static str] {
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
            "alfonso-desktop-pdf",
        ]
    }
}

/// A release archive with this system's real layout. The macOS bundle is
/// signed on this computer, without a certificate.
pub(super) fn app_archive() -> Vec<u8> {
    app_archive_with(None)
}

/// [`app_archive`] with `main` as the main program, for tests that run it.
#[cfg(not(target_os = "macos"))]
fn app_archive_with(main: Option<&[u8]>) -> Vec<u8> {
    let mut files = programs()
        .iter()
        .map(|name| (*name, format!("{name} {APP_VERSION}").into_bytes()))
        .collect::<Vec<_>>();
    if let Some(main) = main {
        files[0].1 = main.to_vec();
    }
    files.push((
        if cfg!(windows) {
            "Alfonso.ico"
        } else {
            "alfonso.png"
        },
        ICON_BYTES.to_vec(),
    ));
    let entries = files
        .iter()
        .map(|(name, bytes)| (*name, bytes.as_slice()))
        .collect::<Vec<_>>();
    stored_zip(&entries)
}

#[cfg(target_os = "macos")]
fn app_archive_with(main: Option<&[u8]>) -> Vec<u8> {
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
    fs::write(bundle.join("Contents/Resources/notes.txt"), APP_VERSION).unwrap();
    std::os::unix::fs::symlink("notes.txt", bundle.join("Contents/Resources/latest.txt")).unwrap();
    fs::write(
        bundle.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.cortexkit.alfonso.desktop</string>
<key>CFBundleExecutable</key><string>alfonso-desktop</string>
<key>CFBundleShortVersionString</key><string>{APP_VERSION}</string>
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

/// Lists the app in a signed release list fixture.
pub(super) fn add_app(
    document: &mut Value,
    assets: &mut BTreeMap<String, Vec<u8>>,
    base: &str,
    archive: &[u8],
) {
    let mut asset = fixture_asset(
        format!("{base}/alfonso.zip"),
        sha256_hex(archive),
        archive.len() as u64,
        None,
    );
    if cfg!(target_os = "linux") {
        let main = format!("{APP} {APP_VERSION}");
        asset["executable_sha256"] = json!(sha256_hex(main.as_bytes()));
    }
    document["components"][APP] = index_component(
        &format!("v{APP_VERSION}"),
        Some(APP_VERSION),
        &host_target(),
        [(APP, asset)],
    );
    assets.insert("/alfonso.zip".into(), archive.to_vec());
}

fn app_index() -> SignedIndex {
    let archive = app_archive();
    serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        add_app(&mut document, &mut assets, base, &archive);
        (document, assets)
    })
}

fn run(fixture: &SetupFixture, index: &SignedIndex, args: &[&str]) -> Output {
    fixture.command(index, args).output().unwrap()
}

/// Every file and link below `root` with its contents, apart from the parts of
/// the data folder that change on any run.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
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
    assert_eq!(main["version"], APP_VERSION);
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

    if !cfg!(target_os = "linux") {
        let output = run(&fixture, &index, &["upgrade", "--check"]);
        let note = "Alfonso Desktop: this version of ck can't update it yet. Left as it is.";
        assert_eq!(
            text(&output.stdout)
                .lines()
                .filter(|line| *line == note)
                .count(),
            1,
            "{}\n{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        assert_eq!(snapshot(&app_folder(&fixture)), placed);
    }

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
