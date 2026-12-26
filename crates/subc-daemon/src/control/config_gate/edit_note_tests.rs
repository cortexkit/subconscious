//! Who may say who changed a settings file, and a name that comes late.

use super::*;
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_protocol::session::{ConfigEditBy, ConfigEditNote, CONFIG_EDIT_NOTE_OP};

const NONCE: &str = "launch-nonce";

/// The real handler over the fixture's settings, for modules that prove their
/// launch with a nonce.
struct Notes {
    handler: ControlHandler,
    path: std::path::PathBuf,
}

impl Notes {
    fn new(fixture: &Fixture) -> Self {
        let supervisor = SupervisorHandle::new();
        for module in ["aft", "another"] {
            supervisor.set_spawn_nonce(module, NONCE.to_owned());
        }
        Self {
            handler: ControlHandler::new(Arc::new(Registry::default()))
                .with_supervisor(supervisor)
                .with_config_runtime(fixture.owner.clone()),
            path: fixture.scratch.0.join("cortexkit/a.jsonc"),
        }
    }

    fn connect(&self, connection: u64, module: &str, nonce: Option<&str>) -> ConnectionId {
        let connection = ConnectionId::new(connection);
        self.handler
            .registry
            .register_with_control_ops(
                subc_protocol::manifest::ModuleManifest::builder(module, "1.0.0").build(),
                subc_protocol::PROTOCOL_VERSION,
                connection,
                Vec::new(),
            )
            .unwrap();
        self.handler
            .hello_launch_nonces
            .lock()
            .unwrap()
            .record(connection, nonce);
        connection
    }

    async fn send(&self, connection: ConnectionId, body: serde_json::Value) -> serde_json::Value {
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            5,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let ctx = RouteCtx {
            connection_id: connection,
            egress: crate::FrameSink::new(mpsc::channel(1).0),
        };
        let [reply]: [Frame; 1] = self
            .handler
            .handle_control_frame(&ctx, frame)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        serde_json::from_slice(&reply.body).unwrap()
    }

    /// The change that waits in the fixture.
    fn note(&self) -> serde_json::Value {
        let mut note = ConfigEditNote::new(
            self.path.to_string_lossy(),
            Some(subc_config::raw_digest(b"{\"limit\":1}")),
            Some(subc_config::raw_digest(b"{\"limit\":2}")),
            ConfigEditBy::Tool,
        );
        note.agent_id = Some("agent_a".into());
        serde_json::to_value(note).unwrap()
    }
}

/// The waiting change with its row, as a review by the module gives it.
async fn plan(fixture: &mut Fixture) {
    let prepared = fixture
        .owner
        .prepare_pending_settings()
        .await
        .unwrap()
        .unwrap();
    fixture.plan = fixture
        .owner
        .finish_plan(prepared, |old, new| {
            let mut changeset = daemon_review(old, new)?;
            let mut change = FieldChange::new(
                "a",
                "/limit",
                RecordedValue::new(json!(1)),
                RecordedValue::new(json!(2)),
                ApplyKind::Live,
            );
            (change.old_source, change.new_source) = (Layer::User, Layer::User);
            changeset.fields.push(change);
            Ok(changeset)
        })
        .unwrap();
}

/// File the service's own card for the plan.
fn file(
    fixture: &Fixture,
) -> tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>> {
    let (handler, owner) = (fixture.handler.clone(), fixture.owner.clone());
    let digest = fixture.plan.digest.clone();
    let token = owner.next_settings_request_order();
    let attempt = super::super::one_card::AutomaticSettingsAttempt {
        token,
        feedback: None,
        replaces: None,
        of_a_project: false,
    };
    tokio::spawn(async move {
        handler
            .request_pending_settings_approval(owner, digest, attempt)
            .await
    })
}

