use std::{
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    sync::mpsc,
};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use rustix::{fs::OFlags, termios::tcgetattr};
use subc_core::setup::{component_binaries_for_target, Component, PlatformObservation};

use super::*;

const PARTS: &[Component] = &[
    Component::Core,
    Component::Claustrum,
    Component::Account,
    Component::Aft,
    Component::Mc,
    Component::Striatum,
    Component::Entorhinal,
    Component::Thalamus,
    Component::Fusiform,
];
const FIXTURE_ARCHIVE: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

fn fixture_version(binary: &str) -> &'static str {
    match binary {
        "ck-auth" => "0.8.0",
        "ck-bus" => "0.3.0",
        _ => env!("CARGO_PKG_VERSION"),
    }
}

pub(super) fn release_components(base: &str) -> Value {
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        panic!("the Setup fixture needs a supported Linux target");
    };
    let mut components = serde_json::Map::new();
    for &part in PARTS {
        let assets = component_binaries_for_target(part, target)
            .iter()
            .copied()
            .chain((part == Component::Core).then_some("ck"))
            .map(|binary| {
                (
                    binary.into(),
                    json!({
                        "url": format!("{base}/unused.zip"), "sha256": FIXTURE_ARCHIVE, "bytes": 1,
                        "reports": fixture_version(binary),
                    }),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        components.insert(
            part.label().into(),
            json!({
                "release": env!("CARGO_PKG_VERSION"), "version": env!("CARGO_PKG_VERSION"),
                "assets": {(target.to_string()): assets},
            }),
        );
    }
    Value::Object(components)
}

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn installation(rig: &Rig) -> Command {
    let home = rig.root.path();
    fs::write(home.join("setup-session"), "").unwrap();
    let data = home.join("cortexkit");
    let tools = home.join("tools");
    let unit = home.join("systemd/user/cortexkit-subc.service");
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::create_dir_all(&tools).unwrap();
    fs::create_dir_all(data.join("bin")).unwrap();
    fs::create_dir_all(data.join("setup")).unwrap();
    fs::write(
        data.join("setup/use.json"),
        json!({
            "schema":"ck.use/v1", "alfonso":false, "own_apps":true, "search_by_meaning":false,
        })
        .to_string(),
    )
    .unwrap();
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        panic!("the Setup fixture needs a supported Linux target");
    };
    let mut mutations = Vec::new();
    for &part in PARTS {
        for binary in component_binaries_for_target(part, target) {
            let path = data.join("bin").join(binary);
            if matches!(*binary, "ck-auth" | "ck-bus") {
                fs::copy(env!("CARGO_BIN_EXE_vault-cli-fixture"), &path).unwrap();
            } else {
                script(
                    &path,
                    &format!(
                        "#!/bin/sh\nprintf '%s\\n' '{binary} {}'\n",
                        fixture_version(binary)
                    ),
                );
            }
            mutations.push(
                json!({"kind":"managed-binary","component": part.label(), "path": path,
                "archive_sha256": FIXTURE_ARCHIVE, "version": env!("CARGO_PKG_VERSION")}),
            );
        }
    }
    fs::write(&unit, format!(
        "[Unit]\nDescription=CortexKit subconscious daemon\n\n[Service]\nExecStart=\"{}\" --config-store-root \"{}\"\nEnvironment=\"XDG_DATA_HOME={}\"\nEnvironment=\"XDG_CONFIG_HOME={}\"\nRestart=on-failure\nDelegate=yes\nDelegateSubgroup=daemon\nKillMode=mixed\nTimeoutStopSec=35\n\n[Install]\nWantedBy=default.target\n",
        data.join("bin/ck-subc").display(), data.join("config-store").display(), home.display(), home.display(),
    )).unwrap();
    mutations.push(json!({"kind":"runtime-definition", "path": &unit}));
    fs::write(
        data.join("installer-manifest.json"),
        json!({
            "schema_version":1, "platform": target.to_string(), "mutations": mutations,
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        data.join("subc.jsonc"),
        r#"{"version":1,"storage":{"backend":"sqlite"}}"#,
    )
    .unwrap();
    script(
        &tools.join("systemctl"),
        r#"#!/bin/sh
case "$2" in
  show-environment) printf 'HOME=%s\nXDG_CONFIG_HOME=%s\n' "$HOME" "$XDG_CONFIG_HOME" ;;
  show) printf 'FragmentPath=%s\n' "$FIXTURE_UNIT" ;;
  is-active) echo active ;;
  is-enabled) echo enabled ;;
esac
"#,
    );
    script(&tools.join("loginctl"), "#!/bin/sh\necho 'Linger=yes'\n");
    let curl = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("curl"))
        .find(|path| path.is_file())
        .expect("the setup fixture needs curl to read its local release list");
    std::os::unix::fs::symlink(curl, tools.join("curl")).unwrap();
    let mut command = rig.command();
    command
        .current_dir(home)
        .env("PATH", tools)
        .env("FIXTURE_UNIT", unit)
        .env("PI_CODING_AGENT_DIR", home.join("pi"))
        .env(
            "CK_RELEASE_INDEX_URL",
            fs::read_to_string(home.join("release-index-url")).unwrap(),
        )
        .env(
            "CK_TEST_RELEASE_INDEX_PUBKEY",
            fs::read_to_string(home.join("release-index-key")).unwrap(),
        )
        .env("CK_TEST_SETUP_CONTROL_OK", "1")
        .env("CK_TEST_NO_DESKTOP_SESSION", "1")
        .env("CK_TEST_NVIDIA_DRIVER", "absent")
        .env("SUBC_CONNECTION_FILE", rig.connection())
        .env(
            "CK_TEST_SETUP_MODULES",
            "aft,claustrum,magic-context,striatum,fusiform,entorhinal,thalamus-harness",
        );
    command
}

