use std::collections::VecDeque;

use super::*;

#[test]
fn continue_prompt_is_flushed_at_the_start_of_its_own_terminal_row() {
    let mut output = io::BufWriter::new(Vec::new());
    write_continue_prompt(&mut output).unwrap();
    let mut terminal = vt100::Parser::new(4, 30, 0);
    terminal.process(b"The command did not finish.");
    terminal.process(output.get_ref());
    assert_eq!(
        terminal.screen().contents(),
        "The command did not finish.\nPress Enter to go on."
    );
    assert_eq!(terminal.screen().cursor_position(), (2, 0));
}

const BOX: &str = "02d449a31fbb267c8f352e9968a79e3e";
const PC: &str = "84126d0dd850199be29021aadbaee68c";

struct Fake<'a> {
    state: &'a str,
    candidates: Value,
    hub: Option<ck_hub::SetupHub>,
    questions: Vec<Question>,
    answers: VecDeque<usize>,
    exits: VecDeque<i32>,
    commands: Vec<Vec<String>>,
    notices: Vec<String>,
    cannot_confirm: Option<&'static str>,
    has_nothing: bool,
    bus_is_configured: bool,
    /// Where the hub is after the join.
    hub_source: Value,
    devices: Value,
    own_hub: Option<HubStep>,
    became_first: usize,
    interactive: bool,
    enrolled_at: Option<u64>,
    scheduled: Vec<Option<u64>>,
    keeps_retry: bool,
    clears_retry: usize,
}

impl<'a> Fake<'a> {
    fn new(state: &'a str, available: usize, answers: &[usize], exits: &[i32]) -> Self {
        // The operation has top-level automatic_shares and registry; only
        // available device rows are options in setup.
        let rows = [
            json!({"fingerprint":BOX,"name":"Build box","platform":"linux","state":"available"}),
            json!({"fingerprint":PC,"name":"Studio PC","platform":"windows","state":"available"}),
        ];
        let mut devices = rows[..available].to_vec();
        devices.push(json!({"fingerprint":"deb0e38ced1e41de6f92e70e80c418d2","name":"Old laptop","platform":"windows","state":"unavailable"}));
        Self {
            state,
            candidates: json!({"registry":"synced","devices":devices,"automatic_shares":[{"module":"ckbus","share":"hub","label":"Use this computer as the main computer"}]}),
            hub: None,
            questions: Vec::new(),
            answers: answers.iter().copied().collect(),
            exits: exits.iter().copied().collect(),
            commands: Vec::new(),
            notices: Vec::new(),
            cannot_confirm: None,
            has_nothing: false,
            bus_is_configured: true,
            hub_source: json!("peer"),
            devices: json!([]),
            own_hub: None,
            became_first: 0,
            interactive: true,
            enrolled_at: None,
            scheduled: Vec::new(),
            keeps_retry: true,
            clears_retry: 0,
        }
    }

    fn alone(answers: &[usize]) -> Self {
        let mut flow = Self::new("connected", 0, answers, &[]);
        flow.candidates["devices"] = json!([]);
        flow.hub_source = Value::Null;
        flow
    }
}

impl Join for Fake<'_> {
    async fn read(&mut self, method: &str) -> Option<Value> {
        match method {
            callosum::DEVICES_READ => Some(
                json!({"devices":self.devices,"hub":(!self.hub_source.is_null()).then(|| json!({"source":self.hub_source})),"self":{
                    "fingerprint":"fedcba9876543210fedcba9876543210","account_name":"New Mac","rendezvous":self.state,
                    "account_joined_ms":self.enrolled_at,
                }}),
            ),
            CANDIDATES_READ => Some(self.candidates.clone()),
            _ => panic!("unexpected method {method}"),
        }
    }

    async fn hub(&mut self, _: &Value) -> ck_hub::SetupHub {
        assert!(self.bus_is_configured);
        self.hub.take().unwrap_or_default()
    }

    fn bus_is_configured(&self) -> bool {
        self.bus_is_configured
    }

    async fn has_nothing(&mut self) -> bool {
        self.has_nothing
    }

    fn ask(&mut self, question: Question) -> Option<usize> {
        self.questions.push(question);
        self.answers.pop_front()
    }

    fn run(&mut self, _: &str, args: &[&str]) -> Option<i32> {
        self.commands
            .push(args.iter().map(|arg| (*arg).to_owned()).collect());
        Some(self.exits.pop_front().expect("unexpected command"))
    }

    fn notice(&mut self, line: &str) {
        self.notices.push(line.to_owned());
    }

    async fn become_first(&mut self) -> Option<HubStep> {
        self.became_first += 1;
        self.own_hub.take()
    }

    fn cannot_confirm(&mut self) -> Option<String> {
        self.cannot_confirm.map(str::to_owned)
    }

    fn interactive(&self) -> bool {
        self.interactive
    }

    fn retry_later(&mut self, _: &Enrollment, not_before: Option<u64>) -> bool {
        self.scheduled.push(not_before);
        self.keeps_retry
    }

    fn clear_retry(&mut self) {
        self.clears_retry += 1;
    }
}

