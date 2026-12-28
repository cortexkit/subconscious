//! The samples of the card for a project's own files: what the surface gets,
//! both answers, and the withdrawal.

use super::*;
use crate::config_gate::runtime::ApprovalRequest;
use subc_protocol::consent::{ConsentDecision, ConsentRequest, ConsentResponse};
use subc_protocol::session::{ConfigEditBy, ConfigEditNote};

const FONSO: &str = "agent_11111111111111111111111111111111";

#[tokio::test]
async fn project_card_samples_match_the_daemons_bytes() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declared| {
        declared.schema["properties"] = json!({
            "lines": {"type":"integer","title":"Lines","description":"An invented setting.","default":1},
            "wait": {"type":"integer","title":"Waiting time","description":"An invented setting.","default":1}
        });
    });
    let project = root(&rig.project_scratch, "project");
    rig.set_projects(vec![member("A", None, &[&project])]);
    let path = root(&project, ".cortexkit").join("a.jsonc");
    std::fs::write(&path, br#"{"lines":100}"#).unwrap();
    let approved = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&approved).await.unwrap();
    rig.ack("A", generation);

    std::fs::write(&path, br#"{"lines":200}"#).unwrap();
    let mut note = ConfigEditNote::new(
        path.to_string_lossy(),
        Some(subc_config::raw_digest(br#"{"lines":100}"#)),
        Some(subc_config::raw_digest(br#"{"lines":200}"#)),
        ConfigEditBy::Tool,
    );
    note.agent_id = Some(FONSO.into());
    let owner = &rig.owner;
    let crate::config_gate::runtime::EditNoteAnswer::AsksForWorkspaces(asked) =
        owner.record_edit_note(note).await.unwrap()
    else {
        panic!("only the list of projects tells whether the file is watched");
    };
    assert!(owner.record_workspace_edit_note(asked).await);

    let (_, mut due) = owner.project_card_files().await.unwrap().unwrap();
    let look = owner
        .prepare_project_card(due.remove("A").unwrap().contents, None, BTreeMap::new())
        .await
        .unwrap();
    assert!(look.out.is_empty(), "{:?}", look.out);
    let view = finish(owner, look.plan.unwrap());
    let token = owner.next_settings_request_order();
    let shown = owner
        .claim_automatic_settings_plan(&view.digest, token, Some("A".into()), true)
        .unwrap();
    assert_eq!(shown, [path]);

    let mut facts = Rig::facts();
    facts.connection = 0;
    facts.caller = crate::caller_identity::CallerIdentity::daemon_settings();
    facts.phone = Some(crate::config_gate::PhoneSurface {
        keeps_cards: true,
        module_id: "callosum".into(),
        connection: 90,
        spawn_generation: 1,
        enabled_by_policy: true,
        opted_in: true,
        approved_declaration: true,
        reserved: true,
        channel_registered: true,
        program_admitted: true,
        active_registration: true,
    });
    let challenge = owner
        .begin_settings_apply_for_request(
            &view.digest,
            &facts,
            &ApprovalRequest::for_attempt(0),
            token,
            crate::config_gate::ApplyPresence::Local,
        )
        .unwrap();
    let crate::config_gate::ApplyChallenge::Interactive(
        crate::config_gate::ApprovalChallenge::Phone {
            request, deadline, ..
        },
    ) = challenge
    else {
        panic!("a project's files are approved on a paired device");
    };
    assert_eq!(deadline, None);

    let mut request = normalize(serde_json::to_value(&*request).unwrap(), &rig, false);
    request["plan"]["daemon_incarnation"] = json!("example-daemon");
    let plan: subc_config::Plan = serde_json::from_value(request["plan"].clone()).unwrap();
    request["plan_digest"] = json!(plan.digest().unwrap());
    let card: ConsentRequest = serde_json::from_value(request.clone()).unwrap();
    assert!(card.is_consistent());
    assert_eq!(
        card.answer_words()
            .map(|words| (words.approve, words.decline)),
        Some(("Use the new settings", "Keep the approved ones"))
    );
    assert_eq!(
        card.note_code.as_deref(),
        Some(subc_protocol::consent::NOTE_LEAVES_THE_FILE)
    );
    let answer = |decision| serde_json::to_value(ConsentResponse::new(&card, decision)).unwrap();
    assert_samples([
        ("project-settings-card.request.json", request),
        (
            "project-settings-card.approved.reply.json",
            answer(ConsentDecision::Approved),
        ),
        (
            "project-settings-card.declined.reply.json",
            answer(ConsentDecision::Declined),
        ),
        (
            "project-settings-card.withdrawal.json",
            // A CANCEL frame has no body. It names the request by its number.
            json!({"frame":"CANCEL","channel":0,"correlation":12,"body":""}),
        ),
    ]);
}
