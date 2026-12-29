use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{Arc, Mutex},
};

use serde_json::{json, Value};
use subc_client_rs::CallError;
use subc_control::machine::MachineStatusReply;
use subc_core::{
    machine::vault::{Check, Way},
    stack::StackResult,
};

use super::{
    decide::{
        decide, Again, Choice, CopiedVault, Key, KeysOpen, Outcome, Person, Reply, Secret, Seen,
        Service, Step, Tried, STORE_UNAVAILABLE, UNLOCK_THE_STORE,
    },
    problem::Problem,
    stream::{self, App},
    view,
};

/// Recorded from the real service.
fn sample(name: &str) -> Value {
    let samples: Value = serde_json::from_str(include_str!(
        "../../../../../vectors/machine-copy-v1/control.json"
    ))
    .unwrap();
    samples[name].clone()
}

fn status(name: &str) -> MachineStatusReply {
    serde_json::from_value(sample(name)["response"].clone()).unwrap()
}

/// `name` with the vault's step still to do, as the service recorded that step.
fn undecided(name: &str, begun: &str) -> MachineStatusReply {
    let mut status = sample(name)["response"].clone();
    status["pending"] = sample(begun)["response"]["pending"].clone();
    serde_json::from_value(status).unwrap()
}

fn refused(name: &str) -> Problem {
    let body = serde_json::from_value(sample(name)["error"].clone()).unwrap();
    Problem::from_call(&CallError::Module(body))
}