#[tokio::test]
async fn signed_in_alone_can_become_first() {
    let mut flow = Fake::alone(&[0]);
    flow.own_hub = Some(HubStep::Completed {
        message: "Started the main computer.",
    });
    assert_eq!(join(&mut flow).await, IS_THE_HUB);
    assert_eq!(flow.questions.len(), 1);
    assert_eq!(
        flow.questions[0].choices,
        ["This is my first computer", "Later"]
    );
    assert_eq!(flow.became_first, 1);
    assert!(flow.commands.is_empty());
}

#[tokio::test]
async fn signed_in_alone_can_wait_without_changing_anything() {
    let mut flow = Fake::alone(&[1]);
    assert_eq!(join(&mut flow).await, "No other computer is in your account yet. Run `ck setup join` again when one is, or to make this one the first.");
    assert_eq!(flow.questions.len(), 1);
    assert_eq!(flow.became_first, 0);
    assert_eq!(flow.clears_retry, 0);
    assert!(flow.commands.is_empty() && flow.scheduled.is_empty());
}

#[tokio::test]
async fn join_does_not_treat_an_unreadable_or_incomplete_list_as_empty() {
    for list in [
        Value::Null,
        json!({"registry":"synced"}),
        json!({"registry":"waiting","devices":[]}),
        json!({"registry":"synced","devices":[{"fingerprint":"invalid"}]}),
        json!({"registry":"synced","devices":[{"fingerprint":BOX,"name":"pine-laptop","platform":"linux","state":"unavailable"}]}),
    ] {
        let mut flow = Fake::alone(&[0]);
        flow.candidates = list;
        let line = join(&mut flow).await;
        assert!(line.starts_with("Join your other computers:"), "{line}");
        assert!(flow.questions.is_empty() && flow.commands.is_empty());
        assert_eq!(flow.became_first, 0);
    }
}

#[tokio::test]
async fn signed_in_alone_without_a_terminal_does_not_ask_or_change_anything() {
    let mut flow = Fake::alone(&[0]);
    flow.interactive = false;
    join(&mut flow).await;
    assert!(flow.questions.is_empty() && flow.commands.is_empty());
    assert!(flow.scheduled.is_empty());
    assert_eq!(flow.became_first, 0);
    assert_eq!(flow.clears_retry, 0);
}

#[tokio::test]
async fn join_keeps_the_code_flow_until_continue_or_when_account_does_not_say() {
    let mut flow = Fake::alone(&[]);
    let devices = flow.read(callosum::DEVICES_READ).await.unwrap();
    let skip = |status| add_computer::skip_code_for_account(&devices, &status);
    assert!(skip(json!({"added_not_used":null})));
    assert!(!skip(
        json!({"added_not_used":{"at_ms":1,"by":"pine-laptop"}})
    ));
    assert!(!skip(json!({})));
    let mut unsigned = devices;
    unsigned["self"]["rendezvous"] = json!("not_enrolled");
    assert!(!add_computer::skip_code_for_account(
        &unsigned,
        &json!({"added_not_used":null})
    ));
}

#[tokio::test]
async fn setup_does_not_offer_or_start_a_join_without_a_configured_bus() {
    let mut flow = Fake::new("connected", 1, &[0], &[0]);
    flow.bus_is_configured = false;
    flow.has_nothing = true;
    let line = join(&mut flow).await;
    assert_eq!(flow.questions.len(), 1, "only the pairing question");
    assert_eq!(flow.commands, [["callosum", "pair", "--computer", BOX]]);
    assert_eq!(flow.notices, [NO_BUS]);
    assert!(line.contains("choose the main computer"), "{line}");
}

