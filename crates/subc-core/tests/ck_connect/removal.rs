use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    process::Command,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signer as _, SigningKey};
use sha2::{Digest, Sha256};
use subc_core::window::{
    journal::{Action, Owner, Record, Role, Step},
    update::UpdateMetadata,
};

use super::*;

const ID: &str = "20240101-000000-0001";
const BEGAN: u64 = 1_704_067_200_000;
const NEW_PROGRAM: &[u8] = b"new harness program";
const OLD_PROGRAM: &[u8] = b"old harness program";

struct Installed {
    rig: Rig,
    manifest: PathBuf,
    program: PathBuf,
    unit: PathBuf,
}

impl Installed {
    fn new() -> Self {
        let rig = Rig::start("", "removal");
        let result = rig.ck(&["pi", "--yes"]);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(rig.journal()["completed"][0]["moved_data"], true);
        let home = rig.root.path();
        let root = home.join("cortexkit");
        let program = root.join("bin/ck-thalamus-harness");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(&program, NEW_PROGRAM).unwrap();
        let unit = home.join("systemd/user/cortexkit-subc.service");
        fs::create_dir_all(unit.parent().unwrap()).unwrap();
        fs::write(&unit, format!(
            "[Unit]\nDescription=CortexKit subconscious daemon\n[Service]\nExecStart=\"{}\" --config-store-root \"{}\"\nEnvironment=\"XDG_CONFIG_HOME={}\"\nEnvironment=\"XDG_DATA_HOME={}\"\nRestart=on-failure\nDelegate=yes\nDelegateSubgroup=daemon\nKillMode=mixed\nTimeoutStopSec=35\n[Install]\nWantedBy=default.target\n",
            root.join("bin/ck-subc").display(), root.join("config-store").display(), home.display(), home.display(),
        )).unwrap();
        let systemctl = home.join("tools/systemctl");
        fs::create_dir_all(systemctl.parent().unwrap()).unwrap();
        fs::write(&systemctl, "#!/bin/sh\ncase \"$2\" in\nshow-environment) printf 'HOME=%s\\nXDG_CONFIG_HOME=%s\\n' \"$HOME\" \"$XDG_CONFIG_HOME\" ;;\nshow) printf 'FragmentPath=%s\\n' \"$FIXTURE_UNIT\" ;;\nis-active) exit 3 ;;\nesac\n").unwrap();
        fs::set_permissions(systemctl, fs::Permissions::from_mode(0o700)).unwrap();
        let manifest = root.join("installer-manifest.json");
        fs::write(&manifest, json!({
            "schema_version":1,
            "platform":cortexkit_release_index::current_target().unwrap(),
            "mutations":[
                {"kind":"managed-binary","path":program,"component":"thalamus-harness","sha256":sha(NEW_PROGRAM)},
                {"kind":"runtime-definition","path":unit},
            ],
        }).to_string()).unwrap();
        Self {
            rig,
            manifest,
            program,
            unit,
        }
    }

    fn command(&self) -> Command {
        let mut command = self.rig.command();
        // All program changes in the fixture use the existing service-manager
        // stand-ins; never discover the host's systemctl or other tools.
        command
            .env("PATH", self.rig.root.path().join("tools"))
            .env("FIXTURE_UNIT", &self.unit);
        command
    }

    fn marker(&self) -> PathBuf {
        self.rig
            .root
            .path()
            .join("cortexkit/setup/own-apps/pi.json")
    }

