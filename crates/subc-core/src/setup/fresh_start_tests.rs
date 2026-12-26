use super::*;
use cortexkit_test_support::ScratchDir;
use serde_json::json;
use std::{
    collections::VecDeque,
    os::unix::fs::{symlink, PermissionsExt as _},
};

const STAMP: &str = "20261225-182233";
const NAME: &str = "cortexkit.before-20261225-182233";
const RUNS_AGAIN: &str = "Nothing was changed, and CortexKit runs again.";

/// An installation in a folder of its own, and what is done with its service.
struct Desk {
    root: ScratchDir,
    /// The names of the running programs, one list for each look. The last stays.
    running: VecDeque<Vec<String>>,
    stops: bool,
    starts: bool,
    calls: Vec<&'static str>,
}

impl Programs for Desk {
    fn stop(&mut self) -> Result<(), String> {
        assert!(self.data().join("claustrum/store.db").exists());
        self.calls.push("stop");
        self.stops.then_some(()).ok_or("not stopped".into())
    }

    fn start(&mut self) -> Result<bool, String> {
        assert!(
            self.data().join("claustrum/store.db").exists(),
            "the service starts only when its folder is back"
        );
        self.calls.push("start");
        self.starts.then_some(true).ok_or("not started".into())
    }

    fn running(&mut self) -> Result<Vec<String>, String> {
        self.calls.push("look");
        if self.running.len() > 1 {
            return Ok(self.running.pop_front().unwrap());
        }
        Ok(self.running.front().cloned().unwrap_or_default())
    }
}

impl Desk {
    fn new(name: &str) -> Self {
        let root = ScratchDir::new(name);
        let desk = Self {
            root,
            running: VecDeque::new(),
            stops: true,
            starts: true,
            calls: Vec::new(),
        };
        let data = desk.data();
        for (path, content) in [
            ("cmd/ck", "the installed ck"),
            ("claustrum/store.db", "secrets"),
            ("nats/server.conf", "listen"),
        ] {
            let path = data.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(desk.root.join("config")).unwrap();
        desk
    }

    fn data(&self) -> PathBuf {
        self.root.path().join("cortexkit")
    }

    fn aside(&self) -> PathBuf {
        self.root.path().join(NAME)
    }

    fn settings(&self) -> PathBuf {
        self.root.path().join("config/subc.jsonc")
    }

    fn plan(&self) -> FreshStart {
        FreshStart::with_stamp(self.data(), &self.settings(), STAMP)
            .unwrap()
            .with_account(self.account(), STAMP)
    }

    /// The folder of `ck account`. Only some tests have one.
    fn account(&self) -> PathBuf {
        self.root.path().join("state/cortexkit/account")
    }

    fn sign_in(&self) {
        fs::create_dir_all(self.account()).unwrap();
        fs::write(self.account().join("state.json"), "a key of the old vault").unwrap();
    }

    /// Every file and folder, with what it holds.
    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found = Vec::new();
        let mut folders = vec![self.root.path().to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path.clone());
                }
                let content = fs::read(&path).unwrap_or_default();
                found.push((path, content));
            }
        }
        found.sort();
        found
    }

    /// Runs with this test's `ck`. `setup` stands for the setup that starts then.
    fn run(&mut self, setup: impl FnOnce(&Path) -> io::Error) -> String {
        let ck = self.data().join("cmd/ck");
        self.plan().run_with(&ck, self, setup)
    }
}

fn never(_: &Path) -> io::Error {
    panic!("setup must not start")
}

#[test]
fn the_old_folder_moves_aside_whole_and_setup_starts_in_a_new_one() {
    let mut desk = Desk::new("fresh-start");
    let (data, aside) = (desk.data(), desk.aside());
    assert_eq!(desk.plan().moves_to(), aside);
    let before = desk.files();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

    let sentence = desk.run(|ck| {
        // This is what a setup finds, and what stays if it is killed at once.
        assert_eq!(ck, data.join("cmd/ck"));
        assert_eq!(fs::read_to_string(ck).unwrap(), "the installed ck");
        assert_eq!(mode(ck), 0o755);
        assert_eq!(mode(&data), 0o700);
        assert!(!data.join("claustrum").exists());
        for (path, content) in &before {
            let Ok(inside) = path.strip_prefix(&data) else {
                continue;
            };
            assert_eq!(fs::read(aside.join(inside)).unwrap_or_default(), *content);
        }
        io::Error::other("no setup in this test")
    });
    // Setup didn't start, so everything is as before.
    assert_eq!(
        sentence,
        format!("Setup couldn't start again. {RUNS_AGAIN}")
    );
    assert_eq!(desk.files(), before);
    assert_eq!(desk.calls, ["stop", "look", "start"]);
}