fn unwrapped(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn every_state_says_what_the_person_can_do() {
    let copied = unwrapped(&view::text(&status("copied")));
    assert!(copied.starts_with(
        "This CortexKit was copied from another computer. Nothing runs here until you say which one counts. ck machine replaces-old This computer replaces the old one."
    ), "{copied}");
    assert!(copied.contains(view::REPLACES_OLD), "{copied}");
    assert!(
        copied.contains(&format!("ck machine keep-both {}", view::KEEP_BOTH)),
        "{copied}"
    );

    for (pending, go_on) in [
        (undecided("copied", "begin-yes"), "replaces-old"),
        (undecided("replaced", "take-its-place-back"), "use-again"),
    ] {
        let text = unwrapped(&view::text(&pending));
        assert!(text.contains("isn't finished"), "{text}");
        let go_on = format!("Go on: ck machine {go_on} ");
        assert!(text.contains(&go_on), "{text}");
        assert!(text.contains("Decide again: ck machine undecide"), "{text}");
        assert!(!text.contains("keep-both"), "{text}");
    }

    let mut different_key = status("replaced");
    different_key.replaced.as_mut().unwrap().same_key = false;
    let replaced = unwrapped(&view::text(&different_key));
    // The recorded time is 27 December 2026, at some hour of this computer.
    assert!(
        replaced.starts_with("Another computer took this one's place on 2"),
        "{replaced}"
    );
    assert!(replaced.contains("December 2026. Nothing runs here. ck machine use-again"));
    assert!(replaced.contains("ck machine keep-both"), "{replaced}");
    assert!(
        replaced.contains("only if you've removed the other one from your account"),
        "{replaced}"
    );
    let same_key = view::text(&status("replaced"));
    assert!(!same_key.contains("only if you've removed"), "{same_key}");

    let sign_in = unwrapped(&view::text(&status("needs-sign-in")));
    assert_eq!(sign_in, "One step is left before CortexKit runs here. ck account login --pair Your other computer goes on until you have signed in here. Then it stops, and everything starts here. ck machine undecide Leave it as it was: the other computer counts.");

    assert_eq!(
        view::text(&status("ok")),
        "This computer counts. Your account hears it as soon as Connected Devices is signed in.\nmachine id: 0123456789abcdef0123456789abcdef"
    );
    let mut settled = sample("ok")["response"].clone();
    settled.as_object_mut().unwrap().remove("pending");
    for ordinary in [serde_json::from_value(settled).unwrap(), status("unknown")] {
        assert_eq!(
            view::text(&ordinary),
            "machine id: 0123456789abcdef0123456789abcdef"
        );
    }
}

#[test]
fn a_released_program_offers_no_way_back_to_a_replaced_computer() {
    let replaced = status("replaced");
    let text = unwrapped(&view::text_with(&replaced, false));
    assert!(text.contains("isn't possible yet"), "{text}");
    assert!(!text.contains("ck machine"), "{text}");
    assert!(view::can_with(&replaced, false).is_empty());
    assert_eq!(view::can_with(&status("copied"), false), ["replaces_old"]);
    assert!(view::text_with(&status("copied"), false).contains("ck machine replaces-old"));

    for name in ["copied", "replaced"] {
        let sample = |name: String| -> Value {
            let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../vectors/ck-machine-v1");
            serde_json::from_slice(&std::fs::read(folder.join(name)).unwrap()).unwrap()
        };
        let mut said = sample(format!("status-{name}.json"));
        let status = serde_json::from_value(said.clone()).unwrap();
        said["can"] = json!(view::can_with(&status, false));
        assert_eq!(said, sample(format!("status-{name}-closed.json")));
    }

    let refusal = subc_protocol::ErrorBody::new(
        subc_daemon::MACHINE_USE_AGAIN_NOT_YET,
        "The service's words.",
    );
    let problem = Problem::from_call(&CallError::Module(refusal));
    assert_eq!(problem.code, "machine_use_again_not_yet");
    assert_eq!(problem.fields()["causes"][0]["code"], problem.code);
    assert_eq!(problem.next, Some("ck upgrade"));
}

#[test]
fn json_adds_what_the_person_and_this_program_can_do() {
    for (name, choices) in [
        ("copied", json!(["replaces_old", "keep_both"])),
        ("replaced", json!(["use_again", "keep_both"])),
        ("ok", json!([])),
        ("unknown", json!([])),
        ("needs-sign-in", json!([])),
    ] {
        let mut expected = sample(name)["response"].clone();
        expected["choices"] = choices;
        expected["can"] = json!(["replaces_old", "use_again"]);
        if name == "needs-sign-in" {
            expected["next"] = json!(["sign_in", "undecide"]);
        }
        assert_eq!(super::status_json(&status(name)).unwrap(), expected);
    }
}

/// A service and a vault that write down what they were asked. The service keeps
/// its state, as the real one does over a restart.
#[derive(Default)]
struct World {
    asked: Vec<&'static str>,
    status: Value,
    begin: Option<Problem>,
    checks: VecDeque<Check>,
    tries: VecDeque<Tried>,
    /// `ck` ends right after this many calls.
    ends_after: Option<usize>,
}

#[derive(Clone)]
struct Stand(Arc<Mutex<World>>);

impl Stand {
    fn new(name: &str, checks: &[Check]) -> Self {
        Self(Arc::new(Mutex::new(World {
            status: sample(name)["response"].clone(),
            checks: checks.iter().cloned().collect(),
            ..World::default()
        })))
    }

    fn set(&self, change: impl FnOnce(&mut World)) {
        change(&mut self.0.lock().unwrap());
    }

    fn call<T>(&self, name: &'static str, act: impl FnOnce(&mut World) -> T) -> T {
        let (result, ends) = {
            let mut world = self.0.lock().unwrap();
            world.asked.push(name);
            let result = act(&mut world);
            (result, world.ends_after == Some(world.asked.len()))
        };
        assert!(!ends, "ck was ended here");
        result
    }

    fn asked(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.0.lock().unwrap().asked)
    }

    fn state(&self) -> String {
        let world = self.0.lock().unwrap();
        world.status["state"].as_str().unwrap().into()
    }

    fn waits(&self) -> bool {
        self.0.lock().unwrap().status["pending"]["step"] == "vault"
    }
}

impl Service for Stand {
    async fn status(&mut self) -> Result<MachineStatusReply, Problem> {
        self.call("status", |world| {
            Ok(serde_json::from_value(world.status.clone()).unwrap())
        })
    }

