use super::*;

#[path = "choose/daemon.rs"]
mod daemon;
#[path = "choose/live.rs"]
mod live;

fn choose(fixture: &SetupFixture, index: &SignedIndex) -> Command {
    stream_command(fixture, index, &["setup", "--stream", "--choose"])
}

fn bin(fixture: &SetupFixture, program: &str) -> PathBuf {
    fixture.data_home.join("cortexkit/bin").join(program)
}

fn settings(fixture: &SetupFixture) -> PathBuf {
    fixture.config_home.join("cortexkit/subc.jsonc")
}

fn manifest(fixture: &SetupFixture) -> PathBuf {
    fixture.data_home.join("cortexkit/installer-manifest.json")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write_json(path: &Path, document: &Value) {
    fs::write(path, serde_json::to_string_pretty(document).unwrap()).unwrap();
}

fn removable_fixture(sample: &str) -> SetupFixture {
    let fixture = installed(sample);
    let path = manifest(&fixture);
    let mut document = read_json(&path);
    for row in document["mutations"].as_array_mut().unwrap() {
        if matches!(row["component"].as_str(), Some("aft" | "insula")) {
            let bytes = fs::read(row["path"].as_str().unwrap()).unwrap();
            row["sha256"] = json!(sha256_hex(&bytes));
        }
    }
    write_json(&path, &document);
    fixture
}

fn dependency_index() -> SignedIndex {
    serve_signed_index(|base| {
        let (mut index, blobs) = setup_index(base, None);
        // These runs only inspect the checklist; neither archive is downloaded.
        let asset = fixture_asset(format!("{base}/unused.zip"), "00".repeat(32), 100, None);
        index["components"]["entorhinal"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [("ck-entorhinal", asset.clone())],
        );
        index["components"]["plexus"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            ["ck-plexus", "ck-plexus-admin", "ck-plexus-catalog"].map(|name| (name, asset.clone())),
        );
        (index, blobs)
    })
}

fn magic_context_index() -> SignedIndex {
    let archive = stored_zip(&[("ck-mc", b"#!/bin/sh\necho 'ck-mc-alpha.22464bf2'\n")]);
    serve_signed_index(|base| setup_index(base, Some(&archive)))
}

fn rows(question: &Value) -> &[Value] {
    question["choices"].as_array().unwrap()
}

fn row_index(question: &Value, component: &str) -> usize {
    rows(question)
        .iter()
        .position(|row| row["component"] == component)
        .unwrap_or_else(|| panic!("{component} is missing from {question}"))
}

fn chosen(question: &Value, add: &[&str], remove: &[&str]) -> Vec<usize> {
    let added = add.iter().map(|name| row_index(question, name));
    let removed: Vec<_> = remove
        .iter()
        .map(|name| row_index(question, name))
        .collect();
    rows(question)
        .iter()
        .enumerate()
        .filter_map(|(i, row)| (row["installed"] == true && !removed.contains(&i)).then_some(i))
        .chain(added)
        .collect()
}

fn answer(run: &mut SetupRun, question: &Value, choices: Option<Vec<usize>>) {
    run.send(json!({"type":"answer", "id":question["id"], "choices":choices}));
}

fn finish(run: SetupRun, code: i32, sample: &str) -> Vec<Value> {
    run.finish(code, Some(sample))
}

fn finish_unchanged(run: SetupRun, sample: &str) {
    let events = finish(run, 0, sample);
    assert_eq!(events[events.len() - 2]["type"], "nothing_changed");
    assert!(events.iter().all(|event| event["type"] != "plan"
        && (event["type"] != "question" || event["kind"] == "components")));
}

#[test]
fn leave_and_unchanged() {
    let fixture = installed("choose-no-changes");
    let index = magic_context_index();
    for sample in [
        "choose-leave",
        "choose-leave-choice-null",
        "choose-unchanged",
    ] {
        let mut run = SetupRun::new(&mut choose(&fixture, &index));
        let question = run.question("components");
        match sample {
            "choose-leave" => answer(&mut run, &question, None),
            "choose-leave-choice-null" => run.answer(&question, None),
            _ => answer(&mut run, &question, Some(chosen(&question, &[], &[]))),
        }
        finish_unchanged(run, sample);
    }
}

#[test]
fn bad_answer_keeps_the_question_open() {
    let fixture = installed("choose-bad-answer");
    let index = magic_context_index();
    let mut run = SetupRun::new(&mut choose(&fixture, &index));
    let question = run.question("components");
    run.answer(&question, Some(0));
    assert_eq!(run.next()["code"], "bad_command");
    answer(&mut run, &question, Some(chosen(&question, &[], &[])));
    assert_eq!(run.next()["type"], "nothing_changed");
    finish_unchanged(run, "choose-bad-answer");
}

#[test]
fn refused_choice_asks_again_with_a_new_id() {
    let fixture = installed("choose-refused");
    let index = dependency_index();
    let mut run = SetupRun::new(&mut choose(&fixture, &index));
    let question = run.question("components");
    answer(
        &mut run,
        &question,
        Some(chosen(&question, &["plexus"], &[])),
    );
    let error = run.next();
    assert_eq!(error["code"], "choice_refused");
    assert_eq!(error["retry"], false);
    let retry = run.question("components");
    assert_ne!(retry["id"], question["id"]);
    assert_eq!(retry["choices"], question["choices"]);
    answer(&mut run, &retry, None);
    finish_unchanged(run, "choose-refused");
}

#[test]
fn offered_missing_need_starts_ticked() {
    let fixture = installed("choose-needs-missing");
    let index = dependency_index();
    let path = manifest(&fixture);
    let mut inventory = read_json(&path);
    for program in ["ck-plexus", "ck-plexus-admin"] {
        let binary = bin(&fixture, program);
        write_executable(&binary, "#!/bin/sh\necho 'plexus 0.1.0'\n");
        inventory["mutations"].as_array_mut().unwrap().push(json!({
            "kind":"managed-binary", "path":binary, "component":"plexus",
        }));
    }
    write_json(&path, &inventory);
    let path = settings(&fixture);
    let mut config = read_json(&path);
    config["modules"]["plexus"] = json!({
        "program":bin(&fixture, "ck-plexus"), "reserved":true, "registration_channel":true,
    });
    write_json(&path, &config);

    let mut command = choose(&fixture, &index);
    command.env("CK_TEST_SETUP_MODULES", "aft,claustrum,insula,plexus");
    let mut run = SetupRun::new(&mut command);
    let question = run.question("components");
    let plexus = &rows(&question)[row_index(&question, "plexus")];
    let need = row_index(&question, "entorhinal");
    assert_eq!(plexus["installed"], true);
    assert!(plexus["requires"]
        .as_array()
        .unwrap()
        .contains(&json!(need)));
    assert_eq!(rows(&question)[need]["installed"], false);
    assert_eq!(rows(&question)[need]["ticked"], true);
    answer(&mut run, &question, None);
    finish_unchanged(run, "choose-needs-missing");
}

#[test]
fn preflight_refusals() {
    let fresh = SetupFixture::fresh("choose-not-installed");
    let pending = installed("choose-needs-repair");
    let path = manifest(&pending);
    let mut document = read_json(&path);
    document["mutations"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["kind"] != "bus-trust");
    write_json(&path, &document);
    let path = settings(&pending);
    let mut config = read_json(&path);
    // The stock NATS entry still needs migration even though Core's binaries are placed.
    config["modules"]["nats-server"] = json!({
        "program":bin(&pending, "nats-server"), "protocol":"none",
        "args":["-c", pending.data_home.join("cortexkit/nats/server.conf")],
    });
    write_json(&path, &config);

    let index = magic_context_index();
    for (fixture, sample, code) in [
        (&fresh, "choose-not-installed", "not_installed"),
        (&pending, "choose-needs-repair", "needs_repair"),
    ] {
        let mut run = SetupRun::new(&mut choose(fixture, &index));
        let start = run.next();
        assert_eq!(start["version"], Value::Null);
        let error = run.next();
        assert_eq!(error["code"], code);
        assert_eq!(error["retry"], false);
        assert_eq!(finish(run, 1, sample).len(), 3);
    }
}

fn plan_changes(plan: &Value) -> Vec<(&str, &str)> {
    plan["parts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| {
            let action = row["action"].as_str().unwrap();
            matches!(action, "install" | "remove" | "update")
                .then(|| (row["component"].as_str().unwrap(), action))
        })
        .collect()
}

