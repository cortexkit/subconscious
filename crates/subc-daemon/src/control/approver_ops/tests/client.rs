use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::{settings, ApprovalKey};
use p256::ecdsa::{signature::Signer as _, Signature, SigningKey};
use subc_control::approver::{self as client, ApproverList, ApproverRequest};

const LOCAL: ConnectionId = ConnectionId::new(10);
const PAIRING: &str = "sample-pairing:1";
const OFFERED: u64 = 1_798_440_000_000;

fn observe_owner(handler: &ControlHandler, connection: ConnectionId, local: bool) {
    if local {
        handler.record_local_connection(connection);
    }
    #[cfg(unix)]
    let peer = subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid());
    #[cfg(windows)]
    let peer = subc_protocol::peer::ObservedPeer::observed_sid(
        subc_os::named_pipe::current_user_sid_string().unwrap(),
    );
    handler
        .observed_peers
        .lock()
        .unwrap()
        .insert(connection, peer);
}

fn phone(seed: u8, name: Option<&str>) -> (ApproverKey, String) {
    let signer = SigningKey::from_slice(&[seed; 32]).unwrap();
    let point = signer.verifying_key().to_encoded_point(false);
    let bytes = point.as_bytes();
    (
        ApproverKey::paired(
            ApproverKind::Phone,
            ApproverAlg::P256,
            URL_SAFE_NO_PAD.encode(bytes),
            format!("{seed:02x}").repeat(32),
            PAIRING.into(),
            name.map(str::to_owned),
        ),
        ApprovalKey::parse(bytes).unwrap().fingerprint(),
    )
}

fn seed_list(fixture: &ReadFixture, devices: Vec<ApproverKey>) {
    let body = serde_json::to_vec(&TakeOverRequest::new("01".repeat(32), devices)).unwrap();
    fixture
        .owner
        .update_approvers(|store| store.take_over_approvers(&body, OFFERED))
        .unwrap();
    fixture
        .handler
        .registry
        .note_approver_take_over(ACCOUNT_BRIDGE, fixture.connection);
}

fn offer(fixture: &ReadFixture, device: ApproverKey) {
    assert_eq!(
        fixture
            .owner
            .update_approvers(|store| store.offer_approver(device, |_| false, OFFERED)),
        Ok(ListedState::Waits)
    );
}

async fn list(handler: &ControlHandler) -> ApproverList {
    let value = call(handler, LOCAL, json!(ApproverRequest::List {}))
        .await
        .unwrap();
    serde_json::from_value(value).unwrap()
}

fn decide(id: &str, allow: bool, revision: &str) -> Value {
    json!(ApproverRequest::Decide {
        id: id.into(),
        allow,
        revision: revision.into()
    })
}

fn start_anew() -> Value {
    json!(client::StartAnewRequest::new())
}

/// Connected Devices names another identity than the list has. The service's own question
/// about it ends without an answer.
async fn refuse_new_identity(
    fixture: &ReadFixture,
    answer: &std::sync::mpsc::Sender<ProviderAnswer>,
    questions: &mut tokio::sync::mpsc::UnboundedReceiver<Shown>,
) {
    assert_eq!(
        fixture.take_over_as(&"09".repeat(32)).await,
        Err(COMPUTER_CHANGED.into())
    );
    assert!(shown(questions).await.contains("new identity"));
    answer.send(ProviderResult::NoPresence.into()).unwrap();
    // The next question starts only when this one is over.
    drop(
        fixture
            .handler
            .forwarding
            .operator_confirms()
            .approver_question_slot()
            .await,
    );
}

