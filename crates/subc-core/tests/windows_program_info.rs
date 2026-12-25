//! What Windows shows a person about `ck` and the service: in Task Manager, in firewall
//! questions and in its notices, instead of a file name.
#![cfg(windows)]

use std::path::Path;

use cortexkit_windows_program_info::{icon_count, version_text};

#[test]
fn windows_reads_the_names_of_ck_and_the_service_from_the_programs() {
    for (program, description) in [
        (env!("CARGO_BIN_EXE_ck"), "CortexKit command line"),
        (env!("CARGO_BIN_EXE_ck-subc"), "CortexKit service"),
    ] {
        let program = Path::new(program);
        for (key, expected) in [
            ("CompanyName", "CortexKit"),
            ("ProductName", "CortexKit"),
            ("FileDescription", description),
            ("FileVersion", env!("CARGO_PKG_VERSION")),
            ("ProductVersion", env!("CARGO_PKG_VERSION")),
        ] {
            let text = version_text(program, key)
                .unwrap_or_else(|error| panic!("{}: {error}", program.display()));
            assert_eq!(
                text.as_deref(),
                Some(expected),
                "{key} of {}",
                program.display()
            );
        }
        assert_eq!(icon_count(program), 1, "{}", program.display());
    }
}
