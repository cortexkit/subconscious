use std::collections::VecDeque;

use super::*;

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
            candidates: json!({"registry":"synced","devices":devices,"automatic_shares":[{"module":"ckbus","share":"hub","label":"Join this message hub"}]}),
            hub: None,
            questions: Vec::new(),
            answers: answers.iter().copied().collect(),
            exits: exits.iter().copied().collect(),
            commands: Vec::new(),
            notices: Vec::new(),
        }
    }
}

impl Join for Fake<'_> {
    async fn read(&mut self, method: &str) -> Option<Value> {
        match method {
            callosum::DEVICES_READ => Some(json!({"devices":[],"self":{
                "fingerprint":"fedcba9876543210fedcba9876543210","account_name":"New Mac","rendezvous":self.state,
            }})),
            CANDIDATES_READ => Some(self.candidates.clone()),
            _ => panic!("unexpected method {method}"),
        }
    }

    async fn hub(&mut self, _: &Value) -> ck_hub::SetupHub {
        self.hub.take().unwrap_or_default()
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
            assert_eq!(line, DONE);
        } else {
            assert_eq!(flow.questions.len(), 1);
            assert_eq!(flow.commands.len(), 1);
            assert_eq!(line, "Join your other computers: pair with Build box / join the hub. Run `ck setup join` to finish.");
        }
    }
}

#[tokio::test]
async fn join_offers_two_candidates_and_retries_only_the_hub_or_skipped_pair() {
    let mut flow = Fake::new("connected", 2, &[1, 0, 0], &[0, 1]);
    let line = join(&mut flow).await;
    assert_eq!(flow.questions.len(), 3);
    assert_eq!(
        flow.questions[1].body[0],
        "Pair with Studio PC (Windows) now?"
    );
    assert_eq!(
        flow.questions[2].body[0],
        "Use Studio PC's message hub for this computer?"
    );
    assert_eq!(
        flow.commands,
        [
            vec!["callosum", "pair", "--computer", PC],
            vec!["hub", "join", PC]
        ]
    );
    assert_eq!(line, "Join your other computers: pair with Build box / join the hub. Run `ck setup join` to finish.");
}

/// A computer that was set up again has a second entry with the same name.
#[tokio::test]
async fn join_names_computers_with_the_same_name_by_their_fingerprint() {
    let mut flow = Fake::new("connected", 2, &[1, 0], &[2]);
    flow.candidates["devices"][1]["name"] = json!("Build box");
    let line = join(&mut flow).await;
    for (question, fingerprint) in flow.questions.iter().zip([BOX, PC]) {
        assert!(
            question.body[0].ends_with(&format!("this one's fingerprint is {fingerprint}.")),
            "{}",
            question.body[0]
        );
        // This computer's own name is there only once.
        assert!(question.body[1].contains("`ck callosum pair --computer \"New Mac\"`"));
    }
    assert_eq!(
        flow.notices,
        [format!(
            "Not paired with Build box ({PC}). Run `ck setup join` to try again."
        )]
    );
    assert!(line.contains(&format!(
        "pair with Build box ({BOX}) / pair with Build box ({PC})"
    )));

    // An old entry of this computer itself: the command names it by fingerprint.
    let mut flow = Fake::new("connected", 1, &[1], &[]);
    flow.candidates["devices"][0]["name"] = json!("New Mac");
    join(&mut flow).await;
    let body = &flow.questions[0].body;
    assert!(body[0].contains(BOX), "{}", body[0]);
    assert!(body[1].contains("`ck callosum pair --computer fedcba9876543210fedcba9876543210`"));
}

#[tokio::test]
async fn join_skips_completed_steps_and_can_choose_an_unknown_hub() {
    let paired = vec![
        (BOX.into(), "Build box".into()),
        (PC.into(), "Studio PC".into()),
    ];
    let mut flow = Fake::new("connected", 0, &[], &[]);
    flow.hub = Some(ck_hub::SetupHub {
        paired: paired.clone(),
        joined: true,
        ..Default::default()
    });
    assert_eq!(join(&mut flow).await, DONE);
    assert!(flow.questions.is_empty());
    assert!(flow.commands.is_empty());

    let mut flow = Fake::new("connected", 0, &[1, 0], &[0]);
    flow.hub = Some(ck_hub::SetupHub {
        paired,
        ..Default::default()
    });
    assert_eq!(join(&mut flow).await, DONE);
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
        (pair_question("Build box", "Linux", None, "\"New Mac\""), "Pair with Build box (Linux) now?\nOn Build box, open the Alfonso app's Computers screen or run `ck callosum pair --computer \"New Mac\"`, then confirm the same 6-digit code on both computers.\n  1. Pair now\n  2. Skip\nChoose an answer [1]: "),
        (choose_hub_question(&BTreeMap::from([(BOX.into(), "Build box".into()), (PC.into(), "Studio PC".into())])), "Which paired computer holds your message hub?\n  1. Build box\n  2. Studio PC\n  3. Skip\nChoose an answer [1]: "),
        (hub_question("Build box"), "Use Build box's message hub for this computer?\n  1. Join the hub\n  2. Skip\nChoose an answer [1]: "),
    ] {
        let mut out = Vec::new();
        assert_eq!(ask_plain(&question, &mut b"\n".as_slice(), &mut out).unwrap(), Some(0));
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }
}
