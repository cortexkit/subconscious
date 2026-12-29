use std::process::Command;

// Cargo enables this crate's test-support feature through its dev dependency.
// Copy `ck` built without test-support before Cargo builds the test binaries.
#[test]
#[ignore = "set CK_SETUP_UNOFFERED_BIN to ck built without test-support"]
fn a_released_setup_does_not_offer_own_apps() {
    let binary = std::env::var_os("CK_SETUP_UNOFFERED_BIN").expect("ck built without test-support");
    let run = |args: &[&str]| {
        Command::new(&binary)
            .env_clear()
            .args(args)
            .output()
            .unwrap()
    };
    let shape = run(&["--ck-build-shape"]);
    assert!(shape.status.success());
    assert_eq!(
        String::from_utf8_lossy(&shape.stdout).trim(),
        "test-support: off"
    );
    let help = run(&["setup", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(!help.contains("--for "), "{help}");
    let refused = run(&["setup", "--for", "own-apps", "--dry-run"]);
    assert_eq!(refused.status.code(), Some(2));
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("unknown option \"--for\""), "{error}");
}