/// Setup is killed right after the folders changed places, and the person runs
/// the install line from the website, which brings a newer `ck`.
#[test]
fn the_install_script_works_in_a_new_folder_that_setup_never_reached() {
    let mut desk = Desk::new("fresh-start-installer");
    let newer = desk.root.path().join("newer-ck");
    fs::write(&newer, "a newer ck").unwrap();
    let data = desk.data();
    let mut placed = None;
    desk.run(|ck| {
        let digest = "ab".repeat(32);
        placed = Some(bootstrap::place(&data, &newer, digest, "9.9.9".into()));
        assert_eq!(fs::read_to_string(ck).unwrap(), "a newer ck");
        io::Error::other("no setup in this test")
    });
    assert_eq!(placed, Some(Ok(())));
}

#[test]
fn a_program_that_still_runs_keeps_the_folder_where_it_is() {
    let mut desk = Desk::new("fresh-start-running");
    desk.running = [vec!["ck".into(), "alfonso-desktop".into()]].into();
    let before = desk.files();
    assert_eq!(
        desk.run(never),
        format!("These programs still run from CortexKit's folder: ck, alfonso-desktop. Close them, then run `ck setup` again. {RUNS_AGAIN}")
    );
    assert_eq!(desk.files(), before);
    assert_eq!(desk.calls.first(), Some(&"stop"));
    assert_eq!(desk.calls.last(), Some(&"start"));

    // One that is just ending gets the time for it.
    let mut desk = Desk::new("fresh-start-ending");
    desk.running = [vec!["ck-bus".into()], Vec::new()].into();
    let sentence = desk.run(|_| io::Error::other("reached"));
    assert!(sentence.starts_with("Setup couldn't"), "{sentence}");
}

#[test]
fn a_folder_that_has_the_name_already_stays_as_it_is() {
    for link in [false, true] {
        let mut desk = Desk::new("fresh-start-taken");
        let other = desk.root.path().join("other");
        if link {
            fs::create_dir(&other).unwrap();
            symlink(&other, desk.aside()).unwrap();
        } else {
            fs::create_dir(desk.aside()).unwrap();
            fs::write(desk.aside().join("kept"), "somebody's").unwrap();
        }
        let before = desk.files();
        let sentence = desk.run(never);
        assert_eq!(
            sentence,
            format!(
                "There is already something at {}. {RUNS_AGAIN}",
                desk.aside().display()
            )
        );
        assert_eq!(desk.files(), before);
    }
}

/// `ck account` names a key that stays behind with the old vault, and then its
/// sign-in stops.
#[test]
fn the_accounts_sign_in_moves_aside_with_the_vault() {
    let mut desk = Desk::new("fresh-start-account");
    assert_eq!(desk.plan().account_moves_to(), None);
    desk.sign_in();
    let (from, plan) = (desk.account(), desk.plan());
    let to = plan.account_moves_to().unwrap().to_owned();
    assert_eq!(to, from.with_file_name("account.before-20261225-182233"));
    let before = desk.files();
    let sentence = desk.run(|_| {
        assert!(!from.exists());
        let kept = fs::read_to_string(to.join("state.json")).unwrap();
        assert_eq!(kept, "a key of the old vault");
        io::Error::other("no setup in this test")
    });
    assert_eq!(
        sentence,
        format!("Setup couldn't start again. {RUNS_AGAIN}")
    );
    assert_eq!(desk.files(), before, "it goes back with the data folder");
}

#[test]
fn an_account_folder_that_can_not_move_stops_the_fresh_start() {
    let mut desk = Desk::new("fresh-start-account-taken");
    desk.sign_in();
    let to = desk.plan().account_moves_to().unwrap().to_owned();
    fs::create_dir(&to).unwrap();
    let before = desk.files();
    assert_eq!(
        desk.run(never),
        format!(
            "There is already something at {}. {RUNS_AGAIN}",
            to.display()
        )
    );
    assert_eq!(desk.files(), before);
    assert_eq!(desk.calls, ["stop", "look", "start"]);

    // It can't go back, for example because another program made a new one.
    fs::remove_dir(&to).unwrap();
    let from = desk.account();
    let sentence = desk.run(|_| {
        fs::create_dir(&from).unwrap();
        io::Error::other("no setup in this test")
    });
    assert_eq!(
        sentence,
        format!(
            "Setup couldn't start again. The folder with your account's sign-in is in {}. CortexKit runs again.",
            to.display()
        )
    );
}

#[test]
fn a_service_that_does_not_stop_or_start_is_named() {
    let mut desk = Desk::new("fresh-start-no-stop");
    desk.stops = false;
    assert_eq!(
        desk.run(never),
        format!("CortexKit couldn't be stopped. `ck stack stop` says why. {RUNS_AGAIN}")
    );
    assert_eq!(desk.calls, ["stop", "start"]);

    let mut desk = Desk::new("fresh-start-no-start");
    desk.starts = false;
    let before = desk.files();
    assert_eq!(
        desk.run(|_| io::Error::other("no setup")),
        "Setup couldn't start again. Your data is where it was, but CortexKit didn't start again. Run `ck stack start`."
    );
    assert_eq!(desk.files(), before);
}

