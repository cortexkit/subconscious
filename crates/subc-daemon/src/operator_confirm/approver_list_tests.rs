//! Questions of Connected Devices whose yes also changes the approval list.

use super::*;
use crate::config_gate::runtime::RuntimeOwner;
use subc_protocol::approver::{
    ApproverAlg, ApproverKey, ApproverKind, ApproverListChange, OfferRequest, PlaceRequest,
    TakeOverRequest, CHANGED_V1, COMPUTER_CHANGED, NOT_CONFIRMED,
};

const NEW_IDENTITY: &str =
    "Give this computer a new identity in Connected Devices? Every pairing on it ends.";
const SENTENCE: &str = "Your devices can't approve here until you allow them again.";
const SHOW_A_CODE: &str = "Show a code to add this computer?";
const ADDER_SENTENCE: &str =
    "Whoever adds it with this code can then also approve what this computer asks for.";
const QUESTION_OF_THE_SERVICE: &str = "This computer has a new identity in your account.";

/// The prompt of this computer. It keeps each question and gives the answer that is set.
struct Desk {
    answer: Mutex<ProviderAnswer>,
    shown: Mutex<Vec<String>>,
}

impl Desk {
    fn new(result: ProviderResult, interactive: bool) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(ProviderAnswer {
                result,
                interactive,
            }),
            shown: Mutex::default(),
        })
    }

    fn shown(&self) -> Vec<String> {
        self.shown.lock().unwrap().clone()
    }
}

impl OperatorProvider for Desk {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("every question goes through ask")
    }

    fn ask(
        &self,
        text: &str,
        _: Option<&LocalProgram>,
        _: bool,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.shown.lock().unwrap().push(text.to_owned());
        let answer = self.answer.lock().unwrap();
        ProviderAnswer {
            result: answer.result.clone(),
            interactive: answer.interactive,
        }
    }
}

