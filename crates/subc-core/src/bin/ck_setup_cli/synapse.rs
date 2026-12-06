use std::{io, path::Path, time::Duration};

use ck_ui::setup::Question;
use serde_json::{json, Value};
use subc_control::ClientControlRequest;
use subc_core::setup::{
    presentation::{self, PartState, SetupEvent, SetupSession, MODEL_DOWNLOAD_CONTINUES},
    Component, SynapseBackendCheck,
};
use tokio::time;

use super::super::{
    discover_connection_file, policy_root_cli, terminal_safe_string, CkClient, CkError,
    CONTROL_RESPONSE_TIMEOUT,
};

mod models;
use models::{Model, ModelOptions, Offer};

const COMPONENT: Component = Component::Synapse;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const DOWNLOAD_WINDOW: Duration = Duration::from_secs(60 * 60);
const UNSUPPORTED: &str = "This computer has no graphics hardware Local AI Engine can use, so search works by exact words.";
const UNCERTAIN: &str = "Setup couldn't decide whether Local AI Engine can run here. Search works by exact words for now. Setup will check again next time.";
const CATALOG_UNAVAILABLE: &str = "Setup couldn't find local models it can use. Search works by exact words for now. Setup will check again next time.";

pub(super) async fn offer(
    session: &SetupSession,
    may_ask: bool,
    opctl: &Path,
    check: SynapseBackendCheck,
) -> Result<(), CkError> {
    if let Some(reason) = unavailable_reason(check) {
        show_unavailable(session, may_ask, reason);
        return Ok(());
    }
    let (mut client, offers) =
        match time::timeout(CONTROL_RESPONSE_TIMEOUT, available_models()).await {
            Ok(Ok((client, ModelOptions::Available(offers)))) => (client, offers),
            Ok(Ok((_, ModelOptions::Installed))) => return Ok(()),
            Ok(Ok((_, ModelOptions::Unavailable))) => {
                show_unavailable(session, may_ask, CATALOG_UNAVAILABLE);
                return Ok(());
            }
            Ok(Err(error)) => {
                presentation::log(format!("Local AI Engine model catalog: {error}"));
                show_unavailable(session, may_ask, CATALOG_UNAVAILABLE);
                return Ok(());
            }
            Err(_) => {
                presentation::log("Local AI Engine model catalog check timed out");
                show_unavailable(session, may_ask, CATALOG_UNAVAILABLE);
                return Ok(());
            }
        };

    let picked = if may_ask {
        let choices = offers.iter().map(Offer::choice).collect::<Vec<_>>();
        ask(session, presentation::model_download_question(&choices))
            .and_then(|index| offers.get(index))
    } else {
        None
    };
    let Some(picked) = picked else {
        let commands = offers[0]
            .downloads()
            .map(|model| format!("`{}`", later_command(opctl, model.id)))
            .collect::<Vec<_>>()
            .join(" and ");
        presentation::emit(SetupEvent::SummaryNote {
            line: format!("To download local search models later, run Local AI Engine's control tool: {commands}."),
        });
        return Ok(());
    };

    let watch = download_offer(&mut client, picked, progress, |model, result| {
        report_download(model, result, opctl);
    });
    let installed = if session.screen().is_some() {
        watch.await
    } else {
        tokio::select! {
            result = watch => result,
            () = ctrl_c() => {
                session.important(MODEL_DOWNLOAD_CONTINUES);
                return Err(CkError::RenderedExit { exit_code: 130 });
            }
        }
    };
    if installed {
        presentation::done(COMPONENT, "search models ready");
    } else {
        presentation::limited(COMPONENT, "not all model downloads finished");
    }
    Ok(())
}

async fn ctrl_c() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        presentation::log(format!("could not watch for Ctrl-C: {error}"));
        std::future::pending::<()>().await;
    }
}

fn unavailable_reason(check: SynapseBackendCheck) -> Option<&'static str> {
    match check {
        SynapseBackendCheck::Usable => None,
        SynapseBackendCheck::Unsupported => Some(UNSUPPORTED),
        SynapseBackendCheck::Uncertain => Some(UNCERTAIN),
    }
}

fn show_unavailable(session: &SetupSession, may_ask: bool, reason: &str) {
    if may_ask {
        ask(session, presentation::search_unavailable_question(reason));
    } else {
        presentation::emit(SetupEvent::SummaryNote {
            line: reason.into(),
        });
    }
}

fn ask(session: &SetupSession, question: Question) -> Option<usize> {
    if let Some(screen) = session.screen() {
        return screen.ask(question);
    }
    let answer = presentation::ask_model_download(
        &question,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
    );
    session.account_for_answer_line();
    answer.unwrap_or_else(|error| {
        presentation::log(format!("could not ask about the local AI model: {error}"));
        None
    })
}

fn later_command(opctl: &Path, id: &str) -> String {
    let program = if cfg!(windows) {
        format!("& '{}'", opctl.display().to_string().replace('\'', "''"))
    } else {
        let home = std::env::var_os("HOME");
        let (prefix, path) = match home.as_ref().and_then(|home| opctl.strip_prefix(home).ok()) {
            Some(relative) => ("~/", relative),
            None => ("", opctl),
        };
        let path = path.to_string_lossy();
        if path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        {
            format!("{prefix}{path}")
        } else {
            format!("{prefix}'{}'", path.replace('\'', "'\\''"))
        }
    };
    format!("{program} models download {id}")
}

async fn available_models() -> Result<(CkClient, ModelOptions), CkError> {
    let mut client = CkClient::connect(discover_connection_file(None)?).await?;
    let health = client
        .rpc_value(ClientControlRequest::SupervisorHealthProbe {
            module_id: COMPONENT.label().into(),
        })
        .await?;
    if health["status"] != "ok" {
        return Err(CkError::Message("Local AI Engine isn't running".into()));
    }
    let offers = catalog_offers(&mut client, cfg!(target_os = "macos")).await?;
    Ok((client, offers))
}

