#![forbid(unsafe_code)]

//! `ck backup` against a stand-in for Backup and Restore that answers from samples of
//! the real one.

mod common;
#[path = "ck_backup/stand_in.rs"]
mod stand_in;
#[cfg(unix)]
#[path = "ck_backup/terminal.rs"]
mod terminal;

use std::{
    process::Output,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use stand_in::{
    on, overview, sample, Answer, Rig, APP, CAUSES, CHANGED, COPIED, ENABLE, ENABLE_BACK, GONE,
    INVITATION, JOIN, JOIN_BACK, TOO_OFTEN,
};

const ENABLED: &str = "engram.backup_enable";
const JOINED: &str = "engram.backup_join";
const TURN_IT_ON: &str = "To turn it on, run: ck backup on";

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\r', "")
}

#[track_caller]
fn assert_ended(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout:\n{}\nstderr:\n{}",
        text(&output.stdout),
        text(&output.stderr)
    );
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    now.as_millis().try_into().unwrap()
}

/// Every state, as somebody reads it, and whether `ck backup on` is what comes next.
fn states() -> Vec<(&'static str, Value, String)> {
    const OFF: &str = "Backup is off on this computer.\n";
    const THEIRS: &str = "This computer can join them.\nTo join them, run: ck backup on";
    const REMOVED: &str = "This computer was removed from your backups.\n";
    const ANOTHER: &str = "Your account already has backups from another computer. ";
    const SAME: &str = "Another computer is backing up as this one. This happens after moving to a new computer or restoring a copy of the disk.\n";
    const OWN: &str = "This computer can get a backup of its own. The other one keeps what it has.\nTo do that, run: ck backup on";
    const AGAIN: &str = "To try again, run: ck backup on";
    const WAITS: &str = "Backup isn't on yet. It waits for somebody to say yes.\n";
    let mut cleaning = overview(ENABLE, "failed_old_backup_cleanup");
    // 2100-01-01
    cleaning["setup"]["cleanupUntilMs"] = json!(4_102_444_800_000_u64);
    let mut newer = overview(ENABLE, "overview_off");
    newer["setup"]["state"] = json!("needs_moon");
    let mut newer_and_silent = newer.clone();
    newer_and_silent.as_object_mut().unwrap().remove("sentence");

    vec![
        ("off", overview(ENABLE, "overview_off"), format!("{OFF}{TURN_IT_ON}")),
        ("invited", overview(INVITATION, "invited"), format!("{OFF}{TURN_IT_ON}")),
        ("invitation unknown", overview(INVITATION, "unavailable"), format!("{OFF}{TURN_IT_ON}")),
        ("checking", overview(ENABLE, "overview_checking"), format!("{OFF}CortexKit is still finding out whether it can be turned on here. Look again in a minute.")),
        ("not invited", overview(INVITATION, "not_invited"), format!("{OFF}Your account has no cloud backup yet.")),
        ("refused as not invited", overview(INVITATION, "post_not_invited"), format!("{OFF}Your account has no cloud backup yet.")),
        ("needs_account", overview(ENABLE, "needs_account"), format!("{OFF}This computer has to be signed in to your CortexKit account first.\nTo sign in, run: ck account login")),
        ("needs_recovery_key", overview(ENABLE, "needs_recovery_key"), format!("{OFF}You need a recovery key first. Write its 24 words down: without them, nobody can open your backups if you lose all your computers.\nTo make one, run: ck auth recovery-key create")),
        ("needs_credit", overview(ENABLE, "needs_credit"), format!("{OFF}Your CortexKit account needs credit before backup can be turned on.")),
        ("needs_approval", overview(ENABLE, "needs_approval"), format!("{OFF}Your account already has backups from Study computer, since 22 Dec 2026, 09:00. {THEIRS}")),
        ("needs_approval, unknown computer", overview(JOIN, "overview_computers"), format!("{OFF}{ANOTHER}{THEIRS}")),
        ("needs_approval after a no", overview(JOIN, "overview_declined"), format!("{OFF}The answer was no, so nothing was changed.\n{ANOTHER}{THEIRS}")),
        ("removed", overview(JOIN_BACK, "overview_removed_computers"), format!("{REMOVED}{ANOTHER}{THEIRS}")),
        ("keys_lost", overview(JOIN_BACK, "overview_keys_lost"), format!("This computer lost its backup keys.\n{ANOTHER}{THEIRS}")),
        ("keys_lost alone", overview(JOIN_BACK, "overview_keys_lost_alone"), "This computer lost its backup keys. You need your recovery key.\nThis can't be done in the terminal yet. Open Alfonso on this computer or on a device that is connected with it, go to Backup & Restore, and choose \"Use these backups\". You need the 24 words of your recovery key.".into()),
        ("copied", overview(COPIED, "overview_copied"), format!("{SAME}{OWN}")),
        ("copied after a no", overview(COPIED, "overview_copied_declined"), format!("{SAME}The answer was no, so nothing was changed.\n{OWN}")),
        ("waiting here", overview(GONE, "overview_waiting_for_person"), format!("{WAITS}This computer asks whether it's you. Answer the question there, or on your phone. The question stays open until 22 Dec 2026, 09:04.")),
        ("waiting elsewhere", overview(JOIN, "overview_waiting"), format!("{WAITS}Say yes in Alfonso on Home Desk, or on your phone. The question stays open until 22 Sep 2026, 14:13.")),
        ("setting_up", overview(ENABLE, "watch_setting_up"), "Backup is being turned on.".into()),
        ("setting_up, other computer away", overview(JOIN, "overview_setting_up_away"), "Backup is being turned on.\nThe other computer isn't reachable. Turn it on, and this goes on by itself.".into()),
        ("setting_up, asked too often", overview(TOO_OFTEN, "overview_asked_too_often"), "Backup is being turned on.\nThree requests in the last hour weren't allowed, so the other computer takes the next one at 21 Sep 2026, 15:13. This goes on by itself.".into()),
        ("failed, no cloud", overview(ENABLE, "failed_cloud_unavailable"), format!("{OFF}CortexKit's servers don't answer. Try again in a minute.\n{AGAIN}")),
        ("failed, internal", overview(ENABLE, "failed_internal"), format!("{OFF}Backup couldn't be turned on.\n{AGAIN}")),
        ("failed, too old", overview(CAUSES, "setup-update-reply"), format!("{OFF}CortexKit on this computer is too old for this.\nTo update it, run: ck upgrade")),
        ("failed, old backup goes", cleaning, format!("{OFF}Your old backup is still being removed. You can turn on backup again after 1 Jan 2100, 00:00.")),
        ("failed, old backup is gone", overview(ENABLE, "failed_old_backup_cleanup"), format!("{OFF}Your old backup is still being removed. You can turn on backup again after 24 Dec 2026, 08:13.\n{AGAIN}")),
        ("account deleted", overview(GONE, "overview_off"), format!("The backup account of this computer was deleted, and its cloud backups with it. Turn on backup to start again.\n{TURN_IT_ON}")),
        ("account left", overview(CHANGED, "left_in_no_account"), "This computer isn't in the account of its backups any more, so it stopped backing up. The backups made before stay in that account. To back it up again, add it to an account first.\nThis computer has to be signed in to your CortexKit account first.\nTo sign in, run: ck account login".into()),
        ("on, no backup yet", overview(ENABLE, "overview_on"), "Backup is on.\nNo backup has been made yet.\nNext backup: 22 Dec 2026, 09:00".into()),
        ("on", on("overview"), "Backup is on.\nLast backup: 15 Jan 2027, 08:00\nNext backup: 16 Jan 2027, 08:00\nUsed: 12.6 KB of 1 GB (less than 1%)".into()),
        ("on, with a problem", on("overview-not-enough-disk-space"), "Backup is on, but there is a problem:\nNot enough free disk space for the next backup: it needs about 3.4 GB, and 1.2 GB is free.\nLast backup: 15 Jan 2027, 08:00\nUsed: 25 KB of 1 GB (less than 1%)".into()),
        ("on, out of credit", on("overview-out-of-credit"), "Cloud backup is paused: add credit to your CortexKit account. Your backups are deleted on 2030-02-20 unless credit is added.\nLast backup: 15 Jan 2027, 08:00\nUsed: 25 KB of 1 GB (less than 1%)".into()),
        ("paused", on("overview-watch"), "Backups are paused until you resume them.\nLast backup: 15 Jan 2027, 08:00\nUsed: 12.6 KB of 1 GB (less than 1%)\nTo go on, run: ck backup on".into()),
        ("unknown", newer, "Backup is off on this computer.".into()),
        ("unknown without a sentence", newer_and_silent, "Backup is in a state that this ck doesn't know. Run ck upgrade.".into()),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_state_reads_as_one_to_a_few_plain_lines() {
    let rig = Rig::new(json!({})).await;
    for (name, overview, expected) in states() {
        rig.module.show(overview);
        let output = rig.ck(&["backup"]).await;
        assert_ended(&output, 0);
        assert_eq!(text(&output.stdout), format!("{expected}\n"), "{name}");
        assert_eq!(text(&output.stderr), "", "{name}");
    }
    assert_eq!(rig.module.methods(), [""; 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_is_one_object_with_its_own_schema() {
    let rig = Rig::new(on("overview")).await;
    let shown = |output: Output| -> Value {
        assert_ended(&output, 0);
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let json = shown(rig.ck(&["--json", "backup"]).await);
    assert_eq!(
        json,
        json!({
            "schema": "ck.backup/v1",
            "state": "on",
            "setup": "on",
            "text": ["Backup is on.", "Last backup: 15 Jan 2027, 08:00", "Next backup: 16 Jan 2027, 08:00", "Used: 12.6 KB of 1 GB (less than 1%)"],
            "next": null,
            "last_backup_at_ms": 1_800_000_000_000_u64,
            "next_backup_at_ms": 1_800_086_400_000_u64,
            "used_bytes": 12602,
            "limit_bytes": 1_000_000_000,
            "overview": on("overview"),
        })
    );
    for (overview, state, setup, next) in [
        (on("overview-watch"), "paused", "on", json!("ck backup on")),
        (
            overview(ENABLE, "overview_off"),
            "off",
            "off",
            json!("ck backup on"),
        ),
        (
            overview(ENABLE, "overview_checking"),
            "off",
            "off",
            json!(null),
        ),
        (
            overview(ENABLE, "needs_account"),
            "off",
            "needs_account",
            json!("ck account login"),
        ),
        (
            overview(JOIN, "overview_waiting"),
            "waiting_for_person",
            "waiting_for_person",
            json!(null),
        ),
        (
            overview(ENABLE, "watch_setting_up"),
            "setting_up",
            "setting_up",
            json!(null),
        ),
    ] {
        rig.module.show(overview);
        let json = shown(rig.ck(&["backup", "--json"]).await);
        assert_eq!(json["state"], state);
        assert_eq!(json["setup"], setup);
        assert_eq!(json["next"], next);
    }
}

/// The first answer of the module and then, in the watch, backup being on.
fn turns_on(rig: &Rig) {
    for (method, file) in [(ENABLED, ENABLE), (JOINED, JOIN)] {
        let answer = if method == ENABLED {
            "enable_setting_up"
        } else {
            "join_started"
        };
        rig.module.answer(method, [Answer::of(file, answer)]);
        rig.module.then(method, |module| {
            module.show(overview(ENABLE, "watch_setting_up"));
            module.show(on("overview"));
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_calls_only_what_the_state_allows() {
    let rig = Rig::new(json!({})).await;
    turns_on(&rig);
    for (file, name, expected) in [
        (ENABLE, "overview_off", Some(ENABLED)),
        (INVITATION, "invited", Some(ENABLED)),
        (GONE, "overview_off", Some(ENABLED)),
        (ENABLE, "off_declined", Some(ENABLED)),
        (ENABLE, "failed_cloud_unavailable", Some(ENABLED)),
        (ENABLE, "needs_approval", Some(JOINED)),
        (JOIN_BACK, "overview_removed_computers", Some(JOINED)),
        (JOIN_BACK, "overview_keys_lost", Some(JOINED)),
        (COPIED, "overview_copied", Some(JOINED)),
        (INVITATION, "not_invited", None),
        (INVITATION, "post_not_invited", None),
        (ENABLE, "needs_account", None),
        (ENABLE, "needs_recovery_key", None),
        (ENABLE, "needs_credit", None),
        (JOIN_BACK, "overview_keys_lost_alone", None),
    ] {
        rig.module.forget_calls();
        let state = overview(file, name);
        rig.module.show(state);
        let output = rig.ck(&["backup", "on", "--yes"]).await;
        let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
        assert_eq!(
            rig.module.methods(),
            Vec::from_iter(expected),
            "{name}: {stdout}{stderr}"
        );
        if expected.is_some() {
            assert_ended(&output, 0);
            assert!(stdout.contains("\nBackup is on.\n"), "{name}: {stdout}");
        } else {
            // The same words as `ck backup`, on stderr.
            assert_ended(&output, 1);
            let status = rig.ck(&["backup"]).await;
            assert_eq!(stderr, text(&status.stdout), "{name}");
            assert_eq!(stdout, "", "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_waits_while_the_module_finds_out() {
    for (then, expected, code) in [
        (overview(INVITATION, "not_invited"), None, 1),
        (overview(INVITATION, "invited"), Some(ENABLED), 0),
    ] {
        let rig = Rig::new(overview(ENABLE, "overview_checking")).await;
        turns_on(&rig);
        let run = rig.ck(&["backup", "on", "--yes"]);
        let finds_out = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(rig.module.methods(), [""; 0], "asked before it was known");
            rig.module.show(then);
        };
        let (output, ()) = tokio::join!(run, finds_out);
        assert_ended(&output, code);
        assert_eq!(rig.module.methods(), Vec::from_iter(expected));
        assert!(text(&output.stdout).starts_with("Finding out whether"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_says_what_happens_and_sends_the_limit() {
    let rig = Rig::new(overview(ENABLE, "overview_offer")).await;
    turns_on(&rig);
    for (arguments, limit, bytes, price) in [
        (
            &["backup", "on", "--yes"][..],
            "50 GB",
            50_000_000_000_u64,
            "$0.75",
        ),
        (
            &["backup", "on", "--limit", "1", "--yes"],
            "1 GB",
            1_000_000_000,
            "$0.02",
        ),
        (
            &["backup", "on", "--yes", "--limit", "20"],
            "20 GB",
            20_000_000_000,
            "$0.30",
        ),
    ] {
        rig.module.show(overview(ENABLE, "overview_offer"));
        rig.module.forget_calls();
        let output = rig.ck(arguments).await;
        assert_ended(&output, 0);
        assert_eq!(rig.module.calls()[0].1["quotaBytes"], bytes);
        assert_eq!(
            text(&output.stdout),
            format!(
                "This turns on the cloud backup of this computer. The first backup starts at once. It includes your chats, memories and settings, and the projects with an .engram file.\n\
                 Your backups can take up to {limit}. At that limit, new backups stop, and nothing is deleted.\n\
                 Storing a full {limit} costs about {price} a month. Backing up and restoring also use some credit.\n\
                 Turning on backup…\n\
                 Backup is on.\nLast backup: 15 Jan 2027, 08:00\nNext backup: 16 Jan 2027, 08:00\nUsed: 12.6 KB of 1 GB (less than 1%)\n"
            )
        );
    }
    for limit in ["0", "51", "2.5", "many"] {
        rig.module.forget_calls();
        let output = rig.ck(&["backup", "on", "--yes", "--limit", limit]).await;
        assert_ended(&output, 2);
        assert!(text(&output.stderr).contains("from 1 to 50"), "{limit}");
        assert_eq!(rig.module.methods(), [""; 0]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_says_who_gives_the_yes_and_keeps_the_limit() {
    let rig = Rig::new(overview(ENABLE, "needs_approval")).await;
    turns_on(&rig);
    let output = rig.ck(&["backup", "on", "--yes", "--limit", "5"]).await;
    assert_ended(&output, 0);
    let stdout = text(&output.stdout);
    for expected in [
        "Your account already has backups from Study computer, since 22 Dec 2026, 09:00.",
        "It includes your chats, memories and settings, and the projects with an .engram file.",
        "Every computer in your backup can read everything in it. Somebody has to say yes in Alfonso on one of the others or on your phone.",
        "--limit counts only when backup is turned on for the first time.",
    ] {
        assert!(stdout.contains(expected), "{expected}\n{stdout}");
    }
    let params = &rig.module.calls()[0].1;
    assert!(params["quotaBytes"].is_null(), "{params}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_terminal_and_without_yes_nothing_is_changed() {
    let rig = Rig::new(overview(ENABLE, "overview_off")).await;
    turns_on(&rig);
    for state in [
        overview(ENABLE, "overview_off"),
        overview(ENABLE, "needs_approval"),
    ] {
        rig.module.show(state);
        let output = rig.ck(&["backup", "on"]).await;
        assert_ended(&output, 2);
        assert_eq!(
            text(&output.stderr),
            "Nobody can answer here, so nothing was changed. To say yes beforehand, run: ck backup on --yes\n"
        );
        assert_eq!(rig.module.methods(), [""; 0]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_follows_a_request_that_waits_elsewhere_until_the_answer() {
    for (answer, code, last) in [
        (on("overview"), 0, "Backup is on.\n"),
        (
            overview(JOIN, "overview_declined"),
            1,
            "The answer was no, so nothing was changed.\n",
        ),
        (
            overview(JOIN, "overview_timed_out"),
            1,
            "Nobody said yes in time, so nothing was changed.\n",
        ),
    ] {
        let rig = Rig::new(overview(ENABLE, "needs_approval")).await;
        rig.module
            .answer(JOINED, [Answer::of(JOIN, "join_started")]);
        rig.module.then(JOINED, move |module| {
            module.show(overview(JOIN, "overview_setting_up_away"));
            module.show_to_the_next_watch([
                overview(JOIN, "overview_waiting"),
                // The module repeats itself when something else in the overview changes.
                overview(JOIN, "overview_waiting"),
                answer.clone(),
            ]);
        });
        let output = rig.ck(&["backup", "on", "--yes"]).await;
        assert_ended(&output, code);
        let both = text(&output.stdout) + &text(&output.stderr);
        let waits = "Say yes in Alfonso on Home Desk, or on your phone. The question stays open until 22 Sep 2026, 14:13.\n";
        assert_eq!(both.matches(waits).count(), 1, "{both}");
        assert!(
            both.contains("The other computer isn't reachable."),
            "{both}"
        );
        assert!(both.contains(last), "{both}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_joins_a_request_that_is_open_already() {
    let rig = Rig::new(overview(JOIN, "overview_waiting")).await;
    let run = rig.ck(&["backup", "on"]);
    let answers = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        rig.module.show(on("overview"));
    };
    let (output, ()) = tokio::join!(run, answers);
    assert_ended(&output, 0);
    assert_eq!(rig.module.methods(), [""; 0]);
    assert!(text(&output.stdout).contains("Say yes in Alfonso on Home Desk"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_is_shown_as_the_sentence_of_the_module() {
    const NEWEST: &str = "Backup and Restore needs its newest version for this. Run: ck upgrade\n";
    let unknown =
        json!({"code": "unknown_method", "message": "unknown method 'x', expected one of a, b"});
    let only_a_code = json!({"code": "some_code", "message": "some_code"});
    for (state, method, refusal, said) in [
        (
            overview(ENABLE, "overview_off"),
            ENABLED,
            sample(ENABLE, "enable_busy"),
            "Recovery or enrollment is running on this computer.\n",
        ),
        (
            overview(ENABLE, "overview_off"),
            ENABLED,
            sample(ENABLE_BACK, "enable_replacing"),
            "This computer is just getting its place in the backup back.\n",
        ),
        (
            overview(ENABLE, "needs_approval"),
            JOINED,
            sample(JOIN, "join_no_computer_ready"),
            "None of your paired computers is ready to share its backup.\n",
        ),
        (
            overview(ENABLE, "overview_off"),
            ENABLED,
            only_a_code,
            "Backup and Restore refused this and didn't say why.\n",
        ),
        (
            overview(ENABLE, "overview_off"),
            ENABLED,
            sample(ENABLE, "enable_untrusted"),
            NEWEST,
        ),
        (
            overview(ENABLE, "needs_approval"),
            JOINED,
            sample(JOIN, "join_untrusted"),
            NEWEST,
        ),
        (
            overview(ENABLE, "overview_off"),
            ENABLED,
            sample(ENABLE, "enable_module_forbidden"),
            NEWEST,
        ),
        (overview(ENABLE, "overview_off"), ENABLED, unknown, NEWEST),
    ] {
        let rig = Rig::new(state).await;
        rig.module.answer(method, [Answer::Recorded(refusal)]);
        let output = rig.ck(&["backup", "on", "--yes"]).await;
        assert_ended(&output, 1);
        assert_eq!(text(&output.stderr), said);
        assert_eq!(rig.module.methods(), [method], "a refusal isn't repeated");
    }
    // A module that lets `ck` read nothing.
    let rig = Rig::new(json!({})).await;
    let refusal = sample(ENABLE, "enable_module_forbidden");
    rig.module
        .answer("backup.overview", [Answer::Recorded(refusal)]);
    for arguments in [&["backup"][..], &["backup", "off"], &["backup", "now"]] {
        let output = rig.ck(arguments).await;
        assert_ended(&output, 1);
        assert_eq!(text(&output.stderr), NEWEST);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_call_is_repeated_with_the_same_key_and_a_new_try_has_a_new_one() {
    let rig = Rig::new(overview(ENABLE, "overview_off")).await;
    turns_on(&rig);
    let again = Answer::of(ENABLE, "enable_setting_up");
    rig.module.answer(ENABLED, [Answer::Lost, again.clone()]);
    let output = rig.ck(&["backup", "on", "--yes"]).await;
    assert_ended(&output, 0);
    let keys = |calls: Vec<(String, Value)>| -> Vec<String> {
        calls
            .iter()
            .map(|(_, params)| params["requestKey"].as_str().unwrap().to_owned())
            .collect()
    };
    let calls = rig.module.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], calls[1]);
    let first = keys(calls)[0].clone();
    assert!((1..=128).contains(&first.len()));

    rig.module.forget_calls();
    rig.module.answer(ENABLED, [again]);
    rig.module.show(overview(ENABLE, "off_declined"));
    assert_ended(&rig.ck(&["backup", "on", "--yes"]).await, 0);
    let second = keys(rig.module.calls());
    assert_eq!(second.len(), 1);
    assert_ne!(second[0], first);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn off_pauses_and_on_goes_on() {
    let rig = Rig::new(on("overview")).await;
    rig.module
        .answer("backup.pause", [Answer::Lost, Answer::of(APP, "pause")]);
    rig.module
        .then("backup.pause", |module| module.show(on("overview-watch")));
    rig.module
        .answer("backup.resume", [Answer::of(APP, "resume")]);
    rig.module
        .then("backup.resume", |module| module.show(on("overview")));

    let output = rig.ck(&["backup", "off"]).await;
    assert_ended(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "Backup is paused.\nThe backups made so far stay, and nothing is deleted.\nTo go on, run: ck backup on\n"
    );
    let calls = rig.module.calls();
    assert_eq!(rig.module.methods(), ["backup.pause", "backup.pause"]);
    assert_eq!(calls[0], calls[1]);

    let output = rig.ck(&["backup", "off"]).await;
    assert_ended(&output, 0);
    assert!(text(&output.stdout).starts_with("Backup is paused already.\n"));

    // Going on isn't a new agreement, so it asks nothing, also without a terminal.
    rig.module.forget_calls();
    let output = rig.ck(&["backup", "on"]).await;
    assert_ended(&output, 0);
    assert_eq!(rig.module.methods(), ["backup.resume"]);
    assert!(text(&output.stdout).starts_with("Backup goes on.\nLast backup: "));

    rig.module.forget_calls();
    let output = rig.ck(&["backup", "on"]).await;
    assert_ended(&output, 0);
    assert!(text(&output.stdout).starts_with("Backup is on.\n"));
    rig.module.show(overview(ENABLE, "overview_off"));
    let output = rig.ck(&["backup", "off"]).await;
    assert_ended(&output, 0);
    assert_eq!(
        text(&output.stdout),
        "Backup isn't on here, so there is nothing to pause.\n"
    );
    assert_eq!(rig.module.methods(), [""; 0]);
}

fn uploading(done: u64) -> Value {
    let mut overview = on("overview");
    overview["progress"] = json!({
        "phase": "uploading", "startedAt": now_ms(),
        "bytesUploaded": done, "bytesToUpload": 4_000_000,
    });
    overview
}

fn reading() -> Value {
    let mut overview = on("overview");
    overview["progress"] = json!({"phase": "reading", "startedAt": now_ms()});
    overview
}

fn history(outcome: &str, reason: Option<&str>) -> Answer {
    let mut reply = sample(APP, "history");
    let item = &mut reply["result"]["items"][0];
    item["outcome"] = json!(outcome);
    item["startedAt"] = json!(now_ms() + 60_000);
    if let Some(reason) = reason {
        item["reason"] = json!(reason);
    }
    Answer::Recorded(reply)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn now_follows_one_backup_to_its_end() {
    let rig = Rig::new(on("overview")).await;
    let ended = rig.folder().join("ended");
    let published = Answer::Recorded(json!({"result": {"published": true, "detail": "captured"}}));
    let answer = Answer::After(ended.clone(), Box::new(published));
    rig.module.answer("backup.run", [answer]);
    let run = rig.ck(&["backup", "now"]);
    let goes_on = async {
        while rig.module.calls().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for overview in [reading(), uploading(0), uploading(10), uploading(3_000_000)] {
            rig.module.show(overview);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        rig.module.show(on("overview"));
        std::fs::write(&ended, "").unwrap();
    };
    let (output, ()) = tokio::join!(run, goes_on);
    assert_ended(&output, 0);
    assert_eq!(rig.module.calls(), [("backup.run".into(), json!({}))]);
    assert_eq!(
        text(&output.stdout),
        "Starting a backup…\n\
         Reading your data\n\
         Uploading: 0 bytes of 4 MB (0%)\n\
         Uploading: 3 MB of 4 MB (75%)\n\
         The backup is done.\n\
         Last backup: 15 Jan 2027, 08:00\nNext backup: 16 Jan 2027, 08:00\nUsed: 12.6 KB of 1 GB (less than 1%)\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn now_says_why_a_backup_is_not_in_the_cloud() {
    let local = Answer::Recorded(
        json!({"result": {"published": false, "detail": "captured + committed locally"}}),
    );
    let paused = "The upload stopped because you paused backups. It goes on when the pause ends.";
    for (overview, run, history, said) in [
        (
            on("overview"),
            local.clone(),
            Some(history("staged", None)),
            "The backup was made on this computer, but it isn't in the cloud yet.\n".to_owned(),
        ),
        (
            on("overview-watch"),
            local,
            Some(history("staged", Some(paused))),
            format!("{paused}\nTo go on, run: ck backup on\n"),
        ),
        (
            on("overview"),
            Answer::of(APP, "enable-never-funded"),
            None,
            "Your CortexKit account has no credit yet. Add credit to turn on cloud backup.\n"
                .into(),
        ),
        (
            on("overview"),
            Answer::Recorded(json!({"code": "busy", "message": "another operation is running"})),
            None,
            "Another operation is running.\n".into(),
        ),
    ] {
        let rig = Rig::new(overview).await;
        rig.module.answer("backup.run", [run]);
        if let Some(history) = history {
            rig.module.answer("backup.history", [history]);
        }
        let output = rig.ck(&["backup", "now"]).await;
        assert_ended(&output, 1);
        assert_eq!(text(&output.stderr), said);
    }
    // Nothing goes to the cloud from a computer whose backup is off.
    let rig = Rig::new(overview(ENABLE, "overview_off")).await;
    let output = rig.ck(&["backup", "now"]).await;
    assert_ended(&output, 1);
    assert!(text(&output.stderr).contains(TURN_IT_ON));
    assert_eq!(rig.module.methods(), [""; 0]);
}

/// A backup has no request key, so a second call could make a second one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_or_second_backup_is_followed_and_not_started_again() {
    let busy = Answer::Recorded(json!({"code": "busy", "message": "a backup is running"}));
    for run in [Answer::Lost, busy] {
        for (outcome, code) in [("published", 0), ("failed", 1)] {
            let rig = Rig::new(uploading(10)).await;
            rig.module.answer("backup.run", [run.clone()]);
            rig.module.answer(
                "backup.history",
                [history(outcome, Some("The cloud said no."))],
            );
            let command = rig.ck(&["backup", "now"]);
            let goes_on = async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                rig.module.show(on("overview"));
            };
            let (output, ()) = tokio::join!(command, goes_on);
            assert_ended(&output, code);
            assert_eq!(rig.module.methods(), ["backup.run"]);
            if code == 1 {
                assert_eq!(text(&output.stderr), "The cloud said no.\n");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_computer_without_the_module_names_the_way_to_it() {
    let rig = Rig::without_the_module(json!({})).await;
    for arguments in [
        &["backup"][..],
        &["backup", "on", "--yes"],
        &["backup", "off"],
    ] {
        let output = rig.ck(arguments).await;
        assert_ended(&output, 1);
        assert_eq!(
            text(&output.stderr),
            "Backup and Restore isn't installed on this computer. To add it, run: ck setup --choose\n"
        );
    }
}

#[cfg(unix)]
mod on_a_terminal {
    use super::{terminal::Terminal, *};

    async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::task::spawn_blocking(work).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_question_is_answered_before_anything_is_sent() {
        let rig = Rig::new(overview(ENABLE, "overview_off")).await;
        turns_on(&rig);
        for (answer, code, methods, last) in [
            ("n\n", 0, vec![], "Nothing was changed.\n"),
            ("\n", 0, vec![], "Nothing was changed.\n"),
            ("\u{3}", 130, vec![], "Nothing was changed.\n"),
            ("y\n", 0, vec![ENABLED], "Backup is on.\n"),
        ] {
            let mut terminal = Terminal::start(&rig.command(&["backup", "on"]));
            let module = rig.module.clone();
            let (ended, screen) = blocking(move || {
                terminal.expect("At that limit, new backups stop, and nothing is deleted.\nTurn on backup? [y/N] ");
                assert_eq!(module.methods(), [""; 0]);
                terminal.press(answer);
                terminal.end()
            })
            .await;
            assert_eq!(ended, code, "{screen}");
            assert!(screen.contains(last), "{screen}");
            assert_eq!(rig.module.methods(), methods);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctrl_c_while_waiting_leaves_the_request_and_says_so() {
        let rig = Rig::new(overview(ENABLE, "needs_approval")).await;
        rig.module
            .answer(JOINED, [Answer::of(JOIN, "join_started")]);
        rig.module.then(JOINED, |module| {
            module.show(overview(JOIN, "overview_waiting"))
        });
        let mut terminal = Terminal::start(&rig.command(&["backup", "on", "--yes"]));
        let (code, screen) = blocking(move || {
            terminal.expect("press Ctrl-C; the question then stays open.");
            terminal.press("\u{3}");
            terminal.end()
        })
        .await;
        assert_eq!(code, 130, "{screen}");
        assert!(
            screen.ends_with(
                "ck stopped waiting, but the question stays open. Say yes in Alfonso on Home Desk, or on your phone. The question stays open until 22 Sep 2026, 14:13.\nTo see how it goes, run: ck backup\n"
            ),
            "{screen}"
        );
        // It takes nothing back, and doesn't ask a second time.
        assert_eq!(rig.module.methods(), [JOINED]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_progress_of_a_backup_is_one_line_that_is_drawn_over() {
        let rig = Rig::new(uploading(10)).await;
        let ended = rig.folder().join("ended");
        let published = Answer::Recorded(json!({"result": {"published": true}}));
        let answer = Answer::After(ended.clone(), Box::new(published));
        rig.module.answer("backup.run", [answer]);
        let terminal = Terminal::start(&rig.command(&["backup", "now"]));
        let module = rig.module.clone();
        let (code, screen) = blocking(move || {
            terminal.expect("\u{1b}[2KUploading: 10 bytes of 4 MB (0%)");
            module.show(uploading(1_000));
            terminal.expect("\u{1b}[2KUploading: 1 KB of 4 MB (0%)");
            std::fs::write(ended, "").unwrap();
            terminal.end()
        })
        .await;
        assert_eq!(code, 0, "{screen}");
        let drawn = screen.split("Starting a backup…\n").nth(1).unwrap();
        let drawn = drawn.split("The backup is done.").next().unwrap();
        assert!(!drawn.contains('\n'), "{screen:?}");
    }

    /// "Verify it's you" takes the password in this terminal while `ck` follows the
    /// request. What `ck` writes then would land in the middle of it.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_drawn_while_the_question_is_open() {
        use std::os::unix::fs::PermissionsExt as _;

        let rig = Rig::new(overview(ENABLE, "overview_off")).await;
        let folder = rig.folder().to_owned();
        let agent = folder.join("agent");
        // It is ready once it closes the descriptor that it was given.
        std::fs::write(
            &agent,
            format!(
                r#"#!/bin/bash
cd '{}'
trap 'stty echo < /dev/tty; exit' TERM
while [ $# -gt 0 ]; do
  if [ "$1" = --notify-fd ]; then eval "exec $2>&-"; fi
  shift
done
touch ready
while [ ! -e ask ]; do sleep 0.02; done
stty -echo < /dev/tty
printf 'Password:<' > /dev/tty
touch asking
while [ ! -e typed ]; do sleep 0.02; done
printf '>\n' > /dev/tty
stty echo < /dev/tty
touch over
while :; do sleep 0.02; done
"#,
                folder.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let answer = Answer::of(ENABLE, "enable_setting_up");
        rig.module.answer(
            ENABLED,
            [Answer::After(folder.join("asking"), Box::new(answer))],
        );

        let mut command = rig.command(&["backup", "on", "--yes"]);
        command.env("CK_TEST_PKTTYAGENT", &agent);
        let terminal = Terminal::start(&command);
        let module = rig.module.clone();
        let (code, screen) = blocking(move || {
            let wait_for = |file: &str| {
                let end = std::time::Instant::now() + Duration::from_secs(40);
                while !folder.join(file).exists() {
                    assert!(
                        std::time::Instant::now() < end,
                        "no {file}:\n{}",
                        terminal.screen()
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            terminal.expect("Turning on backup…");
            assert!(
                folder.join("ready").exists(),
                "the terminal wasn't ready for the question"
            );
            std::fs::write(folder.join("ask"), "").unwrap();
            wait_for("asking");
            // The module goes on telling how it stands while the question is open.
            module.show(overview(ENABLE, "watch_setting_up"));
            let mut waiting = overview(GONE, "overview_waiting_for_person");
            for at in 0..3 {
                waiting["nextBackupAt"] = json!(at);
                module.show(waiting.clone());
            }
            std::thread::sleep(Duration::from_secs(1));
            std::fs::write(folder.join("typed"), "").unwrap();
            wait_for("over");
            module.show(overview(JOIN, "overview_setting_up_vault_unavailable"));
            module.show(on("overview"));
            terminal.end()
        })
        .await;
        assert_eq!(code, 0, "{screen}");
        let (_, asked) = screen.split_once("Password:<").unwrap();
        let (during, after) = asked.split_once(">\n").unwrap();
        assert_eq!(during, "", "{screen}");
        assert!(after.contains("Backup is on.\n"), "{screen}");
        // `ck` leaves the question to the terminal and doesn't ask for it in words.
        assert!(!screen.contains("asks on its own screen"), "{screen}");
    }
}
