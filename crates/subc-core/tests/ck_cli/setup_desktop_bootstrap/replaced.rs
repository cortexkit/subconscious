//! Which `ck` the small app hands over to when one of ours is already there.
//! The probe stands in for both the installed and the listed program.

use super::*;

const FOREIGN: &[u8] = b"a ck that somebody built";

/// A finished first install of the probe.
fn installed() -> HandoffFixture {
    let fixture = HandoffFixture::probe();
    assert_exit(&fixture.run("", &[]).1, 0);
    fixture.index.requests.lock().unwrap().clear();
    fs::remove_file(fixture.root.path().join("started.json")).unwrap();
    fixture
}

impl HandoffFixture {
    fn manifest(&self) -> Value {
        let path = install_root(self.root.path()).join("installer-manifest.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn set_recorded_version(&self, version: &str) {
        let mut manifest = self.manifest();
        manifest["mutations"][0]["version"] = json!(version);
        fs::write(
            install_root(self.root.path()).join("installer-manifest.json"),
            manifest.to_string(),
        )
        .unwrap();
    }

    /// Run the small app again. The program it hands over to must be the
    /// installed one, with the original pipes and its exit code passed on.
    fn assert_continues(&self) -> Value {
        let extra: &[&str] = if cfg!(windows) {
            &["--parent-window", "0042"]
        } else {
            &[]
        };
        let (_, output) = self.run(ANSWER, extra);
        assert_exit(&output, 17);
        assert_eq!(text(&output.stdout), format!("{START}{}", end(17)));
        let started = self.observation();
        let args = [
            &["setup", "--stream"][..],
            extra,
            &["--continue-desktop-setup"],
        ]
        .concat();
        assert_eq!(started["args"], json!(args));
        assert_eq!(
            fs::canonicalize(started["exe"].as_str().unwrap()).unwrap(),
            fs::canonicalize(self.installed()).unwrap()
        );
        assert_eq!(
            sha256_hex(&fs::read(self.installed()).unwrap()),
            self.executable_sha
        );
        started
    }

    fn downloads(&self) -> usize {
        let requests = self.index.requests.lock().unwrap();
        requests.iter().filter(|path| *path == "/ck.zip").count()
    }

    fn copy(&self) -> PathBuf {
        let folder = if cfg!(windows) {
            install_root(self.root.path()).join("setup")
        } else {
            self.root.path().join("state/cortexkit/setup")
        };
        folder.join(platform_binary("replaced-ck"))
    }
}

#[test]
fn an_installed_ck_of_the_same_or_a_newer_version_continues_as_it_is() {
    for version in [VERSION, "9999.0.0"] {
        let fixture = installed();
        fixture.set_recorded_version(version);
        let manifest = fixture.manifest();
        let started = fixture.assert_continues();
        assert_eq!(started["inventory"], manifest, "{version}");
        assert_eq!(fixture.downloads(), 0, "{version}");
        assert!(!fixture.copy().exists());
    }
}

#[test]
fn an_older_installed_ck_is_replaced_before_it_continues() {
    let fixture = installed();
    fixture.set_recorded_version("0.0.1");
    let started = fixture.assert_continues();
    fixture.assert_committed(&started["inventory"]);
    assert_eq!(fixture.downloads(), 1);
    // It was the recorded one, which anybody can download again.
    assert!(!fixture.copy().exists());
}

#[test]
fn a_damaged_or_missing_installed_ck_is_replaced_and_a_changed_one_kept() {
    let fixture = installed();
    let replace_with = |bytes: Option<&[u8]>| {
        fs::remove_file(fixture.installed()).unwrap();
        if let Some(bytes) = bytes {
            fs::write(fixture.installed(), bytes).unwrap();
        }
    };
    replace_with(None);
    fixture.assert_continues();
    assert!(!fixture.copy().exists());

    // The newest copy wins, also over half a copy from a run that was cut off.
    let unfinished = fixture.copy().with_file_name(".replaced-ck.new");
    for bytes in [&b"an earlier one"[..], FOREIGN] {
        replace_with(Some(bytes));
        fs::create_dir_all(unfinished.parent().unwrap()).unwrap();
        fs::write(&unfinished, b"half").unwrap();
        let started = fixture.assert_continues();
        fixture.assert_committed(&started["inventory"]);
        assert_eq!(fs::read(fixture.copy()).unwrap(), bytes);
        assert!(!unfinished.exists());
    }
    assert_eq!(fixture.downloads(), 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(fixture.copy()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

/// Another installer holds the lock longer than the small app waits.
#[test]
fn a_replacement_waits_for_another_installer_and_then_says_so() {
    let fixture = installed();
    fixture.set_recorded_version("0.0.1");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(install_root(fixture.root.path()).join("installer.lock"))
        .unwrap();
    lock.lock().unwrap();
    let mut output = fixture
        .command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    lock.unlock().unwrap();
    output.stdout = after_download(&output.stdout);
    assert_stream_refusal(output, "setup_running", true, &[]);
    assert_eq!(
        fixture.manifest()["mutations"][0]["version"],
        "0.0.1",
        "nothing was replaced"
    );
}

/// Killed at every step of the replacement. The next run finishes it, or
/// leaves a journal that is ready to commit to the new program.
#[test]
fn a_replacement_that_was_killed_is_continued() {
    for point in [
        "journal-before-begin",
        "bootstrap-write-ahead",
        "bootstrap-act",
        "bootstrap-before-commit",
    ] {
        let fixture = installed();
        fs::remove_file(fixture.installed()).unwrap();
        fs::write(fixture.installed(), FOREIGN).unwrap();
        let command = || {
            let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")));
            command
                .env("CK_HANDOFF_PROBE_JOURNAL", "1")
                .env("CK_TEST_SETUP_CONTROL_OK", "1")
                .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
                .env("CK_TEST_NO_DESKTOP_SESSION", "1")
                .stdin(Stdio::null());
            command
        };
        install_crashes::kill_at(command(), &fixture.root.path().join(point), point);
        // The killed program couldn't remove its own download.
        for entry in fs::read_dir(fixture.root.path()).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ck-bootstrap-")
            {
                fs::remove_dir_all(path).unwrap();
            }
        }
        let output = command().output().unwrap();
        assert_exit(&output, 0);
        assert_eq!(
            text(&after_download(&output.stdout)),
            format!("{START}{}", end(0)),
            "{point}"
        );
        assert_eq!(
            sha256_hex(&fs::read(fixture.installed()).unwrap()),
            fixture.executable_sha,
            "{point}"
        );
        assert_eq!(fs::read(fixture.copy()).unwrap(), FOREIGN, "{point}");
    }
}

#[test]
fn a_folder_with_a_foreign_ck_keeps_the_refusal_and_its_files() {
    let fixture = installed();
    let manifest = install_root(fixture.root.path()).join("installer-manifest.json");
    fs::write(&manifest, r#"{"schema_version":1,"mutations":[]}"#).unwrap();
    let (_, output) = fixture.run("", &[]);
    assert_stream_refusal(output.clone(), "setup_unavailable", false, &[]);
    let said = text(&output.stdout);
    assert!(
        said.contains("CortexKit's folder on this computer holds files that Setup doesn't know, so it changed nothing."),
        "{said}"
    );
    assert!(said.contains("setup has no record of"), "{said}");
    assert!(!fixture.root.path().join("started.json").exists());
    assert!(fixture.index.requests.lock().unwrap().is_empty());
    assert_eq!(
        fs::read(&manifest).unwrap(),
        br#"{"schema_version":1,"mutations":[]}"#
    );
}

/// Nothing could be downloaded, so the damaged program stays and the person
/// can try again.
#[test]
fn a_failed_download_leaves_the_damaged_ck_in_place() {
    let mut fixture = installed();
    fs::remove_file(fixture.installed()).unwrap();
    fs::write(fixture.installed(), FOREIGN).unwrap();
    fixture.index.url = "http://127.0.0.1:1/index.json".into();
    let (_, output) = fixture.run("", &[]);
    assert_stream_refusal(output, "download_failed", true, &[]);
    assert_eq!(fs::read(fixture.installed()).unwrap(), FOREIGN);
    assert!(!fixture.copy().exists());
}