#[tokio::test]
async fn join_account_exit_codes_stop_or_allow_the_next_step() {
    for (code, expected) in [
        (0, "Signed in. This computer was approved."),
        (
            1,
            "Joining isn't finished. Run `ck setup join` to finish it.",
        ),
        (
            3,
            "The approval request ended. Run `ck setup join` to start a new one.",
        ),
    ] {
        let mut flow = Fake::new("waiting_for_approval", 0, &[0], &[code]);
        let line = join(&mut flow).await;
        assert_eq!(flow.commands, [["account", "login", "--pair"]]);
        assert_eq!(flow.notices, [expected]);
        assert_eq!(flow.questions.len(), 1);
        assert_eq!(line.contains("sign in /"), code != 0, "{line}");
        assert_eq!(
            line.contains("There's nothing to pair yet."),
            code == 0,
            "{line}"
        );
    }
}

#[tokio::test]
async fn join_starts_connected_devices_and_retries_login_once_after_exit_four() {
    for (retry, expected) in [
        (0, "Signed in. This computer was approved."),
        (
            4,
            "Connected Devices isn't available right now. Run `ck setup join` to try again.",
        ),
    ] {
        let mut flow = Fake::new("waiting_for_approval", 0, &[0], &[4, 0, retry]);
        let line = join(&mut flow).await;
        assert_eq!(
            flow.commands,
            [
                ["account", "login", "--pair"],
                ["module", "start", "callosum"],
                ["account", "login", "--pair"],
            ]
        );
        assert_eq!(flow.notices, [expected]);
        assert_eq!(flow.questions.len(), 1);
        assert_eq!(line.contains("sign in /"), retry != 0, "{line}");
    }
}

