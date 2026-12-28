//! A person forgot the vault's password and has no recovery key. `ck setup`
//! moves the old installation aside and sets up a new one in the same terminal,
//! with a service that really runs.

use super::*;
use crate::vault_password::in_terminal_within;

const NEW_PASSWORD: &str = "a new staple horse";
const WARNING: &str =
    "If you forget your password, everything saved in CortexKit on this computer is lost.";
/// A whole setup starts the service and waits for every module.
const WITHIN: Duration = Duration::from_secs(240);

/// What an installation from nothing needs. The service, its modules and the
/// vault's command are programs from this build.
fn everything(fixture: &SetupFixture) -> SignedIndex {
    serve_signed_index(|base| {
        let (mut document, mut assets) = fresh_setup_index(base, fixture);
        document["components"]["core"]["release"] = json!(format!("subc-core-v{CORE}"));
        document["components"]["core"]["version"] = json!(CORE);
        document["components"]["aft"] =
            json!({"release": "v0.55.1", "version": "0.55.1", "assets": {host_target(): {}}});
        let module = module("new");
        let script = |line: String| format!("#!/bin/sh\necho '{line}'\n").into_bytes();
        for (component, binary, bytes, reports) in [
            (
                "core",
                "ck-subc",
                service::service_program(CORE),
                Some(CORE),
            ),
            (
                "core",
                "ck-subc-mcp",
                script(format!("ck-subc-mcp {CORE}")),
                Some(CORE),
            ),
            ("core", "ck-bus", module.clone(), None),
            ("core", "ck-nats-server", module.clone(), None),
            (
                "claustrum",
                "ck-claustrum",
                module.clone(),
                Some(VAULT_VERSION),
            ),
            ("aft", "ck-aft", module.clone(), None),
        ] {
            let archive = stored_zip(&[(binary, &bytes)]);
            document["components"][component]["assets"][host_target()][binary] = fixture_asset(
                format!("{base}/whole-{binary}.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                reports,
            );
            assets.insert(format!("/whole-{binary}.zip"), archive);
        }
        (document, assets)
    })
}

/// What nothing may change in the installation that moves aside. The service
/// itself writes the rest as it ends, and commands leave their locks there.
fn kept(root: &Path) -> BTreeMap<PathBuf, (u32, Option<Vec<u8>>)> {
    let mut all = service::tree(root);
    all.retain(|path, _| {
        ["bin", "nats", "installer-manifest.json"]
            .iter()
            .any(|own| path.starts_with(own))
            || path.ends_with("claustrum/store.db")
            || path.ends_with("claustrum/chosen")
    });
    all
}

/// The same command with the `ck` that a new installation has.
fn in_new_folder(command: &Command, root: &Path) -> Command {
    let mut installed = Command::new(root.join("cmd/ck"));
    installed.args(command.get_args());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => installed.env(name, value),
            None => installed.env_remove(name),
        };
    }
    installed
        .env("CK_TEST_VAULT_PASSWORD", root.join("claustrum"))
        .env("CK_TEST_NO_DESKTOP_SESSION", "1");
    installed
}

fn moved_aside(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("cortexkit.before-")
        })
        .collect()
}