#[tokio::test]
async fn approver_client_start_anew_asks_nobody_without_a_new_identity() {
    let fixture = ReadFixture::new(false);
    let handler = &fixture.handler;
    observe_owner(handler, LOCAL, true);
    let (answer, mut questions) = hold_answer(&fixture);
    let nothing = json!({"op": "approver.start_anew", "result": "nothing_to_do"});
    // Before the first take-over, after one that fits, and after one that isn't valid.
    assert_eq!(
        call(handler, LOCAL, start_anew()).await,
        Ok(nothing.clone())
    );
    fixture.take_over().await;
    assert_eq!(
        call(handler, LOCAL, start_anew()).await,
        Ok(nothing.clone())
    );
    refuse_new_identity(&fixture, &answer, &mut questions).await;
    assert_eq!(
        fixture.take_over_as("not a key").await,
        Err(KEY_INVALID.into())
    );
    assert_eq!(
        call(handler, LOCAL, start_anew()).await,
        Ok(nothing.clone())
    );

    // A registration that names the list's own identity again has no new one either.
    assert!(fixture.take_over_as(&"09".repeat(32)).await.is_err());
    fixture.take_over().await;
    assert_eq!(call(handler, LOCAL, start_anew()).await, Ok(nothing));
    assert!(questions.try_recv().is_err(), "nobody was asked");
    assert_eq!(fixture.computer(), "01".repeat(32));
}

#[tokio::test]
async fn approver_client_start_anew_waits_for_the_open_question_and_needs_a_persons_yes() {
    let fixture = ReadFixture::new(false);
    let handler = &fixture.handler;
    observe_owner(handler, LOCAL, true);
    seed_list(&fixture, vec![phone(7, Some("Juniper Phone")).0]);
    let (answer, mut questions) = hold_answer(&fixture);
    assert_eq!(
        fixture.take_over_as(&"09".repeat(32)).await,
        Err(COMPUTER_CHANGED.into())
    );
    shown(&mut questions).await;

    // The service's own question is open, so the caller's one waits for its end.
    let ask = || {
        let handler = handler.clone();
        tokio::spawn(async move { call(&handler, LOCAL, start_anew()).await })
    };
    let asked = ask();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(questions.try_recv().is_err(), "two questions at once");
    answer.send(ProviderResult::NoPresence.into()).unwrap();
    assert!(shown(&mut questions).await.contains("new identity"));
    let reply = |result, interactive| ProviderAnswer {
        result,
        interactive,
    };
    answer.send(reply(ProviderResult::Declined, true)).unwrap();
    assert_eq!(asked.await.unwrap(), Err("operator_declined".into()));

    let asked = ask();
    shown(&mut questions).await;
    answer.send(reply(ProviderResult::Approved, false)).unwrap();
    assert_eq!(
        asked.await.unwrap(),
        Err("operator_presence_unavailable".into())
    );
    assert_eq!(fixture.computer(), "01".repeat(32));

    let asked = ask();
    shown(&mut questions).await;
    answer.send(reply(ProviderResult::Approved, true)).unwrap();
    assert_eq!(asked.await.unwrap().unwrap()["result"], "started_anew");
    assert_eq!(fixture.computer(), "09".repeat(32));
    assert!(list(handler).await.keys.is_empty());
    // Until Connected Devices has started again, there is nothing more to do.
    assert_eq!(
        call(handler, LOCAL, start_anew()).await.unwrap()["result"],
        "nothing_to_do"
    );
    assert!(questions.try_recv().is_err());
}

#[tokio::test]
async fn approver_client_requires_direct_local_owner() {
    let fixture = ReadFixture::new(false);
    let handler = &fixture.handler;
    observe_owner(handler, LOCAL, true);
    let current = list(handler).await;
    assert!(current.keys.is_empty());
    for op in [client::LIST, client::DECIDE, client::START_ANEW] {
        assert!(handler.client_ops().iter().any(|name| name == op));
        assert!(!ControlHandler::default()
            .client_ops()
            .iter()
            .any(|name| name == op));
    }
    let network = ConnectionId::new(11);
    observe_owner(handler, network, false);
    let unobserved = ConnectionId::new(12);
    handler.record_local_connection(unobserved);
    // Even an owner-local connection cannot use these operations as a module.
    observe_owner(handler, fixture.connection, true);
    for request in [
        json!(ApproverRequest::List {}),
        decide("unknown", false, &current.revision),
        start_anew(),
    ] {
        for connection in [network, unobserved, fixture.connection] {
            assert_eq!(
                call(handler, connection, request.clone()).await,
                Err("caller_not_authorized".into())
            );
        }
        let response = call_frame(handler, LOCAL, 7, request).await;
        assert_eq!(response.header.ty, FrameType::Error);
        assert_eq!(
            serde_json::from_slice::<Value>(&response.body).unwrap()["code"],
            "caller_not_authorized"
        );
    }
}