#[tokio::test]
async fn join_pair_exit_codes_leave_only_the_unfinished_steps() {
    for code in [0, 1, 2] {
        let mut flow = Fake::new(
            "connected",
            1,
            &[0, 0],
            if code == 0 {
                &[0, 0]
            } else {
                std::slice::from_ref(&code)
            },
        );
        let line = join(&mut flow).await;
        assert_eq!(flow.commands[0], ["callosum", "pair", "--computer", BOX]);
        assert_eq!(
            flow.questions[0].body[0],
            "Pair with Build box (Linux) now?"
        );
        assert!(flow.questions[0].body[1].contains("`ck callosum pair --computer \"New Mac\"`"));
        if code == 0 {
            assert_eq!(flow.commands[1], ["hub", "join", BOX]);
            assert_eq!(
                line,
                "Joined your other computers. This computer is in sync with Build box."
            );
        } else {
            assert_eq!(flow.questions.len(), 1);
            assert_eq!(flow.commands.len(), 1);
            assert_eq!(line, "Join your other computers: pair with Build box / choose the main computer. Run `ck setup join` to finish.");
        }
    }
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

const IN_ACCOUNT: &str = "This computer is added to olga@example.com's account.";

/// The yes on the other device was for everything: no list, no pairing, and no
/// question about the hub on a computer that has nothing of its own.
#[tokio::test]
async fn join_after_a_scan_asks_nothing_more_on_a_computer_that_has_nothing() {
    let hub = |target: Option<&str>| ck_hub::SetupHub {
        paired: vec![
            (BOX.into(), "Build box".into()),
            (PC.into(), "Studio PC".into()),
        ],
        target: target.map(|id| ck_hub::SetupHubTarget {
            fingerprint: id.into(),
            via: id.into(),
        }),
        joined: false,
        ..Default::default()
    };
    let works_with = [("Build box", true), ("Studio PC", false)];
    let on = format!("{IN_ACCOUNT} Works with Build box. Studio PC connects when it's on.");
    for (target, asked_for, said) in [
        (Some(PC), PC, "This computer is in sync with Studio PC."),
        // Nobody has said yet which hub they use. The connected one leads to it.
        (
            None,
            BOX,
            "This computer is in sync with your other computers.",
        ),
    ] {
        let mut flow = Fake::new("connected", 2, &[], &[0]);
        flow.devices =
            json!([{"fingerprint":PC,"tunnel":"away"},{"fingerprint":BOX,"tunnel":"established"}]);
        flow.has_nothing = true;
        flow.hub = Some(hub(target));
        let line = after(&mut flow, Outcome::Added(added(&works_with))).await;
        assert_eq!(line, format!("{on} {said}"));
        assert!(flow.questions.is_empty());
        assert_eq!(
            flow.commands,
            [["hub", "join", asked_for, "--after-pairing"]]
        );
    }

    // With projects of its own, the computer is asked, and can say no.
    let mut flow = Fake::new("connected", 2, &[1], &[]);
    flow.hub = Some(hub(Some(PC)));
    let line = after(&mut flow, Outcome::Added(added(&works_with))).await;
    assert_eq!(flow.questions.len(), 1);
    assert_eq!(flow.questions[0].title, "Keep your computers in sync");
    assert!(flow.commands.is_empty());
    assert!(
        line.ends_with(
            "isn't in sync with your other computers yet. Run `ck setup join` to finish."
        ),
        "{line}"
    );
}

/// Trying the hub now would only wait and fail.
#[tokio::test]
async fn join_after_a_scan_leaves_the_hub_while_nobody_can_be_reached() {
    let mut waits = added(&[("Build box", false)]);
    waits.waits_until_ms = Some(1_798_740_900_000);
    let mut waits_alone = waits.clone();
    waits_alone.works_with.clear();
    let off = format!(
        "{IN_ACCOUNT} Build box connects when it's on. Then run `ck setup join` to finish."
    );
    for (has_nothing, added, end) in [
        (
            true,
            waits.clone(),
            "After that, run `ck setup join` to keep this computer in sync with them.",
        ),
        (
            false,
            waits,
            "After that, run `ck setup join` to keep this computer in sync with them.",
        ),
        (true, added(&[("Build box", false)]), &off),
        (true, waits_alone, "It goes on by itself then."),
    ] {
        let mut flow = Fake::new("connected", 1, &[], &[]);
        flow.has_nothing = has_nothing;
        let line = after(&mut flow, Outcome::Added(added)).await;
        assert!(line.ends_with(end), "{line}");
        assert!(flow.questions.is_empty() && flow.commands.is_empty() && flow.notices.is_empty());
        assert!(
            flow.scheduled.is_empty(),
            "the enrollment time was not reported"
        );
        // The others are only out of reach, so this computer doesn't become the hub.
        assert_eq!(flow.became_first, 0);
    }
}

#[tokio::test]
async fn join_after_a_scan_saves_the_wait_on_an_empty_computer() {
    let mut flow = Fake::new("connected", 1, &[], &[]);
    flow.has_nothing = true;
    flow.enrolled_at = Some(123_456);
    let mut waits = added(&[("Build box", false)]);
    waits.waits_until_ms = Some(1_798_740_900_000);
    let line = after_adding(&mut flow, &waits).await;
    assert!(line.ends_with(JOINS_LATER), "{line}");
    assert_eq!(flow.scheduled, [waits.waits_until_ms]);
    assert!(flow.commands.is_empty());
}

#[tokio::test]
async fn join_when_the_first_computer_has_no_hub_schedules_and_keeps_retrying() {
    let first = "pine-laptop";
    let membership = added(&[(first, true)]);
    let mut flow = Fake::new("connected", 0, &[], &[0]);
    flow.has_nothing = true;
    flow.enrolled_at = Some(123_456);
    flow.hub = Some(ck_hub::SetupHub {
        paired: vec![(BOX.into(), first.into())],
        first_needed: Some(BOX.into()),
        ..Default::default()
    });
    let pending = after_accepting(&mut flow, &membership).await;
    assert_eq!(pending.terminal.as_deref(), Some("pine-laptop isn't set up as your first computer yet. Run `ck setup join` there, and this computer follows by itself."));
    assert_eq!(
        json!(pending.hub),
        json!({"state":"later", "sentence":"pine-laptop isn't set up as your first computer yet. Finish its setup, and this computer follows by itself."})
    );
    assert_eq!(flow.scheduled, [None]);
    assert_eq!(flow.clears_retry, 0);
    assert!(flow.commands.is_empty() && flow.questions.is_empty());

    flow.hub = Some(ck_hub::SetupHub {
        paired: vec![(BOX.into(), first.into())],
        target: Some(ck_hub::SetupHubTarget {
            fingerprint: BOX.into(),
            via: BOX.into(),
        }),
        ..Default::default()
    });
    let devices = flow.read(callosum::DEVICES_READ).await;
    let done = finish_acceptance(&mut flow, &membership, devices).await;
    assert!(matches!(done.hub, Hub::Shared { .. }));
    assert_eq!(flow.commands, [["hub", "join", BOX, "--after-pairing"]]);
    assert_eq!(flow.clears_retry, 1);
    assert!(flow.questions.is_empty());
}

#[tokio::test]
async fn join_does_not_promise_to_follow_if_it_could_not_schedule_a_retry() {
    let mut flow = Fake::new("connected", 0, &[], &[]);
    flow.has_nothing = true;
    flow.enrolled_at = Some(123_456);
    flow.keeps_retry = false;
    flow.interactive = false;
    flow.hub = Some(ck_hub::SetupHub {
        paired: vec![(BOX.into(), "pine-laptop".into())],
        first_needed: Some(BOX.into()),
        ..Default::default()
    });
    let pending = after_accepting(&mut flow, &added(&[("pine-laptop", true)])).await;
    assert_eq!(flow.scheduled, [None]);
    assert_eq!(
        json!(pending.hub),
        json!({"state":"failed", "sentence":"pine-laptop isn't set up as your first computer yet."})
    );
    assert!(flow.commands.is_empty() && flow.questions.is_empty());
}

#[tokio::test]
async fn join_for_the_window_lists_all_candidates_when_no_hub_is_known() {
    let mut flow = Fake::new("connected", 2, &[], &[]);
    flow.interactive = false;
    flow.hub = Some(ck_hub::SetupHub {
        paired: vec![(PC.into(), "Studio".into()), (BOX.into(), "Studio".into())],
        ..Default::default()
    });
    let result = after_accepting(&mut flow, &added(&[("Studio", true)])).await;
    let Hub::Question { choices, .. } = result.hub else {
        panic!("a person's choice is needed")
    };
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.to.as_str())
            .collect::<Vec<_>>(),
        [BOX, PC]
    );
    assert_ne!(choices[0].name, choices[1].name);
    assert!(choices
        .iter()
        .all(|choice| choice.name.starts_with("Studio")));
    assert!(flow.questions.is_empty() && flow.commands.is_empty());
}

