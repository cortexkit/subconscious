use std::{io::Read, path::Path};

use serde_json::Value;

use super::{journal, placement, Snapshot};
use crate::setup::own_apps::{self, BackSummary};

const MAX_MANIFEST: u64 = 512 * 1024;

pub(super) fn going_back(root: &Path, snapshot: &Snapshot) -> Result<Option<BackSummary>, String> {
    if !crate::setup::installation_use::OWN_APPS_OFFERED {
        return Ok(None);
    }
    let dir = journal::dir(root, &snapshot.id)?;
    let mut needs_back = false;
    for (index, record) in snapshot.steps.iter().enumerate() {
        let step = &record.step;
        let binary = step
            .target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let binary = binary.trim_end_matches(".exe");
        let module = match binary {
            "ck-thalamus" | "ck-thalamus-harness" => "thalamus-harness",
            "ck-mc" => "magic-context",
            _ => continue,
        };
        let Some((kind, prior, _)) = placement::placement(step) else {
            continue;
        };
        let saved = placement::saved(&dir, index + 1);
        let manifest = placement::verify_copy(&dir, index + 1, kind, &prior)
            .ok()
            .and_then(|()| {
                // A bundle can carry its checked release declaration. An
                // individual saved executable has no adjacent declaration
                // unless the update also saved one as its own file.
                let path = if saved.is_dir() {
                    saved.join("release-manifest.json")
                } else {
                    let (i, row) = snapshot.steps.iter().enumerate().find(|(_, row)| {
                        row.step.module == step.module
                            && row
                                .step
                                .target
                                .file_name()
                                .is_some_and(|name| name == "release-manifest.json")
                    })?;
                    let (kind, prior, _) = placement::placement(&row.step)?;
                    placement::verify_copy(&dir, i + 1, kind, &prior).ok()?;
                    placement::saved(&dir, i + 1)
                };
                let file = subc_os::open_regular_nofollow(&path).ok()?;
                let mut bytes = Vec::new();
                file.take(MAX_MANIFEST + 1).read_to_end(&mut bytes).ok()?;
                if bytes.len() as u64 > MAX_MANIFEST {
                    return None;
                }
                serde_json::from_slice::<Value>(&bytes).ok()
            });
        needs_back |= !manifest
            .as_ref()
            .is_some_and(|manifest| recognizes(module, manifest));
    }
    if needs_back {
        own_apps::back_summary(root).map_err(|error| error.sentence)
    } else {
        Ok(None)
    }
}

fn recognizes(module: &str, manifest: &Value) -> bool {
    match module {
        "thalamus-harness" => manifest
            .pointer("/settings/schema/properties/personal_apps")
            .is_some(),
        "magic-context" => manifest["operations"]
            .as_object()
            .is_some_and(|rows| rows.contains_key("app_move.went_back")),
        _ => false,
    }
}

#[test]
fn personal_apps_undo_needs_an_explicit_saved_target_capability() {
    use serde_json::json;

    assert!(!recognizes(
        "thalamus-harness",
        &json!({"version":"0.1.4","settings":{"schema":{"properties":{}}}})
    ));
    assert!(!recognizes(
        "thalamus-harness",
        &json!({"personal_apps":true})
    ));
    assert!(recognizes(
        "thalamus-harness",
        &json!({"settings":{"schema":{"properties":{"personal_apps":{"type":"object"}}}}})
    ));
    assert!(!recognizes(
        "magic-context",
        &json!({"operations":{"app_move.start":{}}})
    ));
    assert!(recognizes(
        "magic-context",
        &json!({"operations":{"app_move.went_back":{}}})
    ));
}
