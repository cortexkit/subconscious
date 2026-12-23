use super::*;

#[cfg(target_os = "linux")]
#[path = "../../../tests/fixtures/elf_needing.rs"]
mod elf_needing;

fn version(text: &str) -> Version {
    Version::parse(text).unwrap()
}

#[test]
fn app_glibc_versions_are_compared_number_by_number() {
    assert!(version("2.9") < version("2.35"));
    assert!(version("2.35") < version("2.38"));
    assert!(version("2.38") < version("3.0"));
    assert!(version("2.2.5") < version("2.3"));
    // A distribution's development version is newer than the release before.
    assert!(version("2.39.9000") > version("2.39"));
    for other in ["", "PRIVATE", "2.", "2.x", "ABI_DT_RELR"] {
        assert_eq!(Version::parse(other), None, "{other}");
    }
}

#[test]
fn app_glibc_sentences_name_both_versions() {
    let mut unmet = Unmet {
        needs: version("2.35"),
        has: Some(version("2.31")),
    };
    assert_eq!(
        unmet.left_out(),
        "Alfonso needs a newer Linux than this one (glibc 2.35 or newer, this computer has 2.31). CortexKit itself works here, and you can use Alfonso on another computer."
    );
    assert_eq!(
        unmet.stays("1.3.0"),
        "Alfonso 1.3.0 needs a newer Linux than this one (glibc 2.35 or newer, this computer has 2.31), so the Alfonso you have stays installed."
    );
    unmet.has = None;
    assert_eq!(
        unmet.left_out(),
        "Alfonso needs a Linux with glibc 2.35 or newer, and this computer has no glibc. CortexKit itself works here, and you can use Alfonso on another computer."
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;

    use cortexkit_test_support::ScratchDir;

    use super::{elf_needing::elf_needing, *};

    #[test]
    fn app_glibc_need_is_the_newest_version_even_if_it_is_weak() {
        let root = ScratchDir::new("app-glibc-need");
        let program = root.join("program");
        for (versions, needs) in [
            (
                &[("GLIBC_2.35", false), ("GLIBC_2.39", true)][..],
                Some("2.39"),
            ),
            (
                &[
                    ("GLIBC_2.2.5", false),
                    ("GLIBC_2.35", false),
                    ("GLIBC_2.9", false),
                    ("GLIBC_PRIVATE", false),
                    ("GCC_4.2.0", false),
                ],
                Some("2.35"),
            ),
            // A static program has no such table.
            (&[], None),
        ] {
            fs::write(&program, elf_needing(versions)).unwrap();
            let found = elf::needs(&program).unwrap();
            assert_eq!(found, needs.map(version), "{versions:?}");
        }
    }

    #[test]
    fn app_glibc_checks_the_helpers_and_never_stops_at_a_file_it_cannot_read() {
        let root = ScratchDir::new("app-glibc-programs");
        let app = root.join("alfonso-desktop");
        fs::write(&app, b"not a program").unwrap();
        assert!(elf::needs(&app).is_err());
        assert_eq!(unmet_by(&app), None);
        // No glibc is as new as this.
        let need = elf_needing(&[("GLIBC_99.1", false)]);
        fs::write(root.join("alfonso-desktop-pdf"), &need).unwrap();
        assert_eq!(unmet_by(&app).unwrap().needs, version("99.1"));
        // Another file in the archive isn't one of the app's programs.
        fs::remove_file(root.join("alfonso-desktop-pdf")).unwrap();
        fs::write(root.join("notes"), need).unwrap();
        assert_eq!(unmet_by(&app), None);
    }

    /// The linker's own tables, and a program that runs on this computer.
    #[cfg(target_env = "gnu")]
    #[test]
    fn app_glibc_reads_a_real_program() {
        let program = std::env::current_exe().unwrap();
        assert!(elf::needs(&program).unwrap().is_some());
        assert_eq!(unmet_by(&program), None);
    }
}
