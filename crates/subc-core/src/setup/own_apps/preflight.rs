use serde_json::json;
use subc_control::CatalogListReply;
use subc_protocol::manifest::ProviderRole;

use super::{connection, Refusal, Search, Transport};
use crate::setup::Component;

// App moves use an internal route, but the parts advertise these operations
// on their management surfaces so Setup can check compatibility up front.
const REQUIRED: &[(Component, &[&str])] = &[
    (
        Component::Entorhinal,
        &[
            "project.ensure_unmanaged",
            "project.remove_unmanaged",
            "project.unmanaged_root",
        ],
    ),
    (
        Component::Mc,
        &[
            "app_move.start",
            "app_move.status",
            "app_move.look_again",
            "app_move.report",
            "app_move.settings",
            "app_move.switched",
            "app_move.went_back",
            "app_move.give_up",
        ],
    ),
    (
        Component::Thalamus,
        &[
            "personal.apps",
            "personal.ensure_profile",
            "personal.check_app",
        ],
    ),
];

const MODELS: &[&str] = &["models.catalog", "models.download", "model.status"];

pub(super) async fn check(
    wire: &mut impl Transport,
    search: Option<Search>,
) -> Result<(), Refusal> {
    let reply = wire
        .control(
            json!({"op":"catalog.list"}),
            super::connection::CONTROL_BUDGET,
        )
        .await
        .map_err(|error| connection::refusal(error, false))?;
    let catalog: CatalogListReply =
        serde_json::from_value(reply).map_err(|_| Refusal::with_code("unreadable_reply"))?;
    let mut required = REQUIRED.to_vec();
    // The Local AI Engine is optional; when it isn't running there is no
    // model call to check, and the move can use the small model instead.
    if !matches!(search, Some(Search::SmallModel))
        && catalog
            .modules
            .iter()
            .any(|row| row.module_id == "synapse" && !row.roles.is_empty())
    {
        required.push((Component::Synapse, MODELS));
    }
    let mut names = Vec::new();
    for (part, operations) in required {
        let module = part.module_id().expect("catalog part");
        let row = catalog.modules.iter().find(|row| row.module_id == module);
        let missing: Vec<_> = operations
            .iter()
            .filter(|method| {
                !row.is_some_and(|row| {
                    row.roles.iter().any(|role| {
                        matches!(role, ProviderRole::ManagementSurface { operations, .. }
                    if operations.iter().any(|operation| operation.name == **method))
                    })
                })
            })
            .copied()
            .collect();
        if !missing.is_empty() {
            wire.note(
                &format!("check parts, {module}"),
                &format!("connect_parts_too_old: {}", missing.join(", ")),
            );
            names.push(part.person_name());
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let verb = if names.len() == 1 { "is" } else { "are" };
    Err(Refusal::new(
        "connect_parts_too_old",
        &format!(
            "{} {verb} too old for this. Run ck upgrade, then try again.",
            names.join(" and ")
        ),
    ))
}

#[cfg(test)]
pub(super) fn fixture_reply() -> serde_json::Value {
    let rows: Vec<_> = REQUIRED.iter().map(|(part, methods)| json!({
        "module_id": part.module_id(),
        "roles": [{"role":"management_surface", "config_schema":{}, "observability":[], "identity_scope":[],
            "operations": methods.iter().map(|name| json!({"name":name,"kind":"query"})).collect::<Vec<_>>()
        }],
        "control_ops": []
    })).collect();
    json!({"op":"catalog.list","generation":1,"modules":rows,"subc_ops":[]})
}
