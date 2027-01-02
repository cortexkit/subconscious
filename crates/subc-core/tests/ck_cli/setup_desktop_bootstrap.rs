use super::*;

#[path = "setup_desktop_bootstrap/handoff.rs"]
mod handoff;
#[path = "setup_desktop_bootstrap/inspected_network.rs"]
mod inspected_network;
#[path = "setup_desktop_bootstrap/proxy.rs"]
mod proxy;

const ENTRY: [&str; 3] = ["setup", "--stream", "--bootstrap-desktop"];

struct EntryFixture {
    root: TempDir,
    index: SignedIndex,
}

impl EntryFixture {
    fn new() -> Self {
        Self {
            root: TempDir::new("setup-desktop-bootstrap-argv"),
            index: serve_signed_index(|base| setup_index(base, None)),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(&mut Command::new(env!("CARGO_BIN_EXE_ck-under-test")), args)
    }

    fn run_with(&self, command: &mut Command, args: &[&str]) -> Output {
        configure(command, self.root.path(), &self.index);
        let output = command.args(args).output().unwrap();
        let requests = self.index.requests.lock().unwrap();
        assert!(requests.is_empty(), "{args:?} fetched {requests:?}");
        self.assert_no_files(args);
        output
    }

    fn assert_no_files(&self, args: &[&str]) {
        let files = fs::read_dir(self.root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(files.is_empty(), "{args:?} created {files:?}");
    }

    fn assert_reaches_bootstrap(&self, args: &[&str]) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
        configure(&mut command, self.root.path(), &self.index);
        let output = command.args(args).output().unwrap();
        assert_stream_refusal(output, "setup_too_new", true, args);
        assert_eq!(*self.index.requests.lock().unwrap(), ["/index.json"]);
        self.assert_no_files(args);
    }
}

fn configure(command: &mut Command, root: &Path, index: &SignedIndex) {
    command
        .env("HOME", root.join("home"))
        .env("CK_TEST_MACOS_APPLICATIONS", root.join("home/Applications"))
        .env("USERPROFILE", root.join("home"))
        .env("SHELL", "/bin/bash")
        .env("ZDOTDIR", root.join("zdotdir"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("LOCALAPPDATA", root.join("local"))
        .env("APPDATA", root.join("roaming"))
        .env("CK_TEST_USER_PATH_FILE", root.join("user-path.json"))
        .env("TMPDIR", root)
        .env("TEMP", root)
        .env("TMP", root)
        .env("PATH", root)
        .env("SUBC_CONNECTION_FILE", root.join("no-daemon.json"))
        .env("CK_UPDATE_CACHE_PATH", root.join("update-cache.json"))
        .env("CK_RELEASE_INDEX_URL", &index.url)
        .env("CK_TEST_RELEASE_INDEX_PUBKEY", &index.public_key)
        .env_remove("CK_BOOTSTRAP_WINDOWS_PATH")
        .env_remove("CK_BOOTSTRAP_PROFILE")
        .env_remove("CK_BOOTSTRAP_PROFILE_KIND");
}

fn assert_stream_refusal(output: Output, code: &str, retry: bool, args: &[&str]) {
    assert_exit(&output, 2);
    assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    let stdout = text(&output.stdout);
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 3, "{args:?}: {stdout}");
    for (index, (event, kind)) in events.iter().zip(["start", "error", "end"]).enumerate() {
        assert_eq!(event["schema"], "ck.setup.event/v1", "{args:?}: {event}");
        assert_eq!(event["seq"], index + 1, "{args:?}: {event}");
        assert_eq!(event["type"], kind, "{args:?}: {event}");
    }
    assert!(events[0]["log_path"].is_null(), "{args:?}: {stdout}");
    assert_eq!(events[1]["code"], code, "{args:?}: {stdout}");
    assert_eq!(events[1]["retry"], retry, "{args:?}: {stdout}");
    assert_eq!(events[2]["exit_code"], 2, "{args:?}: {stdout}");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_setup_explains_the_unpublished_intel_local_ai_engine() {
    let target = host_target();
    let intel = target == "darwin-x64"; // A translated ck still uses the Apple silicon release.
    let root = TempDir::new("macos-setup-local-ai");
    let index = serve_signed_index(|base| {
        let (mut index, assets) = setup_stack_index(base);
        let listed = fixture_asset(format!("{base}/unused.zip"), "01".repeat(32), 1, None);
        let core = &mut index["components"]["core"]["assets"][&target];
        for name in ["ck-menu", "ck-sandbox-launch", "ck-mcp-stdio-adapter"] {
            core[name] = listed.clone();
        }
        if intel {
            index["components"]["cerebellum"]["assets"][&target]["ck-cerebellum-extension"] =
                listed;
            index["components"]["synapse"]["assets"] = json!({});
        }
        (index, assets)
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
    configure(&mut command, root.path(), &index);
    let output = command
        // Ordinary Setup uses the system curl to fetch its release list.
        .env("PATH", "/usr/bin:/bin")
        .args(["setup", "--stream", "--dry-run"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let plan = events
        .iter()
        .find(|event| event["type"] == "plan")
        .unwrap_or_else(|| panic!("no plan for {target}: {stdout}"));
    let parts = plan["parts"].as_array().unwrap();
    assert!(
        parts.iter().any(|part| part["component"] == "claustrum"),
        "{plan}"
    );
    assert_eq!(
        parts.iter().any(|part| part["component"] == "synapse"),
        !intel,
        "{plan}"
    );
    let note = events.iter().find(|event| {
        event["type"] == "summary_note"
            && event["text"].as_str().is_some_and(|text| {
                text.starts_with("The Local AI Engine needs a Mac with Apple silicon")
            })
    });
    if intel {
        assert_eq!(note.unwrap_or_else(|| panic!("missing Intel omission note: {stdout}"))["text"],
            "The Local AI Engine needs a Mac with Apple silicon. Search finds words here, and speech goes to a provider.");
    } else {
        assert!(note.is_none(), "{stdout}");
    }
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
}

#[test]
fn setup_desktop_bootstrap_names_the_install_folder_with_unknown_files() {
    let fixture = EntryFixture::new();
    let data_home = fixture.root.path().join("home/data");
    fs::create_dir_all(&data_home).unwrap();
    let folder = data_home.join("cortexkit");
    subc_os::create_private_directory_exclusive(&folder).unwrap();
    // Programs without the record of an installation.
    fs::create_dir(folder.join("bin")).unwrap();
    let file = folder.join("bin/notes.txt");
    fs::write(&file, b"These are not installer files").unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
    configure(&mut command, fixture.root.path(), &fixture.index);
    let output = command
        .env("XDG_DATA_HOME", &data_home)
        .env("LOCALAPPDATA", &data_home)
        .args(ENTRY)
        .output()
        .unwrap();
    assert_stream_refusal(output.clone(), "setup_unavailable", false, &ENTRY);
    let error: Value =
        serde_json::from_slice(output.stdout.split(|&byte| byte == b'\n').nth(1).unwrap()).unwrap();
    let cause = &error["causes"][0];
    assert_eq!(cause["code"], "folder_has_unknown_files");
    let shown = if cfg!(windows) {
        r"~\data\cortexkit"
    } else {
        "~/data/cortexkit"
    };
    assert_eq!(cause["values"], json!({"folder": shown}));
    assert_eq!(fs::read(file).unwrap(), b"These are not installer files");
    assert!(fixture.index.requests.lock().unwrap().is_empty());
}

#[test]
fn setup_desktop_bootstrap_requires_stream_even_with_help() {
    let fixture = EntryFixture::new();
    for args in [
        &["setup", "--bootstrap-desktop"][..],
        &["setup", "--bootstrap-desktop", "--help"],
        &["--help", "setup", "--bootstrap-desktop"],
    ] {
        let output = fixture.run(args);
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert_eq!(
            text(&output.stderr).trim_end(),
            "ck setup --bootstrap-desktop requires --stream",
            "{args:?}"
        );
    }

    // Neither the binary's name nor the empty PATH makes ordinary setup a bootstrap.
    let ordinary_help = fixture.run(&["setup", "--help"]);
    assert_exit(&ordinary_help, 0);
    assert!(text(&ordinary_help.stdout).contains("ck setup"));
    assert!(ordinary_help.stderr.is_empty());
}

#[test]
fn setup_desktop_bootstrap_refuses_all_other_args_before_setup() {
    let fixture = EntryFixture::new();
    let archive = "ab".repeat(32);
    for extra in [
        &["--bootstrap-desktop"][..],
        &["--stream"],
        &["--help"],
        &["--choose"],
        &["--json"],
        &["--verbose"],
        &["--subc", "fixture.json"],
        &["--expect-bootstrap-archive", &archive],
        &["--with", "aft"],
        &["aft"],
        &["--uninstall"],
        &["--dry-run"],
        &["--yes"],
        &["-y"],
        &["--first-computer"],
        &["--add-computer"],
        &["join"],
        &["stray"],
        &["--", "stray"],
    ] {
        let args = [&ENTRY[..], extra].concat();
        assert_stream_refusal(fixture.run(&args), "bad_args", false, &args);
    }
    for prefix in [
        &["--help"][..],
        &["--json"],
        &["--verbose"],
        &["--wait"],
        &["--subc", "fixture.json"],
        &["--stream"],
        &["--bootstrap-desktop"],
    ] {
        let args = [prefix, &ENTRY].concat();
        assert_stream_refusal(fixture.run(&args), "bad_args", false, &args);
    }

    let (_link, mut ckni) = ckni_command(if cfg!(windows) { "ckni.exe" } else { "ckni" });
    assert_stream_refusal(fixture.run_with(&mut ckni, &ENTRY), "ckni", false, &ENTRY);
}

#[test]
fn setup_desktop_bootstrap_checks_one_windows_parent_window_pair() {
    let fixture = EntryFixture::new();
    for pair in [
        &["--parent-window"][..],
        &["--parent-window", ""],
        &["--parent-window", "-1"],
        &["--parent-window", "+1"],
        &["--parent-window", "0x2a"],
        &["--parent-window", "18446744073709551616"],
        &["--parent-window", "42", "--parent-window", "43"],
    ] {
        let args = [&ENTRY[..], pair].concat();
        assert_stream_refusal(fixture.run(&args), "bad_args", false, &args);
    }
    let args = [
        "setup",
        "--stream",
        "--parent-window",
        "42",
        "--bootstrap-desktop",
    ];
    if cfg!(windows) {
        fixture.assert_reaches_bootstrap(&args);
    } else {
        assert_stream_refusal(fixture.run(&args), "bad_args", false, &args);
    }
}

#[test]
fn setup_desktop_bootstrap_valid_entry_does_not_fall_through_to_setup() {
    let fixture = EntryFixture::new();
    // The signed index lacks a usable archive. Only the bootstrap fetches it
    // without opening ordinary setup or leaving an installation behind.
    fixture.assert_reaches_bootstrap(&ENTRY);
}
