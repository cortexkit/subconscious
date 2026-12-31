//! The same restore with the parts' real programs, run by hand before a release:
//!
//! ```sh
//! CK_RESTORE_TRIAL=<folder> cargo test -p subc-core --features test-support \
//!     --test restore_run real_parts -- --ignored --nocapture
//! ```
//!
//! `<folder>/<module id>/` holds for each part:
//!
//! - `program/`: its programs and its `release-manifest.json`
//! - `here/`: its data folder on this computer before the restore, if it has one
//! - `prepared/`: what Backup and Restore hands over, with `restore.json`. The
//!   stand-in fills in `run`, `restore_run`, `undo`, the word `HERE_MACHINE_ID`
//!   and digests that aren't there.
//! - `look.sh`: prints the part's state. It runs in the data folder.
//! - `module.json`: its entry in the service's settings (`args`, `env`), if the
//!   part needs more than its program to start here. `{data}` stands for the
//!   part's data folder, `{beside}` for the copy of the next folder.
//! - `beside/`: files that must lie outside the data folder, such as an invented
//!   key of a vault.
//! - `state/`: what lies in the person's state folder, such as the sign-in.
//! - `synthetic-words`: the recovery key of the backup, for the vault.
//! - `identity.json`: the backup's `device` and `commit_hash`, if the part checks
//!   them. Account and backup keep the stand-in's IDs. Only one part may bring it.
//!
//! It proves the service, `ck` and each part's own steps together. What the
//! state has to be is the owner's to say, so the test prints it and compares
//! only what holds for all: a restore that is taken back leaves the state from
//! before, and one that was cut ends like one that wasn't.

use super::*;
use subc_client_rs::CallOptions;
use subc_protocol::{BindIdentity, RouteTarget};

/// The machine id of the lost computer that the backup is from.
const LOST: &str = "51d7ad1e51d7ad1e51d7ad1e51d7ad1e";

/// With this, the new computer has nothing of its own yet.
fn nothing_here_yet() -> bool {
    std::env::var_os("CK_RESTORE_TRIAL_EMPTY").is_some()
}

/// With this, the backup is one of this computer itself. Only parts whose samples say
/// so may be in the folder.
fn backup_of_this_computer() -> bool {
    std::env::var_os("CK_RESTORE_TRIAL_SAME").is_some()
}

/// Parts whose main program isn't called after their id.
fn main_program(module: &str) -> String {
    match module {
        "magic-context" => "ck-mc".into(),
        "ckbus" => "ck-bus".into(),
        module => format!("ck-{module}"),
    }
}