#[test]
fn upgrade_whole_a_fresh_start_leaves_the_old_data_beside_a_finished_setup() {
    let service = Service::start(Origin::Usual);
    let root = service.root.clone();
    let vault = root.join("claustrum");
    fs::create_dir_all(&vault).unwrap();
    for (name, content) in [
        ("store.db", "everything saved so far"),
        ("chosen", "a forgotten horse\n"),
        ("never-used", "false"),
        // The running vault says that it is locked.
        ("locked", ""),
    ] {
        fs::write(vault.join(name), content).unwrap();
    }
    let releases = SetupFixture::fresh("fresh-start-releases");
    let index = everything(&releases);
    let setup = || {
        let mut command = service.command(
            &index,
            &["setup", "--first-computer", "--safety-level", "balanced"],
        );
        command
            .env("CK_TEST_VAULT_PASSWORD", &vault)
            .env("CK_TEST_NO_DESKTOP_SESSION", "1")
            .env("CK_TEST_NVIDIA_DRIVER", "absent");
        command
    };
    let forgot = [
        ("Password: ", "wrong horse\r"),
        ("Choose an answer [1]:", "3\n"),
        ("Choose an answer [1]:", "2\n"),
    ];
    let settings = service.fixture.home.join(".config/cortexkit/subc.jsonc");
    let before = kept(&root);
    assert!(before.len() > 5, "{before:?}");
    let settings_before = fs::read(&settings).unwrap();

    // A program of the installation that isn't one of the service's own.
    let extra = root.join("cmd/extra-tool");
    fs::create_dir_all(extra.parent().unwrap()).unwrap();
    // Not `sleep`: Ubuntu 26.04 has one program for all of these tools, and that
    // one ends at once under a name that it doesn't know.
    common::copy_executable(Path::new("/bin/sh"), &extra);
    let mut running = Command::new(&extra)
        .args(["-c", "read line"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (code, shown) = in_terminal_within(&setup(), &forgot, WITHIN);
    running.kill().unwrap();
    running.wait().unwrap();
    let said = format!("{shown}\n{}", service.log());
    assert_eq!(code, 1, "{said}");
    assert!(
        shown.contains("These programs still run from CortexKit's folder: extra-tool. Close them, then run `ck setup` again. Nothing was changed, and CortexKit runs again."),
        "{said}"
    );
    assert_eq!(moved_aside(&root), Vec::<PathBuf>::new(), "{said}");
    assert_same(&before, &kept(&root), &said);
    service.until_everything_runs();

    let mut answers = forgot.to_vec();
    let typed = format!("{NEW_PASSWORD}\r");
    answers.extend([
        ("Continue? [y/N]", "y\n"),
        ("Password: ", typed.as_str()),
        ("Again: ", typed.as_str()),
    ]);
    let (code, shown) = in_terminal_within(&setup(), &answers, WITHIN);
    let said = format!("{shown}\n{}", service.log());
    assert_eq!(code, 0, "{said}");

    // The old installation is whole, under the name that the person was told.
    let aside = moved_aside(&root);
    assert_eq!(aside.len(), 1, "{said}");
    assert!(
        shown.contains(&format!("the folder moves to {}", aside[0].display())),
        "{said}"
    );
    assert!(shown.contains("CortexKit stops now, and its old folder moves to"));
    assert_same(&before, &kept(&aside[0]), &said);

    // The new one is a finished setup with a vault of its own.
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "{said}");
    assert!(root.join("cmd/ck").is_file(), "{said}");
    assert!(!vault.join("store.db").exists(), "{said}");
    assert_eq!(
        fs::read_to_string(vault.join("chosen")).unwrap(),
        format!("{NEW_PASSWORD}\n"),
        "{said}"
    );
    assert!(!said.contains("horse"), "{said}");
    assert!(shown.contains("Choose a password for your vault"), "{said}");
    assert!(shown.contains(WARNING), "{said}");
    service.until_everything_runs();
    assert_eq!(service.running_version(), CORE, "{said}");
    service.assert_tidy(&said);

    // The settings stayed, and the service's entries in them are setup's again.
    let settings: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    let old: Value = serde_json::from_slice(&settings_before).unwrap();
    for module in old["modules"].as_object().unwrap().keys() {
        assert_eq!(
            settings["modules"][module]["program"], old["modules"][module]["program"],
            "{said}"
        );
    }
    let again = service.command(&index, &["setup", "--yes", "--first-computer"]);
    let again = in_new_folder(&again, &root).output().unwrap();
    assert_eq!(again.status.code(), Some(0), "{again:?}\n{said}");
    let again = text(&again.stdout);
    assert_eq!(again.matches("already current").count(), 4, "{again}");
    assert!(
        again
            .lines()
            .any(|line| line.contains("CortexKit account") && line.ends_with("already current")),
        "{again}"
    );
    assert!(!again.contains("downloading"), "{again}");
}