fn installed(rig: &Rig) -> Command {
    let mut command = installation(rig);
    command.args(["setup", "--for", "own-apps"]);
    command
}

fn projects(rig: &Rig) {
    let mut report =
        json!({"report":{"settings":{}, "choices":{"apps":[], "projects":[]}, "nightly":[]}});
    fs::write(
        rig.root.path().join("settings-before.json"),
        report.to_string(),
    )
    .unwrap();
    report["report"]["choices"]["projects"] = json!([
        {"app":"pi","project_id":"pj-0000000000000101","set_by":"project_file",
            "choices":[{"consumer":"magic-context.summary","order":[{"model":"example/first"}]}]},
        {"app":"pi","project_id":"pj-0000000000000102","set_by":"project_file",
            "choices":[{"consumer":"magic-context.summary","order":[{"model":"example/second"}]}]},
    ]);
    report["projects"] = json!([
        {"project_id":"pj-0000000000000101","folders":["/synthetic/first-project"]},
        {"project_id":"pj-0000000000000102","folders":["/synthetic/second-project"]},
    ]);
    fs::write(
        rig.root.path().join("settings-ready.json"),
        report.to_string(),
    )
    .unwrap();
    fs::write(
        rig.root.path().join("settings-modules.json"),
        r#"["aft","striatum","magic-context"]"#,
    )
    .unwrap();
}

