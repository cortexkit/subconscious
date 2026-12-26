//! Who changed the files of a real plan, and the samples of it.

use super::*;
use crate::config_gate::runtime::EditNoteAnswer;
use subc_protocol::session::{ConfigEditBy, ConfigEditNote, ConfigEditNoteReply};

const FIRST: &str = "agent_11111111111111111111111111111111";
const SECOND: &str = "agent_22222222222222222222222222222222";

fn note(path: &Path, before: &[u8], after: &[u8], agent: &str) -> ConfigEditNote {
    let mut note = ConfigEditNote::new(
        path.to_string_lossy(),
        Some(subc_config::raw_digest(before)),
        Some(subc_config::raw_digest(after)),
        ConfigEditBy::Tool,
    );
    note.agent_id = Some(agent.into());
    note
}

fn by_a_worker(mut note: ConfigEditNote) -> ConfigEditNote {
    note.by = ConfigEditBy::Command;
    note.worker = true;
    note.description = Some("Tidy the settings".into());
    note
}

struct Computer {
    rig: CaptureRig,
    user: PathBuf,
    workspace: PathBuf,
    own: PathBuf,
    service: PathBuf,
}

impl Computer {
    /// A module whose user file and workspace file are approved.
    async fn new() -> Self {
        let rig = CaptureRig::with_declaration(
            true,
            RootIoPool::new().unwrap(),
            true,
            |declared| {
                let number = |title: &str| json!({"type":"integer","title":title,"description":"An invented setting.","default":1});
                declared.schema["properties"] =
                    json!({"lines": number("Lines"), "wait": number("Waiting time")});
            },
        );
        let project = root(&rig.project_scratch, "project");
        rig.set_projects(vec![member("A", Some("W"), &[&project])]);
        let folder = root(&rig.workspace, ".cortexkit");
        let computer = Self {
            user: PathBuf::from(&rig.rig.declaration.user_file),
            workspace: folder.join("a.jsonc"),
            own: rig.rig.path.join("cortexkit/daemon.jsonc"),
            service: rig.rig.path.join("subc.jsonc"),
            rig,
        };
        std::fs::write(&computer.user, br#"{"lines":100}"#).unwrap();
        std::fs::write(&computer.workspace, br#"{"wait":10}"#).unwrap();
        let first = finish(&computer.rig.owner, computer.rig.prepare().await.unwrap());
        computer.approve(&first).await;
        computer
    }

    async fn approve(&self, view: &ConfigPlanView) {
        let generation = self.rig.apply(view).await.unwrap();
        self.rig.ack("A", generation);
        self.rig
            .owner
            .lock()
            .unwrap()
            .store
            .record_delivery(&tuple(None), generation, true)
            .unwrap();
    }

    async fn record(&self, note: ConfigEditNote) -> bool {
        let owner = &self.rig.owner;
        match owner.record_edit_note(note).await.unwrap() {
            EditNoteAnswer::Recorded(recorded) => recorded,
            EditNoteAnswer::AsksForWorkspaces(asked) => {
                owner.record_workspace_edit_note(asked).await
            }
        }
    }

    /// Write the user file as an agent does, and tell the service.
    async fn agent_writes(&self, before: &[u8], after: &[u8]) {
        std::fs::write(&self.user, after).unwrap();
        assert!(self.record(note(&self.user, before, after, FIRST)).await);
    }

    /// Look at the watched files as the service does every two seconds.
    async fn look(&self) {
        let look = self.rig.owner.pending_settings_fingerprints().await;
        look.unwrap().expect("protection is on");
    }

    /// The plan of all changed files, as `config.plan` makes it.
    async fn plan(&self) -> ConfigPlanView {
        let mut prepared = self.rig.prepare().await.unwrap();
        let captured = &prepared.candidate.modules["a"];
        let mut fields = Vec::new();
        if prepared.review_modules.contains("a") {
            fields.extend(
                crate::config_gate::review::expected_fields(
                    "a",
                    &captured.schema,
                    prepared.bases.get("a"),
                    prepared.base_schemas.get("a"),
                    &captured.view,
                )
                .unwrap()
                .into_values(),
            );
        }
        let answers: Vec<_> = prepared
            .project_reviews()
            .map(|(tuple, review)| (tuple.clone(), reply(review)))
            .collect();
        // The project lists the user's changes again. Only the row of the
        // workspace's own file says something new.
        for (tuple, answer) in answers {
            fields.extend(
                prepared
                    .accept_project_review(&tuple, answer)
                    .unwrap()
                    .into_iter()
                    .filter(|field| field.path == "/wait"),
            );
        }
        self.rig
            .owner
            .finish_plan(prepared, |old, new| {
                let mut changeset = daemon_review(old, new)?;
                changeset.fields = fields;
                Ok(changeset)
            })
            .unwrap()
    }

    fn normal(&self, view: &ConfigPlanView) -> Value {
        let mut view = normalize(serde_json::to_value(view).unwrap(), &self.rig, false);
        view["plan"]["daemon_incarnation"] = json!("example-daemon");
        let plan: subc_config::Plan = serde_json::from_value(view["plan"].clone()).unwrap();
        view["digest"] = json!(plan.digest().unwrap());
        view
    }
}

fn plan_get(view: &Value) -> Value {
    json!({"request":{"op":"config.plan_get","digest":view["digest"]},
        "reply":{"op":"config.plan_get","view":view}})
}

fn card(view: &Value) -> Value {
    let card = crate::config_gate::plan_texts::consent_request(
        &serde_json::from_value(view.clone()).unwrap(),
    )
    .unwrap();
    assert!(card.is_consistent());
    serde_json::to_value(card).unwrap()
}

/// Change `subc.jsonc` and return its bytes before and after.
fn change_service_file(path: &Path, argument: &str) -> (Vec<u8>, Vec<u8>) {
    let before = std::fs::read(path).unwrap();
    let mut document: Value = serde_json::from_slice(&before).unwrap();
    document["modules"]["a"]["args"] = json!([argument]);
    let after = serde_json::to_vec(&document).unwrap();
    std::fs::write(path, &after).unwrap();
    (before, after)
}

#[tokio::test]
async fn plan_authors_samples_match_the_daemons_bytes() {
    let computer = Computer::new().await;
    std::fs::write(&computer.user, br#"{"lines":200}"#).unwrap();
    std::fs::write(&computer.workspace, br#"{"wait":30}"#).unwrap();
    std::fs::write(&computer.own, br#"{"confirm_module_control":true}"#).unwrap();
    let request = by_a_worker(note(
        &computer.user,
        br#"{"lines":150}"#,
        br#"{"lines":200}"#,
        SECOND,
    ));
    // The later change of the user file is told first.
    assert!(computer.record(request.clone()).await);
    let user = note(
        &computer.user,
        br#"{"lines":100}"#,
        br#"{"lines":150}"#,
        FIRST,
    );
    assert!(computer.record(user).await);
    // Nobody told how the workspace file came from 10 to 20.
    let workspace = note(
        &computer.workspace,
        br#"{"wait":20}"#,
        br#"{"wait":30}"#,
        FIRST,
    );
    assert!(computer.record(workspace).await);

    let view = computer.plan().await;
    let view = computer
        .rig
        .owner
        .plan_get(&view.digest)
        .inspect(|read| assert_eq!(*read, view))
        .unwrap();
    let view = computer.normal(&view);
    let paths: Vec<_> = view["plan"]["changeset"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["/lines", "/wait", "/confirm_module_control"]);
    let card = card(&view);
    for named in [&view, &card] {
        assert_eq!(
            named["authors"],
            json!([{"agent_id":FIRST,"by":"tool"},
                {"agent_id":SECOND,"by":"command","worker":true,"description":"Tidy the settings"}])
        );
        assert_eq!(
            named["field_authors"],
            json!([{"authors":[0,1]}, {"authors":[0],"others":true}, {"others":true}])
        );
        assert!(named.get("service_file_authors").is_none());
    }

    let request = normalize(serde_json::to_value(request).unwrap(), &computer.rig, false);
    serde_json::from_value::<ConfigEditNote>(request.clone()).unwrap();
    let reply = |recorded| serde_json::to_value(ConfigEditNoteReply::new(recorded)).unwrap();
    assert_samples([
        ("edit-note.request.json", request),
        ("edit-note.reply.json", reply(true)),
        ("edit-note.not-recorded.reply.json", reply(false)),
        ("plan-authors.json", plan_get(&view)),
        ("consent-request-authors.json", card),
    ]);
}

#[tokio::test]
async fn plan_authors_of_the_services_own_list_have_a_row_of_their_own() {
    let computer = Computer::new().await;
    std::fs::write(&computer.own, br#"{"confirm_module_control":true}"#).unwrap();
    let (before, after) = change_service_file(&computer.service, "--more");
    assert!(
        computer
            .record(note(&computer.service, &before, &after, FIRST))
            .await
    );
    let view = computer.normal(&computer.plan().await);
    assert_eq!(view["authors"], json!([{"agent_id":FIRST,"by":"tool"}]));
    assert_eq!(view["field_authors"], json!([{"others":true}]));
    assert_eq!(view["service_file_authors"], json!({"authors":[0]}));
    // A card has no place for this row, so it can't have the author either.
    let card = card(&view);
    for member in ["authors", "field_authors", "service_file_authors"] {
        assert!(card.get(member).is_none(), "{member}");
    }
    assert_samples([("plan-service-file-authors.json", plan_get(&view))]);

    // A person changed the same file before the agent did.
    let (_, by_hand) = change_service_file(&computer.service, "--by-hand");
    let (_, now) = change_service_file(&computer.service, "--again");
    assert!(
        computer
            .record(note(&computer.service, &by_hand, &now, SECOND))
            .await
    );
    let view = serde_json::to_value(computer.plan().await).unwrap();
    assert_eq!(view["authors"], json!([{"agent_id":SECOND,"by":"tool"}]));
    assert_eq!(
        view["service_file_authors"],
        json!({"authors":[0],"others":true})
    );
}

#[tokio::test]
async fn edit_notes_are_kept_only_for_files_that_are_watched() {
    let computer = Computer::new().await;
    let step = |path: &Path| note(path, b"before", b"after", FIRST);
    for path in [
        &computer.user,
        &computer.workspace,
        &computer.own,
        &computer.service,
    ] {
        assert!(computer.record(step(path)).await, "{}", path.display());
        assert!(!computer.record(note(path, b"same", b"same", FIRST)).await);
    }
    // An accepted project's own file gets a card, too, if an agent changed it.
    let folders = computer.rig.project_scratch.canonicalize().unwrap();
    let own = folders.join("project/.cortexkit/a.jsonc");
    assert!(computer.record(step(&own)).await);
    for path in [
        computer.user.with_file_name("unknown.jsonc"),
        folders.join("project/.cortexkit/unknown.jsonc"),
        folders.join("no-project/.cortexkit/a.jsonc"),
        computer.workspace.with_file_name("unknown.jsonc"),
        "cortexkit/a.jsonc".into(),
    ] {
        assert!(!computer.record(step(&path)).await, "{}", path.display());
    }

    std::fs::write(&computer.user, br#"{"lines":200}"#).unwrap();
    let unwatched = note(
        &computer.user.with_file_name("unknown.jsonc"),
        br#"{"lines":100}"#,
        br#"{"lines":200}"#,
        FIRST,
    );
    let before = computer.plan().await;
    assert!(!computer.record(unwatched).await);
    assert_eq!(computer.rig.owner.plan_get(&before.digest).unwrap(), before);

    let off = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
    let path = PathBuf::from(&off.rig.declaration.user_file);
    assert!(
        matches!(
            off.owner.record_edit_note(step(&path)).await.unwrap(),
            EditNoteAnswer::Recorded(false)
        ),
        "nothing waits for an approval while protection is off"
    );
}

const HUNDRED: &[u8] = br#"{"lines":100}"#;
const TWO_HUNDRED: &[u8] = br#"{"lines":200}"#;

/// Each time, a person makes by hand what the agent made before the decision.
#[tokio::test]
async fn edit_notes_of_a_decided_change_name_nobody_for_the_next_one() {
    let computer = Computer::new().await;
    computer.agent_writes(HUNDRED, TWO_HUNDRED).await;
    let changed = computer.plan().await;
    assert_eq!(changed.authors.len(), 1);
    computer.approve(&changed).await;
    std::fs::write(&computer.user, HUNDRED).unwrap();
    computer.approve(&computer.plan().await).await;
    std::fs::write(&computer.user, TWO_HUNDRED).unwrap();
    let by_hand = computer.plan().await;
    assert_eq!(by_hand.plan.changeset.fields.len(), 1);
    assert_eq!(by_hand.authors, []);

    computer.approve(&by_hand).await;
    let (ten, twenty) = (br#"{"wait":10}"#, br#"{"wait":20}"#);
    std::fs::write(&computer.workspace, twenty).unwrap();
    let workspace = note(&computer.workspace, ten, twenty, SECOND);
    assert!(computer.record(workspace).await);
    let changed = computer.plan().await;
    assert_eq!(changed.authors.len(), 1);
    let owner = &computer.rig.owner;
    owner.revert_capture_plan(changed.digest).await.unwrap();
    assert_eq!(std::fs::read(&computer.workspace).unwrap(), ten);
    std::fs::write(&computer.workspace, twenty).unwrap();
    let by_hand = computer.plan().await;
    assert_eq!(by_hand.plan.changeset.fields.len(), 1);
    assert_eq!(by_hand.authors, []);
}

#[tokio::test]
async fn edit_notes_go_when_their_file_is_no_longer_watched_or_protection_ends() {
    let computer = Computer::new().await;
    computer.agent_writes(HUNDRED, TWO_HUNDRED).await;
    std::fs::write(&computer.workspace, br#"{"wait":20}"#).unwrap();
    let workspace = note(
        &computer.workspace,
        br#"{"wait":10}"#,
        br#"{"wait":20}"#,
        SECOND,
    );
    assert!(computer.record(workspace).await);
    let names = |view: ConfigPlanView| -> Vec<_> {
        view.authors
            .into_iter()
            .map(|author| author.agent_id.unwrap())
            .collect()
    };

    // While nobody can say which workspaces there are, no note goes.
    let listed = computer.rig.registry.reply.lock().unwrap().take();
    computer.look().await;
    *computer.rig.registry.reply.lock().unwrap() = listed.clone();
    computer.look().await;
    assert_eq!(names(computer.plan().await), [FIRST, SECOND]);

    let mut gone = listed.clone();
    gone.as_mut().unwrap().workspaces.clear();
    *computer.rig.registry.reply.lock().unwrap() = gone;
    computer.look().await;
    *computer.rig.registry.reply.lock().unwrap() = listed;
    assert_eq!(names(computer.plan().await), [FIRST]);

    let owner = &computer.rig.owner;
    let off = owner.prepare(PlanKind::Unstamp).unwrap();
    let off = owner.finish_plan(off, daemon_review).unwrap();
    assert!(!owner.edit_notes().is_empty());
    computer.rig.apply(&off).await.unwrap();
    assert!(owner.edit_notes().is_empty());
}

#[tokio::test]
async fn edit_notes_of_all_files_together_have_a_limit() {
    let computer = Computer::new().await;
    computer.agent_writes(HUNDRED, TWO_HUNDRED).await;
    let large = "x".repeat(600 * 1024);
    let step = |path: &Path| note(path, b"before", b"after", &large);
    assert!(computer.record(step(&computer.own)).await);
    assert_eq!(computer.plan().await.authors.len(), 1);
    assert!(computer.record(step(&computer.service)).await);
    assert_eq!(computer.plan().await.authors, [], "the oldest note goes");
}