fn copy_private(from: &Path, to: &Path) {
    if from.is_dir() {
        if !to.exists() {
            subc_os::create_private_directory_exclusive(to).unwrap();
        }
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            copy_private(&entry.path(), &to.join(entry.file_name()));
        }
    } else {
        fs::copy(from, to).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(to, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

fn size(path: &Path) -> u64 {
    if path.is_dir() {
        fs::read_dir(path)
            .unwrap()
            .map(|entry| size(&entry.unwrap().path()))
            .sum()
    } else {
        fs::metadata(path).unwrap().len()
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

struct Trial {
    rig: Rig,
    from: PathBuf,
    parts: Vec<String>,
    unwell: std::cell::Cell<usize>,
}

impl Drop for Trial {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for module in &self.parts {
            let mut status = Command::new(self.rig.program("ck"));
            self.rig.isolate(&mut status);
            let status = status.args(["module", "status", module]).output().unwrap();
            println!("$ ck module status {module}");
            println!("{}", String::from_utf8_lossy(&status.stdout));
            self.print_logs(module);
        }
    }
}

impl Trial {
    /// The last lines of what a part wrote.
    fn print_logs(&self, module: &str) {
        let own = fs::read_dir(self.rig.data(module).join("logs"));
        // What a part wrote to its error output is with the service's logs.
        let service = fs::read_dir(self.rig.root.join("data/cortexkit/run/logs"));
        let service = service
            .into_iter()
            .flatten()
            .flatten()
            .filter(|log| log.file_name().to_string_lossy().starts_with(module));
        for log in own.into_iter().flatten().flatten().chain(service) {
            let text = fs::read_to_string(log.path()).unwrap_or_default();
            let lines: Vec<_> = text.lines().collect();
            println!("--- {}", log.path().display());
            for line in &lines[lines.len().saturating_sub(30)..] {
                println!("{}", line.chars().take(600).collect::<String>());
            }
        }
    }

    /// A part that can't use the confirmed plan goes on without it and says so only here.
    fn say_what_logs_say_about_the_plan(&self) {
        for module in &self.parts {
            let logs = fs::read_dir(self.rig.data(module).join("logs"));
            for log in logs.into_iter().flatten().flatten() {
                let text = fs::read_to_string(log.path()).unwrap_or_default();
                for line in text.lines().filter(|line| line.contains("restore plan")) {
                    println!("{module}: {}", line.chars().take(600).collect::<String>());
                }
            }
        }
    }

    fn install() -> Self {
        let from = PathBuf::from(std::env::var_os("CK_RESTORE_TRIAL").expect("CK_RESTORE_TRIAL"));
        let mut parts: Vec<String> = fs::read_dir(&from)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            // It counts what the chats here cost, and then refuses any restore.
            .filter(|name| nothing_here_yet() || name != "astrocyte")
            .filter(|name| {
                from.join(name)
                    .join("program/release-manifest.json")
                    .is_file()
            })
            .collect();
        parts.sort();
        assert!(!parts.is_empty(), "no part in {}", from.display());
        // Real programs start slower than the stand-ins, and this is one run.
        let mut rig = Rig::install();
        rig.patience = Some(120_000);
        let words = from.join("claustrum/synthetic-words");
        rig.recovery_words = words.is_file().then_some(words);
        let unwell = Default::default();
        let trial = Self {
            rig,
            from,
            parts,
            unwell,
        };
        trial.write_real_parts();
        trial
    }

    /// Put the real parts in the place of the stand-ins for modules.
    fn write_real_parts(&self) {
        let rig = &self.rig;
        let config_path = rig.root.join("config/cortexkit/subc.jsonc");
        let mut config = read_json(&config_path);
        let modules = config["modules"].as_object_mut().unwrap();
        modules.retain(|name, _| matches!(name.as_str(), "engram" | "callosum"));
        let target = current_target().unwrap();
        let mut components = serde_json::Map::new();
        let mut mutations = Vec::new();
        let mut entries = Vec::new();
        let mut made_at = None;
        for module in &self.parts {
            // Two parts have another name in the release lists.
            let product = match module.as_str() {
                "magic-context" => "mc",
                "thalamus-harness" => "thalamus",
                module => module,
            };
            let part = self.from.join(module);
            let manifest = read_json(&part.join("program/release-manifest.json"));
            let stores = manifest.get("stores").cloned().unwrap_or(json!({}));
            let formats = manifest.get("formats").cloned().unwrap_or(json!({}));
            let mut assets = serde_json::Map::new();
            for entry in fs::read_dir(part.join("program")).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if entry.path().is_dir() {
                    // A package's own folder, such as a catalog, goes into the data folder.
                    fs::create_dir_all(rig.data(module)).unwrap();
                    copy_private(&entry.path(), &rig.data(module).join(&name));
                    continue;
                }
                if !name.starts_with("ck-") || !entry.path().is_file() {
                    continue;
                }
                let placed = rig.program(&name);
                fs::copy(entry.path(), &placed).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::set_permissions(&placed, fs::Permissions::from_mode(0o755)).unwrap();
                }
                let sha256 = format!("{:x}", Sha256::digest(fs::read(&placed).unwrap()));
                assets.insert(
                    name,
                    json!({"url": "https://example.invalid/a.zip", "sha256": "0".repeat(64),
                        "bytes": 1, "reports": null, "executable_sha256": sha256}),
                );
                mutations.push(json!({"kind": "managed-binary", "path": placed,
                    "component": product, "sha256": sha256, "version": "1.0.0",
                    "stores": stores, "formats": formats}));
            }
            let mut component = json!({"release": "v1.0.0", "version": "1.0.0", "stores": stores,
                "formats": formats, "assets": {target: assets}});
            if let Some(rules) = manifest.get("restore") {
                component["restore"] = rules.clone();
            }
            components.insert(product.to_owned(), component);
            let mut started = json!({"program": rig.program(&main_program(module)), "args": [],
                "enabled": true, "reserved": true, "registration_channel": true});
            if part.join("module.json").is_file() {
                let own = fs::read_to_string(part.join("module.json")).unwrap();
                let beside = rig.root.join("beside").join(module);
                let own = own
                    .replace("{data}", rig.data(module).to_str().unwrap())
                    .replace("{beside}", beside.to_str().unwrap());
                let own: serde_json::Map<String, Value> = serde_json::from_str(&own).unwrap();
                started.as_object_mut().unwrap().extend(own);
            }
            modules.insert(module.clone(), started);
            // The person signs in before a restore, so the vault has that much.
            let has_data = !nothing_here_yet() || module == "claustrum";
            if has_data && part.join("here").is_dir() {
                copy_private(&part.join("here"), &rig.data(module));
            }
            if part.join("beside").is_dir() {
                let beside = rig.root.join("beside");
                if !beside.exists() {
                    subc_os::create_private_directory_exclusive(&beside).unwrap();
                }
                copy_private(&part.join("beside"), &beside.join(module));
            }
            if part.join("state").is_dir() {
                let state = rig.root.join("home/.local/state");
                fs::create_dir_all(state.parent().unwrap()).unwrap();
                copy_private(&part.join("state"), &state);
            }
            if part.join("prepared").is_dir() {
                let ready = rig.root.join("fixture/prepared").join(module);
                fs::create_dir_all(ready.parent().unwrap()).unwrap();
                copy_private(&part.join("prepared"), &ready);
                let mut document = read_json(&ready.join("restore.json"));
                // The parts' samples were made one by one. Here they are one backup.
                let same = backup_of_this_computer();
                document["computer"] = json!({"name": "Study",
                    "machine_id": if same { "HERE_MACHINE_ID" } else { LOST }});
                assert_eq!(document["this_computer"] == true, same, "{module}");
                made_at = made_at.max(document["made_at_ms"].as_u64());
                fs::write(ready.join("restore.json"), document.to_string()).unwrap();
                for entry in document["entries"].as_array().unwrap() {
                    let bytes = size(&ready.join(entry["path"].as_str().unwrap()));
                    let mut row = json!({"id": entry["id"], "module": module, "version": "1.0.0",
                        "download_bytes": bytes, "disk_bytes": bytes, "comes_back": []});
                    if let Some(formats) = entry.get("formats") {
                        row["formats"] = formats.clone();
                    }
                    entries.push(row);
                }
            }
        }
        fs::write(config_path, config.to_string()).unwrap();
        rig.write_lists(target, components, mutations);
        let backup_path = rig.root.join("fixture/backup");
        let mut backup = read_json(&backup_path);
        backup["inventory"]["entries"] = entries.into();
        // What a part began after its backup is counted from here on.
        if let Some(made_at) = made_at.filter(|_| backup_of_this_computer()) {
            backup["inventory"]["backup"]["made_at_ms"] = made_at.into();
            backup["source"]["newest"]["made_at_ms"] = made_at.into();
        }
        let identities: Vec<_> = (self.parts.iter())
            .map(|module| self.from.join(module).join("identity.json"))
            .filter(|path| path.is_file())
            .collect();
        assert!(identities.len() < 2, "two parts bring an identity");
        for path in identities {
            let own = read_json(&path);
            backup["inventory"]["backup"]["commit_hash"] = own["commit_hash"].clone();
            backup["source"]["newest"]["commit_hash"] = own["commit_hash"].clone();
            backup["inventory"]["backup"]["device"] = own["device"].clone();
            backup["source"]["device"] = own["device"].clone();
        }
        fs::write(backup_path, backup.to_string()).unwrap();
        rig.backup_computer(LOST, '2');
        if !backup_of_this_computer() {
            rig.flag("lost-in-account", "");
        }
    }

    async fn start(&mut self) {
        self.rig.start_service().await;
        let shown = Command::new(self.rig.program("ck"));
        let mut shown = shown;
        self.rig.isolate(&mut shown);
        let shown = shown.args(["machine", "show"]).output().unwrap();
        let shown = String::from_utf8(shown.stdout).unwrap();
        let id = shown
            .split(|letter: char| !letter.is_ascii_hexdigit())
            .find(|word| word.len() == 32)
            .unwrap_or_else(|| panic!("no machine id in {shown:?}"));
        fs::write(self.rig.root.join("fixture/machine-id"), id).unwrap();
        if backup_of_this_computer() {
            self.rig.backup_computer(id, '1');
        }
        self.all_run("after the start").await;
    }

    /// The state after a restore was taken back: the one from before, only the keys
    /// that came into the vault stay there.
    fn taken_back(
        &self,
        before: &BTreeMap<String, String>,
        after: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let mut expected = before.clone();
        if let Some(vault) = after.get("claustrum") {
            expected.insert("claustrum".into(), vault.clone());
        }
        expected
    }

    async fn all_run(&self, when: &str) {
        let service = self.rig.service().await;
        let started = Instant::now();
        loop {
            let list = service.supervisor_list().await.unwrap().modules;
            let down: Vec<_> = list
                .iter()
                .filter(|module| !module.live)
                .map(|module| (&module.module_id, &module.state))
                .collect();
            if down.is_empty() && list.len() == self.parts.len() + 2 {
                break;
            }
            if started.elapsed() > Duration::from_secs(90) {
                println!("NOT RUNNING {when}: {down:?}");
                for (module, _) in &down {
                    self.print_logs(module);
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// A part can run while its start waits for something, and then its files look
    /// right although nothing has opened them. Only its health says so. The first
    /// answer comes up to 40 s after a start.
    async fn all_well(&self, when: &str) {
        use subc_control::SupervisorHealthStatus::{Failing, Unknown, Unresponsive};
        let service = self.rig.service().await;
        let started = Instant::now();
        loop {
            let list = service.supervisor_list().await.unwrap().modules;
            let unwell: Vec<_> = list
                .iter()
                .filter(|module| matches!(module.health, Failing | Unknown | Unresponsive))
                .map(|module| (&module.module_id, module.health))
                .collect();
            if unwell.is_empty() {
                return;
            }
            if started.elapsed() > Duration::from_secs(90) {
                println!("NOT WELL {when}: {unwell:?}");
                for (module, _) in &unwell {
                    self.print_logs(module);
                }
                self.unwell.set(self.unwell.get() + unwell.len());
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// What each part says about its own data. It may still be starting, so the
    /// answer counts once it is the same twice.
    async fn look(&self, when: &str) -> BTreeMap<String, String> {
        let once = || {
            let mut states = BTreeMap::new();
            for module in &self.parts {
                let script = self.from.join(module).join("look.sh");
                if !script.is_file() {
                    continue;
                }
                let mut look = Command::new("bash");
                self.rig.isolate(&mut look);
                let data = self.rig.data(module);
                if !data.is_dir() {
                    states.insert(module.clone(), "no data folder\n".into());
                    continue;
                }
                let output = look
                    .arg(script)
                    .arg(data.join("store.db"))
                    .current_dir(&data)
                    .output()
                    .unwrap();
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&output.stderr));
                states.insert(module.clone(), text);
            }
            states
        };
        // A part takes the restore's note away when its data is in place. One that then
        // has to ask another part keeps a note of its own until it has the answer.
        let open = || {
            let has_note = |module: &&String| {
                let files = fs::read_dir(self.rig.data(module));
                files.into_iter().flatten().flatten().any(|file| {
                    let name = file.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("pending-") || name == "restored.json"
                })
            };
            self.parts.iter().filter(has_note).collect::<Vec<_>>()
        };
        let mut last = once();
        for _ in 0..90 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let next = once();
            if next == last && open().is_empty() {
                break;
            }
            last = next;
        }
        println!("\n######## {when}");
        for module in open() {
            println!("STILL OPEN after 90 s: {module}");
            self.print_logs(module);
            self.print_logs("prefrontal");
        }
        self.all_well(when).await;
        let mut health = Command::new(self.rig.program("ck"));
        self.rig.isolate(&mut health);
        let health = health.arg("health").output().unwrap();
        println!("{}", String::from_utf8_lossy(&health.stdout));
        for (module, state) in &last {
            println!("---- {module}\n{state}");
        }
        last
    }

    async fn say_here(&self, module: &str) {
        let answer = self
            .rig
            .service()
            .await
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module.into(),
                },
                BindIdentity::new("ck", "restore"),
                br#"{"method":"restore.here","params":{}}"#.to_vec(),
                CallOptions::default(),
            )
            .await;
        match answer {
            Ok(answer) => println!("the running part: {}", String::from_utf8_lossy(&answer)),
            Err(error) => println!("the running part: {error:?}"),
        }
    }

    async fn say_status(&self) {
        let status = self.rig.try_status().await;
        println!(
            "status: {}",
            serde_json::to_string_pretty(
                &status.map(|status| serde_json::to_value(status).unwrap())
            )
            .unwrap()
        );
        // The status has only a code. The run's own record says which check it was.
        let folder = self.rig.install_folder().join("restores");
        for file in fs::read_dir(folder).into_iter().flatten().flatten() {
            let text = fs::read_to_string(file.path()).unwrap_or_default();
            for line in text.lines() {
                if line.contains("\"refused\"") || line.contains("\"bad_answer\"") {
                    println!("{}: {line}", file.file_name().display());
                }
            }
        }
    }
}

fn differences(
    what: &str,
    one: &BTreeMap<String, String>,
    two: &BTreeMap<String, String>,
) -> usize {
    let mut wrong = 0;
    for (module, state) in one {
        if two.get(module) != Some(state) {
            println!("DIFFERENT: {module}, {what}");
            wrong += 1;
        }
    }
    wrong
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the parts' real programs, see CK_RESTORE_TRIAL above"]
async fn real_parts() {
    let mut trial = Trial::install();
    trial.start().await;
    let before = trial.look("before the restore").await;
    for module in &trial.parts {
        // What the program and the running part say, as they say it.
        let mut here = Command::new(trial.rig.program(&main_program(module)));
        trial.rig.isolate(&mut here);
        let here = here.args(["restore", "--here", "--json"]).output().unwrap();
        println!(
            "$ {module} restore --here: {:?}\n{}{}",
            here.status.code(),
            String::from_utf8_lossy(&here.stdout),
            String::from_utf8_lossy(&here.stderr)
        );
        trial.say_here(module).await;
    }
    trial.rig.ck(&["--list"]);
    trial.rig.ck(&["--plan", "--backup", BACKUP]);
    trial
        .rig
        .ck(&["--plan", "--json", "--stream", "--backup", BACKUP]);
    // `ck` can't take the lost computer out of the account yet. The person does it first.
    if !backup_of_this_computer() {
        trial.rig.unflag("lost-in-account");
    }
    trial
        .rig
        .wait_for_fixture_output("fixture/log", r#""at":"one""#)
        .await;
    assert!(
        trial.rig.give_recovery_key(),
        "the vault didn't take the key"
    );
    let done = trial.rig.ck(&["--backup", BACKUP]);
    trial.say_status().await;
    trial.all_run("after the restore").await;
    let after = trial.look("after the restore").await;
    trial.say_what_logs_say_about_the_plan();
    assert!(done.status.success(), "the restore didn't end well");
    let run = trial.rig.status().await.run;
    let undone = trial.rig.ck(&["--undo", &run]);
    trial.say_status().await;
    trial.all_run("after it was taken back").await;
    let back = trial.look("after it was taken back").await;
    let mut wrong = usize::from(!undone.status.success());
    let before = trial.taken_back(&before, &after);
    wrong += differences("taken back isn't like before", &before, &back);
    assert!(undone.status.success(), "taking it back didn't end well");

    // The same once more, and the power goes in the middle of Place.
    // CK_RESTORE_CUT names the part to cut; otherwise it's the first one that is seen.
    let only = std::env::var("CK_RESTORE_CUT").ok();
    for module in &trial.parts {
        if only.as_ref().is_some_and(|only| only != module) {
            continue;
        }
        assert!(
            trial.rig.give_recovery_key(),
            "the vault didn't take the key"
        );
        let begun = trial.rig.show(&["--backup", BACKUP]);
        let run = trial.rig.wait_for_step(module, Phase::Place).await;
        let Some(run) = run else {
            println!("the restore was over before anybody saw {module} in Place");
            drop(begun);
            trial.rig.end(true).await;
            continue;
        };
        println!("\n######## cut while {module} is placed");
        #[cfg(unix)]
        trial.rig.kill_worker(&run);
        #[cfg(not(unix))]
        drop(run);
        trial.rig.kill_service();
        drop(begun);
        trial.rig.start_service().await;
        trial.rig.end(false).await;
        trial.all_run("after the cut").await;
        let cut = trial.look("after a cut restore").await;
        wrong += differences("cut isn't like uncut", &after, &cut);
        trial.rig.end(true).await;
        trial.all_run("after the cut one was taken back").await;
        let back = trial.look("after the cut one was taken back").await;
        wrong += differences("taken back after a cut isn't like before", &before, &back);
        break;
    }
    println!("\n######## service log, warnings");
    let log = fs::read_to_string(trial.rig.root.join("service.log")).unwrap_or_default();
    for line in log
        .lines()
        .filter(|line| line.contains("WARN") || line.contains("ERROR"))
        .take(80)
    {
        println!("{}", line.chars().take(400).collect::<String>());
    }
    let wrong = wrong + trial.unwell.get();
    assert_eq!(wrong, 0, "see DIFFERENT and NOT WELL above");
}