    async fn begin(&mut self) -> Result<(), Problem> {
        self.call("begin", |world| {
            if let Some(problem) = world.begin.take() {
                return Err(problem);
            }
            world.status["pending"] = sample("begin-yes")["response"]["pending"].clone();
            Ok(())
        })
    }

    async fn finish(&mut self, _: KeysOpen) -> Result<(), Problem> {
        self.call("finish", |world| {
            assert_eq!(world.status["pending"]["step"], "vault");
            let replaced = world.status["replaced"].clone();
            world.status = sample("ok")["response"].clone();
            if replaced["same_key"] == true {
                world.status["replaced"] = replaced;
                world.status["state"] = json!("needs_sign_in");
            }
            Ok(())
        })
    }

    async fn drop_decision(&mut self) -> Result<(), Problem> {
        self.call("drop", |world| {
            world.status.as_object_mut().unwrap().remove("pending");
            Ok(())
        })
    }

    fn wait_for_modules(
        &mut self,
        sign_in: bool,
        seen: &mut dyn FnMut(&StackResult),
    ) -> StackResult {
        self.call("wait", |world| {
            assert_eq!(sign_in, world.status["state"] == "needs_sign_in");
            let mut result = StackResult::default();
            result.unhealthy.push("aft".into());
            seen(&result);
            result.unhealthy.clear();
            seen(&result);
            result
        })
    }
}

impl CopiedVault for Stand {
    fn check(&mut self) -> Check {
        self.call("check", |world| {
            world.checks.pop_front().unwrap_or(Check::Opens)
        })
    }

    fn open_with(&mut self, key: Key) -> Tried {
        let name = match key {
            Key::Words(words) => {
                assert_eq!(words.as_bytes(), WORDS.as_bytes());
                "recover"
            }
            Key::AskedByTheVault(_) => "recover",
            Key::Password(password) => {
                assert_eq!(password.as_bytes(), PASSWORD.as_bytes());
                "unlock"
            }
        };
        self.call(name, |world| world.tries.pop_front().unwrap_or(Tried::Done))
    }
}

const WORDS: &str = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty more of the words";
const PASSWORD: &str = "a long pass phrase";

#[derive(Default)]
struct Answers {
    replies: VecDeque<Reply>,
    questions: Vec<(String, Vec<Way>, Option<Again>)>,
    steps: Vec<Step>,
}

impl Answers {
    fn with(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            ..Self::default()
        }
    }
}

impl Person for Answers {
    fn begins(&mut self, _: Option<&MachineStatusReply>) {}
    fn step(&mut self, step: Step) {
        self.steps.push(step);
    }
    fn ask_for_a_key(&mut self, reason: &str, ways: &[Way], again: Option<Again>) -> Reply {
        self.questions.push((reason.into(), ways.into(), again));
        self.replies.pop_front().expect("an unexpected question")
    }
    fn waits_for(&mut self, _: &StackResult) {}
}

fn closed() -> Check {
    Check::Closed {
        reason: "key_missing".into(),
        ways: vec![Way::RecoveryKey, Way::Password],
    }
}

fn words() -> Reply {
    Reply::Use(Key::Words(Secret::new(WORDS.into())))
}

async fn go(stand: &Stand, person: &mut Answers) -> Outcome {
    let (mut service, mut vault) = (stand.clone(), stand.clone());
    decide(&Seen::default(), &mut service, &mut vault, person).await
}

#[tokio::test]
async fn the_decision_is_finished_only_after_this_runs_check_said_that_the_keys_open() {
    for name in ["copied", "replaced"] {
        let stand = Stand::new(name, &[Check::Opens]);
        if name == "replaced" {
            stand.set(|world| world.status["replaced"]["same_key"] = json!(false));
        }
        let outcome = go(&stand, &mut Answers::default()).await;
        assert!(matches!(&outcome, Outcome::Counts { .. }), "{outcome:?}");
        assert_eq!(
            stand.asked(),
            ["status", "begin", "check", "finish", "status", "wait"]
        );
    }
    // Nothing to open counts as open.
    let stand = Stand::new("copied", &[Check::NoVault]);
    assert!(matches!(
        go(&stand, &mut Answers::default()).await,
        Outcome::Counts { .. }
    ));
}