fn computer(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

fn phone_key() -> ApproverKey {
    ApproverKey::paired(
        ApproverKind::Phone,
        ApproverAlg::P256,
        "BPaLHeD1zmhhkvS9D9NBY4Y_LonThfi8-4WXlTOlesmwTwIqtrCWyL9CgE2OZ9OLP4iGaYDMkD9o_enS4UPZMmc"
            .into(),
        "02".repeat(32),
        "7f3a9c01:12".into(),
        Some("Example Phone".into()),
    )
}

/// A service with its own settings store, and the Connected Devices that it started, whose
/// list has one phone and belongs to computer 1.
struct World {
    f: Fixture,
    owner: Arc<RuntimeOwner>,
    devices: Module,
    _root: cortexkit_test_support::ScratchDir,
}

impl World {
    async fn new(desk: &Arc<Desk>) -> Self {
        let mut f = Fixture::new(desk.clone(), OperatorLimits::default());
        let (root, owner) = settings_fixture_with_owner(&mut f, &json!({}));
        f.supervisor.set_reserved_nonce("callosum", "nonce".into());
        let mut manifest = ModuleManifest::builder("callosum", "0.1.0")
            .protocol_ver(PROTOCOL_VERSION)
            .display_name(Some("Connected Devices".into()))
            .unwrap()
            .capabilities(Some(CapabilityDeclarations {
                provides: vec![
                    PRESENCE_REQUEST_CAPABILITY.into(),
                    ANY_DEVICE_PRESENCE_CAPABILITY.into(),
                ],
                requires: vec![],
                must_never_reach: vec![],
            }))
            .build();
        manifest.ready = Some(true);
        let listed = Some(vec![CHANGED_V1.into()]);
        let devices = f.module_from(manifest, 43, "nonce", listed).await;
        let world = Self {
            f,
            owner,
            devices,
            _root: root,
        };
        assert_eq!(world.take_over(1).await["result"], "taken");
        world
    }

    fn question(&self) -> OperatorConfirmRequest {
        let mut request =
            OperatorConfirmRequest::new(NEW_IDENTITY, self.devices.key.channel, self.devices.epoch);
        request.approver_list = Some(ApproverListChange::StartAnew);
        request
    }

    /// The question before Connected Devices shows a code for adding this computer.
    fn place_adder(&self) -> OperatorConfirmRequest {
        let mut request = self.question();
        request.summary = SHOW_A_CODE.into();
        request.approver_list = Some(ApproverListChange::PlaceAdder);
        request
    }

    async fn place(&self, device: u8) -> serde_json::Value {
        let request = PlaceRequest::new(computer(device), vec!["app".into()]);
        body(&self.send(request).await[0])
    }

    async fn send(&self, request: impl serde::Serialize) -> Vec<Frame> {
        let request = frame(
            FrameType::Request,
            7,
            serde_json::to_value(request).unwrap(),
        );
        self.f
            .handler
            .handle_control_frame(&self.devices.ctx, request)
            .await
            .unwrap()
    }

    async fn take_over(&self, seed: u8) -> serde_json::Value {
        let request = TakeOverRequest::new(computer(seed), vec![phone_key()]);
        body(&self.send(request).await[0])
    }

    /// The next frame that Connected Devices gets without a request of its own.
    async fn pushed(&mut self) -> Frame {
        receive(&mut self.devices.rx).await
    }

    fn list(&self) -> (String, usize) {
        let list = self.owner.read_approvers().unwrap();
        let keys = list.counts();
        (list.computer.clone(), keys.taken + keys.waiting)
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

#[tokio::test]
async fn approver_list_one_yes_here_also_empties_the_list_and_only_once() {
    let desk = Desk::new(ProviderResult::Approved, true);
    let mut world = World::new(&desk).await;
    assert!(world.send(world.question()).await.is_empty());
    assert_eq!(
        body(&world.pushed().await),
        json!({"op":"operator.confirm", "outcome":"confirmed",
            "answered_at":"this_computer", "interactive":true})
    );
    assert_eq!(
        desk.shown(),
        [format!(
            "approve a request from Connected Devices: {NEW_IDENTITY} {SENTENCE} (requested by a local program)"
        )]
    );
    assert_eq!(
        world.list(),
        (computer(1), 1),
        "the yes alone changes nothing"
    );
    // The same identity again needs no new list and leaves the yes for the new one.
    assert_eq!(world.take_over(1).await["keys"][0]["state"], "taken");

    let answer = world.take_over(9).await;
    assert_eq!(answer["result"], "already_taken", "{answer}");
    assert_eq!(answer["keys"], json!([]));
    assert_eq!(body(&world.pushed().await)["op"], "approver.changed");
    assert_eq!(world.list(), (computer(9), 0));
    let offer = body(&world.send(OfferRequest::new(phone_key())).await[0]);
    assert_eq!(offer["result"], "waits", "{offer}");
    assert_eq!(desk.shown().len(), 1, "nobody was asked a second time");

    // The yes was for one new identity. The next one needs a question again.
    desk.answer.lock().unwrap().result = ProviderResult::Declined;
    assert_eq!(world.take_over(10).await["code"], COMPUTER_CHANGED);
    until("the service asks by itself", || desk.shown().len() == 2).await;
    assert!(desk.shown()[1].starts_with(QUESTION_OF_THE_SERVICE));
    assert_eq!(world.list().0, computer(9));
}

#[tokio::test]
async fn approver_list_one_yes_here_lets_one_device_that_adds_the_computer_answer() {
    let desk = Desk::new(ProviderResult::Approved, true);
    let mut world = World::new(&desk).await;
    assert_eq!(world.place(3).await["code"], NOT_CONFIRMED);
    assert!(world.send(world.place_adder()).await.is_empty());
    assert_eq!(
        body(&world.pushed().await),
        json!({"op":"operator.confirm", "outcome":"confirmed",
            "answered_at":"this_computer", "interactive":true})
    );
    assert_eq!(
        desk.shown(),
        [format!(
            "approve a request from Connected Devices: {SHOW_A_CODE} {ADDER_SENTENCE} (requested by a local program)"
        )]
    );
    // This yes doesn't give the list away, and a take-over doesn't use it up.
    assert_eq!(world.take_over(1).await["open_devices"], json!(null));
    let place = world.place(3).await;
    assert_eq!(
        place,
        json!({"op":"approver.place", "device_key":computer(3), "may_add":["app"]})
    );
    assert_eq!(body(&world.pushed().await)["op"], "approver.changed");
    assert_eq!(
        world.take_over(1).await["open_devices"],
        json!([computer(3)])
    );
    assert_eq!(world.place(4).await["code"], NOT_CONFIRMED);
    assert_eq!(desk.shown().len(), 1);
}

#[tokio::test]
async fn approver_list_take_over_without_a_yes_is_refused_and_the_service_asks() {
    for asked_without_the_member in [false, true] {
        let desk = Desk::new(ProviderResult::Approved, true);
        let mut world = World::new(&desk).await;
        if asked_without_the_member {
            let mut question = world.question().with_answer_at_this_computer();
            question.approver_list = None;
            assert!(world.send(question).await.is_empty());
            assert_eq!(body(&world.pushed().await)["outcome"], "confirmed");
            assert!(!desk.shown()[0].contains(SENTENCE));
        }
        desk.answer.lock().unwrap().result = ProviderResult::Declined;
        assert_eq!(world.take_over(9).await["code"], COMPUTER_CHANGED);
        until("the service asks by itself", || {
            desk.shown()
                .iter()
                .any(|text| text.starts_with(QUESTION_OF_THE_SERVICE))
        })
        .await;
        assert_eq!(world.list(), (computer(1), 1));
    }
}

/// The device answers whatever it is asked with a yes, and this computer can't ask.
#[tokio::test]
async fn approver_list_yes_of_a_device_or_without_a_person_is_not_remembered() {
    for (route, place) in ["local", "fed-phone", "fed-app", "no-person"]
        .into_iter()
        .flat_map(|route| [(route, false), (route, true)])
    {
        let result = if route == "no-person" {
            ProviderResult::Approved
        } else {
            ProviderResult::NoPresence
        };
        let desk = Desk::new(result, route != "no-person");
        let mut world = World::new(&desk).await;
        if route.starts_with("fed-") {
            stamp_device_route(&world.f, &world.devices, route, Some("production"));
        }
        let question = if place {
            world.place_adder()
        } else {
            world.question()
        };
        assert!(world.send(question).await.is_empty(), "{route}");
        let answer = loop {
            let received = world.pushed().await;
            if received.header.ty != FrameType::Request {
                break received;
            }
            let mut yes = PresenceReply::new(PresenceOutcome::Verified, None);
            yes.device = Some(DEVICE.into());
            let yes = serde_json::to_value(yes).unwrap();
            world
                .f
                .handler
                .handle_control_frame(
                    &world.devices.ctx,
                    frame(FrameType::Response, received.header.corr, yes),
                )
                .await
                .unwrap();
        };
        // The list is what counts, so look at it before the answer to the question.
        if place {
            assert_eq!(world.place(3).await["code"], NOT_CONFIRMED, "{route}");
        } else {
            assert_eq!(
                world.take_over(9).await["code"],
                COMPUTER_CHANGED,
                "{route}"
            );
        }
        assert_eq!(world.list(), (computer(1), 1), "{route}");
        assert_unavailable(&answer, "no_presence");
    }
}

#[tokio::test]
async fn approver_list_member_is_refused_before_anybody_is_asked() {
    for place in [false, true] {
        refused_before_anybody_is_asked(place).await;
    }
}

async fn refused_before_anybody_is_asked(place: bool) {
    let desk = Desk::new(ProviderResult::Approved, true);
    let world = World::new(&desk).await;
    let other = world.f.module("workspace-tools", 44, "other").await;
    let (question, sentence) = if place {
        (world.place_adder(), ADDER_SENTENCE)
    } else {
        (world.question(), SENTENCE)
    };
    let own = |member: &str, value: serde_json::Value| {
        let mut request = serde_json::to_value(&question).unwrap();
        request[member] = value;
        request
    };
    let mut foreign = serde_json::to_value(&question).unwrap();
    foreign["route_channel"] = json!(other.key.channel);
    foreign["route_epoch"] = json!(other.epoch);
    let review = json!({"format":"operator-review/v1", "title":NEW_IDENTITY,
        "sections":[{"heading":"Changes", "entries":[{"label":"Identity"}]}]});
    for (name, ctx, request) in [
        ("another module", &other.ctx, foreign),
        ("review", &world.devices.ctx, own("review", review)),
        (
            "empty review",
            &world.devices.ctx,
            own("review", json!(null)),
        ),
        (
            "pairing",
            &world.devices.ctx,
            own("approver_pairing", json!({"device_key": computer(2)})),
        ),
        (
            "key",
            &world.devices.ctx,
            own("approver_key", json!(computer(2))),
        ),
        (
            "value",
            &world.devices.ctx,
            own("approver_list", json!("empty")),
        ),
        (
            "null",
            &world.devices.ctx,
            own("approver_list", json!(null)),
        ),
        (
            "another place",
            &world.devices.ctx,
            own("answer_at", json!("anywhere")),
        ),
    ] {
        let replies = world
            .f
            .handler
            .handle_control_frame(ctx, frame(FrameType::Request, 7, request))
            .await
            .unwrap();
        assert_eq!(replies.len(), 1, "{name}");
        assert_eq!(body(&replies[0])["code"], "invalid_control_body", "{name}");
    }

    // Both texts together must fit into the summary's limit.
    let room = 200 - sentence.chars().count() - 1;
    let mut long = question.clone();
    long.summary = format!("{}.", "x".repeat(room));
    let refusal = world.send(long.clone()).await;
    assert_eq!(body(&refusal[0])["code"], "operator_summary_invalid");
    assert!(desk.shown().is_empty());
    assert_eq!(world.take_over(9).await["code"], COMPUTER_CHANGED);
    until("only the service has asked", || desk.shown().len() == 1).await;
    long.summary = format!("{}.", "x".repeat(room - 1));
    assert!(world.send(long).await.is_empty());
}

#[tokio::test]
async fn approver_list_sentence_follows_the_words_of_the_module() {
    let desk = Desk::new(ProviderResult::Approved, true);
    let mut world = World::new(&desk).await;
    #[derive(Debug)]
    struct Words;
    impl crate::prompt_words::PromptWords for Words {
        fn language(&self, _: &str) -> Option<&'static str> {
            Some("en")
        }
        fn render(
            &self,
            phrase: &cortexkit_causes::Phrase,
            owner: &str,
            _: &str,
            _: crate::prompt_words::PromptForm,
        ) -> Option<String> {
            match (owner, phrase.code.as_str()) {
                ("callosum", "new_identity") => Some(NEW_IDENTITY.into()),
                ("subc", "note_approvers_start_anew") => Some(SENTENCE.into()),
                ("callosum", "show_a_code") => Some(SHOW_A_CODE.into()),
                _ => None,
            }
        }
    }
    world.f.forwarding.operator_confirms().lock().words = Some(Arc::new(Words));
    let mut question = world.question();
    question.words = Some(json!({"code":"new_identity"}));
    assert!(world.send(question).await.is_empty());
    world.pushed().await;
    let shown = desk.shown().remove(0);
    let sentence = if cfg!(target_os = "macos") {
        SENTENCE.trim_end_matches('.')
    } else {
        SENTENCE
    };
    assert_eq!(shown, format!("{NEW_IDENTITY} {sentence}"));

    // These lists don't know the other sentence. The window then shows the English texts of
    // both, and never the question without the sentence.
    let mut question = world.place_adder();
    question.words = Some(json!({"code":"show_a_code"}));
    assert!(world.send(question).await.is_empty());
    world.pushed().await;
    assert!(
        desk.shown()[1].contains(&format!("{SHOW_A_CODE} {ADDER_SENTENCE}")),
        "{:?}",
        desk.shown()
    );
}

/// Recorded exchanges, with fixed numbers for the route that the service hands out.
pub(super) async fn samples() -> Vec<(&'static str, serde_json::Value)> {
    let mut samples = Vec::new();
    for name in [
        "start-anew-confirmed.json",
        "refused-start-anew-unknown-value.json",
        "refused-start-anew-with-pairing.json",
        "refused-start-anew-with-review.json",
        "refused-start-anew-from-another-module.json",
        "place-adder-confirmed.json",
        "refused-place-adder-with-pairing.json",
    ] {
        let desk = Desk::new(ProviderResult::Approved, true);
        let mut world = World::new(&desk).await;
        let other = world.f.module("workspace-tools", 44, "other").await;
        let question = if name.contains("place-adder") {
            world.place_adder()
        } else {
            world.question()
        };
        let mut request = serde_json::to_value(question).unwrap();
        let mut ctx = world.devices.ctx.clone();
        match name {
            "refused-start-anew-unknown-value.json" => request["approver_list"] = json!("empty"),
            "refused-start-anew-with-pairing.json" | "refused-place-adder-with-pairing.json" => {
                request["approver_pairing"] = json!({"device_key": computer(2)});
            }
            "refused-start-anew-with-review.json" => {
                request["review"] = json!({"format":"operator-review/v1", "title":NEW_IDENTITY,
                    "sections":[{"heading":"Changes", "entries":[{"label":"Identity"}]}]});
            }
            "refused-start-anew-from-another-module.json" => {
                request["route_channel"] = json!(other.key.channel);
                request["route_epoch"] = json!(other.epoch);
                ctx = other.ctx.clone();
            }
            _ => {}
        }
        let refused = world
            .f
            .handler
            .handle_control_frame(&ctx, frame(FrameType::Request, 7, request.clone()))
            .await
            .unwrap()
            .pop();
        let reply = match refused {
            Some(refused) => refused,
            None => world.pushed().await,
        };
        request["route_channel"] = json!(3);
        request["route_epoch"] = json!(1);
        let kind = if reply.header.ty == FrameType::Response {
            "RESPONSE"
        } else {
            "ERROR"
        };
        samples.push((
            name,
            json!({"request": request, "question": desk.shown().first(),
                "reply": {"type": kind, "body": body(&reply)}}),
        ));
    }
    samples
}
