//! The menu as macOS runs it: inside its app, whose `LSUIElement` keeps it out of
//! the Dock. Started outside of an app it behaves differently.

#![cfg(target_os = "macos")]

use std::{
    fs,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const INFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>ck-menu</string>
<key>CFBundleIdentifier</key><string>dev.cortexkit.menu-test</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#;

/// A Mac without a screen ends the menu too, but as a success.
#[test]
fn the_menu_stays_when_it_starts_from_its_app() {
    let home = tempfile::tempdir().unwrap();
    let contents = home.path().join("Test.app/Contents");
    let program = contents.join("MacOS/ck-menu");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(contents.join("Info.plist"), INFO).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_ck-menu"), &program).unwrap();

    let mut menu = Command::new(&program)
        .env("HOME", home.path())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let enough = Instant::now() + Duration::from_secs(5);
    while Instant::now() < enough {
        if menu.try_wait().unwrap().is_some() {
            let ended = menu.wait_with_output().unwrap();
            let said = String::from_utf8_lossy(&ended.stderr);
            assert!(ended.status.success(), "the menu ended: {said}");
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    menu.kill().unwrap();
    menu.wait().unwrap();
}
