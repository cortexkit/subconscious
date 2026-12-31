use std::{path::Path, time::Duration};

use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::restore::{RestoreAction, RestoreStatusNow, RestoreStatusState};

/// A stopped or older service may be what the person is running Setup to fix.
/// If a connected service knows restore status, don't ignore a failed check.
pub async fn refuse_program_change(
    connection: Option<&Path>,
    uninstall: bool,
) -> Result<(), String> {
    let connect = async {
        match connection {
            Some(path) => SubcConsumer::connect_local(path, ConsumerOptions::default()).await,
            None => SubcConsumer::connect_default_local(ConsumerOptions::default()).await,
        }
    };
    let Ok(Ok(client)) = tokio::time::timeout(Duration::from_secs(2), connect).await else {
        return Ok(());
    };
    let unavailable = || {
        "The CortexKit service didn't say whether a restore is running. Try again, or stop the service first with `ck stack stop`."
            .to_owned()
    };
    let reply = match client.restore_status().await {
        Ok(reply) => reply,
        Err(error)
            if super::control::error_body(&error)
                .is_some_and(|body| body.code == "unknown_control_op") =>
        {
            return Ok(())
        }
        Err(error) => {
            crate::setup::presentation::log(format!("restore status: {error}"));
            let may_go_on = super::control::error_body(&error).is_some_and(may_go_on);
            return may_go_on.then_some(()).ok_or_else(unavailable);
        }
    };
    let status: RestoreStatusNow = serde_json::from_value(reply).map_err(|_| unavailable())?;
    refusal(&status, uninstall).map_or(Ok(()), Err)
}

/// The service can't read its record of restores, but it knows that no part is half
/// restored. An update or Setup may be what repairs that service.
fn may_go_on(body: &subc_protocol::ErrorBody) -> bool {
    let blocks = body.detail.as_ref().map(|detail| &detail["blocks_update"]);
    body.code == "restore_unavailable" && blocks == Some(&serde_json::Value::Bool(false))
}

fn refusal(status: &RestoreStatusNow, uninstall: bool) -> Option<String> {
    if !status.facts.blocks_update {
        return None;
    }
    if !uninstall {
        return Some("A restore isn't finished. Run `ck restore --status` to see how to go on or take it back, then update.".into());
    }
    if let Some(run) = &status.status.run {
        let id = super::one_line(&run.run);
        if run.state == RestoreStatusState::Running {
            return Some(format!(
                "A restore is running. Stop it first with `ck restore --stop {id}`, then uninstall."
            ));
        }
        if run.can.contains(&RestoreAction::Undo) {
            return Some(format!(
                "A restore isn't finished. Take it back with `ck restore --undo {id}`, then uninstall."
            ));
        }
    }
    Some(
        "A restore isn't finished. Run `ck restore --status` to see how to take it back, then uninstall."
            .into(),
    )
}

#[cfg(test)]
#[test]
fn restore_update_gate_respects_the_service_bit_even_without_a_run() {
    use subc_control::restore::RestoreStatusFacts;

    assert!(refusal(&RestoreStatusNow::default(), false).is_none());
    let status = RestoreStatusNow {
        facts: RestoreStatusFacts {
            blocks_update: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let update = refusal(&status, false).unwrap();
    let uninstall = refusal(&status, true).unwrap();
    assert!(update.ends_with("then update."));
    assert!(uninstall.ends_with("then uninstall."));
    assert!(update.contains("`ck restore --status`"));
    assert!(uninstall.contains("`ck restore --status`"));
}

#[cfg(test)]
#[test]
fn an_unreadable_record_blocks_no_update_unless_a_part_is_half_restored() {
    use serde_json::json;

    let body = |detail| {
        let body = subc_protocol::ErrorBody::new("restore_unavailable", "unreadable");
        match detail {
            Some(detail) => body.with_detail(detail),
            None => body,
        }
    };
    assert!(may_go_on(&body(Some(json!({"blocks_update": false})))));
    assert!(!may_go_on(&body(Some(json!({"blocks_update": true})))));
    assert!(
        !may_go_on(&body(None)),
        "a service that says nothing about it"
    );
    let other = subc_protocol::ErrorBody::new("restore_sender_not_allowed", "no");
    assert!(!may_go_on(
        &other.with_detail(json!({"blocks_update": false}))
    ));
}