#[test]
fn a_folder_that_can_not_come_back_is_named_and_nothing_starts_over_it() {
    let mut desk = Desk::new("fresh-start-away");
    let (aside, away) = (desk.aside(), desk.root.path().join("away"));
    let sentence = desk.run(|_| {
        fs::rename(&aside, &away).unwrap();
        io::Error::other("no setup")
    });
    assert_eq!(
        sentence,
        format!(
            "Setup couldn't start again. Your data is in {}. Run `ck setup` again.",
            aside.display()
        )
    );
    assert!(!desk.calls.contains(&"start"), "{:?}", desk.calls);
    assert!(
        desk.data().join("cmd/ck").exists(),
        "the new folder keeps the `ck` that the person runs next"
    );
}

#[test]
fn a_linked_folder_is_refused_before_anything_stops() {
    let desk = Desk::new("fresh-start-link");
    assert_eq!(desk.plan().cannot_move(), None);
    let elsewhere = desk.root.path().join("elsewhere");
    fs::rename(desk.data(), &elsewhere).unwrap();
    symlink(&elsewhere, desk.data()).unwrap();
    assert_eq!(
        desk.plan().cannot_move().unwrap(),
        format!(
            "CortexKit's folder {} is a link or a drive of its own, so Setup can't move it. Nothing was changed.",
            desk.data().display()
        )
    );
}

/// The files outside the data folder stay, so the new installation has to know
/// that they are setup's. Otherwise it would refuse the service's start file and
/// leave the message bus alone.
#[test]
fn the_new_record_knows_what_stays_outside_the_folder() {
    let desk = Desk::new("fresh-start-record");
    let data = desk.data();
    let unit = desk.root.path().join("cortexkit-subc.service");
    let digest = digest_file(&data.join("cmd/ck")).unwrap();
    let rows = json!([
        {"kind": "runtime-definition", "path": unit, "definition_semantics": "{}"},
        {"kind": "runtime-registration", "path": unit, "identifier": "cortexkit-subc.service"},
        {"kind": "configuration", "path": desk.settings(), "values": ["modules.aft"]},
        {"kind": "shell-profile-path", "path": "/home/ada/.bashrc"},
        {"kind": "managed-binary", "path": data.join("cmd/ck"), "component": "core",
            "sha256": digest, "archive_sha256": "ab".repeat(32), "version": "0.1.0"},
        {"kind": "managed-binary", "path": data.join("bin/ck-subc"), "sha256": "cd"},
        {"kind": "bus-trust", "path": data.join("nats"), "state": "applied",
            "root_pub": "12".repeat(32), "signer_pub": "34".repeat(32),
            "sysaccount_pub": "56".repeat(32), "activation_pending": false},
        {"kind": "computer-answer", "path": data, "joins_others": true},
        {"kind": "broca-key-intent", "path": desk.settings(), "deployment_key_id": "5"},
        // Of a kind that is kept, but its file moved aside with the folder.
        {"kind": "configuration", "path": data.join("nats/server.conf"), "values": []},
    ]);
    let manifest = json!({"schema_version": 1, "platform": "linux-x64", "mutations": rows});
    fs::write(data.join(MANIFEST), manifest.to_string()).unwrap();
    let broca = desk.root.path().join("config/broca.jsonc");
    fs::write(
        &broca,
        "{\n// my own key\n\"session_storage\": {\"deployment_key_id\": 78}}\n",
    )
    .unwrap();

    let record = |desk: &Desk| -> Vec<Value> {
        let record = desk.plan().record(&data.join("cmd/ck")).unwrap();
        let record: Value = serde_json::from_str(&record.serialized()).unwrap();
        record["mutations"].as_array().unwrap().clone()
    };
    let new = record(&desk);
    let old = rows.as_array().unwrap();
    for kept in &old[..5] {
        assert!(new.contains(kept), "{kept} in {new:?}");
    }
    let pending = json!({"kind": "bus-trust", "path": data.join("nats"), "state": "pending",
        "root_pub": "", "signer_pub": "", "sysaccount_pub": "", "activation_pending": false});
    assert!(new.contains(&pending), "{new:?}");
    let key = json!({"kind": "broca-key-intent", "path": broca, "deployment_key_id": "78"});
    assert!(new.contains(&key), "{new:?}");
    assert_eq!(new.len(), 7, "{new:?}");

    // Another `ck` than the installed one, and a bus that setup didn't make.
    fs::write(data.join("cmd/ck"), "a newer ck").unwrap();
    let manifest = json!({"schema_version": 1, "mutations": [old[4].clone()]});
    fs::write(data.join(MANIFEST), manifest.to_string()).unwrap();
    fs::remove_file(&broca).unwrap();
    let new = record(&desk);
    assert_eq!(new.len(), 1, "{new:?}");
    assert_eq!(new[0]["sha256"], digest_file(&data.join("cmd/ck")).unwrap());
    assert_eq!(new[0]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(new[0].get("archive_sha256"), None);
}