fn confirm(run: &mut SetupRun, removing: bool) -> Value {
    let question = run.question("confirm_plan");
    assert_eq!(question["title"], "Change modules?");
    assert_eq!(question["choices"][0]["label"], "Apply");
    assert_eq!(
        question["choices"][0]["tone"],
        json!(removing.then_some("danger"))
    );
    run.answer(&question, Some(0));
    question
}

fn part_done(events: &[Value], component: &str) -> bool {
    events.iter().any(|event| {
        event["type"] == "part" && event["component"] == component && event["state"] == "done"
    })
}

fn assert_kept_data(events: &[Value], name: &str) {
    let note = format!(
        "Data and settings for {name} stay on this computer; adding it back picks them up."
    );
    assert!(events
        .iter()
        .any(|event| event["type"] == "summary_note" && event["text"] == note));
}

#[test]
fn adds_one_part() {
    let fixture = installed("choose-add");
    let index = magic_context_index();
    let mut run = SetupRun::new(&mut choose(&fixture, &index));
    let question = run.question("components");
    answer(&mut run, &question, Some(chosen(&question, &["mc"], &[])));
    assert_eq!(plan_changes(&run.event("plan")), [("mc", "install")]);
    confirm(&mut run, false);
    let events = finish(run, 0, "choose-add");
    assert!(part_done(&events, "mc"));
    assert!(bin(&fixture, "ck-mc").is_file());
}

