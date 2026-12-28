use super::*;
use std::{io::Write as _, process::Stdio, time::Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const START: &str = "{\"schema\":\"ck.setup.event/v1\",\"seq\":1,\"type\":\"start\"}\n";
const ANSWER: &str = "{\"type\":\"answer\",\"id\":1,\"choice\":0}\n";
const STOP: &str = "{\"type\":\"stop\"}\n";

struct HandoffFixture {
    root: TempDir,
    index: SignedIndex,
    archive_sha: String,
    executable_sha: String,
}

impl HandoffFixture {
    fn probe() -> Self {
        Self::new(&fs::read(env!("CARGO_BIN_EXE_setup-handoff-probe")).unwrap())
    }

    fn new(executable: &[u8]) -> Self {
        Self::with_release(executable, |_, _, _| {})
    }

    fn with_release(
        executable: &[u8],
        edit: impl FnOnce(&mut Value, &mut BTreeMap<String, Vec<u8>>, &str),
    ) -> Self {
        // As in a release: the program and the license texts of what is in it.
        let archive = stored_zip(&[
            (&platform_binary("ck"), executable),
            ("THIRD-PARTY-NOTICES.md", b"license texts"),
        ]);
        let archive_sha = sha256_hex(&archive);
        let executable_sha = sha256_hex(executable);
        let index = serve_signed_index(|base| {
            let (mut document, mut assets) = setup_index(base, None);
            set_ck_release(
                &mut document,
                base,
                "/ck.zip",
                &archive,
                &archive_sha,
                &executable_sha,
            );
            assets.insert("/ck.zip".into(), archive);
            edit(&mut document, &mut assets, base);
            (document, assets)
        });
        Self {
            root: TempDir::new("setup-desktop-handoff"),
            index,
            archive_sha,
            executable_sha,
        }
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        configure(&mut command, self.root.path(), &self.index);
        command
            .args(ENTRY)
            .env("CK_HANDOFF_PROBE_DIR", self.root.path())
            .env("CK_BOOTSTRAP_PROFILE", "profile sentinel")
            .env("CK_BOOTSTRAP_PROFILE_KIND", "kind sentinel")
            .env("CK_BOOTSTRAP_WINDOWS_PATH", "path sentinel")
            .env("CK_TEST_SETUP_PREFLIGHT_OK", "1");
        command
    }

    fn installed(&self) -> PathBuf {
        install_root(self.root.path())
            .join("cmd")
            .join(platform_binary("ck"))
    }

    #[cfg(unix)]
    fn bash_profile(&self) -> PathBuf {
        self.root.path().join(if cfg!(target_os = "macos") {
            "home/.bash_profile"
        } else {
            "home/.bashrc"
        })
    }

    fn assert_committed(&self, inventory: &Value) {
        let installed = self.installed();
        let expected = json!({
            "kind": "managed-binary", "path": installed, "component": "core",
            "sha256": self.executable_sha, "archive_sha256": self.archive_sha, "version": VERSION,
        });
        assert!(
            inventory["mutations"]
                .as_array()
                .unwrap()
                .contains(&expected),
            "{inventory:#}"
        );
    }

    fn observation(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.path().join("started.json")).unwrap()).unwrap()
    }

    fn run(&self, input: &str, extra: &[&str]) -> (u32, Output) {
        self.run_with(input, extra, |_| {})
    }

    fn run_with(
        &self,
        input: &str,
        extra: &[&str],
        edit: impl FnOnce(&mut Command),
    ) -> (u32, Output) {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(input.as_bytes()).unwrap();
        drop(writer);
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")));
        edit(&mut command);
        let child = command
            .args(extra)
            .stdin(reader)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let id = child.id();
        let mut output = wait_output(child);
        output.stdout = after_download(&output.stdout);
        (id, output)
    }
}

