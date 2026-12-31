use super::*;

const PROGRAM: &str = "ck-cerebellum";
const EXTENSION: &str = "ck-cerebellum-extension";
const RELOAD: &str = "If you use Browser and Computer Use in your own Chrome, restart Chrome, or click the extension's reload button in chrome://extensions, to use its new version.";

fn release_extension(version: &str) -> Release {
    release(
        EXTENSION,
        version,
        serde_json::to_vec(&json!({"version": version})).unwrap(),
    )
}

fn rig_with_chrome() -> Rig {
    let mut rig = Rig::new(&Extra::default());
    let path = rig.bin(PROGRAM);
    let program = module_release(PROGRAM, "1.0.0", "none");
    executable(&path, &program);
    let digest = sha256(&program);
    rig.installed.insert(PROGRAM, digest.clone());
    let manifest = rig.data().join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "managed-binary", "path": path, "component": "cerebellum", "sha256": digest,
        "archive_sha256": installed_archive(PROGRAM),
    }));
    fs::write(manifest, inventory.to_string()).unwrap();
    rig.edit_settings(|modules| {
        modules.insert(
            "cerebellum".into(),
            Value::Object(
                standard::module("cerebellum")
                    .unwrap()
                    .entry(standard::System::current(), &rig.data().join("bin")),
            ),
        );
    });
    rig.keep_list(rig.publish(vec![release_extension("1.0.0")]));
    rig
}

