use super::*;
use cortexkit_test_support::ScratchDir;

#[test]
fn desktop_windows_archive_accepts_only_the_exact_icon_name() {
    let staging = ScratchDir::new("windows-archive-icon");
    let executable = staging.join(PROGRAM);
    fs::write(&executable, b"app").unwrap();
    for helper in HELPERS {
        fs::write(staging.join(helper.name), b"helper").unwrap();
    }
    validate_helpers(&executable).unwrap();
    fs::write(staging.join("Alfonso.ico"), b"icon").unwrap();
    validate_helpers(&executable).unwrap();
    fs::remove_file(staging.join("Alfonso.ico")).unwrap();
    for unexpected in ["alfonso.ico", "alfonso.png", "unrelated.exe"] {
        let path = staging.join(unexpected);
        fs::write(&path, b"extra file").unwrap();
        assert!(validate_helpers(&executable)
            .unwrap_err()
            .contains(unexpected));
        fs::remove_file(path).unwrap();
    }
}
