use super::*;
use cortexkit_test_support::ScratchDir;
use std::{env, fs, process::Command};

const ENV_HELPER: &str = "setup::bootstrap_handoff::tests::production_environment_helper";
const PHASE: &str = "CK_HANDOFF_ENV_HELPER_PHASE";
const VARS: [&str; 5] = [
    "CK_RELEASE_INDEX_URL",
    "CK_TEST_RELEASE_INDEX_PUBKEY",
    "CK_BOOTSTRAP_PROFILE",
    "CK_BOOTSTRAP_PROFILE_KIND",
    "CK_BOOTSTRAP_WINDOWS_PATH",
];

#[test]
fn an_app_in_the_way_has_its_own_error() {
    let code = |found| refuse_other_app(found).map_err(|error| error.code());
    assert_eq!(code(Ok(None)), Ok(()));
    assert_eq!(code(Ok(Some("Alfonso.app".into()))), Err("other_app"));
    assert_eq!(code(Err("no home folder".into())), Err("setup_unavailable"));
}

#[test]
fn production_handoff_replaces_inherited_path_variables_and_scrubs_release_overrides() {
    let fixture = ScratchDir::new("handoff-environment");
    let home = fixture.join("home");
    let mut command = Command::new(env::current_exe().unwrap());
    command.args(["--ignored", "--exact", ENV_HELPER, "--nocapture"]);
    command
        .env(PHASE, "bootstrap")
        .env("HOME", &home)
        .env("SHELL", "/bin/bash")
        .env("ZDOTDIR", fixture.join("zdotdir"))
        .env("XDG_CONFIG_HOME", fixture.join("config"))
        .env("XDG_STATE_HOME", fixture.join("state"));
    for (index, var) in VARS.into_iter().enumerate() {
        command.env(var, format!("sentinel-{index}"));
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("only bootstrap-selected PATH"));
}

#[test]
#[ignore = "exec/spawn fixture, invoked by the environment test"]
fn production_environment_helper() {
    assert_eq!(env::var(PHASE).unwrap(), "bootstrap");
    if env::args().any(|arg| arg == "--test-threads=1") {
        for var in &VARS[..2] {
            assert!(env::var_os(var).is_none(), "{var} reached the child");
        }
        #[cfg(unix)]
        {
            let home = std::path::PathBuf::from(env::var_os("HOME").unwrap());
            let name = if cfg!(target_os = "macos") {
                ".bash_profile"
            } else {
                ".bashrc"
            };
            assert_eq!(env::var_os(VARS[2]), Some(home.join(name).into_os_string()));
            assert_eq!(env::var(VARS[3]).as_deref(), Ok("posix"));
            assert!(env::var_os(VARS[4]).is_none());
        }
        #[cfg(windows)]
        {
            assert!(env::var_os(VARS[2]).is_none());
            assert!(env::var_os(VARS[3]).is_none());
            assert_eq!(env::var(VARS[4]).as_deref(), Ok("1"));
        }
        println!("only bootstrap-selected PATH");
        return;
    }
    for (index, var) in VARS.into_iter().enumerate() {
        assert_eq!(env::var(var).unwrap(), format!("sentinel-{index}"));
    }
    let image = env::current_exe().unwrap();
    let digest = files::digest(&image).unwrap().unwrap();
    // A harness argument distinguishes the launched copy without changing
    // the environment that the bootstrap passes to it.
    let args = [
        "--ignored",
        "--exact",
        ENV_HELPER,
        "--nocapture",
        "--test-threads=1",
    ]
    .map(OsString::from)
    .into();
    assert_eq!(launch(&image, args, &digest, false, true).unwrap(), 0);
}

#[test]
fn changed_or_nonregular_destination_is_left_alone_without_execution_guidance() {
    let fixture = ScratchDir::new("bootstrap-launch-binding");
    let path = fixture
        .path()
        .join(if cfg!(windows) { "ck.exe" } else { "ck" });
    fs::write(&path, b"verified bytes").unwrap();
    let expected = files::digest(&path).unwrap().unwrap();
    let control = launch(&path, vec![], &expected, false, false).unwrap_err();
    assert!(control
        .to_string()
        .contains("Run installed `ck setup --stream`."));

    let assert_refused = || {
        let error = launch(&path, vec![], &expected, false, false).unwrap_err();
        assert_eq!(error.exit_code(), 1);
        let sentence = error.to_string();
        assert!(sentence.contains(&path.display().to_string()), "{sentence}");
        assert!(sentence.contains("failed verification"), "{sentence}");
        assert!(!sentence.contains("ck setup"), "{sentence}");
    };
    fs::write(&path, b"changed after unlock").unwrap();
    assert_refused();
    assert_eq!(fs::read(&path).unwrap(), b"changed after unlock");

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_refused();
    assert!(path.is_dir());
}

#[cfg(windows)]
#[test]
fn launches_verified_executable_beyond_legacy_windows_path_limit() {
    use std::{
        os::windows::ffi::OsStrExt as _,
        path::{Component, Prefix},
    };

    let fixture = ScratchDir::new("bootstrap-long-launch");
    let path = fixture.join("x".repeat(245)).join("ck.exe");
    assert!(
        matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(..)))
    );
    assert!(path.as_os_str().encode_wide().count() > 260);
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::copy(env::current_exe().unwrap(), &path).unwrap();
    let digest = files::digest(&path).unwrap().unwrap();
    // Run the copied test executable without executing any tests in the child.
    let args = ["--list", "--exact", "unused"].map(OsString::from).into();
    assert_eq!(launch(&path, args, &digest, false, false).unwrap(), 0);
}