async fn catalog_offers(
    client: &mut impl ModelCalls,
    macos: bool,
) -> Result<ModelOptions, CkError> {
    let catalog = client
        .model_call(wire::CATALOG, json!({"runnable_here": true}))
        .await?;
    models::offers(&catalog, macos)
}

trait ModelCalls {
    async fn model_call(&mut self, method: &str, params: Value) -> Result<Value, CkError>;
}

impl ModelCalls for CkClient {
    async fn model_call(&mut self, method: &str, params: Value) -> Result<Value, CkError> {
        let route =
            policy_root_cli::open_management(self, COMPONENT.label(), "setup-model").await?;
        let reply = self
            .route_request_value(route, json!({"method": method, "params": params}))
            .await;
        self.route_goodbye(route).await;
        wire::operation_result(reply?)
    }
}

mod wire {
    use super::*;

    pub(super) const CATALOG: &str = "models.catalog";
    pub(super) const DOWNLOAD: &str = "models.download";
    pub(super) const STATUS: &str = "model.status";

    pub(super) fn operation_result(mut reply: Value) -> Result<Value, CkError> {
        let result = match reply.get_mut("result") {
            Some(result) => result.take(),
            None => reply,
        };
        if result.get("job_id").is_none() {
            if let Some(error) = result.get("error") {
                return Err(CkError::Message(format!(
                    "model operation refused: {error}"
                )));
            }
        }
        Ok(result)
    }

    pub(super) fn status_params(queued: &Value) -> Result<Value, CkError> {
        let job = queued["job_id"].as_str().filter(|id| !id.is_empty());
        job.map(|id| json!({"job_id": id}))
            .ok_or_else(|| CkError::Message("missing model download job ID".into()))
    }

    pub(super) enum Status {
        Installed,
        Waiting(String),
    }

    pub(super) fn job_status(reply: &Value) -> Result<Status, DownloadError> {
        let phrase = match reply["state"].as_str() {
            Some("committed") => return Ok(Status::Installed),
            Some("cancelled") => return Err(DownloadError::Cancelled),
            Some("failed") => {
                let error = &reply["error"];
                if error["code"] == "download_failed"
                    && (error["details"]["reason"] == "storage_full"
                        || error["reason"] == "storage_full")
                {
                    return Err(DownloadError::DiskFull);
                }
                return Err(DownloadError::Failed(error.clone()));
            }
            Some("queued") => "queued".into(),
            Some("downloading") => {
                match (reply["bytes_done"].as_u64(), reply["bytes_total"].as_u64()) {
                    (Some(done), Some(total)) => {
                        presentation::model_download_progress_text(done, total)
                    }
                    _ => "downloading".into(),
                }
            }
            Some("verifying") => "verifying".into(),
            _ => "waiting for the model download".into(),
        };
        Ok(Status::Waiting(phrase))
    }
}

fn progress(phrase: String) {
    presentation::emit(SetupEvent::Part {
        component: COMPONENT,
        state: PartState::ModelDownload { phrase },
    });
}

#[derive(Debug)]
enum DownloadError {
    DiskFull,
    Cancelled,
    Failed(Value),
    Call(CkError),
    TimedOut,
}

impl From<CkError> for DownloadError {
    fn from(error: CkError) -> Self {
        Self::Call(error)
    }
}

fn report_download(model: &Model, result: Result<(), DownloadError>, opctl: &Path) {
    let reason = match result {
        Ok(()) => "installed".into(),
        Err(error) => {
            let reason = match error {
                DownloadError::DiskFull => "download failed: not enough disk space",
                DownloadError::Cancelled => "download was cancelled",
                DownloadError::TimedOut => "setup stopped waiting for the download",
                DownloadError::Failed(detail) => {
                    presentation::log(format!("{} download status: {detail}", model.id));
                    "download failed"
                }
                DownloadError::Call(error) => {
                    presentation::log(format!("{} download request: {error}", model.id));
                    "download failed"
                }
            };
            let command = later_command(opctl, model.id);
            format!("{reason}. To check or retry, run Local AI Engine's control tool: `{command}`")
        }
    };
    presentation::emit(SetupEvent::SummaryNote {
        line: format!("{}: {reason}.", model.name),
    });
}

async fn download_offer(
    client: &mut impl ModelCalls,
    offer: &Offer,
    mut progress: impl FnMut(String),
    mut finished: impl FnMut(&Model, Result<(), DownloadError>),
) -> bool {
    let mut installed = true;
    for model in offer.downloads() {
        let result = time::timeout(DOWNLOAD_WINDOW, download(client, model.id, &mut progress))
            .await
            .unwrap_or(Err(DownloadError::TimedOut));
        installed &= result.is_ok();
        finished(model, result);
    }
    installed
}

async fn download(
    client: &mut impl ModelCalls,
    id: &str,
    mut report: impl FnMut(String),
) -> Result<(), DownloadError> {
    let mut reply = client
        .model_call(wire::DOWNLOAD, json!({"catalog_id": id}))
        .await?;
    let status_params = wire::status_params(&reply)?;
    let mut last = String::new();
    loop {
        match wire::job_status(&reply)? {
            wire::Status::Installed => return Ok(()),
            wire::Status::Waiting(phrase) if phrase != last => {
                last = phrase.clone();
                report(phrase);
            }
            wire::Status::Waiting(_) => {}
        }
        time::sleep(POLL_INTERVAL).await;
        reply = client
            .model_call(wire::STATUS, status_params.clone())
            .await?;
    }
}

#[cfg(test)]
mod tests;