#[tokio::test]
async fn a_replacement_with_the_same_key_needs_a_new_sign_in() {
    let stand = Stand::new("replaced", &[]);
    assert!(matches!(
        go(&stand, &mut Answers::default()).await,
        Outcome::SignIn { .. }
    ));
}

#[tokio::test]
async fn the_recovery_key_opens_the_vault_and_the_vault_is_asked_again() {
    let stand = Stand::new("copied", &[closed(), closed(), Check::Opens]);
    stand.set(|world| {
        world.tries = [Tried::Wrong(Way::RecoveryKey), Tried::Done, Tried::Done].into()
    });
    let mut person = Answers::with([words(), words(), words()]);
    let outcome = go(&stand, &mut person).await;
    assert!(matches!(outcome, Outcome::Counts { .. }), "{outcome:?}");
    assert_eq!(
        stand.asked(),
        [
            "status", "begin", "check", "recover", "recover", "check", "recover", "check",
            "finish", "status", "wait"
        ],
        "a recovery that says it worked isn't enough"
    );
    let again: Vec<_> = person.questions.iter().map(|asked| asked.2).collect();
    assert_eq!(
        again,
        [
            None,
            Some(Again::Wrong(Way::RecoveryKey)),
            Some(Again::StillClosed)
        ]
    );
    assert_eq!(person.questions[0].1, [Way::RecoveryKey, Way::Password]);
}

#[tokio::test]
async fn without_a_key_the_choice_is_taken_back_and_never_finished() {
    let nothing_helps = Check::Closed {
        reason: "key_missing".into(),
        ways: Vec::new(),
    };
    for (check, replies, questions) in [
        (closed(), vec![Reply::Neither], 1),
        (nothing_helps, Vec::new(), 0),
    ] {
        let stand = Stand::new("copied", &[check]);
        let mut person = Answers::with(replies);
        let outcome = go(&stand, &mut person).await;
        assert!(matches!(outcome, Outcome::TakenBack { .. }), "{outcome:?}");
        assert_eq!(stand.asked(), ["status", "begin", "check", "drop"]);
        assert_eq!(person.questions.len(), questions);
        assert!(!stand.waits());
        assert_eq!(stand.state(), "copied");
    }
}

/// A Linux computer that signs in by itself leaves its keyring locked. The person unlocks
/// it, and the same command goes on.
#[tokio::test]
async fn a_locked_password_store_leaves_the_choice_as_it_is() {
    for (ways, reply) in [
        (Vec::new(), None),
        (vec![Way::RecoveryKey], Some(Reply::Neither)),
        (vec![Way::RecoveryKey], Some(Reply::Nobody)),
    ] {
        let stand = Stand::new(
            "copied",
            &[Check::Closed {
                reason: STORE_UNAVAILABLE.into(),
                ways,
            }],
        );
        let mut person = Answers::with(reply);
        let questions = person.replies.len();
        let Outcome::Waits(problem) = go(&stand, &mut person).await else {
            panic!("the choice has to wait");
        };
        assert_eq!(problem.code, "vault_key_store_unavailable");
        assert!(problem.sentence.contains(UNLOCK_THE_STORE), "{problem:?}");
        assert_eq!(problem.next, Some("ck machine replaces-old"));
        assert_eq!(person.questions.len(), questions);
        assert_eq!(stand.asked(), ["status", "begin", "check"]);
        assert!(stand.waits());
    }
}