/// What follows the lines about the download of `ck`, which go from zero to all
/// of it before the downloaded program writes its `start`. There are none when
/// nothing was downloaded.
fn after_download(stdout: &[u8]) -> Vec<u8> {
    let mut rest = text(stdout);
    let mut heard = Vec::new();
    while let Some((line, after)) = rest.split_once('\n') {
        let event: Value = serde_json::from_str(line).unwrap_or_default();
        if event["type"] != "download" {
            break;
        }
        assert_eq!(event["schema"], "ck.setup.event/v1");
        assert_eq!(event["seq"], 0);
        heard.push((event["done_bytes"].clone(), event["total_bytes"].clone()));
        rest = after.to_owned();
    }
    if let Some((_, all)) = heard.first().cloned() {
        assert_eq!(heard.first(), Some(&(json!(0), all.clone())));
        assert_eq!(heard.last(), Some(&(all.clone(), all)));
    }
    assert!(!rest.contains("\"type\":\"download\""), "{rest}");
    rest.into_bytes()
}

fn install_root(root: &Path) -> PathBuf {
    root.join(if cfg!(windows) { "local" } else { "data" })
        .join("cortexkit")
}

fn set_ck_release(
    document: &mut Value,
    base: &str,
    path: &str,
    archive: &[u8],
    archive_sha: &str,
    executable_sha: &str,
) {
    let core = &mut document["components"]["core"];
    core["version"] = json!(VERSION);
    core["release"] = json!(format!("subc-core-v{VERSION}"));
    core["assets"][host_target()]["ck"] = json!({
        "url": format!("{base}{path}"), "sha256": archive_sha,
        "bytes": archive.len(), "executable_sha256": executable_sha,
    });
}

/// Only ends a test that hangs. A busy Windows machine can take more than ten
/// seconds to check and start a program that was just written.
const PROCESS_LIMIT: Duration = Duration::from_secs(120);

