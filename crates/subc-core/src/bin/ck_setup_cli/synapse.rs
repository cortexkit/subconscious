use std::{io, path::Path, time::Duration};

use serde_json::{json, Value};
use subc_control::ClientControlRequest;
use subc_core::setup::{
    presentation::{self, PartState, SetupEvent, SetupSession, MODEL_DOWNLOAD_CONTINUES},
    Component,
};
use tokio::time;

use super::super::{
    discover_connection_file, policy_root_cli, CkClient, CkError, CONTROL_RESPONSE_TIMEOUT,
};

const COMPONENT: Component = Component::Synapse;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const DOWNLOAD_WINDOW: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, PartialEq, Eq)]
struct ModelOffer {
    bytes: u64,
    update: bool,
}

pub(super) async fn offer(
    session: &SetupSession,
    may_ask: bool,
    opctl: &Path,
) -> Result<(), CkError> {
    let (mut client, model) = match time::timeout(CONTROL_RESPONSE_TIMEOUT, available_model()).await
    {
        Ok(Ok(Some(model))) => model,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(error)) => {
            presentation::log(format!("Local AI Engine model catalog: {error}"));
            return Ok(());
        }
        Err(_) => {
            presentation::log("Local AI Engine model catalog check timed out");
            return Ok(());
        }
    };

    let command = later_command(opctl);
    if !may_ask || !ask(session, model) {
        presentation::emit(SetupEvent::SummaryNote {
            line: format!("Local AI model download skipped. Download it later: {command}"),
        });
        return Ok(());
    }

    let watch = time::timeout(DOWNLOAD_WINDOW, download(&mut client, progress));
    let result = if session.screen().is_some() {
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
    match result {
        Ok(Ok(())) => presentation::done(COMPONENT, "model installed"),
        Ok(Err(error)) => {
            let reason = match &error {
                DownloadError::DiskFull => "model download failed: not enough disk space",
                DownloadError::Cancelled => "model download was cancelled",
                DownloadError::Failed(_) | DownloadError::Call(_) => "model download failed",
            };
            match error {
                DownloadError::Failed(detail) => {
                    presentation::log(format!("model download status: {detail}"))
                }
                DownloadError::Call(error) => {
                    presentation::log(format!("model download request: {error}"))
                }
                DownloadError::DiskFull | DownloadError::Cancelled => {}
            }
            presentation::limited(COMPONENT, format!("{reason}; retry: {command}"));
        }
        Err(_) => presentation::limited(
            COMPONENT,
            format!("stopped waiting for the model download; check or retry: {command}"),
        ),
    }
    Ok(())
}

async fn ctrl_c() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        presentation::log(format!("could not watch for Ctrl-C: {error}"));
        std::future::pending::<()>().await;
    }
}

fn ask(session: &SetupSession, model: ModelOffer) -> bool {
    if let Some(screen) = session.screen() {
        return screen.ask(presentation::model_download_question(
            model.bytes,
            model.update,
        )) == Some(0);
    }
    let answer = presentation::ask_model_download(
        model.bytes,
        model.update,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
    );
    session.account_for_answer_line();
    answer.unwrap_or_else(|error| {
        presentation::log(format!("could not ask about the local AI model: {error}"));
        false
    })
}

fn later_command(opctl: &Path) -> String {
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
    format!("{program} models download {}", wire::MODEL)
}

async fn available_model() -> Result<Option<(CkClient, ModelOffer)>, CkError> {
    let mut client = CkClient::connect(discover_connection_file(None)?).await?;
    let health = client
        .rpc_value(ClientControlRequest::SupervisorHealthProbe {
            module_id: COMPONENT.label().into(),
        })
        .await?;
    if health["status"] != "ok" {
        return Ok(None);
    }
    let catalog = client.model_call(wire::CATALOG, json!({})).await?;
    Ok(wire::offer(&catalog)?.map(|offer| (client, offer)))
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

    pub(super) const MODEL: &str = "qwen3-embedding-0.6b";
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

    pub(super) fn offer(catalog: &Value) -> Result<Option<ModelOffer>, CkError> {
        let models = catalog["models"]
            .as_array()
            .ok_or_else(|| CkError::Message("missing model catalog".into()))?;
        let Some(model) = models.iter().find(|model| model["id"] == MODEL) else {
            return Ok(None);
        };
        let update = match model["install_state"].as_str() {
            Some("installed") => return Ok(None),
            Some("not_installed") => false,
            Some("stale") => true,
            _ => return Err(CkError::Message("unrecognized model install state".into())),
        };
        let backends = model["backends"]
            .as_array()
            .ok_or_else(|| CkError::Message("missing model backends".into()))?;
        if !backends.iter().any(|backend| backend["runnable"] == true) {
            presentation::log(format!(
                "Local AI model has no runnable backend: {backends:?}"
            ));
            return Ok(None);
        }
        let bytes = model["download_bytes"]
            .as_u64()
            .ok_or_else(|| CkError::Message("missing model download size".into()))?;
        Ok(Some(ModelOffer { bytes, update }))
    }

    pub(super) fn download_params() -> Value {
        json!({"catalog_id": MODEL})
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
}

impl From<CkError> for DownloadError {
    fn from(error: CkError) -> Self {
        Self::Call(error)
    }
}

async fn download(
    client: &mut impl ModelCalls,
    mut report: impl FnMut(String),
) -> Result<(), DownloadError> {
    let mut reply = client
        .model_call(wire::DOWNLOAD, wire::download_params())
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