#[tokio::test]
async fn edit_note_is_taken_only_from_code_tools_itself() {
    let mut fixture = Fixture::new().await;
    plan(&mut fixture).await;
    let notes = Notes::new(&fixture);
    let digest = fixture.plan.digest.clone();
    let refused = [
        ("a client", ConnectionId::new(31)),
        ("another module", notes.connect(32, "another", Some(NONCE))),
        ("the name without a proof", notes.connect(33, "aft", None)),
    ];
    for (who, connection) in refused {
        let reply = notes.send(connection, notes.note()).await;
        assert_eq!(reply["code"], "caller_forbidden", "{who}");
    }
    notes
        .handler
        .registry
        .deregister_connection(ConnectionId::new(33))
        .unwrap();
    let forged = notes.connect(34, "aft", Some("another nonce"));
    let reply = notes.send(forged, notes.note()).await;
    assert_eq!(reply["code"], "caller_forbidden");
    assert_eq!(fixture.owner.plan_get(&digest).unwrap(), fixture.plan);

    notes
        .handler
        .registry
        .deregister_connection(forged)
        .unwrap();
    let code_tools = notes.connect(35, "aft", Some(NONCE));
    let mut unknown = notes.note();
    unknown["sender"] = json!("agent_b");
    let reply = notes.send(code_tools, unknown).await;
    assert_eq!(reply["code"], "invalid_control_body");
    assert_eq!(
        notes.send(code_tools, notes.note()).await,
        json!({"op":CONFIG_EDIT_NOTE_OP,"recorded":true})
    );
    let mut elsewhere = notes.note();
    elsewhere["path"] = json!(fixture.scratch.0.join("notes.txt"));
    assert_eq!(
        notes.send(code_tools, elsewhere).await,
        json!({"op":CONFIG_EDIT_NOTE_OP,"recorded":false})
    );
    assert_eq!(fixture.owner.plan_get(&digest).unwrap().authors.len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn edit_note_after_the_card_shows_in_the_plan_and_changes_nothing_else() {
    let mut fixture = Fixture::new().await;
    plan(&mut fixture).await;
    let notes = Notes::new(&fixture);
    let code_tools = notes.connect(35, "aft", Some(NONCE));
    let apply = file(&fixture);
    let (correlation, card) = fixture.request().await;
    assert!(card.authors.is_empty() && card.field_authors.is_empty());

    assert_eq!(
        notes.send(code_tools, notes.note()).await["recorded"],
        json!(true)
    );
    let named = fixture.owner.plan_get(&fixture.plan.digest).unwrap();
    assert_eq!(
        serde_json::to_value((&named.authors, &named.field_authors)).unwrap(),
        json!([[{"agent_id":"agent_a","by":"tool"}], [{"authors":[0]}]])
    );
    let mut without = named.clone();
    without.authors.clear();
    without.field_authors.clear();
    assert_eq!(without, fixture.plan, "only the names are new");
    assert!(
        fixture.frames.try_recv().is_err(),
        "a name alone files no other card"
    );

    fixture.answer(PHONE, correlation, &card);
    assert!(matches!(
        apply.await.unwrap().unwrap(),
        ConfigControlResponse::Applied { .. }
    ));
    fixture.stop().await;
}

#[tokio::test]
async fn edit_note_between_the_plan_and_the_card_names_the_author_on_it() {
    let mut fixture = Fixture::new().await;
    plan(&mut fixture).await;
    let notes = Notes::new(&fixture);
    let code_tools = notes.connect(35, "aft", Some(NONCE));
    notes.send(code_tools, notes.note()).await;
    let apply = file(&fixture);
    let (correlation, card) = fixture.request().await;
    assert_eq!(
        serde_json::to_value((&card.authors, &card.field_authors)).unwrap(),
        json!([[{"agent_id":"agent_a","by":"tool"}], [{"authors":[0]}]])
    );
    fixture.answer(PHONE, correlation, &card);
    assert!(matches!(
        apply.await.unwrap().unwrap(),
        ConfigControlResponse::Applied { .. }
    ));
    fixture.stop().await;
}

/// The person makes by hand what the agent made before the "no".
#[tokio::test]
async fn edit_note_of_a_declined_change_names_nobody_for_the_next_one() {
    let mut fixture = Fixture::new().await;
    let notes = Notes::new(&fixture);
    let code_tools = notes.connect(35, "aft", Some(NONCE));
    notes.send(code_tools, notes.note()).await;
    plan(&mut fixture).await;
    let changed = std::fs::read(&notes.path).unwrap();
    let apply = file(&fixture);
    let (correlation, card) = fixture.request().await;
    assert_eq!(card.authors.len(), 1);
    let body = ConsentResponse::new(&card, ConsentDecision::Declined);
    let frame = Frame::build(
        FrameType::Response,
        control_flags(),
        0,
        0,
        correlation,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    fixture
        .handler
        .handle_module_relay_response(PHONE, frame)
        .unwrap();
    let declined = apply.await.unwrap().unwrap_err();
    assert_eq!(declined.code, "settings_card_declined");
    assert_ne!(std::fs::read(&notes.path).unwrap(), changed);

    std::fs::write(&notes.path, &changed).unwrap();
    plan(&mut fixture).await;
    assert_eq!(fixture.plan.plan.changeset.fields.len(), 1);
    assert_eq!(fixture.plan.authors, []);
    fixture.stop().await;
}

#[tokio::test]
async fn edit_note_before_the_card_names_the_author_on_it() {
    let mut fixture = Fixture::new().await;
    let notes = Notes::new(&fixture);
    let code_tools = notes.connect(35, "aft", Some(NONCE));
    notes.send(code_tools, notes.note()).await;
    plan(&mut fixture).await;
    assert_eq!(fixture.plan.authors.len(), 1);
    let apply = file(&fixture);
    let (_, card) = fixture.request().await;
    assert_eq!(card.authors, fixture.plan.authors);
    assert_eq!(card.field_authors, fixture.plan.field_authors);
    assert_eq!(card.plan_digest, fixture.plan.digest);
    apply.abort();
    let _ = apply.await;
    fixture.stop().await;
}
