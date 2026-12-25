//! What Windows shows a person about the menu: in Task Manager, in firewall
//! questions and in its notices, instead of a file name.
#![cfg(windows)]

use std::path::Path;

use cortexkit_windows_program_info::{icon_count, version_text};

#[test]
fn windows_reads_the_menus_name_from_the_program() {
    let program = Path::new(env!("CARGO_BIN_EXE_ck-menu"));
    for (key, expected) in [
        ("CompanyName", "CortexKit"),
        ("ProductName", "CortexKit"),
        ("FileDescription", "CortexKit menu"),
    ] {
        let text = version_text(program, key)
            .unwrap_or_else(|error| panic!("{}: {error}", program.display()));
        assert_eq!(text.as_deref(), Some(expected), "{key}");
    }
    // The menu carries the release's version, which its own package doesn't.
    let output = std::process::Command::new(program)
        .arg("--version")
        .output()
        .unwrap();
    let version = version_text(program, "FileVersion").unwrap().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("ck-menu {version}")
    );
    assert_eq!(icon_count(program), 1);
}
