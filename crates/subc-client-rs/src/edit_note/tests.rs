use super::*;
use crate::{operator_review_test_support::*, stand_in::serve_against_stand_in_with_ops};
use serde_json::{json, Value};

struct FixtureModule;

#[async_trait]
impl ModuleHandler for FixtureModule {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        unreachable!("fixtures send only channel-0 frames")
    }
}

fn note() -> ConfigEditNote {
    let digest = subc_config::raw_digest(b"{}");
    let mut note = ConfigEditNote::new("/a.jsonc", None, Some(digest), ConfigEditBy::Tool);
    note.agent_id = Some("agent_a".into());
    note
}

#[tokio::test]
async fn edit_note_sends_the_note_and_reads_whether_it_was_recorded() {
    let mut served =
        serve_against_stand_in_with_ops(|_| FixtureModule, &[CONFIG_EDIT_NOTE_OP]).await;
    for recorded in [true, false] {
        let handle = served.handle.clone();
        let call = tokio::spawn(async move { handle.config_edit_note(&note()).await });
        let request = recv(&mut served.daemon).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap(),
            serde_json::to_value(note()).unwrap()
        );
        let reply = json!({"op":"config.edit_note", "recorded":recorded});
        send(
            &mut served.daemon,
            frame(FrameType::Response, request.header.corr, &reply),
        )
        .await;
        let read = timeout(WAIT, call).await.unwrap().unwrap().unwrap();
        assert_eq!(read, recorded);
    }

    let handle = served.handle.clone();
    let call = tokio::spawn(async move { handle.config_edit_note(&note()).await });
    let request = recv(&mut served.daemon).await;
    let refusal = json!({"code":"caller_forbidden", "message":"no"});
    send(
        &mut served.daemon,
        frame(FrameType::Error, request.header.corr, &refusal),
    )
    .await;
    let refused = timeout(WAIT, call).await.unwrap().unwrap().unwrap_err();
    assert_eq!(refused.code(), Some("caller_forbidden"));
    drop(served.daemon);
    timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn edit_note_sends_nothing_to_a_service_without_the_operation() {
    let mut served = serve_against_stand_in_with_ops(|_| FixtureModule, &["catalog.update"]).await;
    let refused = served.handle.config_edit_note(&note()).await.unwrap_err();
    assert_eq!(
        refused,
        ScopeCallError::NotSupported {
            op: CONFIG_EDIT_NOTE_OP
        }
    );
    assert!(
        timeout(Duration::from_millis(30), read_frame(&mut served.daemon))
            .await
            .is_err()
    );
    drop(served.daemon);
    timeout(WAIT, served.serve).await.unwrap().unwrap().unwrap();
}