#[test]
fn motor_is_offered_unticked_and_marked_optional_in_the_chosen_plan() {
    let fixture = installed("choose-motor");
    let index = serve_signed_index(|base| {
        let (mut index, blobs) = setup_index(base, None);
        let asset = fixture_asset(format!("{base}/motor.zip"), "00".repeat(32), 100, None);
        index["components"]["motor"] = index_component(
            "v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [("ck-motor", asset)],
        );
        (index, blobs)
    });
    let mut run = SetupRun::new(&mut choose(&fixture, &index));
    let question = run.question("components");
    let row = &rows(&question)[row_index(&question, "motor")];
    assert_eq!(row["label"], "Remote Builds (motor)");
    assert_eq!(row["ticked"], false);
    assert_eq!(row["locked"], false);
    assert_eq!(
        row["detail"],
        json!([
        "Runs builds and tests on CortexKit's build servers. Your account needs access to them."
    ])
    );
    assert_eq!(
        row["requires"],
        json!([
            row_index(&question, "core"),
            row_index(&question, "account")
        ])
    );
    answer(
        &mut run,
        &question,
        Some(chosen(&question, &["motor"], &[])),
    );
    let plan = run.event("plan");
    assert_eq!(plan_changes(&plan), [("motor", "install")]);
    assert_eq!(
        plan["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["component"] == "motor")
            .unwrap()["optional"],
        true
    );
    let question = run.question("confirm_plan");
    run.answer(&question, None);
    finish(run, 0, "choose-motor-declined");
    assert!(!bin(&fixture, "ck-motor").exists());
}

#[test]
fn chat_bots_is_offered_unticked_only_when_listed() {
    let fixture = installed("choose-chat-bots");
    for offered in [false, true] {
        let index = serve_signed_index(|base| {
            let (mut index, blobs) = setup_index(base, None);
            let target = host_target();
            let asset = fixture_asset(format!("{base}/unused.zip"), "00".repeat(32), 100, None);
            index["components"]["prefrontal"] = index_component(
                "v0.1.0",
                Some("0.1.0"),
                &target,
                [("ck-prefrontal", asset.clone())],
            );
            if offered {
                index["components"]["wernicke"] =
                    index_component("v0.1.0", Some("0.1.0"), &target, [("ck-wernicke", asset)]);
            }
            (index, blobs)
        });
        let mut run = SetupRun::new(&mut choose(&fixture, &index));
        let question = run.question("components");
        let row = rows(&question)
            .iter()
            .find(|row| row["component"] == "wernicke");
        if !offered {
            assert!(row.is_none(), "{question}");
            answer(&mut run, &question, None);
            run.finish(0, None);
            continue;
        }

        let row = row.expect("Chat Bots is in the signed list");
        assert_eq!(row["label"], "Chat Bots (wernicke)");
        assert_eq!(row["ticked"], false);
        assert_eq!(row["locked"], false);
        assert_eq!(row["installed"], false);
        assert_eq!(
            row["detail"],
            json!(["Lets your Fonsos answer in Slack, Discord and Telegram."])
        );
        let requires = row["requires"].as_array().unwrap();
        assert_eq!(requires.len(), 2);
        for need in ["claustrum", "prefrontal"] {
            assert!(requires.contains(&json!(row_index(&question, need))));
        }
        answer(
            &mut run,
            &question,
            Some(chosen(&question, &["wernicke"], &[])),
        );
        assert_eq!(run.next()["code"], "choice_refused");
        let retry = run.question("components");
        answer(&mut run, &retry, None);
        finish_unchanged(run, "choose-chat-bots-needs");
    }
}

#[cfg(unix)]
const CHAT_BOTS_READY: &str =
    "Chat Bots is ready. To connect a bot, open a Fonso's details in Alfonso and choose Bot links.";

#[cfg(unix)]
fn chat_bots_index(fixture: &SetupFixture) -> SignedIndex {
    serve_signed_index(|base| {
        let (mut index, mut archives) = setup_index(base, None);
        for (id, program) in [("prefrontal", "ck-prefrontal"), ("wernicke", "ck-wernicke")] {
            let archive = fixture_archive(
                fixture._root.path(),
                program,
                &format!("{program} 0.1.0"),
                0,
            );
            let path = format!("/{program}.zip");
            let asset = fixture_asset(
                format!("{base}{path}"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some("0.1.0"),
            );
            index["components"][id] =
                index_component("v0.1.0", Some("0.1.0"), &host_target(), [(program, asset)]);
            archives.insert(path, archive);
        }
        (index, archives)
    })
}

#[cfg(unix)]
#[test]
fn setup_wernicke_installs_chat_bots_and_its_missing_requirement() {
    let fixture = SetupFixture::installed("setup-chat-bots");
    let index = chat_bots_index(&fixture);
    let output = fixture
        .command(&index, &["setup", "wernicke"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(text(&output.stdout).matches(CHAT_BOTS_READY).count(), 1);
    let program = bin(&fixture, "ck-wernicke");
    assert_eq!(
        fs::read(&program).unwrap(),
        b"#!/bin/sh\necho 'ck-wernicke 0.1.0'\n"
    );
    assert!(
        bin(&fixture, "ck-prefrontal").is_file(),
        "{}",
        text(&output.stdout)
    );
    let (_, config) = subc_jsonc::read_document(&settings(&fixture)).unwrap();
    assert_eq!(
        config["modules"]["wernicke"],
        json!({"program": program, "reserved": true, "registration_channel": true})
    );
    assert!(!fixture
        .config_home
        .join("cortexkit/wernicke.jsonc")
        .exists());

    let output = fixture
        .command(&index, &["setup", "wernicke"])
        .env(
            "CK_TEST_SETUP_MODULES",
            "aft,claustrum,insula,prefrontal,wernicke",
        )
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(!text(&output.stdout).contains(CHAT_BOTS_READY));
}

#[cfg(unix)]
#[test]
fn a_first_bare_setup_plans_the_needs_of_chat_bots_but_not_chat_bots() {
    let fixture = SetupFixture::fresh("setup-without-chat-bots");
    let index = chat_bots_index(&fixture);
    let plan = |args: &[&str]| {
        let output = fixture.command(&index, args).output().unwrap();
        assert_exit(&output, 0);
        text(&output.stdout)
    };
    let bare = plan(&["setup", "--dry-run", "--verbose"]);
    assert!(bare.contains("Agent Coordination"), "{bare}");
    assert!(!bare.contains("ck-wernicke"), "{bare}");
    let asked = plan(&["setup", "wernicke", "--dry-run", "--verbose"]);
    assert!(asked.contains("ck-wernicke"), "{asked}");
}

#[cfg(unix)]
#[test]
fn setup_stream_only_announces_chat_bots_when_new_and_running() {
    for running in [true, false] {
        let fixture = installed("choose-chat-bots-ready");
        let index = chat_bots_index(&fixture);
        let mut command = choose(&fixture, &index);
        if !running {
            command.env("CK_TEST_SETUP_DOWN_PART", "wernicke");
        }
        let mut run = SetupRun::new(&mut command);
        let question = run.question("components");
        answer(
            &mut run,
            &question,
            Some(chosen(&question, &["prefrontal", "wernicke"], &[])),
        );
        assert_eq!(
            plan_changes(&run.event("plan")),
            [("prefrontal", "install"), ("wernicke", "install")]
        );
        confirm(&mut run, false);
        let events = run.finish(0, None);
        let note = events.iter().find(|event| event["text"] == CHAT_BOTS_READY);
        assert!(part_done(&events, "wernicke"), "{events:?}");
        assert_eq!(
            events.iter().any(|event| event["type"] == "part"
                && event["component"] == "wernicke"
                && event["running"] == false),
            !running,
            "{events:?}"
        );
        if running {
            let note = note.expect("a newly installed, running module gets a closing note");
            assert_eq!(note["type"], "summary_note");
            assert_eq!(note["kind"], "text");
            assert_eq!(
                events[note["seq"].as_u64().unwrap() as usize]["type"],
                "summary"
            );

            let mut run = SetupRun::new(&mut choose(&fixture, &index));
            let question = run.question("components");
            assert_eq!(
                rows(&question)[row_index(&question, "wernicke")]["installed"],
                true
            );
            answer(&mut run, &question, Some(chosen(&question, &[], &[])));
            let events = run.finish(0, None);
            assert!(events
                .iter()
                .any(|event| event["type"] == "nothing_changed"));
            assert!(!events.iter().any(|event| event["text"] == CHAT_BOTS_READY));
        } else {
            assert!(note.is_none(), "{events:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removes_one_part_or_every_unlocked_part() {
    let index = magic_context_index();
    for (sample, remove) in [
        ("choose-remove", &["aft"][..]),
        ("choose-remove-all", &["aft", "insula"][..]),
    ] {
        let fixture = removable_fixture(sample);
        let daemon = daemon::Daemon::start(None).await;
        let mut run = SetupRun::new(
            choose(&fixture, &index)
                .env("SUBC_CONNECTION_FILE", &daemon.connection)
                .env_remove("CK_TEST_SERVICE_WAIT_MS"),
        );
        let question = run.question("components");
        let chosen = chosen(&question, &[], remove);
        if sample == "choose-remove-all" {
            assert!(chosen.iter().all(|&i| rows(&question)[i]["locked"] == true));
        }
        answer(&mut run, &question, Some(chosen));
        let plan = run.event("plan");
        assert_eq!(plan["parts"].as_array().unwrap().len(), remove.len());
        let expected = remove
            .iter()
            .map(|&name| (name, "remove"))
            .collect::<Vec<_>>();
        assert_eq!(plan_changes(&plan), expected);

        let mut body = Vec::new();
        for component in remove {
            let label = &rows(&question)[row_index(&question, component)]["label"];
            body.push(format!("Remove {}.", label.as_str().unwrap()));
        }
        body.push("Data and settings of removed parts stay on this computer.".into());
        assert_eq!(confirm(&mut run, true)["body"], json!(body));

        let events = finish(run, 0, sample);
        for component in remove {
            assert!(part_done(&events, component));
            assert!(!daemon.enabled(component));
            assert!(!bin(&fixture, &format!("ck-{component}")).exists());
            let label = &rows(&question)[row_index(&question, component)]["label"];
            assert_kept_data(&events, label.as_str().unwrap());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adds_and_removes_in_one_plan() {
    let fixture = removable_fixture("choose-mixed");
    let daemon = daemon::Daemon::start(None).await;
    let index = magic_context_index();
    let mut run = SetupRun::new(
        choose(&fixture, &index)
            .env("SUBC_CONNECTION_FILE", &daemon.connection)
            .env_remove("CK_TEST_SERVICE_WAIT_MS"),
    );
    let question = run.question("components");
    answer(
        &mut run,
        &question,
        Some(chosen(&question, &["mc"], &["aft"])),
    );
    let plan = run.event("plan");
    let mut changes = plan_changes(&plan);
    changes.sort_unstable();
    assert_eq!(changes, [("aft", "remove"), ("mc", "install")]);
    confirm(&mut run, true);
    let events = finish(run, 0, "choose-mixed");
    assert!(part_done(&events, "aft") && part_done(&events, "mc"));
    assert!(!bin(&fixture, "ck-aft").exists());
    assert!(bin(&fixture, "ck-mc").is_file());
}

fn finish_stopped(run: SetupRun, sample: &str) -> Vec<Value> {
    let events = finish(run, 130, sample);
    assert_eq!(events[events.len() - 2]["type"], "stopping");
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stops_during_remove_and_restores_the_first_removal() {
    use tokio::sync::oneshot;

    let fixture = removable_fixture("choose-stop-during-remove");
    let before_settings = fs::read(settings(&fixture)).unwrap();
    let before_manifest = fs::read(manifest(&fixture)).unwrap();
    let before_binaries = ["aft", "insula"].map(|module| {
        let path = bin(&fixture, &format!("ck-{module}"));
        let bytes = fs::read(&path).unwrap();
        (module, path, bytes)
    });
    let index = magic_context_index();
    let (reached, stopping_second) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let daemon = daemon::Daemon::start(Some(daemon::RemovalPause {
        module: "insula",
        reached,
        resume,
    }))
    .await;
    let mut run = SetupRun::new(
        choose(&fixture, &index)
            .env("SUBC_CONNECTION_FILE", &daemon.connection)
            .env_remove("CK_TEST_SERVICE_WAIT_MS"),
    );
    let question = run.question("components");
    answer(
        &mut run,
        &question,
        Some(chosen(&question, &[], &["aft", "insula"])),
    );
    confirm(&mut run, true);
    tokio::time::timeout(TIMEOUT, stopping_second)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !bin(&fixture, "ck-aft").exists(),
        "first removal has changed the files"
    );
    assert_ne!(fs::read(settings(&fixture)).unwrap(), before_settings);
    run.send(json!({"type":"stop"}));
    run.event("stopping");
    release.send(()).unwrap();
    let events = finish_stopped(run, "choose-stop-during-remove");
    assert!(!part_done(&events, "aft"));
    assert_eq!(fs::read(settings(&fixture)).unwrap(), before_settings);
    assert_eq!(fs::read(manifest(&fixture)).unwrap(), before_manifest);
    for (module, path, bytes) in before_binaries {
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(daemon.enabled(module));
    }
}

fn held_probe_index() -> SignedIndex {
    serve_signed_index(|base| {
        let (mut index, mut assets) = setup_index(base, None);
        let probe = b"#!/bin/sh\nif [ \"$1\" = --check-backend ]; then\n\
                      touch \"$CK_CHOOSE_PROBE_READY\"\n\
                      while [ ! -e \"$CK_CHOOSE_PROBE_RELEASE\" ]; do sleep 0.02; done\n\
                      exit 0\nfi\necho 'ck-synapse 0.1.0'\n";
        index["components"]["synapse"] = index_component(
            "synapse-v0.1.0",
            Some("0.1.0"),
            &host_target(),
            [
                ("ck-synapse", &probe[..]),
                ("ck-synapse-worker-llama", &b"#!/bin/sh\nexit 0\n"[..]),
                ("ck-synapse-worker-cuda", &b"#!/bin/sh\nexit 0\n"[..]),
                ("ck-synapse-worker-vulkan", &b"#!/bin/sh\nexit 0\n"[..]),
            ]
            .map(|(name, script)| {
                let path = format!("/{name}.zip");
                let archive = stored_zip(&[(name, script)]);
                let asset = fixture_asset(
                    format!("{base}{path}"),
                    sha256_hex(&archive),
                    archive.len() as u64,
                    Some("0.1.0"),
                );
                assets.insert(path, archive);
                (name, asset)
            }),
        );
        (index, assets)
    })
}

// Let the child probe finish even if an assertion fails while it is held.
struct ReleaseProbe(PathBuf);

impl Drop for ReleaseProbe {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, b"");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stops_during_add_and_keeps_the_committed_removal() {
    let fixture = removable_fixture("choose-stop-during-add");
    let daemon = daemon::Daemon::start(None).await;
    let index = held_probe_index();
    let ready = fixture._root.path().join("probe-ready");
    let mut run = SetupRun::new(
        choose(&fixture, &index)
            .env("SUBC_CONNECTION_FILE", &daemon.connection)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .env("CK_CHOOSE_PROBE_READY", &ready)
            .env(
                "CK_CHOOSE_PROBE_RELEASE",
                fixture._root.path().join("probe-release"),
            ),
    );
    let release = ReleaseProbe(fixture._root.path().join("probe-release"));
    let question = run.question("components");
    answer(
        &mut run,
        &question,
        Some(chosen(&question, &["synapse"], &["aft"])),
    );
    confirm(&mut run, true);
    // The backend probe runs inside the install transaction, after binary staging.
    tokio::time::timeout(TIMEOUT, async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("staged Synapse reaches its backend probe");
    assert!(!bin(&fixture, "ck-aft").exists());
    assert!(bin(&fixture, "ck-synapse").is_file());
    run.send(json!({"type":"stop"}));
    run.event("stopping");
    drop(release);
    let events = finish_stopped(run, "choose-stop-during-add");
    assert!(part_done(&events, "aft"));
    assert!(!part_done(&events, "synapse"));
    assert!(!bin(&fixture, "ck-aft").exists());
    assert!(!bin(&fixture, "ck-synapse").exists());
    assert!(!bin(&fixture, "ck-synapse-worker-llama").exists());
    assert!(!bin(&fixture, "ck-synapse-worker-cuda").exists());
    assert!(!bin(&fixture, "ck-synapse-worker-vulkan").exists());
    assert!(!daemon.enabled("aft"));
}