/// Somebody who began with the phone has no other computer that could be the hub.
#[tokio::test]
async fn join_after_a_scan_makes_a_computer_that_is_alone_its_own_hub() {
    let done = super::super::HUB_COMPLETED;
    let not_done = "Main computer: not done — the message bus did not answer.";
    for (step, end) in [
        (
            Some(HubStep::Completed { message: done }),
            format!("{IN_ACCOUNT} {done}"),
        ),
        (
            Some(HubStep::Failed {
                message: not_done.into(),
            }),
            format!("{IN_ACCOUNT} {not_done}"),
        ),
        (None, IN_ACCOUNT.to_owned()),
    ] {
        let mut flow = Fake::new("connected", 0, &[], &[]);
        flow.own_hub = step;
        assert_eq!(after(&mut flow, Outcome::Added(added(&[]))).await, end);
        assert_eq!(flow.became_first, 1);
        assert!(flow.questions.is_empty() && flow.commands.is_empty());
    }
}

#[tokio::test]
async fn join_with_a_code_ends_with_what_is_true() {
    for (outcome, end) in [
        (
            Outcome::LeavesByCommand("Run `ck account logout` in a terminal.".into()),
            "Run `ck account logout` in a terminal.",
        ),
        (
            Outcome::Later,
            "Add this computer to your others: run `ck setup join`.",
        ),
        (
            Outcome::NotConfirmed,
            "Run `ck setup join` and press Go on, so that this computer works with your others.",
        ),
        (
            Outcome::AlreadyAdded(Some("olga@example.com".into())),
            "This computer is in olga@example.com's account already.",
        ),
    ] {
        let mut flow = Fake::new("connected", 1, &[], &[]);
        flow.has_nothing = true;
        assert_eq!(after(&mut flow, outcome).await, end);
        assert!(flow.questions.is_empty() && flow.commands.is_empty());
    }

    // Without a code, and after the sign-in, the pairing one by one follows.
    let mut flow = Fake::new("not_enrolled", 1, &[1], &[]);
    after(&mut flow, Outcome::WithoutCode).await;
    assert_eq!(flow.questions[0].title, "Sign in to join");
    let mut flow = Fake::new("waiting_for_approval", 1, &[1], &[]);
    after(&mut flow, Outcome::SignedIn).await;
    assert_eq!(flow.questions.len(), 1);
    assert_eq!(flow.questions[0].title, "Pair with a computer");
}