fn setup_log(home: &Path) -> String {
    fs::read_dir(home.join("state/cortexkit/setup"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn drive(command: &Command, answers: &[(&str, &[u8])]) -> (u32, String) {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 36,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let terminal = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(OFlags::NOCTTY.bits() as i32)
        .open(pair.master.tty_name().unwrap())
        .unwrap();
    let original = tcgetattr(&terminal).unwrap();
    let mut builder = CommandBuilder::new(command.get_program());
    builder.env_clear();
    builder.args(command.get_args());
    builder.cwd(command.get_current_dir().unwrap());
    for (name, value) in command.get_envs() {
        builder.env(name, value.unwrap());
    }
    builder.env("TERM", "xterm-256color");
    let mut input = pair.master.take_writer().unwrap();
    let mut output = pair.master.try_clone_reader().unwrap();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(n @ 1..) = output.read(&mut bytes) {
            if send.send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut child = pair.slave.spawn_command(builder).unwrap();
    let mut parser = vt100::Parser::new(36, 120, 0);
    let mut received = Vec::new();
    let mut next = 0;
    let mut confirmed = false;
    let mut skipped_presence = false;
    let mut closed = false;
    let mut closing_page = String::new();
    let limit = Instant::now() + Duration::from_secs(12);
    let exit = loop {
        if let Ok(bytes) = receive.recv_timeout(Duration::from_millis(25)) {
            parser.process(&bytes);
            received.extend(bytes);
            let contents = parser.screen().contents();
            if let Some((line, keys)) = answers
                .get(next)
                .filter(|(line, _)| contents.contains(line))
            {
                assert!(
                    contents.contains("CortexKit setup"),
                    "not a Setup page: {line}\n{contents}"
                );
                input.write_all(keys).unwrap();
                input.flush().unwrap();
                next += 1;
            } else if !confirmed
                && (contents.contains("Continue setup?") || contents.contains("Install CortexKit?"))
            {
                input.write_all(b"\r").unwrap();
                input.flush().unwrap();
                confirmed = true;
            } else if !skipped_presence
                && contents.contains("Do it now")
                && contents.contains("Not now")
            {
                input.write_all(b"\x1b[B\r").unwrap();
                input.flush().unwrap();
                skipped_presence = true;
            } else if !closed
                && contents.contains("Press Enter to close")
                && next < answers.len()
                && answers[next].0 != "Press Enter to close"
            {
                // Let an early refusal close, then fail with the captured screen.
                closing_page = contents;
                input.write_all(b"\r").unwrap();
                input.flush().unwrap();
                closed = true;
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status.exit_code();
        }
        if Instant::now() >= limit {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!(
                "Setup did not finish; next was {:?}:\n{}\n{}\n{}",
                answers.get(next).map(|(line, _)| line),
                parser.screen().contents(),
                String::from_utf8_lossy(&received),
                setup_log(command.get_current_dir().unwrap())
            );
        }
    };
    let restored = tcgetattr(&terminal).unwrap();
    assert_eq!(format!("{restored:?}"), format!("{original:?}"));
    drop(input);
    drop(terminal);
    drop(pair);
    reader.join().unwrap();
    for bytes in receive.try_iter() {
        received.extend(bytes);
    }
    let shown = String::from_utf8_lossy(&received).into_owned();
    assert_eq!(
        next,
        answers.len(),
        "Setup missed an expected page:\n{closing_page}\n{shown}\n{}",
        setup_log(command.get_current_dir().unwrap())
    );
    assert!(
        !shown.contains("Choose an answer [1]:"),
        "a plain prompt ran on the screen"
    );
    (exit, shown)
}

#[test]
fn setup_own_apps_terminal() {
    let rig = Rig::start("", "setup");
    fs::write(rig.root.path().join("left-memory"), "").unwrap();
    let command = installed(&rig);
    projects(&rig);
    let (code, shown) = drive(
        &command,
        &[
            ("For Pi on this computer.", b"\r"),
            ("Use the models that these projects name?", b"\x1b[B \r"),
            ("Press Enter to close", b"\r"),
        ],
    );
    assert_eq!(code, 0, "{shown}\n{}", setup_log(rig.root.path()));
    assert!(
        shown.contains("Pi uses the new CortexKit plugin now."),
        "{shown}"
    );
    assert!(shown.contains("1 memory stayed"), "{shown}");
    // Nothing on this computer tells of another one.
    let log = setup_log(rig.root.path());
    assert!(log.contains("ck auth recovery-key create"), "{log}");
    assert!(!log.contains("recovery-key import"), "{log}");
    assert!(!shown.contains("Turn it on in Alfonso"), "{shown}");
    assert_ne!(rig.settings(), BEFORE);
    let routing = fs::read_to_string(rig.root.path().join("cortexkit/striatum.jsonc")).unwrap();
    assert!(
        routing.contains("example/second") && !routing.contains("example/first"),
        "{routing}"
    );

    for (keys, code) in [(&b"\x1b[B\r"[..], 0), (&b"\x03"[..], 130)] {
        let rig = Rig::start("", "setup");
        let command = installed(&rig);
        let mut answers = vec![("For Pi on this computer.", keys)];
        if code == 0 {
            answers.push(("Press Enter to close", b"\r"));
        }
        let (actual, shown) = drive(&command, &answers);
        assert_eq!(actual, code, "{shown}");
        assert_eq!(rig.settings(), BEFORE, "the move didn't go ahead");
        if code == 130 {
            let install = rig.root.path().join("cortexkit");
            let journal = install.join("setup/own-apps/journal.json");
            let before = fs::read(&journal).unwrap();
            assert_eq!(
                subc_core::setup::own_apps::pending_move_notices(&install),
                ["Pi isn't connected yet. Run ck connect pi to go on."]
            );
            assert_eq!(fs::read(journal).unwrap(), before);
        }
    }
}

#[test]
fn setup_own_apps_asks_before_stopping_opencode_service() {
    let rig = Rig::start("personal.ensure_profile", "setup");
    open_code_service(&rig);
    let command = installed(&rig);
    let (code, shown) = drive(
        &command,
        &[
            ("For OpenCode on this computer.", b"\r"),
            ("without a window. End it now?", b"\r"),
            ("Press Enter to close", b"\r"),
        ],
    );
    assert_eq!(code, 0, "{shown}\n{}", setup_log(rig.root.path()));
    assert!(shown.contains("End it"), "{shown}");
    assert!(
        shown.contains("OpenCode uses the new CortexKit plugin now."),
        "{shown}"
    );
    assert_eq!(
        fs::read_to_string(rig.root.path().join("service-actions")).unwrap(),
        "stop\nstart\n"
    );
}

fn installer_placed_ck(rig: &mut Rig) -> PathBuf {
    let cmd = rig.root.path().join("cortexkit/cmd");
    fs::create_dir_all(&cmd).unwrap();
    let placed = cmd.join(rig.ck_program.file_name().unwrap());
    fs::hard_link(&rig.ck_program, &placed)
        .or_else(|_| fs::copy(&rig.ck_program, &placed).map(|_| ()))
        .unwrap();
    rig.ck_program = fs::canonicalize(&placed).unwrap();
    rig.ck_program.clone()
}

#[test]
fn setup_records_the_installer_placed_ck_before_connect_can_refuse() {
    let mut rig = Rig::start("", "setup");
    let placed = installer_placed_ck(&mut rig);
    let mut command = installed(&rig);
    fs::write(rig.root.path().join("old-projects-part"), "").unwrap();
    let setup = command.arg("--yes").output().unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&setup.stdout),
        String::from_utf8_lossy(&setup.stderr)
    );
    assert!(!setup.status.success(), "{text}");
    assert!(
        text.contains("Fonsos and Projects is too old for this."),
        "{text}"
    );
    let data = rig.root.path().join("cortexkit");
    let manifest: Value =
        serde_json::from_slice(&fs::read(data.join("installer-manifest.json")).unwrap()).unwrap();
    assert!(
        manifest["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| { entry["kind"] == "managed-binary" && entry["path"] == json!(placed) }),
        "Setup did not record its own program: {manifest}"
    );
    assert_eq!(subc_core::setup::unfinished(&data).unwrap(), None);

    let mut check = rig.command();
    for (name, value) in command.get_envs() {
        check.env(name, value.unwrap());
    }
    let result = check.args(["upgrade", "--check"]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
}
