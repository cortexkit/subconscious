use super::*;
use crate::setup_stream::SetupRun;
use std::{
    io::{self, Cursor},
    os::unix::fs::MetadataExt as _,
    sync::mpsc,
};

struct RealChain {
    _outer: TempDir,
    bootstrap: PathBuf,
    handoff: HandoffFixture,
    adoption: mpsc::Receiver<io::Result<Vec<u8>>>,
}

impl RealChain {
    fn new(repack_for_child: bool) -> Self {
        // Keep the debug build within the expanded-size cap, using the same
        // executable image for the bootstrap and the installed copy.
        let outer = TempDir::new("setup-handoff-bootstrap-image");
        let bootstrap = outer.path().join("ck");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &bootstrap);
        assert!(Command::new("strip")
            .arg("-S")
            .arg(&bootstrap)
            .status()
            .unwrap()
            .success());
        #[cfg(target_os = "macos")]
        assert!(Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&bootstrap)
            .status()
            .unwrap()
            .success());
        let image = fs::read(&bootstrap).unwrap();
        let executable_sha = sha256_hex(&image);
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "ck",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .compression_level(Some(1))
                .unix_permissions(0o755),
        )
        .unwrap();
        zip.write_all(&image).unwrap();
        let archive = zip.finish().unwrap().into_inner();
        let archive_sha = sha256_hex(&archive);
        drop(image);

        let root = TempDir::new("setup-desktop-real-chain");
        let manifest = install_root(root.path()).join("installer-manifest.json");
        let (send, adoption) = mpsc::channel();
        let mut send = Some(send);
        let mut archive_requested = false;
        let index = serve_signed_index_observed(
            Duration::ZERO,
            |base| {
                let (mut first, mut assets) = setup_index(base, None);
                set_ck_release(
                    &mut first,
                    base,
                    "/ck.zip",
                    &archive,
                    &archive_sha,
                    &executable_sha,
                );
                let second = repack_for_child.then(|| {
                    // Repack the same executable. Only the ZIP changes, so
                    // refusal must be for the signed archive digest itself.
                    let mut zip = zip::ZipWriter::new_append(Cursor::new(archive.clone())).unwrap();
                    zip.set_comment("alternate archive of the same ck image");
                    let alternate = zip.finish().unwrap().into_inner();
                    let alternate_sha = sha256_hex(&alternate);
                    assert_ne!(alternate_sha, archive_sha);
                    let path = "/repacked-ck.zip";
                    let mut second = first.clone();
                    set_ck_release(
                        &mut second,
                        base,
                        path,
                        &alternate,
                        &alternate_sha,
                        &executable_sha,
                    );
                    assets.insert(path.into(), alternate);
                    second
                });
                assets.insert("/ck.zip".into(), archive);
                ((first, assets), second)
            },
            move |path| {
                archive_requested |= path == "/ck.zip";
                if path == "/index.json" && archive_requested {
                    if let Some(send) = send.take() {
                        // Capture what the bootstrap committed before the
                        // installed child receives its index response.
                        send.send(fs::read(&manifest)).unwrap();
                    }
                }
            },
        );
        Self {
            _outer: outer,
            bootstrap,
            handoff: HandoffFixture {
                root,
                index,
                archive_sha,
                executable_sha,
            },
            adoption,
        }
    }

    fn run(&self) -> SetupRun {
        let mut command = self.handoff.command(&self.bootstrap);
        command
            .env("CK_TEST_NO_DESKTOP_SESSION", "1")
            .env("CK_TEST_SETUP_CONTROL_OK", "1")
            .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
            // A continued setup reads the release list with the system's curl.
            .env("PATH", std::env::var_os("PATH").unwrap());
        SetupRun::new(&mut command)
    }

    fn assert_only_adopted_ck(&self) {
        let committed = self.assert_adopted_ck();
        let manifest = install_root(self.handoff.root.path()).join("installer-manifest.json");
        assert_eq!(fs::read(manifest).unwrap(), committed);
    }

    fn assert_adopted_ck(&self) -> Vec<u8> {
        // Both invocations use the same URL. The archive fetch separates the
        // bootstrap's read from the installed child's read; neither retries.
        assert_eq!(
            *self.handoff.index.requests.lock().unwrap(),
            ["/index.json", "/ck.zip", "/index.json"]
        );
        let install = install_root(self.handoff.root.path());
        let committed = self.adoption.try_recv().unwrap().unwrap();
        let inventory: Value = serde_json::from_slice(&committed).unwrap();
        self.handoff.assert_committed(&inventory);
        assert_eq!(inventory["mutations"].as_array().unwrap().len(), 1);
        assert!(!install.join("installer.journal").try_exists().unwrap());
        assert!(!install.join("bin").try_exists().unwrap());

        let installed = self.handoff.installed();
        assert_eq!(
            sha256_hex(&fs::read(&installed).unwrap()),
            self.handoff.executable_sha
        );
        let inode = |path| {
            let info = fs::metadata(path).unwrap();
            (info.dev(), info.ino())
        };
        assert_ne!(inode(&self.bootstrap), inode(&installed));
        committed
    }

    fn write_profile(&self, bytes: &[u8]) -> PathBuf {
        let profile = self.handoff.bash_profile();
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        fs::write(&profile, bytes).unwrap();
        profile
    }

    fn assert_recorded_profile(&self) {
        let manifest = install_root(self.handoff.root.path()).join("installer-manifest.json");
        let inventory: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
        self.handoff.assert_committed(&inventory);
        // Uninstall needs both markers and the exact file owned by Setup.
        let owned_profile = json!({
            "kind": "shell-profile-path",
            "path": self.handoff.bash_profile(),
            "begin_marker": "# cortexkit-managed PATH begin",
            "end_marker": "# cortexkit-managed PATH end",
        });
        let mutations = inventory["mutations"].as_array().unwrap();
        assert_eq!(mutations.len(), 2, "{inventory:#}");
        assert!(mutations.contains(&owned_profile), "{inventory:#}");
    }
}

