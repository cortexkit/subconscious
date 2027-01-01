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
    // Let each test choose when the daemon can first see an extension. Its
    // children inherit the release server address from when it started.
    rig.publish(vec![]);
    rig
}

async fn start_chrome(rig: &Rig) {
    rig.start().await;
    rig.wait_serving("cerebellum", "1.0.0").await;
    rig.publish(vec![release_extension("1.0.0")]);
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
    start_chrome(&rig).await;
    let check = rig.json(&["upgrade", "--check"]);
    assert_eq!(check["updates"], json!([]));
    assert_eq!(check["still_to_do"][0]["code"], "chrome_extension");
    assert_eq!(check["still_to_do"][0]["fix"], "upgrade");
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
    start_chrome(&rig).await;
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
    start_chrome(&rig).await;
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
    start_chrome(&rig).await;
    upgrade(&rig);
    rig.publish(vec![
        update(PROGRAM, "1.1.0", "none"),
        release(EXTENSION, "1.1.0", b"not an extension manifest".to_vec()),
    ]);
    let text = upgrade(&rig);
    assert!(
        text.contains("The extension for your own Chrome isn't up to date yet."),
        "{text}"
    );
    assert!(!text.contains("ck setup cerebellum"), "{text}");
    assert!(!text.contains(RELOAD), "{text}");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.1.0");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
    let check = rig.json(&["upgrade", "--check", "--report"]);
    assert_eq!(check["updates"], json!([]));
    assert_eq!(
        check["still_to_do"],
        json!([{
            "code": "chrome_extension", "fix": "upgrade",
            "module_id": "cerebellum", "name": "Browser and Computer Use",
            "sentence": "The extension for your own Chrome isn't up to date yet.",
        }])
    );
    // The next version can be a good one, so the service tries again.
    let again = rig.quiet(&["upgrade", "--finish"]);
    assert_eq!(again.status.code(), Some(1), "{again:?}");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
    assert_eq!(
        rig.json(&["upgrade", "--check", "--report"])["still_to_do"],
        check["still_to_do"]
    );
}

/// An installation whose extension is from before Setup kept receipts for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_from_before_the_receipts_is_replaced_and_kept() {
    let rig = rig_with_chrome();
    let live = rig.data().join("cerebellum-extension");
    fs::create_dir(&live).unwrap();
    fs::write(live.join("manifest.json"), r#"{"version":"0.9.0"}"#).unwrap();
    rig.publish(vec![release_extension("1.0.0")]);
    assert_eq!(finish(&rig)["result"], "finished");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
    let kept = fs::read_dir(rig.data())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.to_string_lossy()
                .contains("cerebellum-extension.kept-")
        })
        .expect("the earlier folder is kept");
    assert!(fs::read_to_string(kept.join("manifest.json"))
        .unwrap()
        .contains("0.9.0"));
    let check = rig.json(&["upgrade", "--check", "--report"]);
    assert!(check.get("still_to_do").is_none(), "{check}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_stays_with_a_program_that_was_refused() {
    let rig = rig_with_chrome();
    start_chrome(&rig).await;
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

fn finish(rig: &Rig) -> Value {
    let output = rig.quiet(&["upgrade", "--finish"]);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

#[test]
#[ignore = "needs the update rig binaries; see the top of this file"]
fn chrome_extension_finish_does_not_wait_for_install_lock() {
    let rig = rig_with_chrome();
    let help = rig.quiet(&["upgrade", "--help"]);
    assert!(help.status.success(), "{help:?}");
    assert!(!String::from_utf8_lossy(&help.stdout).contains("--finish"));
    rig.publish(vec![release_extension("1.0.0")]);
    let lock = fs::File::create(rig.data().join("installer.lock")).unwrap();
    lock.lock().unwrap();
    assert_eq!(finish(&rig)["result"], "busy");
    assert!(!rig.data().join("cerebellum-extension").exists());
    drop(lock);
    assert_eq!(finish(&rig)["result"], "finished");
    assert_eq!(installed_extension(&rig)["version"], "1.0.0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn chrome_extension_daemon_finishes_old_update_and_undo_restores_the_old_tree() {
    let rig = rig_with_chrome();
    start_chrome(&rig).await;
    upgrade(&rig);
    let old_tree = installed_extension(&rig);
    rig.publish(vec![
        update(PROGRAM, "1.1.0", "none"),
        release_extension("1.1.0"),
    ]);
    let before = rig.json(&["upgrade", "--check", "--report"]);
    assert!(before.get("still_to_do").is_none(), "{before}");
    let output = rig
        .command(&["upgrade"])
        .env("CK_TEST_UPGRADE_WITHOUT_CHROME", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.1.0");
    assert_eq!(installed_extension(&rig), old_tree);
    let update = subc_daemon::update_runs::newest(&rig.data())
        .unwrap()
        .unwrap();
    let window = rig.data().join("windows").join(update.undo_id.unwrap());
    assert!(!window.join("chrome-extension").exists());
    let pending = rig.json(&["upgrade", "--check", "--report"]);
    assert_eq!(pending["still_to_do"][0]["fix"], "upgrade", "{pending}");
    assert_eq!(
        pending["still_to_do"][0]["sentence"],
        "The extension for your own Chrome isn't up to date yet."
    );

    // The restarted service inherits the release list for the new program.
    assert!(rig.stop_service().status.success());
    rig.start().await;
    let client = SubcConsumer::connect(&rig.connection(), ConsumerOptions::default())
        .await
        .unwrap();
    let deadline = Instant::now() + LIMIT;
    loop {
        let status = client.updates_status(false).await.unwrap().status;
        if status.report.as_ref().is_some_and(|report| {
            report.index.reason.is_none() && !report.extra.contains_key("still_to_do")
        }) {
            assert_eq!(installed_extension(&rig)["version"], "1.1.0");
            assert_eq!(
                status.apply.as_ref().unwrap()["run_id"],
                pending["apply"]["run_id"]
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{status:?}\n{}",
            rig.service_log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(window.join("chrome-extension/tree/manifest.json").is_file());
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    assert_eq!(release_of(&rig.bin(PROGRAM)), "1.0.0");
    assert_eq!(installed_extension(&rig), old_tree);
}