/// On a computer with nothing of its own, the pairing is the last thing that the
/// person confirms.
#[tokio::test]
async fn join_right_after_a_pairing_asks_nothing_more_on_a_computer_that_has_nothing() {
    let unasked = ["hub", "join", BOX, "--after-pairing"];
    for (source, line) in [
        (
            "peer",
            "Joined your other computers. This computer is in sync with Build box.",
        ),
        (
            "self",
            "Joined your other computers. Build box uses this computer as its main computer.",
        ),
    ] {
        let mut flow = Fake::new("connected", 1, &[0], &[0, 0]);
        flow.has_nothing = true;
        flow.hub_source = json!(source);
        assert_eq!(join(&mut flow).await, line);
        assert_eq!(flow.questions.len(), 1, "only the pairing is asked about");
        assert_eq!(flow.commands[1], unasked);
    }

    // With projects of its own, the computer is asked as before.
    let mut flow = Fake::new("connected", 1, &[0, 0], &[0, 0]);
    join(&mut flow).await;
    assert_eq!(flow.questions.len(), 2);
    assert_eq!(flow.commands[1], unasked[..3]);

    // So is one whose pairing is from an earlier run: nobody has just confirmed it.
    let mut flow = Fake::new("connected", 0, &[0], &[0]);
    flow.has_nothing = true;
    flow.hub = Some(ck_hub::SetupHub {
        paired: vec![(BOX.into(), "Build box".into())],
        ..Default::default()
    });
    join(&mut flow).await;
    assert_eq!(flow.questions.len(), 1);
    assert_eq!(flow.commands, [&unasked[..3]]);
}

#[tokio::test]
async fn join_offers_one_list_and_ends_when_the_person_goes_on() {
    // The second computer, yes; then "No, go on"; then its hub, which fails.
    let mut flow = Fake::new("connected", 2, &[1, 0, 1, 0], &[0, 1]);
    let line = join(&mut flow).await;
    assert_eq!(
        flow.questions[0].choices,
        ["Build box (Linux)", "Studio PC (Windows)", "None now"]
    );
    assert_eq!(flow.questions[0].selected, 0);
    assert_eq!(
        flow.questions[1].body[0],
        "Pair with Studio PC (Windows) now?"
    );
    assert_eq!(
        flow.questions[1].choices,
        ["Pair now", "Choose another computer"]
    );
    assert_eq!(
        flow.questions[2].choices,
        ["Build box (Linux)", "No, go on"]
    );
    assert_eq!(flow.questions[2].selected, 1);
    assert_eq!(
        flow.questions[3].body[0],
        "Use Studio PC as the main computer of this one?"
    );
    assert_eq!(flow.questions.len(), 4);
    assert_eq!(
        flow.commands,
        [
            vec!["callosum", "pair", "--computer", PC],
            vec!["hub", "join", PC]
        ]
    );
    // A computer that the person didn't choose isn't unfinished.
    assert_eq!(
        line,
        "Join your other computers: choose the main computer. Run `ck setup join` to finish."
    );
}

#[tokio::test]
async fn join_with_none_chosen_leaves_one_line_and_not_one_for_each_computer() {
    for answers in [&[2][..], &[][..]] {
        let mut flow = Fake::new("connected", 2, answers, &[]);
        let line = join(&mut flow).await;
        assert_eq!(flow.questions.len(), 1);
        assert!(flow.commands.is_empty());
        assert_eq!(line, "Join your other computers: pair with your other computers / choose the main computer. Run `ck setup join` to finish.");
    }
}

#[tokio::test]
async fn join_goes_back_to_the_list_after_a_change_of_mind_and_after_a_failed_pairing() {
    let mut flow = Fake::new("connected", 2, &[0, 1, 1, 0, 1, 0, 1], &[2, 0]);
    let line = join(&mut flow).await;
    let titles: Vec<_> = flow.questions.iter().map(|q| q.body[0].as_str()).collect();
    let list = "Which of your computers do you want to pair with? Choose one that you can use now.";
    assert_eq!(titles[0], list);
    assert_eq!(titles[1], "Pair with Build box (Linux) now?");
    assert_eq!(titles[2], list);
    assert_eq!(titles[3], "Pair with Studio PC (Windows) now?");
    // The pairing failed, and the same computer can be chosen again.
    assert_eq!(titles[4], list);
    assert_eq!(titles[5], "Pair with Studio PC (Windows) now?");
    assert_eq!(titles[6], "Do you want to pair with another computer?");
    assert_eq!(
        flow.notices,
        ["Not paired with Studio PC. Run `ck setup join` to try again."]
    );
    // It worked in the end, so its failure isn't left in the summary.
    assert!(!line.contains("pair with"), "{line}");
}