#[tokio::test]
async fn a_check_or_a_recovery_that_cant_tell_leaves_the_choice_as_it_is() {
    for (check, says) in [
        (Check::Unsure, "couldn't tell"),
        (Check::TooOld, "Update CortexKit first: ck upgrade"),
    ] {
        let stand = Stand::new("copied", &[check]);
        let Outcome::Waits(problem) = go(&stand, &mut Answers::default()).await else {
            panic!("the choice has to wait");
        };
        assert!(problem.sentence.contains(says), "{problem:?}");
        assert!(problem.next.is_some());
        assert_eq!(stand.asked(), ["status", "begin", "check"]);
        assert!(stand.waits());
    }
    for (reply, tried) in [
        (Some(words()), Tried::Failed(Way::RecoveryKey)),
        (Some(words()), Tried::Interrupted),
        (Some(Reply::Gone), Tried::Done),
        (Some(Reply::Nobody), Tried::Done),
    ] {
        let stand = Stand::new("copied", &[closed()]);
        stand.set(|world| world.tries = [tried].into());
        let outcome = go(&stand, &mut Answers::with(reply)).await;
        assert!(
            matches!(outcome, Outcome::Waits(_) | Outcome::Interrupted { .. }),
            "{outcome:?}"
        );
        let asked = stand.asked();
        assert!(
            !asked.contains(&"finish") && !asked.contains(&"drop"),
            "{asked:?}"
        );
        assert!(stand.waits());
    }
}

#[tokio::test]
async fn a_no_to_verify_its_you_asks_nothing_else() {
    for (name, says) in [
        (
            "begin-no",
            "You said no when CortexKit asked whether it's you. Nothing was changed.",
        ),
        ("begin-no-answer", "Nothing was done"),
        ("not-copied", "isn't waiting for a decision"),
    ] {
        let stand = Stand::new("copied", &[]);
        stand.set(|world| world.begin = Some(refused(name)));
        let Outcome::Refused(problem) = go(&stand, &mut Answers::default()).await else {
            panic!("{name} has to end it");
        };
        assert!(
            problem.sentence.contains(says) || name == "begin-no-answer",
            "{problem:?}"
        );
        assert_eq!(stand.asked(), ["status", "begin"], "{name}");
        assert_eq!(stand.state(), "copied");
    }
}

#[test]
fn without_verify_its_you_the_refusal_leads_to_its_setup() {
    let body = json!({"code": "operator_presence_unavailable", "message": "refused",
        "detail": {"reason": "operator_prompt_setup_required"}});
    let problem = Problem::from_call(&CallError::Module(serde_json::from_value(body).unwrap()));
    assert_eq!(problem.next, Some("ck setup operator-prompt"));
    assert!(problem.sentence.contains("ck setup operator-prompt"));
}

