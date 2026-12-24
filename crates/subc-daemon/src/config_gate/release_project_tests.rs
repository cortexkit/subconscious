//! Workspace and project files when a module's update changes its settings.

use super::*;
use crate::config_store::DueSettings;
use subc_control::config::setting_note_codes as notes;

fn settings(new: bool) -> serde_json::Value {
    let number =
        |default: i64| json!({"type": "integer", "description": "A setting", "default": default});
    let mut settings = json!({"limit": number(1), "pace": number(if new { 30 } else { 60 })});
    settings["limit"]["x-ck-bound"] = json!("raise_only");
    settings["mode"] = number(0);
    if new {
        settings["added"] = number(4);
    } else {
        settings["old"] = number(2);
        settings["mode"]["x-ck-layers"] = json!(["user"]);
    }
    settings
}

#[tokio::test]
async fn an_update_keeps_what_projects_had_and_starts_nothing_they_couldnt_set() {
    let rig = CaptureRig::with_declaration(true, RootIoPool::new().unwrap(), true, |declared| {
        declared.schema["properties"] = settings(false);
    });
    let project = root(&rig.project_scratch, "updated");
    rig.set_projects(vec![member("P", Some("W"), &[&project])]);
    std::fs::write(&rig.rig.declaration.user_file, r#"{"limit":5}"#).unwrap();
    let file = root(&project, ".cortexkit").join("a.jsonc");
    std::fs::write(&file, r#"{"limit":9,"old":3}"#).unwrap();
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    let generation = rig.apply(&plan).await.unwrap();
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), generation, true)
        .unwrap();
    rig.ack("P", generation);
    let shown = |rig: &CaptureRig| {
        let state = rig.owner.lock().unwrap();
        let (_, body) = state.store.loaded_admission_state();
        body.generations[&body.last_generation]
            .delivery
            .as_ref()
            .unwrap()
            .project_views["a"]["P"]
            .clone()
    };
    assert_eq!(
        shown(&rig).effective,
        json!({"limit": 9, "old": 3, "pace": 60, "mode": 0})
    );

    // This line isn't allowed in a project's file before the update.
    std::fs::write(&file, r#"{"limit":9,"old":3,"mode":8}"#).unwrap();
    {
        let mut state = rig.owner.lock().unwrap();
        let mut releases = state.store.body().unwrap().releases.clone();
        releases.modules.entry("a".into()).or_default().settings_due = Some(DueSettings {
            source: "CortexKit release: a 1.1.0".into(),
            version: Some("1.1.0".into()),
            restored: false,
        });
        state.store.record_releases(releases).unwrap();
    }
    rig.owner
        .delivery_spawned_in_slot(
            "a",
            tokio::time::Instant::now(),
            Duration::ZERO,
            Duration::ZERO,
            true,
        )
        .unwrap()
        .unwrap();
    let mut declaration = rig.rig.declaration.clone();
    declaration.schema["properties"] = settings(true);
    rig.owner
        .declare(ConnectionId::new(20), "a", declaration, true)
        .unwrap();
    let view = shown(&rig);
    assert_eq!(
        view.effective,
        json!({"limit": 9, "pace": 60, "mode": 0, "added": 4})
    );
    // The project's values follow once the module has its own.
    let generation = rig
        .owner
        .lock()
        .unwrap()
        .store
        .body()
        .unwrap()
        .last_generation;
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(&tuple(None), generation, true)
        .unwrap();
    let delivered = rig.get("P", 20);
    assert_eq!(delivered.pending.unwrap().effective, view.effective);

    // The person approves the project's file as it is now. The line for the
    // removed setting is still there and does no harm.
    let plan = finish(&rig.owner, rig.prepare().await.unwrap());
    assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
    rig.apply(&plan).await.unwrap();
    let view = shown(&rig);
    assert_eq!(
        view.effective,
        json!({"limit": 9, "pace": 60, "mode": 8, "added": 4})
    );
    let state = rig.owner.lock().unwrap();
    let (_, body) = state.store.loaded_admission_state();
    let delivery = body.generations[&body.last_generation]
        .delivery
        .as_ref()
        .unwrap();
    let shown = super::super::super::release_settings::approved_notes(
        body,
        "a",
        &delivery.declarations["a"],
        &view,
        Some("P"),
    );
    let codes: Vec<_> = shown
        .iter()
        .map(|note| (note.path.as_str(), note.code.as_str()))
        .collect();
    assert_eq!(
        codes,
        [
            ("/added", notes::NEW),
            ("/pace", notes::KEPT),
            ("/old", notes::REMOVED)
        ]
    );
    assert!(shown
        .iter()
        .all(|note| note.project_id.as_deref() == Some("P")));
}