#[test]
fn same_release_reexecutes_the_real_installed_ck_with_one_setup_stream() {
    let fixture = RealChain::new(false);
    let mut run = fixture.run();
    let question = run.question("confirm_plan");
    let (first, last) = (&run.downloads[0], run.downloads.last().unwrap());
    assert_eq!(first["done_bytes"], 0);
    assert!(last["done_bytes"].as_u64().unwrap() > 0);
    assert_eq!(last["done_bytes"], last["total_bytes"]);
    run.answer(&question, None);
    let events = run.finish(0, None);
    assert_eq!(events[0]["version"], VERSION);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "start")
            .count(),
        1
    );
    assert_eq!(
        events.iter().filter(|event| event["type"] == "end").count(),
        1
    );
    fixture.assert_adopted_ck();
    fixture.assert_recorded_profile();
}

/// The person closed the small app before anything but `ck` was installed. The
/// second run used to refuse the folder that the first one had made.
#[test]
fn a_run_that_stopped_after_ck_is_continued_without_rewriting_the_path_block() {
    let fixture = RealChain::new(false);
    let profile = fixture.write_profile(b"# user settings\n");
    let mut first = fixture.run();
    let question = first.question("confirm_plan");
    first.answer(&question, None);
    first.finish(0, None);
    let original_inode = fs::metadata(&profile).unwrap().ino();
    let expected = format!(
        "# user settings\n# cortexkit-managed PATH begin\nexport PATH=\"{}:$PATH\"\n# cortexkit-managed PATH end\n",
        fixture.handoff.installed().parent().unwrap().display()
    );
    assert_eq!(fs::read_to_string(&profile).unwrap(), expected);

    let mut second = fixture.run();
    let question = second.question("confirm_plan");
    second.answer(&question, None);
    let events = second.finish(0, None);
    assert!(events[0]["log_path"].is_string(), "{events:?}");
    assert_eq!(fs::read_to_string(&profile).unwrap(), expected);
    assert_eq!(fs::metadata(&profile).unwrap().ino(), original_inode);
    fixture.assert_recorded_profile();
    assert_eq!(
        *fixture.handoff.index.requests.lock().unwrap(),
        ["/index.json", "/ck.zip", "/index.json", "/index.json"]
    );
}

#[test]
fn a_damaged_path_block_is_logged_and_does_not_stop_setup() {
    let fixture = RealChain::new(false);
    let damaged = b"# user settings\n# cortexkit-managed PATH begin\n";
    let profile = fixture.write_profile(damaged);
    let mut run = fixture.run();
    let question = run.question("confirm_plan");
    run.answer(&question, None);
    let events = run.finish(0, None);
    assert!(!events.iter().any(|event| event["type"] == "error"));
    assert_eq!(fs::read(&profile).unwrap(), damaged);
    fixture.assert_only_adopted_ck();
    let reason = fs::read_dir(fixture.handoff.root.path().join("state/cortexkit/setup"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .flat_map(|log| {
            log.lines()
                .filter(|line| line.starts_with("Skipped adding ck to PATH:"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(reason.len(), 1, "{reason:?}");
    assert!(reason[0].contains("malformed CortexKit PATH markers"));
}

/// Killed between placing `ck` and closing its transaction. Whatever is
/// recorded at that moment, the next run finishes or repeats the placement.
#[test]
fn a_run_killed_while_it_placed_ck_is_continued_by_the_next_one() {
    for point in ["bootstrap-act", "bootstrap-before-commit"] {
        let fixture = RealChain::new(false);
        install_crashes::kill_at(
            fixture.handoff.command(&fixture.bootstrap),
            &fixture.handoff.root.path().join(point),
            point,
        );
        let mut run = fixture.run();
        let question = run.question("confirm_plan");
        run.answer(&question, None);
        run.finish(0, None);
        let install = install_root(fixture.handoff.root.path());
        assert!(!install.join("installer.journal").exists(), "{point}");
        fixture.handoff.assert_committed(
            &serde_json::from_slice(&fs::read(install.join("installer-manifest.json")).unwrap())
                .unwrap(),
        );
    }
}

#[test]
fn changed_signed_archive_refuses_in_the_real_child_and_keeps_the_adopted_ck() {
    let fixture = RealChain::new(true);
    let events = fixture.run().finish(2, None);
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(events[0]["log_path"].is_null(), "{events:?}");
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["code"], "bootstrap_release_mismatch");
    assert_eq!(events[1]["retry"], false);
    fixture.assert_only_adopted_ck();
}