struct HeldAnswer {
    shown: tokio::sync::mpsc::UnboundedSender<Shown>,
    answer: Mutex<std::sync::mpsc::Receiver<ProviderAnswer>>,
}

struct Shown {
    text: String,
    program: Option<u32>,
}

impl OperatorProvider for HeldAnswer {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        ProviderResult::Unavailable
    }

    fn ask(
        &self,
        question: &str,
        program: Option<&crate::operator_confirm::LocalProgram>,
        _: bool,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.shown
            .send(Shown {
                text: question.to_owned(),
                program: program.map(crate::operator_confirm::LocalProgram::pid),
            })
            .unwrap();
        self.answer
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| ProviderResult::Unavailable.into())
    }
}

fn hold_answer(
    fixture: &ReadFixture,
) -> (
    std::sync::mpsc::Sender<ProviderAnswer>,
    tokio::sync::mpsc::UnboundedReceiver<Shown>,
) {
    let (shown, questions) = tokio::sync::mpsc::unbounded_channel();
    let (send, answer) = std::sync::mpsc::channel();
    fixture.handler.forwarding.operator_confirms().configure(
        Arc::new(HeldAnswer {
            shown,
            answer: Mutex::new(answer),
        }),
        Default::default(),
    );
    (send, questions)
}

async fn shown(questions: &mut tokio::sync::mpsc::UnboundedReceiver<Shown>) -> String {
    next_question(questions).await.text
}

