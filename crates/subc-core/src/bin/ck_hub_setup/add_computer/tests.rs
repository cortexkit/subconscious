#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

use ck_ui::setup::PageAnswer;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::*;

const SAMPLES: &str = include_str!("../../../../tests/fixtures/add-computer-lines-v1/samples.json");
const EARLIER_YES: &str =
    include_str!("../../../../tests/fixtures/add-computer-lines-v1/earlier-work-yes.jsonl");
const EARLIER_NO: &str =
    include_str!("../../../../tests/fixtures/add-computer-lines-v1/earlier-work-no.jsonl");
const NEW: &str = "account login --pair --json --new";
const SIGN_IN: &str = "account login --pair --json --sign-in";
const ACCEPT: &str = "account devices accept --json";
const LEAVE: &str = "account devices leave --json";

fn sample(name: &str) -> Vec<Value> {
    let samples: Value = serde_json::from_str(SAMPLES).unwrap();
    samples[name].as_array().expect(name).clone()
}

/// Stands in for `ck`. Each call says the next prepared run, a line at a time: it
/// waits until setup has drawn what a line changes. The same line once more changes
/// nothing, so the one after it waits for nothing new. Then it stays until its input
/// closes, or ends if the run is over.
const STAND_IN: &str = r#"#!/bin/sh
dir=${0%/*}
echo "$*" >> "$dir/calls"
n=$(($(cat "$dir/count") + 1))
echo $n > "$dir/count"
# Setup first draws that it has started this.
sleep 0.2
while IFS= read -r line || [ -n "$line" ]; do
  while [ "$(cat "$dir/drawn")" = "$before" ]; do sleep 0.01; done
  [ "$line" = "$last" ] || before=$(cat "$dir/drawn")
  last=$line
  printf '%s\n' "$line"
  # These change nothing on the page.
  case "$line" in
    *'"accepted"}'* | *'"for":"sign_in"'* | *'"for":"approval"'*) before= ;;
    *'"for":"earlier_work"'*) [ -f "$dir/hold-earlier-work" ] || before= ;;
  esac
done < "$dir/run-$n"
if [ -f "$dir/stays-$n" ]; then
  cat > /dev/null
  echo "ended $n" >> "$dir/calls"
fi
"#;

struct StandIn(TempDir);

impl StandIn {
    fn new(runs: &[Vec<Value>]) -> Self {
        let lines: Vec<String> = runs
            .iter()
            .map(|run| run.iter().map(|line| format!("{line}\n")).collect())
            .collect();
        Self::saying(&lines)
    }

    /// A run without an end stays.
    fn saying(runs: &[String]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (index, run) in runs.iter().enumerate() {
            fs::write(dir.path().join(format!("run-{}", index + 1)), run).unwrap();
            let last = run.lines().last().unwrap_or_default();
            if !last.contains(r#""event":"done""#) && !last.contains(r#""event":"refused""#) {
                fs::write(dir.path().join(format!("stays-{}", index + 1)), "").unwrap();
            }
        }
        fs::write(dir.path().join("count"), "0").unwrap();
        fs::write(dir.path().join("drawn"), "0").unwrap();
        fs::write(dir.path().join("calls"), "").unwrap();
        let program = dir.path().join("ck");
        fs::write(&program, STAND_IN).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }

    fn ends_at_once(self, run: usize) -> Self {
        fs::remove_file(self.path(&format!("stays-{run}"))).unwrap();
        self
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn caller(&self) -> Caller {
        Caller::new(&self.path("ck"), None)
    }

    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.path("calls")).unwrap();
        calls.lines().map(str::to_owned).collect()
    }
}

/// Keeps the pages and gives each prepared answer on the first page that has the
/// choice.
struct Pages<'a> {
    stand_in: &'a StandIn,
    pages: Vec<Page>,
    answers: Vec<Option<&'static str>>,
    closed: bool,
    /// How often something changed on the terminal.
    changes: usize,
    /// What was said when the terminal was left to a question, and after how many pages.
    lent: Vec<(String, usize)>,
    is_lent: bool,
}

impl<'a> Pages<'a> {
    fn new(stand_in: &'a StandIn, answers: &[Option<&'static str>]) -> Self {
        Self {
            stand_in,
            pages: Vec::new(),
            answers: answers.to_vec(),
            closed: false,
            changes: 0,
            lent: Vec::new(),
            is_lent: false,
        }
    }

    fn changed(&mut self) {
        self.changes += 1;
        // Written in one step, so that the stand-in never reads half of it.
        let next = self.stand_in.path("drawn-next");
        fs::write(&next, self.changes.to_string()).unwrap();
        fs::rename(next, self.stand_in.path("drawn")).unwrap();
    }
}

fn around(asks_here: bool, cannot_ask: fn() -> Option<String>) -> Around {
    Around {
        now_ms: before_every_end,
        open: opens,
        asks_here,
        cannot_ask,
    }
}

/// An answer that stands for leaving the page about the account.
const LEAVES: Option<&str> = None;

impl Front for Pages<'_> {
    fn show(&mut self, page: Page, answer: PageAnswer) -> bool {
        assert!(!self.closed && !self.is_lent);
        self.pages.push(page.clone());
        let choice = match self.answers.first() {
            // While the program runs, "Later" is there all the time. The answers mean
            // the page that ends a run.
            Some(Some("Later")) if page.choices[..].iter().any(|c| c.ends_with(" instead")) => None,
            Some(Some(choice)) => {
                let choice = choice.trim_end_matches(" at once");
                page.choices.iter().position(|c| c == choice).map(Some)
            }
            Some(None) => page.choices.iter().any(|c| c == "Continue").then_some(None),
            None => None,
        };
        if let Some(choice) = choice {
            self.answers.remove(0);
            answer(choice);
        }
        self.changed();
        true
    }

    fn close(&mut self) {
        assert!(!self.is_lent);
        self.closed = true;
    }

    fn lend(&mut self, line: &str) {
        self.is_lent = true;
        self.lent.push((line.to_owned(), self.pages.len()));
        self.changed();
    }

    fn take_back(&mut self) {
        assert!(std::mem::take(&mut self.is_lent));
    }
}

fn before_every_end() -> u64 {
    1_798_740_000_000
}

static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn opens(address: &str) -> bool {
    OPENED.lock().unwrap().push(address.to_owned());
    true
}

fn go(stand_in: &StandIn, answers: &[Option<&'static str>]) -> (Outcome, Vec<Page>) {
    go_at(stand_in, answers, before_every_end)
}

fn go_at(
    stand_in: &StandIn,
    answers: &[Option<&'static str>],
    now_ms: fn() -> u64,
) -> (Outcome, Vec<Page>) {
    let mut front = Pages::new(stand_in, answers);
    let adding = Adding::new(stand_in.caller());
    let outcome = Flow::new(
        &mut front,
        adding,
        Around {
            now_ms,
            ..around(false, || None)
        },
    )
    .run();
    assert!(front.closed);
    assert!(front.answers.is_empty(), "left: {:?}", front.answers);
    (outcome, front.pages)
}

/// A page in one line: its code, its bold sentence and its first line.
fn in_short(page: &Page) -> String {
    let code = page.code.as_ref().map(|code| code.digits().to_string());
    let parts = code.iter().chain(&page.lead).chain(page.lines.first());
    parts.cloned().collect::<Vec<_>>().join(" | ")
}

fn added(works_with: &[(&str, bool)]) -> Added {
    Added {
        account_name: Some("olga@example.com".into()),
        by: Some("iPhone".into()),
        works_with: works_with
            .iter()
            .map(|(name, connected)| ((*name).to_owned(), *connected))
            .collect(),
        waits_until_ms: None,
        accepted: true,
        work_stays_apart: false,
    }
}

const GETTING: &str = "Getting a code…";
const FIRST: &str = "4711 8302 5519";
const ALLOW: &str = "Now allow it on your device.";
const VERIFY: &str = "Verify it's you to show the code.";
const FINISHING: &str =
    "This computer is added to olga@example.com's account, allowed on iPhone. | Finishing…";
const ACCOUNT: &str = "This computer is added to olga@example.com's account, allowed on iPhone. | Continue only if this is your account. Until then nothing is shared.";
const CONNECTING: &str = "Connecting with your other computers…";

const PRESSED: &str = "continue_pressed";
const YES: Option<&str> = Some("Continue");
const UNDO: Option<&str> = Some("That's wrong: undo it");

/// Every recorded run, from the program over the reader to the pages.
#[test]
fn every_recorded_run_becomes_the_right_pages_and_the_right_end() {
    let both = added(&[("mac-studio", true), ("server", true)]);
    let mut late = added(&[("mac-studio", false)]);
    late.waits_until_ms = Some(1_798_740_900_000);
    let scanned = [GETTING, FIRST, ALLOW, FINISHING, ACCOUNT, CONNECTING];
    let from_studio = |line: &str| line.replace("iPhone", "Alfonso on mac-studio");
    let (finishing, account) = (from_studio(FINISHING), from_studio(ACCOUNT));
    let mut by_studio = both.clone();
    by_studio.by = Some("Alfonso on mac-studio".into());
    let goes_on = "Going on where this computer was added…";
    let not_in = "This computer is no longer in your account.";
    let too_many = "The codes were used up without adding this computer. Try again in 40 minutes.";
    let moved = "This computer is in another account now. Adding it here takes it out of that one.";
    let off = added(&[("mac-studio", true), ("server", false)]);
    let half = "This computer is out of your account, but its Connected Devices isn't yet. Try again to finish it.";
    let link = "Sign in on the page that opens in your browser. Its address, only for you to read:";
    let approve = "On another device of yours, open Computers in Alfonso, look for this computer under Device approvals, and type this code:";
    let ended = "The sign-in was ended in the browser. Nothing was changed.";

    type Case<'a> = (
        &'a [&'a str],
        &'a [Option<&'static str>],
        Vec<&'a str>,
        Outcome,
    );
    let takes_out = "This takes the computer out of olga@example.com's account again.";
    let cases: Vec<Case> = vec![
        (&["scan_same_network", PRESSED], &[YES], scanned.to_vec(), Outcome::Added(both.clone())),
        (&["scan_same_network", "continue_pressed_one_is_off"], &[YES], scanned.to_vec(), Outcome::Added(off)),
        (&["scan_other_network", "continue_pressed_within_the_ten_minutes"], &[YES], scanned.to_vec(), Outcome::Added(late)),
        (&["first_computer_with_a_phone", PRESSED], &[YES], scanned.to_vec(), Outcome::Added(both.clone())),
        (
            &["codes_run_out_and_one_wrong_guess", PRESSED], &[YES],
            vec![GETTING, FIRST, "9022 1447 6038", "3350 7196 4482", ALLOW, &finishing, &account, CONNECTING],
            Outcome::Added(by_studio),
        ),
        (
            &["not_a_fresh_computer", PRESSED], &[YES],
            vec![GETTING, VERIFY, FIRST, ALLOW, FINISHING, ACCOUNT, CONNECTING],
            Outcome::Added(both.clone()),
        ),
        (
            &["not_confirmed"], &[Some("Later")],
            vec![GETTING, VERIFY, "No code was shown, because nobody confirmed on this computer. Nothing was changed."],
            Outcome::Later,
        ),
        (
            &["person_says_no", "scan_same_network", PRESSED], &[Some("Try again"), YES],
            [&[GETTING, FIRST, ALLOW, "This computer wasn't added. You can try again."][..], &scanned].concat(),
            Outcome::Added(both.clone()),
        ),
        (&["too_many_codes"], &[Some("Later")], vec![GETTING, FIRST, too_many], Outcome::Later),
        (&["in_another_account"], &[Some("Leave it as it is")], vec![GETTING, moved], Outcome::Later),
        (&["already_added"], &[], vec![GETTING], Outcome::AlreadyAdded(Some("olga@example.com".into()))),
        (&["in_the_account_but_connected_with_nothing", PRESSED], &[YES], scanned.to_vec(), Outcome::Added(both.clone())),
        (&["old_parts"], &[], vec![GETTING], Outcome::WithoutCode),
        (
            &["ended_after_added_then_called_again", PRESSED], &[YES],
            vec![GETTING, goes_on, FINISHING, ACCOUNT, CONNECTING], Outcome::Added(both.clone()),
        ),
        (
            &["setup_closed_before_continue_then_called_again"], &[LEAVES],
            vec![GETTING, goes_on, FINISHING, ACCOUNT], Outcome::NotConfirmed,
        ),
        (
            &["phone_put_away_after_yes", PRESSED], &[YES],
            vec![GETTING, FIRST, ALLOW, "Waiting for your iPhone. Open Alfonso there once more.", FINISHING, ACCOUNT, CONNECTING],
            Outcome::Added(both.clone()),
        ),
        (
            &["scan_same_network", "continue_pressed_too_late"], &[YES, Some("Later")],
            [&scanned[..], &[not_in]].concat(), Outcome::Later,
        ),
        (
            &["scan_same_network", "undo"], &[UNDO, Some("Undo it"), Some("Later")],
            vec![
                GETTING, FIRST, ALLOW, FINISHING, ACCOUNT, takes_out,
                "Taking this computer out of the account…", "Verify it's you to undo this.", pages::OUT,
            ],
            Outcome::Later,
        ),
        (
            &["scan_same_network", "undo_half_done", "undo"],
            &[UNDO, Some("Undo it"), Some("Try again"), Some("Later")],
            vec![
                GETTING, FIRST, ALLOW, FINISHING, ACCOUNT, takes_out,
                "Taking this computer out of the account…", "Verify it's you to undo this.", half,
                "Taking this computer out of the account…", "Verify it's you to undo this.", pages::OUT,
            ],
            Outcome::Later,
        ),
    ];
    let mut known: Vec<&str> = Vec::new();
    for (names, answers, expected, outcome) in cases {
        known.extend(names);
        let runs: Vec<_> = names.iter().map(|name| sample(name)).collect();
        let stand_in = StandIn::new(&runs);
        let (end, pages) = go(&stand_in, answers);
        assert_eq!(end, outcome, "{names:?}");
        let shown: Vec<String> = pages.iter().map(in_short).collect();
        assert_eq!(shown, expected, "{names:?}");
    }

    // The sign-in follows a code that the person didn't want.
    let code = vec![sample("scan_same_network")[0].clone()];
    let moment = "One moment…";
    for (name, answers, pages_of_it, outcome) in [
        (
            "sign_in_instead",
            &[Some("Sign in instead")][..],
            vec![
                link,
                "This computer joins olga@example.com's account.",
                approve,
            ],
            Outcome::SignedIn,
        ),
        (
            "sign_in_ended_in_the_browser",
            &[Some("Sign in instead"), Some("Later")],
            vec![link, ended],
            Outcome::Later,
        ),
    ] {
        known.push(name);
        let stand_in = StandIn::new(&[code.clone(), sample(name)]);
        let (end, pages) = go(&stand_in, answers);
        assert_eq!(end, outcome, "{name}");
        let shown: Vec<String> = pages.iter().map(in_short).collect();
        let before = [GETTING, moment, "Opening the sign-in…"];
        assert_eq!(shown, [&before[..], &pages_of_it].concat(), "{name}");
        // The first program is over before the second one starts.
        assert_eq!(stand_in.calls(), [NEW, "ended 1", SIGN_IN], "{name}");
        if name == "sign_in_instead" {
            let link = &pages[3];
            assert_eq!(
                link.lines[1],
                "https://account.cortexkit.io/login/start#SAMPLE"
            );
            assert!(link.lines[3].ends_with("0123-4567-89ab"));
            assert_eq!(pages[5].lines[2], "3792 7651 1409");
        }
    }
    let opened = OPENED.lock().unwrap();
    assert!(!opened.is_empty());
    for address in &*opened {
        assert_eq!(address, "http://127.0.0.1:49731/open/SAMPLE");
    }

    let samples: Value = serde_json::from_str(SAMPLES).unwrap();
    for name in samples.as_object().unwrap().keys() {
        assert!(known.contains(&name.as_str()), "nobody looks at {name}");
    }
}

/// The exchange with the device can break off after it has read the code. No recorded
/// run has that.
#[test]
fn a_new_code_after_a_used_one_replaces_it_without_a_word() {
    let mut run = sample("scan_same_network");
    let next = sample("codes_run_out_and_one_wrong_guess")[1].clone();
    run.splice(2..2, [next, json!({"event": "taken"})]);
    let (_, pages) = go(&StandIn::new(&[run]), &[LEAVES]);
    let shown: Vec<String> = pages.iter().map(in_short).collect();
    let second = "9022 1447 6038";
    assert_eq!(
        shown,
        [GETTING, FIRST, ALLOW, second, ALLOW, FINISHING, ACCOUNT]
    );
}

#[test]
fn a_page_says_what_it_should_besides_its_first_line() {
    let connect = sample("in_the_account_but_connected_with_nothing");
    let stand_in = StandIn::new(&[connect, sample("continue_pressed")]);
    let (_, pages) = go(&stand_in, &[Some("Continue")]);
    assert_eq!(pages[0].title, "Add this computer");
    assert!(pages[1..]
        .iter()
        .all(|page| page.title == "Connect with your other computers"));
    for page in &pages[..3] {
        assert_eq!(page.choices, ["Sign in instead", "Later"]);
    }
    // Between the yes and the last page there is nothing to choose.
    assert!(pages[3].choices.is_empty());
    let last = &pages[4];
    assert_eq!(last.choices, ["Continue", "That's wrong: undo it"]);
    assert_eq!(last.selected, 0);
    // Nothing is connected before "Continue", so nothing is said about it.
    assert_eq!(
        last.lines[1..],
        [
            "",
            "It will work with:",
            "  mac-studio",
            "  server",
            "  and computers that you add later"
        ]
    );
    assert_eq!(pages[5].choices, [""; 0]);

    let stand_in = StandIn::new(&[sample("scan_other_network")]);
    let (end, pages) = go(&stand_in, &[LEAVES]);
    assert_eq!(end, Outcome::NotConfirmed);
    let from = super::super::super::stop_for_update::local_clock_time(1_798_740_900_000);
    let waits = format!("For your safety it works with your other computers from {from}.");
    assert_eq!(pages[4].lines[1], waits);
    assert_eq!(
        summary(&parse_added("continue_pressed_within_the_ten_minutes")),
        format!("This computer is added to olga@example.com's account. {waits} It goes on by itself then.")
    );
    assert_eq!(
        summary(&parse_added("continue_pressed_one_is_off")),
        "This computer is added to olga@example.com's account. Works with mac-studio. server connects when it's on."
    );
}

fn parse_added(name: &str) -> Added {
    let line = sample(name).pop().unwrap().to_string();
    match parse(line.as_bytes()) {
        Ok(Some(Event::Done(added))) => added,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_account_without_a_name_isnt_an_empty_place() {
    let mut run = sample("scan_same_network");
    for line in &mut run[2..] {
        line["account_name"] = Value::Null;
    }
    let (_, pages) = go(&StandIn::new(&[run]), &[LEAVES]);
    let last = pages.last().unwrap();
    assert_eq!(
        last.lead.as_deref(),
        Some("This computer is added to an account without a name, allowed on iPhone.")
    );
}

/// A stranger could have read the code from the screen first, so only the person's
/// "Continue" lets the account in.
#[test]
fn only_go_on_accepts_the_account() {
    let run = || StandIn::new(&[sample("scan_same_network"), sample("continue_pressed")]);
    let stand_in = run();
    go(&stand_in, &[Some("Continue")]);
    assert_eq!(stand_in.calls(), [NEW, ACCEPT]);

    let stand_in = run();
    assert_eq!(go(&stand_in, &[LEAVES]).0, Outcome::NotConfirmed);
    assert_eq!(stand_in.calls(), [NEW]);

    // Nobody gets as far as the page.
    let mut cut_off = sample("scan_same_network");
    cut_off.pop();
    let stand_in = StandIn::new(&[cut_off]).ends_at_once(1);
    let (end, pages) = go(&stand_in, &[Some("Later")]);
    assert_eq!(end, Outcome::NotConfirmed);
    assert_eq!(pages.last().unwrap().lines, [pages::NOT_FINISHED]);
    assert_eq!(stand_in.calls(), [NEW]);

    // A program from before the question has nothing to accept.
    let mut before = sample("scan_same_network");
    for line in &mut before[2..] {
        line.as_object_mut().unwrap().remove("accepted");
        line["works_with"][0]["connected"] = json!(true);
    }
    let stand_in = StandIn::new(&[before]);
    let (end, pages) = go(&stand_in, &[Some("Continue")]);
    assert_eq!(
        end,
        Outcome::Added(added(&[("mac-studio", true), ("server", false)]))
    );
    assert_eq!(
        pages[4].lines,
        [
            "",
            "It works with:",
            "  mac-studio",
            "  server (connects when it's on)",
            "  and computers that you add later"
        ]
    );
    assert_eq!(stand_in.calls(), [NEW]);
}

/// It counts from `accepted` on, also when the program ends before `done`.
#[test]
fn an_accepted_account_stays_accepted_without_the_last_line() {
    let accepted = vec![json!({"event": "accepted"})];
    let stand_in = StandIn::new(&[sample("scan_same_network"), accepted]).ends_at_once(2);
    let (end, _) = go(&stand_in, &[Some("Continue")]);
    assert_eq!(
        end,
        Outcome::Added(added(&[("mac-studio", false), ("server", false)]))
    );
}

/// `ck account` saves the yes first and can find out afterwards that this computer
/// can't join as it is. Giving up then doesn't take the yes back.
#[test]
fn a_refusal_after_the_yes_can_be_tried_again_and_keeps_the_account() {
    let refused = vec![
        json!({"event": "accepted"}),
        json!({"event": "refused", "code": "join_refused", "message": "This computer can't connect yet."}),
    ];
    let stand_in = StandIn::new(&[sample("scan_same_network"), refused.clone(), refused]);
    let (end, _) = go(&stand_in, &[YES, Some("Try again"), Some("Later")]);
    assert_eq!(stand_in.calls(), [NEW, ACCEPT, ACCEPT]);
    assert_eq!(
        end,
        Outcome::Added(added(&[("mac-studio", false), ("server", false)]))
    );
}

#[test]
fn earlier_work_question_leaves_room_for_the_prompt_and_says_what_stays_apart() {
    let question = "This computer was in another account. Confirm that it's you to bring its chats, saved keys and permissions along.";
    let stays_apart = "Your earlier work on this computer stays apart. To bring it in, run `ck callosum use-shared-permissions`.";
    let first = sample("scan_same_network")
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    for (recording, declined) in [(EARLIER_YES, false), (EARLIER_NO, true)] {
        for asks_here in [false, true] {
            let stand_in = StandIn::saying(&[first.clone(), recording.to_owned()]);
            let mut front = Pages::new(&stand_in, &[YES]);
            let adding = Adding::new(stand_in.caller());
            let end = Flow::new(&mut front, adding, around(asks_here, || None)).run();
            assert!(front.closed);
            assert_eq!(stand_in.calls(), [NEW, ACCEPT]);
            if asks_here {
                assert_eq!(
                    front
                        .lent
                        .iter()
                        .filter(|(line, _)| line == question)
                        .count(),
                    1
                );
            } else {
                let page = front
                    .pages
                    .iter()
                    .find(|page| page.lines == [question])
                    .unwrap();
                assert!(page.choices.is_empty());
            }
            let Outcome::Added(added) = end else {
                panic!("{end:?}");
            };
            assert!(added.accepted);
            assert_eq!(summary(&added).contains(stays_apart), declined);
        }
    }
}

#[tokio::test]
async fn earlier_work_question_can_outlast_the_connection_deadline() {
    let stand_in = StandIn::saying(&[EARLIER_YES.to_owned()]);
    fs::write(stand_in.path("hold-earlier-work"), "").unwrap();
    let draw = stand_in.path("drawn");
    let program = stand_in.path("ck");
    let (confirm, confirmed) = tokio::sync::oneshot::channel();
    let mut confirm = Some(confirm);
    let accepting = accept(&program, None, |notice| match notice {
        AcceptNotice::Accepted { .. } => fs::write(&draw, "1").unwrap(),
        AcceptNotice::ConfirmEarlierWork => confirm.take().unwrap().send(()).unwrap(),
    });
    let answering = async {
        // Wait on real time until the child gets to the question; advance only
        // the reader's clock while the child waits for the answer.
        tokio::time::timeout(Duration::from_secs(5), confirmed)
            .await
            .expect("the child should ask")
            .unwrap();
        tokio::time::pause();
        tokio::time::sleep(CONNECTS_WITHIN + Duration::from_secs(1)).await;
        tokio::time::resume();
        fs::write(&draw, "2").unwrap();
    };
    let (result, ()) = tokio::join!(accepting, answering);
    match result {
        Acceptance::Done(_) => {}
        Acceptance::Refused(refusal, _) => panic!("{}: {}", refusal.code, refusal.message),
    }
}

/// The question is typed into this terminal, so the page has to be gone while it is
/// open, and nothing here may read the keys.
#[test]
fn the_page_leaves_the_terminal_while_the_question_is_open_there() {
    let runs = [
        sample("not_a_fresh_computer"),
        sample("undo"),
        sample("not_confirmed"),
    ];
    let stand_in = StandIn::new(&runs);
    let answers = [
        Some("That's wrong: undo it"),
        Some("Undo it"),
        Some("Show a new code"),
        Some("Later"),
    ];
    let mut front = Pages::new(&stand_in, &answers);
    let adding = Adding::new(stand_in.caller());
    let end = Flow::new(&mut front, adding, around(true, || None)).run();
    assert_eq!(end, Outcome::Later);
    let shown: Vec<String> = front.pages.iter().map(in_short).collect();
    let next: Vec<_> = front
        .lent
        .iter()
        .map(|(line, after)| (line.as_str(), shown[*after].as_str()))
        .collect();
    let nobody =
        "No code was shown, because nobody confirmed on this computer. Nothing was changed.";
    // Not even the first page is there: the question can be quicker than its line.
    let expected = [
        (GETTING, FIRST),
        (VERIFY, FIRST),
        ("Taking this computer out of the account…", pages::OUT),
        (pages::VERIFY_TO_UNDO, pages::OUT),
        (GETTING, nobody),
        (VERIFY, nobody),
    ];
    assert_eq!(next, expected);
}

/// "Nobody confirmed" alone would leave the person with a "Try again" that can't help.
#[test]
fn a_computer_that_cannot_ask_says_what_helps() {
    fn help() -> Option<String> {
        Some("Set it up with `ck setup operator-prompt`.".into())
    }
    for asks_here in [false, true] {
        let stand_in = StandIn::new(&[sample("not_confirmed")]);
        let mut front = Pages::new(&stand_in, &[Some("Later")]);
        let adding = Adding::new(stand_in.caller());
        let end = Flow::new(&mut front, adding, around(asks_here, help)).run();
        assert_eq!(end, Outcome::Later);
        let last = front.pages.last().unwrap();
        assert_eq!(last.lines, [help().unwrap()]);
        assert_eq!(last.choices, ["Try again", "Later"]);
        assert_eq!(stand_in.calls(), [NEW]);

        // It can also turn out that nobody has to be asked.
        let stand_in = StandIn::new(&[sample("not_a_fresh_computer")]);
        let mut front = Pages::new(&stand_in, &[LEAVES]);
        let adding = Adding::new(stand_in.caller());
        let end = Flow::new(&mut front, adding, around(asks_here, help)).run();
        assert_eq!(end, Outcome::NotConfirmed);
        assert_eq!(in_short(front.pages.last().unwrap()), ACCOUNT);
    }
}

/// Two parts of CortexKit can ask, one after the other. The page stays away until the
/// code is there, and nothing is said twice.
#[test]
fn a_second_question_before_the_code_changes_nothing() {
    let mut run = sample("not_a_fresh_computer");
    assert_eq!(run[0]["event"], "confirm");
    run.insert(1, run[0].clone());
    for asks_here in [false, true] {
        let stand_in = StandIn::new(&[run.clone()]);
        let mut front = Pages::new(&stand_in, &[LEAVES]);
        let adding = Adding::new(stand_in.caller());
        Flow::new(&mut front, adding, around(asks_here, || None)).run();
        let shown: Vec<String> = front.pages.iter().map(in_short).collect();
        let lent: Vec<_> = front
            .lent
            .iter()
            .map(|(line, at)| (line.as_str(), *at))
            .collect();
        let from_the_code = [FIRST, ALLOW, FINISHING, ACCOUNT];
        if asks_here {
            assert_eq!(lent, [(GETTING, 0), (VERIFY, 0)]);
            assert_eq!(shown, from_the_code);
        } else {
            assert!(lent.is_empty(), "{lent:?}");
            assert_eq!(shown, [&[GETTING, VERIFY][..], &from_the_code].concat());
        }
    }
}

/// Another window is adding this computer at that moment. Nothing was changed, so
/// both ways stay open.
#[test]
fn an_undo_that_another_window_holds_up_can_be_tried_again() {
    let busy = "Another window is adding this computer right now. Nothing was changed.";
    let refused = json!({"event": "refused", "code": "enrollment_busy", "message": busy});
    let runs = [sample("scan_same_network"), vec![refused], sample("undo")];

    let stand_in = StandIn::new(&runs);
    let answers = [UNDO, Some("Undo it"), Some("Try again"), Some("Later")];
    let (end, pages) = go(&stand_in, &answers);
    assert_eq!(end, Outcome::Later);
    assert!(pages.iter().any(|page| page.lines == [busy]));
    assert_eq!(in_short(pages.last().unwrap()), pages::OUT);
    assert_eq!(stand_in.calls(), [NEW, LEAVE, LEAVE]);

    let stand_in = StandIn::new(&runs);
    let answers = [UNDO, Some("Undo it"), Some("Go back"), LEAVES];
    let (end, pages) = go(&stand_in, &answers);
    assert_eq!(end, Outcome::NotConfirmed);
    assert_eq!(in_short(pages.last().unwrap()), ACCOUNT);
    assert_eq!(stand_in.calls(), [NEW, LEAVE]);
}

#[test]
fn a_computer_leaves_its_account_only_after_the_yes() {
    let runs = || {
        [
            sample("in_another_account"),
            sample("undo"),
            sample("scan_same_network"),
            sample("continue_pressed"),
        ]
    };
    for answer in ["Leave it as it is", "Take it out and add it here"] {
        let stand_in = StandIn::new(&runs());
        let takes_it_out = answer.starts_with("Take");
        let answers = [Some(answer), Some("Continue")];
        let (end, pages) = go(&stand_in, &answers[..1 + usize::from(takes_it_out)]);
        // The answer that changes nothing is the one that Enter gives.
        assert_eq!(pages[1].selected, 1);
        assert_eq!(pages[1].choices[1], "Leave it as it is");
        if takes_it_out {
            assert!(matches!(end, Outcome::Added(_)));
            assert_eq!(stand_in.calls(), [NEW, LEAVE, NEW, ACCEPT]);
            assert_eq!(in_short(&pages[3]), pages::VERIFY_TO_TAKE_OUT);
        } else {
            assert_eq!(end, Outcome::Later);
            assert_eq!(stand_in.calls(), [NEW]);
        }
    }
}

#[test]
fn the_undo_asks_first_and_then_offers_a_new_code() {
    let undo = Some("That's wrong: undo it");
    let runs = [
        sample("scan_same_network"),
        sample("undo"),
        sample("already_added"),
    ];
    let stand_in = StandIn::new(&runs);
    let (_, pages) = go(&stand_in, &[undo, Some("Undo it"), Some("Show a new code")]);
    assert_eq!(stand_in.calls(), [NEW, LEAVE, NEW]);
    assert_eq!(pages[5].selected, 1, "Enter doesn't undo");

    let stand_in = StandIn::new(&runs);
    let (end, pages) = go(&stand_in, &[undo, Some("Go back"), LEAVES]);
    assert_eq!(end, Outcome::NotConfirmed);
    assert_eq!(stand_in.calls(), [NEW]);
    assert_eq!(in_short(&pages[6]), in_short(&pages[4]));
}

/// The person must read it before they confirm, on the page and also where the
/// question comes to this terminal.
#[test]
fn leaving_says_when_no_other_device_can_add_a_computer_afterwards() {
    for (last_approver, takes_out) in [(true, false), (true, true), (false, false)] {
        let mut leaves = sample("undo");
        assert_eq!(leaves[0]["event"], "confirm");
        leaves[0]["last_approver"] = json!(last_approver);
        let (first, answers, verify) = if takes_out {
            (
                "in_another_account",
                vec![Some("Take it out and add it here"), LEAVES],
                pages::VERIFY_TO_TAKE_OUT,
            )
        } else {
            (
                "scan_same_network",
                vec![UNDO, Some("Undo it"), Some("Later")],
                pages::VERIFY_TO_UNDO,
            )
        };
        let mut expected = vec![verify];
        if last_approver {
            expected.push("None of your other devices can add a computer after this.");
        }
        for asks_here in [false, true] {
            let runs = [sample(first), leaves.clone(), sample("scan_same_network")];
            let stand_in = StandIn::new(&runs);
            let mut front = Pages::new(&stand_in, &answers);
            let adding = Adding::new(stand_in.caller());
            Flow::new(&mut front, adding, around(asks_here, || None)).run();
            let verifies = |lines: &str| lines.starts_with(verify);
            let on_pages: Vec<_> = front
                .pages
                .iter()
                .map(|page| page.lines.join("\n"))
                .collect();
            let on_pages: Vec<_> = on_pages.into_iter().filter(|page| verifies(page)).collect();
            let lent = front.lent.iter().map(|(lines, _)| lines.clone());
            let lent: Vec<_> = lent.filter(|lines| verifies(lines)).collect();
            let (said, nothing) = if asks_here {
                (lent, on_pages)
            } else {
                (on_pages, lent)
            };
            assert_eq!(said, [expected.join("\n")]);
            assert!(nothing.is_empty(), "{nothing:?}");
        }
    }
}

/// The same call can never pass, so the page offers nothing that would repeat it.
/// Nor does it go back to "Continue": the connections to the other computers are gone
/// already, and only the account key is left.
#[test]
fn a_computer_that_only_a_command_takes_out_says_which_one() {
    let help =
        "Only the account key is left here. To remove it, run `ck account logout` in a terminal.";
    let refused = json!({"event": "refused", "code": "needs_terminal", "message": help});
    for (first, answers) in [
        (
            "scan_same_network",
            &[UNDO, Some("Undo it"), Some("Close")][..],
        ),
        (
            "in_another_account",
            &[Some("Take it out and add it here"), Some("Close")],
        ),
    ] {
        let stand_in = StandIn::new(&[sample(first), vec![refused.clone()]]);
        let (end, pages) = go(&stand_in, answers);
        let last = pages.last().unwrap();
        assert_eq!(last.lines, [help]);
        assert_eq!(last.choices, ["Close"]);
        assert_eq!(end, Outcome::LeavesByCommand(help.into()));
        assert_eq!(stand_in.calls(), [NEW, LEAVE]);
    }
}

#[test]
fn a_program_that_ends_without_a_result_leaves_a_choice() {
    let unknown = r#"{"event":"music","digits":7}"#;
    for (said, ends) in [
        (String::new(), true),
        ("Killed\n".into(), false),
        ("[1]\n".into(), false),
        (
            r#"{"event":"add","digits":"12","qr":"x","expires_at_ms":1}"#.to_owned() + "\n",
            false,
        ),
        (format!("{{\"event\":\"{}\"}}\n", "x".repeat(70_000)), false),
        ("x".repeat(70_000), false),
    ] {
        let mut stand_in = StandIn::saying(&[said.clone(), sample_text("already_added")]);
        if ends {
            stand_in = stand_in.ends_at_once(1);
        }
        let (end, pages) = go(&stand_in, &[Some("Try again")]);
        assert!(matches!(end, Outcome::AlreadyAdded(_)));
        assert_eq!(pages[1].lines, [pages::NOT_FINISHED], "{:.60}", said);
        assert_eq!(pages[1].choices, ["Try again", "Later"]);
    }
    // An event and a member that nobody knows yet are no reason to stop.
    assert_eq!(parse(unknown.as_bytes()), Ok(None));
    assert_eq!(
        parse(br#"{"event":"taken","more":1}"#),
        Ok(Some(Event::Taken))
    );
    assert_eq!(parse(br#"{"event":"waiting","for":"rain"}"#), Ok(None));
}

fn sample_text(name: &str) -> String {
    sample(name)
        .iter()
        .map(|line| format!("{line}\n"))
        .collect()
}

/// Setup went on after it had started the program, and one of its steps broke it.
#[test]
fn a_program_that_broke_before_its_page_starts_again_unasked() {
    let stand_in = StandIn::saying(&[String::new(), sample_text("already_added")]).ends_at_once(1);
    let mut adding = Adding::new(stand_in.caller());
    adding.start(Way::Code);
    let mut front = Pages::new(&stand_in, &[]);
    let end = Flow::new(&mut front, adding, around(false, || None)).run();
    assert!(matches!(end, Outcome::AlreadyAdded(_)));
    assert_eq!(stand_in.calls(), [NEW, NEW]);
}

#[test]
fn an_old_code_goes_away_without_a_new_one() {
    static NOW: AtomicU64 = AtomicU64::new(1_798_740_000_000);
    let stand_in = StandIn::new(&[vec![sample("scan_same_network")[0].clone()]]);
    struct Ages<'a>(Pages<'a>);
    impl Front for Ages<'_> {
        fn show(&mut self, page: Page, answer: PageAnswer) -> bool {
            let had_code = self.0.pages.iter().any(|page| page.code.is_some());
            if page.code.is_some() {
                NOW.store(1_798_740_600_000, Ordering::Relaxed);
            } else if had_code {
                self.0.answers = vec![Some("Later at once")];
            }
            self.0.show(page, answer)
        }
        fn close(&mut self) {
            self.0.close();
        }
        fn lend(&mut self, _: &str) {}
        fn take_back(&mut self) {}
    }
    let mut front = Ages(Pages::new(&stand_in, &[]));
    let adding = Adding::new(stand_in.caller());
    let now = || NOW.load(Ordering::Relaxed);
    assert_eq!(
        Flow::new(
            &mut front,
            adding,
            Around {
                now_ms: now,
                ..around(false, || None)
            }
        )
        .run(),
        Outcome::Later
    );
    let shown: Vec<String> = front.0.pages.iter().map(in_short).collect();
    assert_eq!(shown, [GETTING, FIRST, GETTING, "One moment…"]);
}

#[test]
fn another_try_after_too_many_codes_is_possible_only_later() {
    let mut run = sample("too_many_codes");
    run.last_mut().unwrap()["retry_after_s"] = json!(1);
    let stand_in = StandIn::new(&[run, sample("already_added")]);
    let begin = Instant::now();
    let (_, pages) = go(&stand_in, &[Some("Try again")]);
    assert!(begin.elapsed() >= Duration::from_secs(1));
    assert_eq!(pages[2].choices, ["Later"]);
    assert_eq!(pages[3].choices, ["Try again", "Later"]);
    assert_eq!(stand_in.calls(), [NEW, NEW]);
}

#[test]
fn only_a_program_that_says_so_knows_the_code() {
    let temp = tempfile::tempdir().unwrap();
    let ck = temp.path().join("ck");
    let caller = Caller::new(&ck, None);
    assert!(!caller.knows_the_code(), "no such program");
    for (answer, code, knows) in [
        (r#"{"methods":["google"],"new_computer":1}"#, 0, true),
        (r#"{"methods":["google"]}"#, 0, false),
        (r#"{"new_computer":0}"#, 0, false),
        (r#"{"new_computer":1}"#, 2, false),
        ("usage: ck account login", 2, false),
        ("", 0, false),
    ] {
        let script = format!(
            "#!/bin/sh\n[ \"$*\" = 'account login --methods --new' ] || exit 99\necho '{answer}'\nexit {code}\n"
        );
        fs::write(&ck, script).unwrap();
        fs::set_permissions(&ck, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(caller.knows_the_code(), knows, "{answer}");
    }
}

fn is_running(pid: u32) -> bool {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::test_kill_process(pid).is_ok()
}

#[test]
fn ending_setup_ends_the_program_also_one_that_does_not_listen() {
    for script in [
        "cat > /dev/null",
        // Only a signal ends this one.
        "echo; exec sleep 600",
    ] {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", script]);
        let program = Program::start(command, |_| true).unwrap();
        let pid = program.id();
        assert!(is_running(pid));
        drop(program);
        assert!(!is_running(pid), "{script}");
    }
}

#[test]
fn a_code_is_in_no_debug_output() {
    let events: Vec<_> = ["scan_same_network", "sign_in_instead"]
        .iter()
        .flat_map(|name| sample(name))
        .map(|line| parse(line.to_string().as_bytes()).unwrap())
        .collect();
    let shown = format!("{events:?}");
    for secret in ["4711", "SAMPLE", "379276511409", "3792"] {
        assert!(!shown.contains(secret), "{secret}: {shown}");
    }
}

/// What the terminal shows, and what the person types into it.
struct Terminal {
    out: Arc<Mutex<Vec<u8>>>,
    keys: mpsc::Sender<&'static str>,
    front: AsLines,
}

impl Terminal {
    fn new(size: fn() -> Option<(u16, u16)>) -> Self {
        let out = Arc::new(Mutex::new(Vec::new()));
        let (keys, typed) = mpsc::channel::<&'static str>();
        let typed = Mutex::new(typed);
        let front = AsLines::new(
            out.clone(),
            Arc::new(move |line: &mut String| {
                // A closed channel is the end of the input.
                let text = typed.lock().unwrap().recv().unwrap_or_default();
                line.push_str(text);
                Ok(text.len())
            }),
            size,
            || {},
        );
        Self { out, keys, front }
    }

    fn text(&self) -> String {
        String::from_utf8(self.out.lock().unwrap().clone()).unwrap()
    }

    fn show(&mut self, page: Page) -> mpsc::Receiver<Option<usize>> {
        let (send, answer) = mpsc::channel();
        let send = Box::new(move |choice| send.send(choice).unwrap());
        assert!(self.front.show(page, send));
        answer
    }
}

fn code_page(digits: &str) -> Page {
    let mut page = Page::new("Add this computer", &[], &["Sign in instead", "Later"]);
    page.code = Some(ck_ui::setup::AddCode::new(digits, "https://example.com/"));
    page
}

#[test]
fn without_the_full_screen_the_pages_are_lines() {
    let mut terminal = Terminal::new(|| None);
    terminal.show(Page::new("Add this computer", &[GETTING], &[]));
    let first = terminal.show(code_page("471183025519"));
    let second = terminal.show(code_page("902214476038"));
    let type_it = "Without a phone: in Alfonso on another computer, open Computers, choose \"Add a computer…\" and type";
    let choices = "  1. Sign in instead\n  2. Later\nChoose an answer [1]: ";
    assert_eq!(
        terminal.text(),
        format!(
            "Add this computer\n{GETTING}\n{type_it}\n  4711 8302 5519\n{choices}\nNew code:\n{type_it}\n  9022 1447 6038\n{choices}"
        )
    );
    assert!(first.recv().is_err());
    terminal.keys.send("3\n").unwrap();
    terminal.keys.send("2\n").unwrap();
    assert_eq!(second.recv().unwrap(), Some(1));
    assert!(terminal
        .text()
        .ends_with("Enter one of the numbers above.\nChoose an answer [1]: "));

    // The end of the input is no answer, least of all "Continue".
    let mut terminal = Terminal::new(|| None);
    let last = terminal.show(pages::last(&added(&[]), false));
    drop(terminal.keys);
    assert_eq!(last.recv().unwrap(), None);
}

/// A line that is still awaited would otherwise take the answer to setup's next
/// question.
#[test]
fn closing_the_lines_waits_for_the_open_one() {
    let mut terminal = Terminal::new(|| None);
    let answer = terminal.show(code_page("471183025519"));
    let (keys, front) = (terminal.keys.clone(), &mut terminal.front);
    thread::scope(|scope| {
        let closing = scope.spawn(|| front.close());
        thread::sleep(Duration::from_millis(50));
        assert!(!closing.is_finished());
        keys.send("\n").unwrap();
    });
    assert!(answer.recv().is_err());
    assert!(terminal.text().ends_with("\nPress Enter to go on. "));
    // Nobody waits now, so nothing holds it up.
    terminal.front.close();
}