fn installed_extension(rig: &Rig) -> Value {
    let path = rig.data().join("cerebellum-extension/manifest.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn upgrade(rig: &Rig) -> String {
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    text
}

fn assert_reload_only(text: &str) {
    assert_eq!(text.matches(RELOAD).count(), 1, "{text}");
    assert!(
        !text.contains("run `ck setup` to give its extension"),
        "{text}"
    );
}

async fn pause_upgrade_at(rig: &Rig, args: &[&str], point: &str) -> (std::process::Child, PathBuf) {
    let marker = rig.root.join(point);
    let mut child = rig
        .command(args)
        .env("CK_TEST_INSTALL_CRASH_POINT", point)
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let reached = tokio::time::timeout(LIMIT, async {
        loop {
            if marker.is_file() || child.try_wait().unwrap().is_some() {
                break marker.is_file();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or(false);
    if !reached {
        let _ = child.kill();
        panic!(
            "the update did not reach {point}: {:?}",
            child.wait_with_output().unwrap()
        );
    }
    (child, marker)
}

fn end_at_checkpoint(child: std::process::Child, marker: &Path) -> Output {
    fs::write(
        marker.with_extension("end"),
        "end the installer without cleanup",
    )
    .unwrap();
    child.wait_with_output().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_only_repair_reports_change_and_no_setup_reminder() {
    let rig = rig_with_chrome();
    rig.start().await;
    rig.wait_serving("cerebellum", "1.0.0").await;
    let check = rig.json(&["upgrade", "--check"]);
    assert_eq!(check["updates"], json!([]));
    assert_eq!(check["still_to_do"][0]["code"], "chrome_extension");
    let text = upgrade(&rig);
    assert!(text.contains("Done."), "{text}");
    assert_reload_only(&text);
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.0.0");
    let check = rig.json(&["upgrade", "--check"]);
    assert!(check.get("still_to_do").is_none(), "{check}");

    fs::remove_dir_all(rig.data().join("cerebellum-extension")).unwrap();
    let check = rig.json(&["upgrade", "--check", "--report"]);
    let digest = check["plan_digest"]
        .as_str()
        .expect("an approved plan digest");
    let output = rig.quiet(&["upgrade", "--stream", "--plan", digest, "--no-backup"]);
    assert!(output.status.success(), "{output:?}");
    let events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let plan = events.iter().find(|line| line["type"] == "plan").unwrap();
    assert!(plan["total_download_bytes"].as_u64().unwrap() > 0);
    assert_eq!(plan["still_to_do"][0]["code"], "chrome_extension");
    let end = &events.last().unwrap()["upgrade"];
    assert_eq!(end["result"], "updated", "{events:?}");
    assert!(end.get("still_to_do").is_none(), "{end}");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_waits_for_commit_and_follows_program_through_undo() {
    let rig = rig_with_chrome();
    rig.start().await;
    rig.wait_serving("cerebellum", "1.0.0").await;
    upgrade(&rig);

    rig.publish(vec![
        update(PROGRAM, "1.1.0", "none"),
        release_extension("1.1.0"),
    ]);
    assert_reload_only(&upgrade(&rig));
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.1.0");
    assert_eq!(installed_extension(&rig)["version"], "1.1.0");
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.0.0");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");

    rig.publish(vec![
        update(PROGRAM, "1.2.0", "none"),
        release_extension("1.2.0"),
    ]);
    let (child, marker) = pause_upgrade_at(&rig, &["upgrade"], "upgrade-module-placed").await;
    let before_commit = release_of(&rig.bin(PROGRAM));
    let extension_before_commit = fs::read(rig.data().join("cerebellum-extension/manifest.json"));
    let output = end_at_checkpoint(child, &marker);
    assert_eq!(output.status.code(), Some(137), "{output:?}");
    assert_eq!(before_commit, "1.2.0");
    assert_eq!(
        serde_json::from_slice::<Value>(&extension_before_commit.unwrap()).unwrap()["version"],
        "1.0.0",
        "the program hasn't committed"
    );

    assert_reload_only(&upgrade(&rig));
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.2.0");
    assert_eq!(installed_extension(&rig)["version"], "1.2.0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_undo_still_excludes_setup_during_the_swap() {
    let rig = rig_with_chrome();
    rig.start().await;
    rig.wait_serving("cerebellum", "1.0.0").await;
    upgrade(&rig);
    rig.publish(vec![
        update(PROGRAM, "1.1.0", "none"),
        release_extension("1.1.0"),
    ]);
    assert_reload_only(&upgrade(&rig));

    let (child, marker) =
        pause_upgrade_at(&rig, &["upgrade", "--undo"], "extension-old-renamed").await;
    let put_back = release_of(&rig.bin(PROGRAM));
    let setup = rig.quiet(&["setup", "cerebellum", "--stream"]);
    let undo = end_at_checkpoint(child, &marker);

    assert_eq!(put_back, "1.0.0", "the program is restored before the swap");
    assert_eq!(setup.status.code(), Some(2), "{setup:?}");
    let stdout = String::from_utf8_lossy(&setup.stdout);
    assert!(stdout.contains("\"code\":\"setup_running\""), "{stdout}");
    assert_eq!(undo.status.code(), Some(2), "{undo:?}");
    assert!(
        String::from_utf8_lossy(&undo.stderr).contains("The undo ended before it was finished."),
        "{undo:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_failure_is_still_a_successful_program_update() {
    let rig = rig_with_chrome();
    rig.start().await;
    rig.wait_serving("cerebellum", "1.0.0").await;
    upgrade(&rig);
    rig.publish(vec![
        update(PROGRAM, "1.1.0", "none"),
        release(EXTENSION, "1.1.0", b"not an extension manifest".to_vec()),
    ]);
    let text = upgrade(&rig);
    assert!(text.contains("run `ck setup cerebellum`"), "{text}");
    assert!(!text.contains(RELOAD), "{text}");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.1.0");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
    let check = rig.json(&["upgrade", "--check", "--report"]);
    assert_eq!(check["updates"], json!([]));
    assert_eq!(check["still_to_do"][0]["code"], "chrome_extension");
    assert!(check["still_to_do"][0]["sentence"]
        .as_str()
        .unwrap()
        .contains("ck setup cerebellum"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_stays_with_a_program_that_was_refused() {
    let rig = rig_with_chrome();
    rig.start().await;
    rig.wait_serving("cerebellum", "1.0.0").await;
    upgrade(&rig);
    rig.stamp().await;
    rig.publish(vec![
        unchecked(PROGRAM, "1.1.0"),
        release_extension("1.1.0"),
    ]);
    let text = upgrade(&rig);
    assert!(!text.contains(RELOAD), "{text}");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.0.0");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
}