#[tokio::test]
async fn join_shows_connected_computers_first_and_the_rest_in_steps() {
    let mut flow = Fake::new("connected", 0, &[LISTED, LISTED, 0, 1, LISTED + 1], &[]);
    let rows: Vec<Value> = (0..8)
        .map(|n| {
            let mut row = json!({
                "fingerprint": format!("{n:032x}"), "name": format!("Box {n}"),
                "platform": "linux", "state": "available",
            });
            match n {
                7 => row["online"] = json!(true),
                5 => (row["online"], row["last_seen_ms"]) = (json!(false), json!(1)),
                _ => row["online"] = json!(false),
            }
            row
        })
        .collect();
    flow.candidates["devices"] = json!(rows);
    join(&mut flow).await;
    let choices = &flow.questions[0].choices;
    assert_eq!(choices.len(), LISTED + 2);
    assert_eq!(choices[0], "Box 7 (Linux), connected now");
    assert!(choices[1].starts_with("Box 5 (Linux), last seen "));
    assert_eq!(choices[2], "Box 0 (Linux), not connected");
    assert_eq!(choices[LISTED], "Show more computers");
    assert_eq!(
        flow.questions[1].choices,
        [
            "Box 4 (Linux), not connected",
            "Box 6 (Linux), not connected",
            "Show more computers",
            "None now"
        ]
    );
}

#[test]
fn join_says_when_a_computer_was_last_there_only_if_that_is_known() {
    let row = |online, last_seen_ms| Candidate {
        fingerprint: BOX.into(),
        name: "Build box".into(),
        platform: "linux".into(),
        state: "available".into(),
        online,
        last_seen_ms,
    };
    let now = 100 * DAY_MS;
    for (online, at, text) in [
        (None, None, ""),
        (Some(true), None, ", connected now"),
        (Some(false), None, ", not connected"),
        (Some(false), Some(now - 1), ", last seen today"),
        (Some(false), Some(now - DAY_MS), ", last seen yesterday"),
        (
            Some(false),
            Some(now - 9 * DAY_MS),
            ", last seen 9 days ago",
        ),
        // The other computer's clock is ahead.
        (Some(false), Some(now + DAY_MS), ", last seen today"),
    ] {
        assert_eq!(seen(&row(online, at), now), text);
    }
}

/// Without "Verify it's you", every pairing ends as refused.
#[tokio::test]
async fn join_offers_no_pairing_where_nobody_can_confirm_it() {
    let mut flow = Fake::new("connected", 2, &[], &[]);
    flow.cannot_confirm = Some("CortexKit can't ask whether it's you.");
    let line = join(&mut flow).await;
    assert!(flow.questions.is_empty());
    assert!(flow.commands.is_empty());
    assert_eq!(
        flow.notices,
        ["You can't pair this computer yet. CortexKit can't ask whether it's you."]
    );
    assert!(line.contains("pair with your other computers"), "{line}");

    // Nothing to pair with, nothing to say.
    let mut flow = Fake::new("connected", 0, &[], &[]);
    flow.cannot_confirm = Some("CortexKit can't ask whether it's you.");
    join(&mut flow).await;
    assert!(flow.notices.is_empty());
}

/// A computer that was set up again has a second entry with the same name.
#[tokio::test]
async fn join_names_computers_with_the_same_name_by_their_fingerprint() {
    let mut flow = Fake::new("connected", 2, &[1, 0], &[2]);
    flow.candidates["devices"][1]["name"] = json!("Build box");
    let line = join(&mut flow).await;
    assert_eq!(
        flow.questions[0].choices[..2],
        [
            "Build box (Linux) · 02d449a3",
            "Build box (Windows) · 84126d0d"
        ]
    );
    let body = &flow.questions[1].body;
    assert!(
        body[0].ends_with(&format!("this one's fingerprint is {PC}.")),
        "{}",
        body[0]
    );
    assert!(body[1].starts_with("On Build box · 84126d0d, "));
    // This computer's own name is there only once.
    assert!(body[1].contains("`ck callosum pair --computer \"New Mac\"`"));
    assert_eq!(
        flow.notices,
        ["Not paired with Build box · 84126d0d. Run `ck setup join` to try again."]
    );
    assert!(line.contains("pair with Build box · 84126d0d"));
    assert!(!line.contains(BOX), "{line}");

    // An old entry of this computer itself: the command names it by fingerprint.
    let mut flow = Fake::new("connected", 1, &[1], &[]);
    flow.candidates["devices"][0]["name"] = json!("New Mac");
    join(&mut flow).await;
    let body = &flow.questions[0].body;
    assert!(body[0].contains(BOX), "{}", body[0]);
    assert!(body[1].contains("`ck callosum pair --computer fedcba9876543210fedcba9876543210`"));

    // Two servers with one name: the hub question and the end name the other one's key, too.
    let mut flow = Fake::new("connected", 1, &[0, 0], &[0, 0]);
    flow.candidates["devices"][0]["name"] = json!("New Mac");
    let line = join(&mut flow).await;
    assert_eq!(
        flow.questions[1].body,
        ["Use New Mac · 02d449a3 as the main computer of this one?"]
    );
    assert!(
        line.ends_with("This computer is in sync with New Mac · 02d449a3."),
        "{line}"
    );
}

