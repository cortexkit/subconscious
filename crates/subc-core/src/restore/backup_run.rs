use serde::Deserialize;
use serde_json::json;

use super::{
    backup::{bad_reply, request, Route},
    Refusal,
};

#[derive(Deserialize)]
struct Ready {
    ready: bool,
}

pub(super) async fn ready(route: &impl Route, run: &str) -> Result<(), Refusal> {
    let reply: Ready = request(route, "engram.restore_ready", json!({"restore_run":run})).await?;
    if !reply.ready {
        return Err(not_ready());
    }
    Ok(())
}

pub(super) fn not_ready() -> Refusal {
    Refusal::new("backup_not_ready", "Backup and Restore couldn't make this backup ready. Check your connection before continuing.")
}

#[derive(Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(super) enum Preparation {
    Preparing {
        bytes_done: Option<u64>,
        bytes_total: Option<u64>,
    },
    /// Backup and Restore gives the folder's digest to the service, not to `ck`.
    Prepared {},
}

pub(super) async fn prepare(
    route: &impl Route,
    run: &str,
    module: &str,
) -> Result<Preparation, Refusal> {
    request(
        route,
        "engram.restore_prepare",
        json!({"restore_run":run, "module":module}),
    )
    .await
}

#[derive(Deserialize)]
struct Finished {
    released: bool,
}

pub(super) async fn finish(route: &impl Route, run: &str) -> Result<(), Refusal> {
    let reply: Finished =
        request(route, "engram.restore_finish", json!({"restore_run":run})).await?;
    if !reply.released {
        return Err(bad_reply());
    }
    Ok(())
}