/// `ck` ends after any of its calls, and the same command goes on from there.
#[tokio::test]
async fn an_ended_run_goes_on_and_asks_the_vault_again() {
    // Each of the five calls of a run that finds the vault open.
    for ends_after in 1..=5 {
        let stand = Stand::new("copied", &[]);
        stand.set(|world| world.ends_after = Some(ends_after));
        let first = stand.clone();
        let ended = tokio::spawn(async move { go(&first, &mut Answers::default()).await }).await;
        assert!(
            ended.is_err(),
            "the run has to end after {ends_after} calls"
        );
        let before = stand.asked();
        assert_eq!(before.len(), ends_after);

        stand.set(|world| world.ends_after = None);
        let outcome = go(&stand, &mut Answers::default()).await;
        assert!(matches!(outcome, Outcome::Counts { .. }), "{outcome:?}");
        let asked = stand.asked();
        if before.contains(&"finish") {
            assert_eq!(asked, ["status", "wait"], "after {before:?}");
        } else {
            assert_eq!(
                asked,
                ["status", "begin", "check", "finish", "status", "wait"],
                "after {before:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_page_that_is_out_of_date_changes_and_asks_nothing() {
    let seen = |state: &str, replaced_at| Seen {
        state: Some(state.into()),
        replaced_at,
    };
    for (now, seen, fits) in [
        ("copied", seen("copied", None), true),
        ("copied", seen("replaced", Some(1_798_391_000_000)), false),
        ("replaced", seen("copied", None), false),
        ("replaced", seen("replaced", Some(1_798_391_000_000)), true),
        ("replaced", seen("replaced", Some(1_798_390_000_000)), false),
        ("ok", seen("copied", None), false),
    ] {
        let stand = Stand::new(now, &[]);
        let (mut service, mut vault) = (stand.clone(), stand.clone());
        let mut person = Answers::default();
        let outcome = decide(&seen, &mut service, &mut vault, &mut person).await;
        if fits {
            assert!(
                matches!(
                    (now, &outcome),
                    ("copied", Outcome::Counts { .. }) | ("replaced", Outcome::SignIn { .. })
                ),
                "{outcome:?}"
            );
            continue;
        }
        let Outcome::Refused(problem) = outcome else {
            panic!("{now} isn't what the person saw");
        };
        assert_eq!(stand.asked(), ["status"]);
        let fields = problem.fields();
        assert_eq!(fields["code"], "machine_state_changed");
        assert_eq!(fields["detail"]["status"], sample(now)["response"]);
    }
}

#[tokio::test]
async fn a_computer_that_isnt_held_has_nothing_to_decide() {
    let stand = Stand::new("unknown", &[]);
    assert!(matches!(
        go(&stand, &mut Answers::default()).await,
        Outcome::Refused(_)
    ));
    assert_eq!(stand.asked(), ["status"]);
}

#[test]
fn the_app_names_what_the_person_saw() {
    let parse = |line: &str| {
        let words: Vec<_> = line.split(' ').map(Into::into).collect();
        match super::parse(&words) {
            Ok(super::Command::Machine(super::Action::Decide { choice, seen })) => {
                Some((choice, seen))
            }
            _ => None,
        }
    };
    assert_eq!(
        parse("replaces-old"),
        Some((Choice::ReplacesOld, Seen::default()))
    );
    assert_eq!(
        parse("use-again --from replaced --replaced-at 17"),
        Some((
            Choice::UseAgain,
            Seen {
                state: Some("replaced".into()),
                replaced_at: Some(17)
            }
        ))
    );
    for wrong in [
        "replaces-old --from ok",
        "replaces-old --from",
        "replaces-old --from replaced",
        "replaces-old --from copied --replaced-at 17",
        "replaces-old --replaced-at 17",
        "replaces-old now",
    ] {
        assert_eq!(parse(wrong), None, "{wrong}");
    }
}

async fn streamed(stand: &Stand, input: String) -> (i32, Vec<Value>, String) {
    let mut out = Vec::new();
    let mut app = App::new(&mut out, stream::input(Cursor::new(input)));
    let (mut service, mut vault) = (stand.clone(), stand.clone());
    let exit = stream::run(
        &mut app,
        Choice::ReplacesOld,
        &Seen::default(),
        &mut service,
        &mut vault,
    )
    .await;
    drop(app);
    let text = String::from_utf8(out).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line["schema"], "ck.machine.event/v1");
        assert_eq!(line["seq"], index + 1);
    }
    assert_eq!(lines[0]["type"], "start");
    let last = lines.last().unwrap();
    assert_eq!(last["type"], "ended");
    assert_eq!(last["exit_code"], exit);
    (exit, lines, text)
}

fn answer(id: u64, way: Value, secret: &str) -> String {
    json!({"type": "answer", "id": id, "way": way, "secret": secret}).to_string() + "\n"
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_takes_the_keys_and_never_repeats_them() {
    let stand = Stand::new("copied", &[closed(), closed(), Check::Opens]);
    stand.set(|world| {
        world.tries = [Tried::Wrong(Way::RecoveryKey), Tried::Done, Tried::Done].into();
    });
    let input = [
        // Lines that don't fit the question.
        format!("{WORDS}\n"),
        answer(7, json!("recovery_key"), WORDS),
        answer(1, json!("card"), WORDS),
        answer(1, json!("recovery_key"), WORDS),
        answer(2, json!("recovery_key"), WORDS),
        answer(3, json!("password"), PASSWORD),
    ]
    .concat();
    let (exit, lines, text) = streamed(&stand, input).await;
    assert_eq!(exit, 0);
    assert!(
        !text.contains("twelve") && !text.contains("pass phrase"),
        "{text}"
    );
    let of =
        |kind: &str| -> Vec<&Value> { lines.iter().filter(|line| line["type"] == kind).collect() };
    assert_eq!(of("error").len(), 3);
    let again: Vec<_> = of("question").iter().map(|line| &line["again"]).collect();
    assert_eq!(
        again,
        [
            &json!(null),
            &json!("wrong_recovery_key"),
            &json!("still_closed")
        ]
    );
    assert_eq!(
        of("question")[0]["ways"],
        json!(["recovery_key", "password"])
    );
    let waiting: Vec<_> = of("progress")
        .iter()
        .map(|line| &line["waiting_for"])
        .collect();
    assert_eq!(waiting, [&json!(["aft"]), &json!([])]);
    assert_eq!(lines.last().unwrap()["outcome"], "counts");
    assert_eq!(
        stand.asked(),
        [
            "status", "begin", "check", "recover", "recover", "check", "unlock", "check", "finish",
            "status", "wait"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_tells_a_no_from_an_app_that_has_gone() {
    let stand = Stand::new("copied", &[closed()]);
    let (exit, lines, _) = streamed(&stand, answer(1, json!(null), "")).await;
    assert_eq!(
        (exit, &lines.last().unwrap()["outcome"]),
        (1, &json!("taken_back"))
    );
    assert!(!stand.waits());

    // Its input ends while the question is open.
    let stand = Stand::new("copied", &[closed()]);
    let (exit, lines, _) = streamed(&stand, String::new()).await;
    assert_eq!(
        (exit, &lines.last().unwrap()["outcome"]),
        (1, &json!("waits"))
    );
    assert!(stand.waits());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_streams_first_line_has_the_status_and_what_can_be_done() {
    let stand = Stand::new("copied", &[Check::Unsure]);
    let (exit, lines, _) = streamed(&stand, String::new()).await;
    assert_eq!(exit, 1);
    assert_eq!(lines[0]["status"], sample("copied")["response"]);
    assert_eq!(lines[0]["choices"], json!(["replaces_old", "keep_both"]));
    assert_eq!(lines[0]["can"], json!(["replaces_old", "use_again"]));
    assert_eq!(lines[0]["choice"], "replaces_old");
    let error = lines.iter().find(|line| line["type"] == "error").unwrap();
    assert_eq!(error["code"], "machine_vault_unsure");
    assert_eq!(error["causes"][0]["code"], "machine_vault_unsure");
    assert_eq!(lines.last().unwrap()["outcome"], "waits");
}

/// The exact call that the vault's owner has agreed to.
#[cfg(unix)]
#[test]
fn the_words_go_to_the_vaults_program_on_a_pipe_only() {
    use super::running::recover_with;
    use std::os::unix::fs::PermissionsExt as _;

    let root = cortexkit_test_support::ScratchDir::new("copied-recover");
    let program = |exit: i32| {
        let path = root.join(format!("ck-auth-{exit}"));
        // A short-lived shell writes it, so that no writable descriptor of this
        // process keeps it from being started.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{0}/args'\nenv > '{0}/env'\ncat > '{0}/input'\ncat '{0}/input'\nexit {exit}\n",
            root.path().display()
        );
        std::fs::write(root.join("script"), script).unwrap();
        assert!(std::process::Command::new("cp")
            .arg(root.join("script"))
            .arg(&path)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let words = || Secret::new(WORDS.into());
    for (exit, tried) in [
        (0, Tried::Done),
        (13, Tried::Wrong(Way::RecoveryKey)),
        (1, Tried::Failed(Way::RecoveryKey)),
        (10, Tried::Failed(Way::RecoveryKey)),
    ] {
        assert_eq!(recover_with(&program(exit), &words()), tried);
    }
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    assert_eq!(read("args"), "recover --words-stdin\n");
    assert_eq!(read("input"), format!("{WORDS}\n"));
    assert!(!read("env").contains("twelve"));

    // Too few words never reach the program.
    std::fs::remove_file(root.join("args")).unwrap();
    let few = Secret::new("one two".into());
    assert_eq!(
        recover_with(&program(0), &few),
        Tried::Wrong(Way::RecoveryKey)
    );
    assert!(!root.join("args").exists());
}