#[tokio::test]
async fn join_skips_completed_steps_and_can_choose_an_unknown_hub() {
    let paired = vec![
        (BOX.into(), "Build box".into()),
        (PC.into(), "Studio PC".into()),
    ];
    let mut flow = Fake::new("connected", 0, &[], &[]);
    let on_hub = |paired: &Vec<(String, String)>| ck_hub::SetupHub {
        paired: paired.clone(),
        target: Some(ck_hub::SetupHubTarget {
            fingerprint: PC.into(),
            via: BOX.into(),
        }),
        joined: true,
        ..Default::default()
    };
    flow.hub = Some(on_hub(&paired));
    let done =
        "Joined your other computers. This computer already uses Studio PC as its main computer.";
    assert_eq!(join(&mut flow).await, done);
    assert!(flow.questions.is_empty());
    assert!(flow.commands.is_empty());

    // It's on the hub, and a pairing is still open.
    let mut flow = Fake::new("connected", 1, &[0], &[2]);
    flow.hub = Some(on_hub(&paired));
    assert_eq!(
        join(&mut flow).await,
        "This computer already uses Studio PC as its main computer. Join your other computers: pair with Build box. Run `ck setup join` to finish."
    );

    let mut flow = Fake::new("connected", 0, &[1, 0], &[0]);
    flow.hub = Some(ck_hub::SetupHub {
        paired,
        ..Default::default()
    });
    assert_eq!(
        join(&mut flow).await,
        "Joined your other computers. This computer is in sync with Studio PC."
    );
    assert_eq!(
        flow.questions[0].choices,
        ["Build box", "Studio PC", "Skip"]
    );
    assert_eq!(flow.commands, [["hub", "join", PC]]);
}

#[cfg(unix)]
#[test]
fn join_foreground_program_preserves_each_owners_exit_codes() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp = tempfile::tempdir().unwrap();
    let ck = temp.path().join("ck");
    for (args, codes) in [
        (&["account", "login", "--pair"][..], &[0, 1, 3, 4][..]),
        (&["callosum", "pair", "--computer", BOX][..], &[0, 1, 2][..]),
        (&["hub", "join", PC][..], &[0, 1][..]),
    ] {
        for &code in codes {
            let script = format!(
                "#!/bin/sh\n[ \"$*\" = '{}' ] || exit 99\nexit {code}\n",
                args.join(" ")
            );
            fs::write(&ck, script).unwrap();
            fs::set_permissions(&ck, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(run_command(&ck, None, args).unwrap(), Some(code));
        }
    }
}

#[test]
fn join_plain_questions_match_the_terminal_prompts() {
    for (question, expected) in [
        (sign_in_question(), "Sign in to your CortexKit account now to join your other computers?\n  1. Sign in now\n  2. Skip for now\nChoose an answer [1]: "),
        (pair_question("Build box", "Linux", None, "\"New Mac\"", "Skip"), "Pair with Build box (Linux) now?\nOn Build box, open the Alfonso app's Computers screen or run `ck callosum pair --computer \"New Mac\"`, then confirm the same 6-digit code on both computers.\n  1. Pair now\n  2. Skip\nChoose an answer [1]: "),
        (choose_hub_question(&BTreeMap::from([(BOX.into(), "Build box".into()), (PC.into(), "Studio PC".into())])), "Which of your computers is the main computer?\n  1. Build box\n  2. Studio PC\n  3. Skip\nChoose an answer [1]: "),
        (hub_question("Build box"), "Use Build box as the main computer of this one?\n  1. Use it\n  2. Skip\nChoose an answer [1]: "),
    ] {
        let mut out = Vec::new();
        assert_eq!(ask_plain(&question, &mut b"\n".as_slice(), &mut out).unwrap(), Some(0));
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }
}