// The probe emits only a few lines, so its pipes cannot fill before it exits.
fn wait_output(mut child: std::process::Child) -> Output {
    let deadline = Instant::now() + PROCESS_LIMIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("handoff process did not exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn end(code: i32) -> String {
    format!(
        "{{\"schema\":\"ck.setup.event/v1\",\"seq\":2,\"type\":\"end\",\"exit_code\":{code}}}\n"
    )
}

#[test]
fn signed_probe_gets_fixed_argv_selected_path_environment_and_the_original_pipes() {
    let fixture = HandoffFixture::probe();
    let extra: &[&str] = if cfg!(windows) {
        &["--parent-window", "0042"]
    } else {
        &[]
    };
    let (outer_pid, output) = fixture.run(ANSWER, extra);
    assert_exit(&output, 17);
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(text(&output.stdout), format!("{START}{}", end(17)));
    let recorded = fixture.observation();
    if cfg!(windows) {
        assert_ne!(recorded["pid"], outer_pid);
    } else {
        assert_eq!(recorded["pid"], outer_pid);
    }
    assert_eq!(
        fs::canonicalize(recorded["exe"].as_str().unwrap()).unwrap(),
        fs::canonicalize(fixture.installed()).unwrap()
    );
    let args = [
        &["setup", "--stream"][..],
        extra,
        &["--expect-bootstrap-archive", &fixture.archive_sha],
    ]
    .concat();
    assert_eq!(recorded["args"], json!(args));
    let mut vars = json!({
        "CK_RELEASE_INDEX_URL": fixture.index.url,
        "CK_TEST_RELEASE_INDEX_PUBKEY": fixture.index.public_key,
    });
    #[cfg(unix)]
    {
        vars["CK_BOOTSTRAP_PROFILE"] = json!(fixture.bash_profile());
        vars["CK_BOOTSTRAP_PROFILE_KIND"] = json!("posix");
    }
    #[cfg(windows)]
    {
        vars["CK_BOOTSTRAP_WINDOWS_PATH"] = json!("1");
    }
    assert_eq!(recorded["vars"], vars);
    fixture.assert_committed(&recorded["inventory"]);
    assert_eq!(
        *fixture.index.requests.lock().unwrap(),
        ["/index.json", "/ck.zip"]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn real_zsh_reports_the_zdotdir_from_zshenv() {
    let fixture = HandoffFixture::probe();
    let inherited = fixture.root.path().join("zdotdir");
    let startup = fixture.root.path().join("from .zshenv");
    fs::create_dir(&inherited).unwrap();
    fs::write(
        inherited.join(".zshenv"),
        b"print 'startup noise'\nZDOTDIR=${HOME:h}'/from .zshenv'\n",
    )
    .unwrap();
    let (_, output) = fixture.run_with("", &[], |command| {
        command.env("SHELL", "/bin/zsh");
    });
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(text(&output.stdout), format!("{START}{}", end(0)));
    let vars = &fixture.observation()["vars"];
    assert_eq!(vars["CK_BOOTSTRAP_PROFILE"], json!(startup.join(".zshrc")));
    assert_eq!(vars["CK_BOOTSTRAP_PROFILE_KIND"], "posix");
}

#[test]
fn incomplete_and_contradictory_child_streams_keep_their_bytes_and_status() {
    for (input, tail, code) in [
        ("missing end\n", String::new(), 0),
        ("truncated\n", "{\"schema\":\"ck.setup.event/v1\"".into(), 5),
        ("contradictory status\n", end(0), 7),
    ] {
        let fixture = HandoffFixture::probe();
        let (_, output) = fixture.run(input, &[]);
        assert_exit(&output, code);
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(text(&output.stdout), format!("{START}{tail}"));
    }
}

#[test]
fn signed_but_unlaunchable_ck_is_committed_and_reports_installed_setup_guidance() {
    let bytes = b"not a native executable image";
    let fixture = HandoffFixture::new(bytes);
    let (_, output) = fixture.run("", &[]);
    assert_exit(&output, 1);
    assert!(output.stderr.is_empty(), "{output:?}");
    let events: Vec<Value> = text(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["retry"], false);
    assert_eq!(events[1]["code"], "setup_unavailable");
    assert_eq!(
        events[1]["sentence"],
        "Setup couldn't start on this computer. Restart the computer, then open Alfonso Setup again."
    );
    let detail = events[1]["detail"].as_str().unwrap();
    assert!(
        detail.contains("Run installed ck setup --stream."),
        "{detail}"
    );
    assert!(!detail.contains("--bootstrap-desktop"), "{detail}");
    assert_eq!(events[2]["type"], "end");
    assert_eq!(events[2]["exit_code"], 1);
    let installed = fixture.installed();
    assert_eq!(fs::read(&installed).unwrap(), bytes);
    let install = installed.parent().unwrap().parent().unwrap();
    assert!(!install.join("installer.journal").exists());
    let inventory =
        serde_json::from_slice(&fs::read(install.join("installer-manifest.json")).unwrap())
            .unwrap();
    fixture.assert_committed(&inventory);
}

#[test]
fn queued_stop_and_eof_are_delivered_to_the_child() {
    let stop = HandoffFixture::probe();
    let (_, output) = stop.run(STOP, &[]);
    assert_exit(&output, 130);
    assert_eq!(
        text(&output.stdout),
        format!(
            concat!(
            "{}{{\"schema\":\"ck.setup.event/v1\",\"seq\":2,\"type\":\"stopping\"}}\n",
            "{{\"schema\":\"ck.setup.event/v1\",\"seq\":3,\"type\":\"end\",\"exit_code\":130}}\n"
        ),
            START
        )
    );

    let eof = HandoffFixture::probe();
    let (_, output) = eof.run("", &[]);
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout), format!("{START}{}", end(0)));
}

#[cfg(windows)]
fn wait_for_probe_file(path: &Path) -> Vec<u8> {
    let deadline = Instant::now() + PROCESS_LIMIT;
    loop {
        if let Ok(bytes) = fs::read(path) {
            if !bytes.is_empty() {
                return bytes;
            }
        }
        assert!(Instant::now() < deadline, "probe did not write {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(windows)]
#[test]
fn terminating_the_windows_waiter_leaves_the_child_running() {
    let fixture = HandoffFixture::probe();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut waiter = fixture
        .command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")))
        .stdin(reader)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_probe_file(&fixture.root.path().join("started.json"));
    assert!(waiter.try_wait().unwrap().is_none());
    waiter.kill().unwrap();
    assert!(!waiter.wait().unwrap().success());
    writer.write_all(STOP.as_bytes()).unwrap();
    drop(writer);
    assert_eq!(
        wait_for_probe_file(&fixture.root.path().join("finished")),
        b"130"
    );
    let output = waiter.wait_with_output().unwrap();
    assert!(
        text(&output.stdout).ends_with("\"exit_code\":130}\n"),
        "{output:?}"
    );
}

#[cfg(windows)]
#[test]
fn closing_windows_stdout_does_not_cancel_or_complete_the_child() {
    let fixture = HandoffFixture::probe();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let (stdout_reader, stdout_writer) = std::io::pipe().unwrap();
    let mut waiter = fixture
        .command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")))
        .stdin(reader)
        .stdout(stdout_writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_probe_file(&fixture.root.path().join("started.json"));
    drop(stdout_reader);
    assert!(waiter.try_wait().unwrap().is_none());
    assert!(!fixture.root.path().join("finished").exists());
    writer.write_all(b"stdout closed\n").unwrap();
    drop(writer);
    let output = wait_output(waiter);
    assert_exit(&output, 11);
    assert_eq!(
        wait_for_probe_file(&fixture.root.path().join("finished")),
        b"11"
    );
}

#[cfg(unix)]
#[path = "real_chain.rs"]
mod real_chain;

#[path = "replaced.rs"]
mod replaced;

/// The installed `ck` would refuse an app without a listed program checksum, so
/// the bundled one stops before it installs even itself.
#[test]
fn an_app_without_a_listed_checksum_stops_the_first_install_before_ck_is_placed() {
    let probe = fs::read(env!("CARGO_BIN_EXE_setup-handoff-probe")).unwrap();
    let archive = setup_desktop_app::app_archive();
    let fixture = HandoffFixture::with_release(&probe, |document, assets, base| {
        setup_desktop_app::add_app(document, assets, base, &archive);
        let app = setup_desktop_app::APP;
        document["components"][app]["assets"][host_target()][app]
            .as_object_mut()
            .unwrap()
            .remove("executable_sha256");
    });
    let (_, output) = fixture.run("", &[]);
    assert_stream_refusal(output, "list_unusable", true, &[]);
    assert!(!install_root(fixture.root.path()).exists());
}

/// The bundled `ck` looks for someone else's Alfonso before it installs even
/// itself, but only when this release would place the app.
#[test]
fn an_alfonso_from_elsewhere_stops_the_first_install_before_ck_is_placed() {
    let probe = fs::read(env!("CARGO_BIN_EXE_setup-handoff-probe")).unwrap();
    let archive = setup_desktop_app::app_archive_of("1.3.0", None);
    for listed in [true, false] {
        let fixture = HandoffFixture::with_release(&probe, |document, assets, base| {
            if listed {
                setup_desktop_app::add_app(document, assets, base, &archive);
            }
        });
        let root = fixture.root.path();
        let other = if cfg!(windows) {
            root.join("local/Programs/Alfonso/Alfonso.exe")
        } else if cfg!(target_os = "macos") {
            root.join("home/Applications/Alfonso.app/Contents/MacOS/Alfonso")
        } else {
            root.join("data/applications/io.cortexkit.alfonso-desktop.desktop")
        };
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, b"someone else's Alfonso").unwrap();
        let (_, output) = fixture.run("", &[]);
        assert_eq!(fs::read(&other).unwrap(), b"someone else's Alfonso");
        if listed {
            assert_stream_refusal(output.clone(), "other_app", true, &[]);
            let said = text(&output.stdout);
            assert!(
                said.contains("Move it aside, then try again. Nothing was changed."),
                "{said}"
            );
            assert!(!install_root(root).exists());
        } else {
            assert!(fixture.installed().is_file(), "{output:?}");
        }
    }
}