    fn uninstall(&self) -> Output {
        let home = self.rig.root.path();
        // Setup uses curl for the signed release list. Leave other host
        // programs off PATH, and point curl only at the fixture's loopback URL.
        let curl = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("curl"))
            .find(|path| path.is_file())
            .expect("the setup fixture needs curl to read its local release list");
        std::os::unix::fs::symlink(curl, home.join("tools/curl")).unwrap();
        self.command()
            .env(
                "CK_RELEASE_INDEX_URL",
                fs::read_to_string(home.join("release-index-url")).unwrap(),
            )
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                fs::read_to_string(home.join("release-index-key")).unwrap(),
            )
            .env("CK_TEST_SETUP_CONTROL_OK", "1")
            .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
            .args(["setup", "--uninstall", "--yes"])
            .output()
            .unwrap()
    }

    fn stage_undo(&self, compatible: bool) -> PathBuf {
        let root = self.manifest.parent().unwrap();
        let window = root.join("windows").join(ID);
        let saved = window.join("saved");
        fs::create_dir_all(&saved).unwrap();
        let properties = if compatible {
            json!({"personal_apps":{"type":"object"}})
        } else {
            json!({})
        };
        let earlier =
            json!({"version":"0.1.4","settings":{"schema":{"properties":properties}}}).to_string();
        let current =
            json!({"version":"0.1.5","settings":{"schema":{"properties":{"personal_apps":{"type":"object"}}}}})
                .to_string();
        let declaration = root.join("bin/release-manifest.json");
        fs::write(&declaration, &current).unwrap();
        let mut journal = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(window.join("journal"))
            .unwrap();
        let mut append =
            |row: Record| writeln!(journal, "{}", serde_json::to_string(&row).unwrap()).unwrap();
        append(Record::Begin {
            version: 1,
            id: ID.into(),
            began_ms: BEGAN,
            unprotected: true,
            note: None,
        });
        for (index, (target, before, after, role)) in [
            (&self.program, OLD_PROGRAM, NEW_PROGRAM, Some(Role::Binary)),
            (&declaration, earlier.as_bytes(), current.as_bytes(), None),
        ]
        .into_iter()
        .enumerate()
        {
            let index = index + 1;
            fs::write(saved.join(index.to_string()), before).unwrap();
            append(Record::Step {
                step: Box::new(Step {
                    target: target.clone(),
                    action: Action::File {
                        before: Some(sha(before)),
                        after: Some(sha(after)),
                        mode: Some(fs::metadata(target).unwrap().permissions().mode() & 0o7777),
                    },
                    owner: Owner::current().unwrap(),
                    module: Some("thalamus-harness".into()),
                    role,
                    config_generation: None,
                }),
            });
            append(Record::Done { index });
        }
        let mut update = UpdateMetadata::new("Updated the harness".into(), None);
        update.finished_ms = Some(BEGAN + 1);
        update.write(&window).unwrap();
        declaration
    }
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) async fn start_release_index(root: &Path, setup: bool) {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{base}/index.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let components = if setup {
        super::setup_terminal::release_components(&base)
    } else {
        json!({"core":{"release":"fixture-core","version":env!("CARGO_PKG_VERSION")}})
    };
    let body = json!({"schema":1,"channel":"alpha","generated_at_ms":now,"components":components})
        .to_string();
    let signing = SigningKey::from_bytes(&[0x42; 32]);
    let signature = STANDARD.encode(signing.sign(body.as_bytes()).to_bytes());
    fs::write(root.join("release-index-url"), url).unwrap();
    fs::write(
        root.join("release-index-key"),
        STANDARD.encode(signing.verifying_key()),
    )
    .unwrap();
    let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nX-CortexKit-Signature-Ed25519: {signature}\r\n\r\n", body.len());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            while stream
                .read_line(&mut line)
                .await
                .is_ok_and(|chars| chars > 0)
                && !line.trim().is_empty()
            {
                line.clear();
            }
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(body.as_bytes()).await;
        }
    });
}