async fn next_question(questions: &mut tokio::sync::mpsc::UnboundedReceiver<Shown>) -> Shown {
    tokio::time::timeout(Duration::from_secs(5), questions.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn approver_client_joins_existing_question_and_retries_only_without_an_answer() {
    for (result, interactive, expected) in [
        (ProviderResult::Approved, true, "taken"),
        (ProviderResult::Declined, true, "removed"),
        (ProviderResult::Approved, false, "waiting"),
    ] {
        let fixture = ReadFixture::new(true);
        let handler = &fixture.handler;
        observe_owner(handler, LOCAL, true);
        seed_list(&fixture, vec![]);
        let (device, id) = phone(7, Some("Juniper Phone"));
        offer(&fixture, device);
        let current = list(handler).await;
        let (send, mut questions) = hold_answer(&fixture);
        let confirms = handler.forwarding.operator_confirms();
        let waiting = WaitingKey::new(&fixture.owner.read_approvers().unwrap(), &id).unwrap();
        let original =
            confirms.ask_about_waiting_key(waiting.clone(), &handler.forwarding, &handler.registry);
        let question = next_question(&mut questions).await;
        assert!(question.text.contains("Juniper Phone"));
        assert_eq!(
            question.program, None,
            "no caller for the service's question"
        );
        #[cfg(target_os = "linux")]
        let _caller = record_prompt_program(&confirms);
        let task = tokio::spawn({
            let handler = handler.clone();
            async move {
                call(&handler, LOCAL, decide(&id, true, &current.revision))
                    .await
                    .unwrap()
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while confirms.approver_question_waiters(&waiting) != 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the request joined the already-open question");
        assert_eq!(list(handler).await.keys[0].state, "waiting");
        send.send(ProviderAnswer {
            result,
            interactive,
        })
        .unwrap();
        assert_eq!(
            approver_questions::allowed(original).await,
            expected == "taken"
        );
        #[cfg(target_os = "linux")]
        if expected == "waiting" {
            let question = next_question(&mut questions).await;
            assert!(question.text.contains("Juniper Phone"));
            assert_eq!(question.program, Some(std::process::id()));
            send.send(ProviderResult::NoPresence.into()).unwrap();
        }
        let result = task.await.unwrap();
        assert_eq!(result["keys"][0]["state"], expected);
        assert!(
            questions.try_recv().is_err(),
            "no further questions about the same key"
        );
    }
}

#[cfg(target_os = "linux")]
fn record_prompt_program(
    confirms: &crate::operator_confirm::OperatorConfirms,
) -> std::os::unix::net::UnixStream {
    let (client, accepted) = std::os::unix::net::UnixStream::pair().unwrap();
    let peer = subc_os::local_peer::capture_unix_peer(&accepted);
    confirms.record_program(
        LOCAL,
        crate::operator_confirm::program::ProgramEvidence::Local(peer),
    );
    client
}

#[tokio::test]
async fn approver_client_asks_in_the_callers_program_and_saves_without_a_waiting_caller() {
    let fixture = ReadFixture::new(false);
    let handler = &fixture.handler;
    observe_owner(handler, LOCAL, true);
    seed_list(&fixture, vec![]);
    let (device, id) = phone(7, Some("Juniper Phone"));
    offer(&fixture, device);
    let current = list(handler).await;
    let (send, mut questions) = hold_answer(&fixture);
    let confirms = handler.forwarding.operator_confirms();
    #[cfg(target_os = "linux")]
    let _caller = record_prompt_program(&confirms);
    let request = tokio::spawn({
        let handler = handler.clone();
        async move { call(&handler, LOCAL, decide(&id, true, &current.revision)).await }
    });
    let question = next_question(&mut questions).await;
    assert!(question.text.contains("Juniper Phone"));
    #[cfg(target_os = "linux")]
    assert_eq!(question.program, Some(std::process::id()));

    // Drop the reply waiter before the provider's answer reaches the service.
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    send.send(ProviderAnswer {
        result: ProviderResult::Approved,
        interactive: true,
    })
    .unwrap();
    drop(confirms.approver_question_slot().await);
    assert_eq!(list(handler).await.keys[0].state, "taken");
}

#[tokio::test]
async fn approver_client_asks_about_only_one_key_at_a_time() {
    let fixture = ReadFixture::new(false);
    let handler = &fixture.handler;
    observe_owner(handler, LOCAL, true);
    seed_list(&fixture, vec![]);
    let (first, first_id) = phone(7, Some("Juniper Phone"));
    let (second, second_id) = phone(8, Some("Maple Phone"));
    offer(&fixture, first);
    offer(&fixture, second);
    let current = list(handler).await;
    let (send, mut questions) = hold_answer(&fixture);
    let confirms = handler.forwarding.operator_confirms();
    let slot = confirms.approver_question_slot().await;
    let start = |id: &str| {
        let request = decide(id, true, &current.revision);
        let handler = handler.clone();
        tokio::spawn(async move { call(&handler, LOCAL, request).await.unwrap() })
    };
    let first = start(&first_id);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), questions.recv())
            .await
            .is_err(),
        "a prompt opened before its turn"
    );
    drop(slot);
    assert!(shown(&mut questions).await.contains("Juniper Phone"));
    let second = start(&second_id);
    let waiting = WaitingKey::new(&fixture.owner.read_approvers().unwrap(), &second_id).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while confirms.approver_question_waiters(&waiting) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the second request is waiting for its turn");
    assert!(questions.try_recv().is_err(), "two questions at once");

    send.send(ProviderResult::Declined.into()).unwrap();
    assert!(shown(&mut questions).await.contains("Maple Phone"));
    assert_eq!(
        list(handler)
            .await
            .keys
            .iter()
            .find(|row| row.id == first_id)
            .unwrap()
            .state,
        "removed",
        "the first answer must be saved before the second question opens",
    );
    send.send(ProviderResult::NoPresence.into()).unwrap();
    first.await.unwrap();
    second.await.unwrap();
}

#[tokio::test]
async fn approver_client_removal_refuses_later_proof_and_survives_restart() {
    use crate::operator_confirm::proof::{settings_yes, Card, Judgement};

    let mut fixture = ReadFixture::new(true);
    observe_owner(&fixture.handler, LOCAL, true);
    let (device, id) = phone(8, Some("Maple Phone"));
    let device_id =
        crate::config_store::approvers::device_fingerprint(device.device_key.as_deref()).unwrap();
    seed_list(&fixture, vec![device]);
    let current = list(&fixture.handler).await;
    let first = fixture.read().await;
    let digest = subc_config::raw_digest(b"approval list test");
    let signer = SigningKey::from_slice(&[8; 32]).unwrap();
    let check = |owner: &RuntimeOwner, issued_at_ms| {
        let statement = settings::Statement {
            computer: "01".repeat(32),
            signer: settings::Signer::Paired {
                device_fingerprint: device_id.clone(),
                pairing_id: PAIRING.into(),
            },
            elicitation_id: "el_sample".into(),
            round: 0,
            base_revision: "1".into(),
            plan_digest: digest.to_string(),
            approved: true,
            issued_at_ms,
        }
        .to_bytes();
        let signature: Signature = signer.sign(&statement);
        let proof = ApprovalProof::new(
            URL_SAFE_NO_PAD.encode(statement),
            URL_SAFE_NO_PAD.encode(signature.to_der()),
            id.clone(),
        );
        settings_yes(
            owner.read_approvers().as_deref(),
            Some(&proof),
            &Card {
                plan_digest: &digest,
                base_revision: 1,
                first_sent_ms: OFFERED,
                now_ms: issued_at_ms,
            },
            None,
        )
    };
    assert_eq!(check(&fixture.owner, OFFERED), Ok(OFFERED));
    let (_answer, mut questions) = hold_answer(&fixture);
    offer(&fixture, phone(9, Some("Alder Phone")).0);
    assert_eq!(
        call(
            &fixture.handler,
            LOCAL,
            decide(&id, false, &current.revision)
        )
        .await,
        Err(client::REVISION_OLD.into())
    );
    assert_eq!(check(&fixture.owner, OFFERED), Ok(OFFERED));
    let current = list(&fixture.handler).await;
    assert!(call(
        &fixture.handler,
        LOCAL,
        decide(&id, false, &current.revision)
    )
    .await
    .is_ok());
    assert!(
        questions.try_recv().is_err(),
        "removal does not need confirmation"
    );
    assert_eq!(
        check(&fixture.owner, OFFERED + 1),
        Err(Judgement::UnknownKey)
    );
    let latest = fixture.read_after(&first).await;
    fixture.notice(&latest).await;
    let current = list(&fixture.handler).await;

    let ReadFixture {
        _root: root,
        handler,
        owner,
        out,
        ..
    } = fixture;
    drop((handler, owner, out));
    let owner = Arc::new(RuntimeOwner::new(
        "approver-read".into(),
        ConfigStore::open_digest_only_for_tests(
            StoreRoot::from_service_definition(root.to_path_buf()).unwrap(),
        ),
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path: root.join("subc.jsonc"),
            config_home: root.to_path_buf(),
            projects: Arc::new(OfflineProjectRegistry),
        },
    ));
    let restarted = ControlHandler::default().with_explicit_config_store(owner.clone());
    observe_owner(&restarted, LOCAL, true);
    assert_eq!(list(&restarted).await, current);
    assert_eq!(check(&owner, OFFERED + 2), Err(Judgement::UnknownKey));
    let row = current.keys.iter().find(|row| row.id == id).unwrap();
    assert_eq!(row.state, "removed");
}

#[tokio::test]
async fn approver_client_vectors_are_handler_bodies() {
    use sha2::{Digest, Sha256};
    use std::{fmt::Write as _, fs, path::Path};

    let fixture = ReadFixture::new(false);
    let handler = &fixture.handler;
    observe_owner(handler, LOCAL, true);
    let mut records = Vec::new();
    async fn record(
        records: &mut Vec<(&str, Value)>,
        handler: &ControlHandler,
        connection: ConnectionId,
        name: &'static str,
        request: Value,
    ) -> Value {
        let response = call_frame(handler, connection, 0, request.clone()).await;
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        records.push((name, json!({"request": request, "response": body})));
        body
    }
    let list_request = json!(ApproverRequest::List {});
    let empty = record(&mut records, handler, LOCAL, "empty", list_request.clone()).await;
    assert_eq!(empty["keys"], json!([]));

    let (mut local, here) = key(6);
    local.name = Some("Sample Studio".into());
    seed_list(&fixture, vec![local]);
    let (waiting, yes) = phone(7, Some("Juniper Phone"));
    let public_bytes = waiting.public_key.clone();
    offer(&fixture, waiting);
    let mixed = record(
        &mut records,
        handler,
        LOCAL,
        "two-devices",
        list_request.clone(),
    )
    .await;
    assert!(!mixed.to_string().contains(&public_bytes));
    assert!(!mixed.to_string().contains(&"07".repeat(32)));
    let named = mixed["keys"].as_array().unwrap();
    assert!(named
        .iter()
        .any(|row| row["this_computer"] == true && row["state"] == "taken"));
    assert!(named
        .iter()
        .any(|row| row.get("this_computer").is_none() && row["state"] == "waiting"));

    let (unnamed, unanswered) = phone(8, None);
    offer(&fixture, unnamed);
    let without_name = record(
        &mut records,
        handler,
        LOCAL,
        "unnamed",
        list_request.clone(),
    )
    .await;
    let row = without_name["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == unanswered)
        .unwrap();
    assert!(row["device"].get("name").is_none());
    let current = without_name["revision"].as_str().unwrap();

    let (answer, mut questions) = hold_answer(&fixture);
    for (name, id, result) in [
        (
            "allow-no-answer",
            unanswered.as_str(),
            ProviderResult::NoPresence,
        ),
        ("allow-yes", yes.as_str(), ProviderResult::Approved),
    ] {
        let request = decide(id, true, current);
        let send = async {
            shown(&mut questions).await;
            answer
                .send(ProviderAnswer {
                    result,
                    interactive: true,
                })
                .unwrap();
        };
        let (body, ()) = tokio::join!(record(&mut records, handler, LOCAL, name, request), send);
        let row = body["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(
            row["state"],
            if name == "allow-yes" {
                "taken"
            } else {
                "waiting"
            }
        );
        assert_eq!(body["revision"] == current, name == "allow-no-answer");
    }
    let revision = list(handler).await.revision;
    let removed = record(
        &mut records,
        handler,
        LOCAL,
        "remove",
        decide(&yes, false, &revision),
    )
    .await;
    assert!(removed["keys"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == yes && row["state"] == "removed"));
    let revision = removed["revision"].as_str().unwrap();

    let mut vault = key(5).0;
    vault.kind = ApproverKind::Vault;
    let vault_id = key(5).1;
    let unknown = decide(&vault_id, false, revision);
    let stale = decide(&unanswered, true, current);
    let protected = decide(&here, false, revision);
    for (name, request, code) in [
        ("refuse-old-revision", stale, client::REVISION_OLD),
        ("refuse-unknown-id", unknown, client::ID_UNKNOWN),
        ("refuse-this-computer", protected, client::LOCAL_REQUIRED),
        (
            "refuse-invalid-body",
            json!({"op": client::DECIDE}),
            "invalid_control_body",
        ),
    ] {
        assert_eq!(
            record(&mut records, handler, LOCAL, name, request).await["code"],
            code
        );
    }
    offer(&fixture, vault);
    let revision = list(handler).await.revision;
    assert_eq!(
        record(
            &mut records,
            handler,
            LOCAL,
            "refuse-vault",
            decide(&vault_id, true, &revision)
        )
        .await["code"],
        client::CANNOT_ALLOW
    );
    assert_eq!(
        record(
            &mut records,
            handler,
            fixture.connection,
            "refuse-module",
            list_request.clone()
        )
        .await["code"],
        "caller_not_authorized"
    );

    // A second app of this computer has a key of its own, and finds its row by the
    // key's fingerprint.
    let (second, second_id) = key(9);
    offer(&fixture, second);
    let waiting = list(handler).await;
    let row = waiting.keys.iter().find(|row| row.id == second_id).unwrap();
    assert_eq!((row.this_computer, row.state.as_str()), (true, "waiting"));
    let request = decide(&second_id, true, &waiting.revision);
    let send = async {
        shown(&mut questions).await;
        answer
            .send(ProviderAnswer {
                result: ProviderResult::Approved,
                interactive: true,
            })
            .unwrap();
    };
    let (allowed, ()) = tokio::join!(
        record(&mut records, handler, LOCAL, "allow-this-computer", request),
        send
    );
    assert!(allowed["keys"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == second_id && row["state"] == "taken"));

    record(
        &mut records,
        handler,
        LOCAL,
        "start-anew-nothing-to-do",
        start_anew(),
    )
    .await;
    refuse_new_identity(&fixture, &answer, &mut questions).await;
    for (name, result) in [
        ("refuse-start-anew-declined", ProviderResult::Declined),
        ("start-anew", ProviderResult::Approved),
    ] {
        let send = async {
            shown(&mut questions).await;
            answer
                .send(ProviderAnswer {
                    result,
                    interactive: true,
                })
                .unwrap();
        };
        tokio::join!(
            record(&mut records, handler, LOCAL, name, start_anew()),
            send
        );
    }

    let no_store = ControlHandler::default();
    observe_owner(&no_store, LOCAL, true);
    assert_eq!(
        record(&mut records, &no_store, LOCAL, "refuse-store", list_request).await["code"],
        STORE_UNAVAILABLE
    );

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/approver-list-v1");
    let update = std::env::var_os("UPDATE_GOLDEN").as_deref() == Some("1".as_ref());
    let mut sums = String::new();
    for (name, actual) in records {
        let name = format!("{name}.json");
        let path = dir.join(&name);
        let bytes = if update {
            let mut bytes = serde_json::to_vec_pretty(&actual).unwrap();
            bytes.push(b'\n');
            fs::write(&path, &bytes).unwrap();
            bytes
        } else {
            let bytes = fs::read(&path).unwrap();
            let expected = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                without_run_values(actual),
                without_run_values(expected),
                "{name}"
            );
            bytes
        };
        writeln!(sums, "{:x}  {name}", Sha256::digest(bytes)).unwrap();
    }
    if update {
        fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    } else {
        assert_eq!(fs::read_to_string(dir.join("SHA256SUMS")).unwrap(), sums);
    }
}

fn without_run_values(mut sample: Value) -> Value {
    for side in ["request", "response"] {
        let object = sample[side].as_object_mut().unwrap();
        if let Some(revision) = object.get_mut("revision") {
            assert!(crate::config_store::approvers::valid_fingerprint(
                revision.as_str().unwrap()
            ));
            *revision = json!("opaque revision");
        }
    }
    // Decisions happen at wall-clock time, unlike the seeded offers. The list
    // after a decision also shows the ones that were made before it.
    if sample["response"]["op"] == client::DECIDE {
        for row in sample["response"]["keys"].as_array_mut().unwrap() {
            let since = row["since_ms"].as_u64().unwrap();
            if since != OFFERED && row["state"] != "waiting" {
                assert!(since > 0);
                row["since_ms"] = json!("decision time");
            }
        }
    }
    sample
}
