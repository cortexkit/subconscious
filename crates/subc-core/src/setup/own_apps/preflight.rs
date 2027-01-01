use serde_json::json;
use subc_control::CatalogListReply;
use subc_protocol::manifest::ProviderRole;

use super::{connection, Refusal, Search, Transport};
use crate::setup::Component;

// What each part has to declare before anything is changed. Context and Memory
// Manager declares its moves as an internal service, the others on their
// management surfaces.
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
const SERVICE_ENV_MINIMUM: semver::Version = semver::Version::new(0, 1, 9);

async fn catalog(wire: &mut impl Transport) -> Result<CatalogListReply, Refusal> {
    let reply = wire
        .control(
            json!({"op":"catalog.list"}),
            super::connection::CONTROL_BUDGET,
        )
        .await
        .map_err(|error| connection::refusal(error, false))?;
    serde_json::from_value(reply).map_err(|_| Refusal::with_code("unreadable_reply"))
}

fn declares(role: &ProviderRole, method: &str) -> bool {
    match role {
        ProviderRole::ManagementSurface { operations, .. } => {
            operations.iter().any(|operation| operation.name == method)
        }
        ProviderRole::InternalService { operations, .. } => {
            operations.iter().any(|operation| operation == method)
        }
        _ => false,
    }
}

fn supports_service_environment(catalog: &CatalogListReply) -> bool {
    catalog
        .modules
        .iter()
        .find(|row| row.module_id == Component::Thalamus.module_id().expect("catalog part"))
        .and_then(|row| row.module_version.as_deref())
        .and_then(|version| semver::Version::parse(version).ok())
        .is_some_and(|version| version >= SERVICE_ENV_MINIMUM)
}

pub(super) async fn service_environment(wire: &mut impl Transport, terminal: bool) -> bool {
    terminal
        && std::env::var_os("XDG_STATE_HOME").is_some()
        && catalog(wire)
            .await
            .is_ok_and(|catalog| supports_service_environment(&catalog))
}

pub(super) async fn check(
    wire: &mut impl Transport,
    search: Option<Search>,
) -> Result<bool, Refusal> {
    let catalog = catalog(wire).await?;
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
                !row.is_some_and(|row| row.roles.iter().any(|role| declares(role, method)))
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
        return Ok(supports_service_environment(&catalog));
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
    let rows: Vec<_> = REQUIRED
        .iter()
        .map(|(part, methods)| {
            let role = if *part == Component::Mc {
                json!({"role":"internal_service", "service_id":"mc-app-move/v1", "transport":"bulk",
                    "agent_facing":false, "operations":methods})
            } else {
                json!({"role":"management_surface", "config_schema":{}, "observability":[], "identity_scope":[],
                    "operations": methods.iter().map(|name| json!({"name":name,"kind":"query"})).collect::<Vec<_>>()})
            };
            json!({"module_id":part.module_id(), "roles":[role], "control_ops":[]})
        })
        .collect();
    json!({"op":"catalog.list","generation":1,"modules":rows,"subc_ops":[]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_state_home_requires_harness_0_1_9_or_later() {
        for (version, supported) in [
            (None, false),
            (Some("0.1.8"), false),
            (Some("0.1.9-rc.1"), false),
            (Some("0.1.9"), true),
            (Some("0.2.0"), true),
        ] {
            let mut catalog = fixture_reply();
            let module = catalog["modules"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["module_id"] == "thalamus-harness")
                .unwrap();
            module["module_version"] = json!(version);
            let catalog = serde_json::from_value(catalog).unwrap();
            assert_eq!(
                supports_service_environment(&catalog),
                supported,
                "{version:?}"
            );
        }
    }
}
