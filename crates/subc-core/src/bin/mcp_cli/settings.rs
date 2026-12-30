use super::*;
use subc_control::config::{
    ConfigControlRequest as Request, ConfigControlResponse as Response, ConfigEdit,
    ConfigEditAction,
};

pub(super) struct View {
    pub effective: Value,
    generation: u64,
    stamped: bool,
}

pub(super) async fn read(client: &mut CkClient) -> Result<View, CkError> {
    let reply = client
        .rpc_value_with_timeout(
            Request::Show {
                module_id: SETTINGS_MODULE.into(),
                project_id: None,
                through: None,
            },
            CONTROL_RESPONSE_TIMEOUT,
        )
        .await?;
    let Response::Show {
        module_id,
        stamped,
        base_generation,
        effective,
        ..
    } = serde_json::from_value(reply)?
    else {
        return Err(unexpected());
    };
    if module_id != SETTINGS_MODULE {
        return Err(unexpected());
    }
    Ok(View {
        effective,
        generation: base_generation,
        stamped,
    })
}

pub(super) fn update(
    effective: &Value,
    app: &ToolGroupApp,
    selected: &BTreeSet<Group>,
    replace: bool,
) -> BTreeSet<Group> {
    let requested = mcp_apps::requested(effective, app.name);
    let mut groups = groups::resolve(Some(app), &requested, cfg!(windows)).0;
    if replace {
        groups.extend(selected);
    } else {
        groups.retain(|group| !selected.contains(group));
    }
    groups
}

pub(super) async fn change(
    client: &mut CkClient,
    view: View,
    app: &ToolGroupApp,
    selected: &BTreeSet<Group>,
    replace: bool,
) -> Result<(), CkError> {
    let next = update(&view.effective, app, selected, replace);
    let requested = mcp_apps::requested(&view.effective, app.name);
    let (_, ignored) = groups::resolve(Some(app), &requested, cfg!(windows));
    let mut groups = names(&next)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    groups.extend(
        ignored
            .into_iter()
            .filter(|name| Group::parse(name).is_none_or(|group| !selected.contains(&group)))
            .map(str::to_owned),
    );
    if groups == requested {
        return Ok(());
    }
    let entry =
        mcp_apps::settings_entry(&view.effective, app.name).map_or(app.name, |(entry, _)| entry);
    let edit = ConfigEdit {
        module_id: SETTINGS_MODULE.into(),
        layer: "user".into(),
        workspace_id: None,
        project_id: None,
        path: format!("/harness/{entry}/replace_groups"),
        action: ConfigEditAction::Set { set: json!(groups) },
    };
    let reply = client
        .rpc_value_with_timeout(
            Request::Plan {
                base_generations: Some([(SETTINGS_MODULE.into(), view.generation)].into()),
                edits: Some(vec![edit]),
            },
            Duration::from_secs(30),
        )
        .await?;
    let Response::Plan { view: plan } = serde_json::from_value(reply)? else {
        return Err(unexpected());
    };
    let digest = plan.digest;
    if !plan.refusals.is_empty() || plan.nothing_to_approve {
        let _ = client
            .rpc_value_with_timeout(Request::PlanDiscard { digest }, CONTROL_RESPONSE_TIMEOUT)
            .await;
        let causes = plan
            .refusals
            .iter()
            .map(|reason| reason.code.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(refused(
            "mcp_settings_refused",
            format!(
                "CortexKit could not prepare the settings change. Run ck config status. {causes}"
            ),
        ));
    }
    let asking = view
        .stamped
        .then(subc_core::setup::presentation::terminal_for_question)
        .flatten();
    let reply = client
        .rpc_value_with_timeout(
            Request::Apply {
                digest: digest.clone(),
            },
            CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET),
        )
        .await;
    drop(asking);
    match reply {
        Err(CkError::ResponseTimeout { timeout }) => Err(CkError::OutcomeUnknown {
            operation: "MCP settings change".into(), verify_command: "ck doctor".into(), timeout,
        }),
        Err(error @ CkError::Rejected { .. }) => {
            let _ = client.rpc_value_with_timeout(Request::PlanDiscard { digest }, CONTROL_RESPONSE_TIMEOUT).await;
            Err(error)
        }
        Err(error) => Err(error),
        Ok(reply) if reply["waiting"] == true => Err(refused("mcp_settings_waiting", "CortexKit did not apply the settings change. Check Settings and run the command again.".into())),
        Ok(reply) => {
            if matches!(serde_json::from_value(reply)?, Response::Applied { .. }) { Ok(()) } else { Err(unexpected()) }
        }
    }
}

fn unexpected() -> CkError {
    refused(
        "mcp_settings_response",
        "CortexKit returned an unexpected settings reply. Run ck config status.".into(),
    )
}
