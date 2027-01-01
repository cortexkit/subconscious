//! `ck upgrade --undo` as real processes, with a stand-in for systemd.

use super::{
    assert_exit, create_private_journal, sha256_hex,
    stack_restart::{output, pid, until, Service},
    text,
};
use rustix::process::{kill_process, kill_process_group, Signal};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Output,
};
use subc_core::window::{
    journal::Record,
    update::{Change, ChangeAction, ChangeState, UpdateMetadata},
};
use tokio::process::Child;

const ID: &str = "20240101-000000-0001";
const BEGAN: u64 = 1_704_067_200_000;

/// A running CortexKit whose last update added one program.
struct Updated {
    service: Service,
    root: PathBuf,
    added: PathBuf,
}

impl Updated {
    async fn new(name: &str) -> Self {
        let service = Service::running(name).await;
        let root = service.fixture.data_home.join("cortexkit");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let added = bin.join("added-companion");
        fs::write(&added, "new companion").unwrap();
        let folder = root.join("windows").join(ID);
        fs::create_dir_all(&folder).unwrap();
        let mut journal = create_private_journal(&folder.join("journal"));
        let begin = Record::Begin {
            version: 1,
            id: ID.into(),
            began_ms: BEGAN,
            unprotected: true,
            note: None,
        };
        writeln!(journal, "{}", serde_json::to_string(&begin).unwrap()).unwrap();
        let mut update = UpdateMetadata::new("Added a companion".into(), None);
        update.finished_ms = Some(BEGAN + 1);
        update.changes.push(Change {
            transaction: None,
            action: ChangeAction::AbsentFile {
                path: added.clone(),
                after_sha256: sha256_hex(b"new companion"),
            },
            state: ChangeState::Done,
        });
        update.write(&folder).unwrap();
        Self {
            service,
            root,
            added,
        }
    }

    fn undo_command(&self, ck: &Path, more: &[&str]) -> tokio::process::Command {
        let mut command = self.service.command(ck);
        command
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .args(["upgrade", "--undo"])
            .args(more);
        command
    }

    fn undo_with(&self, ck: &Path, more: &[&str]) -> Child {
        self.undo_command(ck, more).spawn().unwrap()
    }