#[test]
fn personal_apps_undo_disconnects_before_incompatible_restore_but_keeps_compatible_apps() {
    for compatible in [false, true] {
        let installed = Installed::new();
        let declaration = installed.stage_undo(compatible);
        let settings = installed.rig.settings();
        let marker = installed.marker();
        let marker_bytes = fs::read(&marker).unwrap();
        let outcome = installed
            .command()
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1")
            .args(["upgrade", "--undo", "--json"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&outcome.stderr);
        let program_during_back = installed.rig.root.path().join("program-during-went-back");
        if compatible {
            assert!(!program_during_back.exists());
            assert!(
                !stderr.contains("the older version doesn't know it"),
                "{outcome:?}"
            );
            assert_eq!(installed.rig.settings(), settings);
            assert_eq!(fs::read(marker).unwrap(), marker_bytes);
        } else {
            assert_eq!(
                fs::read(program_during_back).as_deref().ok(),
                Some(NEW_PROGRAM),
                "way back must complete before the earlier program is installed: {outcome:?}"
            );
            assert!(
                stderr.contains("the older version doesn't know it"),
                "incompatible undo must name the way back in its confirmation: {outcome:?}"
            );
            assert_eq!(installed.rig.settings(), BEFORE);
            assert!(!marker.exists());
        }
        assert!(outcome.status.success(), "{outcome:?}");
        assert_eq!(fs::read(&installed.program).unwrap(), OLD_PROGRAM);
        let restored: Value = serde_json::from_slice(&fs::read(declaration).unwrap()).unwrap();
        assert_eq!(
            restored
                .pointer("/settings/schema/properties/personal_apps")
                .is_some(),
            compatible
        );
    }
}

/// The app goes on with the plugin of the update that was undone. The sentence
/// about it is an extra: without it, the undo ends the same way.
#[test]
fn an_undo_names_the_open_app_and_never_depends_on_the_answer() {
    for (state, reason) in [
        ("hold-app-open", None),
        ("apps-refused", Some("unknown_method")),
        ("apps-silent", Some("no answer within 5 seconds")),
    ] {
        let installed = Installed::new();
        installed.stage_undo(true);
        let home = installed.rig.root.path();
        fs::remove_file(home.join("apps-asked")).unwrap();
        fs::write(home.join(state), "").unwrap();
        let outcome = installed
            .command()
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1")
            .args(["upgrade", "--undo"])
            .output()
            .unwrap();
        assert!(outcome.status.success(), "{state}: {outcome:?}");
        assert_eq!(fs::read(&installed.program).unwrap(), OLD_PROGRAM);
        assert!(home.join("apps-asked").exists(), "{state}: {outcome:?}");
        let stdout = String::from_utf8_lossy(&outcome.stdout);
        let sentence = "\nPi is still open. Start it again to use the version that is back.\n";
        assert_eq!(stdout.ends_with(sentence), reason.is_none(), "{outcome:?}");
        assert_eq!(stdout.contains("still open"), reason.is_none(), "{stdout}");
        let logs: String = fs::read_dir(home.join("state/cortexkit/setup"))
            .into_iter()
            .flatten()
            .map(|log| fs::read_to_string(log.unwrap().path()).unwrap())
            .collect();
        assert!(logs.contains(reason.unwrap_or_default()), "{state}: {logs}");
    }
}

#[test]
fn uninstall_keeps_the_installation_when_waiting_for_an_open_app_fails() {
    let installed = Installed::new();
    let settings = installed.rig.settings();
    let marker = installed.marker();
    let paths = [
        &installed.manifest,
        &installed.program,
        &installed.unit,
        &marker,
    ];
    let installed_bytes = paths.map(|path| fs::read(path).unwrap());
    fs::write(installed.rig.root.path().join("hold-app-open"), "").unwrap();
    // Let disconnect see the open window, then fail its next request to check
    // which apps are running. Uninstall must respect the unsuccessful
    // disconnect without waiting for the full ten-minute timeout.
    let outcome = installed.uninstall();

    assert_eq!(
        paths.map(|path| fs::read(path).ok()),
        installed_bytes.map(Some),
        "a failed way back must not remove any installed files: {outcome:?}"
    );
    assert_eq!(installed.rig.settings(), settings);
    assert_eq!(outcome.status.code(), Some(4), "{outcome:?}");
    assert!(
        installed
            .rig
            .root
            .path()
            .join("open-app-wait-failed")
            .exists(),
        "must reach the wait for Pi: {outcome:?}"
    );
    assert!(installed.rig.journal()["completed"][0]["id"].is_string());
}