    fn undo(&self, more: &[&str]) -> Child {
        self.undo_with(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), more)
    }

    async fn reaches_the_stop(&self) {
        until("the service stops", || self.service.log() == "stop\n").await;
        assert!(!self.service.connection.exists());
        assert!(self.added.exists(), "files are put back after the stop");
    }

    /// The undo ran to its end, whoever watched it.
    async fn is_undone(&self) {
        until("the service starts", || self.service.connection.exists()).await;
        self.service.nothing_is_left().await;
        assert_eq!(self.service.log(), "stop\nstart\n");
        assert!(!self.added.exists());
        let open = output(self.undo(&["--list", "--json"])).await;
        assert_exit(&open, 0);
        assert_eq!(json(&open)["updates"], serde_json::json!([]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_undo_reports_the_stop_before_it_can_finish() {
    let updated = Updated::new("upgrade-undo-terminal").await;
    let go = updated.service.folder.join("go");
    let added = updated.added.clone();
    let command = updated.undo_command(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &[]);
    let screen = super::common::terminal::when_visible(
        &command.into_std(),
        "Stopping CortexKit.",
        move || {
            assert!(added.exists(), "undo hasn't put the earlier files back yet");
            fs::write(go, "").unwrap();
        },
    );
    assert!(screen
        .screen()
        .contents()
        .contains("Undone: \"Added a companion\"."));
    updated.is_undone().await;
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

#[tokio::test]
async fn an_undo_is_finished_after_its_command_was_killed_at_the_stop() {
    let updated = Updated::new("upgrade-undo-killed").await;
    let mut ck = updated.undo(&[]);
    updated.reaches_the_stop().await;
    // A closed terminal takes everything in the command's process group along.
    kill_process_group(pid(&ck), Signal::KILL).unwrap();
    ck.wait().await.unwrap();
    updated.service.let_the_stop_end();
    updated.is_undone().await;
}

#[tokio::test]
async fn ctrl_c_ends_only_the_waiting_for_an_undo() {
    let updated = Updated::new("upgrade-undo-interrupted").await;
    let ck = updated.undo(&[]);
    updated.reaches_the_stop().await;
    kill_process(pid(&ck), Signal::INT).unwrap();
    let output = output(ck).await;
    assert_exit(&output, 130);
    assert_eq!(text(&output.stdout), "");
    let said = text(&output.stderr);
    assert!(
        said.trim()
            .ends_with("The undo goes on. Run ck stack status to see how CortexKit is."),
        "{said}"
    );
    updated.service.let_the_stop_end();
    updated.is_undone().await;
}

#[tokio::test]
async fn an_undo_that_nobody_disturbs_says_how_it_went() {
    let updated = Updated::new("upgrade-undo-text").await;
    updated.service.let_the_stop_end();
    let plain = output(updated.undo(&[])).await;
    assert_exit(&plain, 0);
    let said = text(&plain.stdout);
    assert!(said.starts_with("Undone: \"Added a companion\"."), "{said}");
    // The question stood in the process with the terminal, and only there.
    let asked = text(&plain.stderr);
    assert_eq!(
        asked
            .matches("Undo \"Added a companion\" and restart CortexKit?")
            .count(),
        1,
        "{asked}"
    );
    assert!(!asked.contains("Stopping CortexKit."), "{asked}");
    updated.is_undone().await;

    let updated = Updated::new("upgrade-undo-json").await;
    updated.service.let_the_stop_end();
    let undone = output(updated.undo(&["--json"])).await;
    assert_exit(&undone, 0);
    let answer = json(&undone);
    assert_eq!(answer["schema"], "ck.upgrade.undo/v1");
    assert_eq!(answer["error"], serde_json::Value::Null);
    assert_eq!(answer["updates"][0]["id"], ID);
    assert!(!text(&undone.stderr).contains("Stopping CortexKit."));
    updated.is_undone().await;
}

fn last_app_record(root: &Path, other: bool, damaged: bool) {
    let folder = root.join("updates");
    fs::create_dir_all(&folder).unwrap();
    let mut parts = vec![serde_json::json!({"component": "alfonso-desktop", "version": "0.7.0"})];
    if other {
        parts.push(serde_json::json!({"component": "account", "version": "1.0.0"}));
    }
    let mut lines = vec![
        serde_json::json!({"type": "start", "at_ms": BEGAN + 2}),
        serde_json::json!({"type": "plan", "parts": parts}),
        serde_json::json!({"type": "part", "component": "alfonso-desktop", "state": "done"}),
    ];
    if other {
        lines.push(serde_json::json!({"type": "part", "component": "account", "state": "done"}));
    }
    lines.push(serde_json::json!({"type": "end", "at_ms": BEGAN + 3,
        "upgrade": {"result": "updated", "app": {"state": "placed", "version": "0.7.0"}}}));
    let mut record = String::new();
    for (index, mut line) in lines.into_iter().enumerate() {
        line["schema"] = serde_json::json!("ck.setup.event/v1");
        line["seq"] = serde_json::json!(index + 1);
        record.push_str(&format!("{line}\n"));
    }
    if damaged {
        record.insert_str(0, "not json\n");
    }
    fs::write(folder.join("20240101T000001Z-0001.jsonl"), record).unwrap();
}

async fn last_app_question(name: &str, other: bool, damaged: bool) -> String {
    let updated = Updated::new(name).await;
    last_app_record(&updated.root, other, damaged);
    updated.service.let_the_stop_end();
    let result = output(updated.undo(&[])).await;
    assert_exit(&result, 0);
    updated.is_undone().await;
    text(&result.stderr).to_owned()
}

#[tokio::test]
async fn last_app_alone_precedes_the_older_undo_question() {
    let asked = last_app_question("last-app-alone", false, false).await;
    assert!(asked.contains("Alfonso 0.7.0 stays. This takes back the update before it:\nUndo \"Added a companion\""), "{asked}");
}

#[tokio::test]
async fn last_app_with_another_part_does_not_precede_the_question() {
    let only = last_app_question("last-app-control-mixed", false, false).await;
    assert!(only.contains("Alfonso 0.7.0 stays."), "{only}");
    let mixed = last_app_question("last-app-mixed", true, false).await;
    assert!(!mixed.contains("Alfonso 0.7.0 stays."), "{mixed}");
}

/// The update that is taken back is the newest one, so there is nothing to explain.
#[tokio::test]
async fn last_app_updated_before_the_undone_update_does_not_precede_the_question() {
    let updated = Updated::new("last-app-earlier").await;
    last_app_record(&updated.root, false, false);
    let record = updated.root.join("updates/20240101T000001Z-0001.jsonl");
    let lines = fs::read_to_string(&record).unwrap();
    for (later, earlier) in [(BEGAN + 2, BEGAN - 3), (BEGAN + 3, BEGAN - 2)] {
        assert!(lines.contains(&later.to_string()));
        let text = fs::read_to_string(&record).unwrap();
        fs::write(
            &record,
            text.replace(&later.to_string(), &earlier.to_string()),
        )
        .unwrap();
    }
    updated.service.let_the_stop_end();
    let result = output(updated.undo(&[])).await;
    assert_exit(&result, 0);
    let asked = text(&result.stderr);
    assert!(!asked.contains("Alfonso 0.7.0 stays."), "{asked}");
}

#[tokio::test]
async fn last_app_alone_without_an_older_update_is_explained() {
    let updated = Updated::new("last-app-no-older").await;
    fs::remove_dir_all(updated.root.join("windows").join(ID)).unwrap();
    last_app_record(&updated.root, false, false);
    let answer = output(updated.undo(&[])).await;
    assert_exit(&answer, 2);
    let said = text(&answer.stderr);
    assert!(said.contains("Your last update changed only Alfonso (0.7.0). An undo doesn't change Alfonso.\nNo open update."), "{said}");
    let json_answer = output(updated.undo(&["--json"])).await;
    assert_exit(&json_answer, 2);
    assert_eq!(json(&json_answer)["error"]["message"], "No open update.");
}

#[tokio::test]
async fn last_app_damaged_record_does_not_precede_the_question() {
    let intact = last_app_question("last-app-control-damaged", false, false).await;
    assert!(intact.contains("Alfonso 0.7.0 stays."), "{intact}");
    let damaged = last_app_question("last-app-damaged", false, true).await;
    assert!(!damaged.contains("Alfonso 0.7.0 stays."), "{damaged}");
}

/// The program is gone when the second process should start.
#[tokio::test]
async fn an_undo_whose_second_process_cannot_start_changes_nothing() {
    let updated = Updated::new("upgrade-undo-no-worker").await;
    let service = &updated.service;
    service.let_the_stop_end();
    let ck = service.folder.join("ck");
    // `cp` writes it, not this process: a child of another test could hold the
    // copy open for writing, and Linux then refuses to start it.
    let copied = std::process::Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_ck-under-test"))
        .arg(&ck)
        .status()
        .unwrap();
    assert!(copied.success());
    // The stand-in for systemd takes it away before the question.
    fs::write(service.folder.join("remove"), ck.to_str().unwrap()).unwrap();
    let refused = output(updated.undo_with(&ck, &[])).await;
    assert_exit(&refused, 2);
    assert!(!ck.exists());
    let said = text(&refused.stderr);
    assert!(
        said.contains("Nothing was undone: the undo couldn't start"),
        "{said}"
    );
    assert_eq!(service.log(), "");
    assert!(service.connection.exists() && updated.added.exists());
    service.nothing_is_left().await;
}

/// The person agreed to one undo. Another one needs a question of its own.
#[tokio::test]
async fn the_second_process_undoes_only_what_the_person_agreed_to() {
    let updated = Updated::new("upgrade-undo-other").await;
    updated.service.let_the_stop_end();
    let token = "1f-2a";
    let asked = |update: &str, question: &str| {
        let request = serde_json::json!({
            "asker": {"pid": std::process::id(), "start": null},
            "note": {"update": update, "question": question, "verified": true},
        });
        let file = |state: &str| updated.root.join(format!("upgrade-undo-{token}.{state}"));
        fs::write(file("requested"), request.to_string()).unwrap();
        file("answer")
    };
    for (update, question) in [
        ("20230101-000000-0001", "Undo another update?"),
        (ID, "Undo Added a companion?"),
    ] {
        let answer = asked(update, question);
        assert_exit(&output(updated.undo(&["detached", token])).await, 0);
        let said = fs::read_to_string(&answer).unwrap();
        assert!(said.contains("changed while waiting"), "{said}");
        fs::remove_file(answer).unwrap();
        fs::remove_file(updated.root.join(format!("upgrade-undo-{token}.taken"))).unwrap();
    }
    // Without a request there is nothing to do.
    assert_exit(&output(updated.undo(&["detached", token])).await, 0);
    assert_eq!(updated.service.log(), "");
    assert!(updated.added.exists());
    updated.service.nothing_is_left().await;
}
