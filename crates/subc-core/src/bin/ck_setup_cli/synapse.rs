use std::{borrow::Cow, path::Path, time::Duration};

use ck_ui::setup::Question;
use serde_json::{json, Value};
use subc_control::ClientControlRequest;
use subc_core::setup::{
    presentation::{
        self, PartState, SetupEvent, SetupSession, StreamQuestion, MODEL_DOWNLOAD_CONTINUES,
    },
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
    check: SynapseBackendCheck,
) -> Result<(), CkError> {
    if let Some(reason) = unavailable_reason(&check) {
        show_unavailable(session, may_ask, &reason);
        return Ok(());
    }
    if let Some(notice) = check.experimental_notice() {
        presentation::limited(COMPONENT, notice);
    }
    let (mut client, offers) =
        match time::timeout(CONTROL_RESPONSE_TIMEOUT, available_models(None)).await {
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
        ask(
            session,
            presentation::model_download_question(&choices),
            StreamQuestion::new("search_models", "Skip"),
        )
        .and_then(|index| offers.get(index))
    } else {
        None
    };
    let Some(picked) = picked else {
        for (terminal, app) in deferred_download_lines(&offers[0]) {
            summary_note(terminal, app);
        }
        return Ok(());
    };

    download_selected_offer(session, &mut client, picked, check).await
}

async fn download_selected_offer(
    session: &SetupSession,
    client: &mut impl ModelCalls,
    picked: &Offer,
    check: SynapseBackendCheck,
) -> Result<(), CkError> {
    let watch = download_offer(client, picked, progress, report_download);
    let installed = if session.screen().is_some() || session.stream().is_some() {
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
    // Keep the hardware notice on the row after download progress. The summary
    // already reports the outcome of each model download separately.
    if let Some(notice) = check.experimental_notice() {
        presentation::limited(COMPONENT, notice);
    } else if installed {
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

fn unavailable_reason(check: &SynapseBackendCheck) -> Option<Cow<'static, str>> {
    match check {
        SynapseBackendCheck::Usable | SynapseBackendCheck::UsableExperimental => None,
        SynapseBackendCheck::Unsupported => Some(UNSUPPORTED.into()),
        SynapseBackendCheck::Blocked(reason) => Some(
            format!("{reason} Until then, search works by exact words. Setup will check again next time.")
                .into(),
        ),
        SynapseBackendCheck::Uncertain => Some(UNCERTAIN.into()),
    }
}

fn show_unavailable(session: &SetupSession, may_ask: bool, reason: &str) {
    if may_ask {
        ask(
            session,
            presentation::search_unavailable_question(reason),
            StreamQuestion::new("search_unavailable", "Continue"),
        );
    } else {
        presentation::emit(SetupEvent::SummaryNote {
            line: reason.into(),
        });
    }
}

fn ask(session: &SetupSession, question: Question, meta: StreamQuestion) -> Option<usize> {
    if let Some(stream) = session.stream() {
        return stream.ask(question, meta);
    }
    if let Some(screen) = session.screen() {
        return screen.ask(question);
    }
    session
        .ask_model_download_on_terminal(&question)
        .unwrap_or_else(|error| {
            presentation::log(format!("could not ask about the local AI model: {error}"));
            None
        })
}

fn deferred_download_lines(offer: &Offer) -> impl Iterator<Item = (String, String)> + '_ {
    std::iter::once((
        "To download local search models later, run:".into(),
        "You can download these local search models later:".into(),
    ))
    .chain(
        offer
            .downloads()
            .map(|model| (later_command(model.id), model.name.clone())),
    )
}

fn summary_note(terminal: String, app: String) {
    presentation::emit_with_stream(
        SetupEvent::SummaryNote { line: terminal },
        SetupEvent::SummaryNote { line: app },
    );
}

fn later_command(id: &str) -> String {
    format!("ck synapse models download {id}")
}

/// Whether Local AI Engine runs here, could use a search model and has none yet, so
/// that setup asks about them. False when it can't tell.
pub(in super::super) async fn models_are_missing(connection: Option<&Path>) -> bool {
    matches!(
        available_models(connection).await,
        Ok((_, ModelOptions::Available(_)))
    )
}

async fn available_models(connection: Option<&Path>) -> Result<(CkClient, ModelOptions), CkError> {
    let mut client = CkClient::connect(discover_connection_file(connection)?).await?;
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
        Waiting(ModelProgress),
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
        let downloading = reply["state"] == "downloading";
        Ok(Status::Waiting(ModelProgress {
            phrase,
            done_bytes: downloading.then(|| reply["bytes_done"].as_u64()).flatten(),
            total_bytes: downloading.then(|| reply["bytes_total"].as_u64()).flatten(),
        }))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ModelProgress {
    phrase: String,
    done_bytes: Option<u64>,
    total_bytes: Option<u64>,
}

fn progress(progress: ModelProgress, redraw_terminal: bool) {
    presentation::emit(SetupEvent::DownloadProgress {
        component: COMPONENT,
        state: PartState::ModelDownload {
            phrase: progress.phrase,
        },
        done_bytes: progress.done_bytes,
        total_bytes: progress.total_bytes,
        redraw_terminal,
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

fn report_download(model: &Model, result: Result<(), DownloadError>) {
    let name = &model.name;
    match result {
        Ok(()) => presentation::emit(SetupEvent::SummaryNote {
            line: format!("{name}: installed."),
        }),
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
            let command = later_command(model.id);
            summary_note(
                format!("{name}: {reason}. To retry, run `{command}`."),
                format!("{name}: {reason}. See the log, then try the download again."),
            );
        }
    }
}

async fn download_offer(
    client: &mut impl ModelCalls,
    offer: &Offer,
    mut progress: impl FnMut(ModelProgress, bool),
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
    mut report: impl FnMut(ModelProgress, bool),
) -> Result<(), DownloadError> {
    let mut reply = client
        .model_call(wire::DOWNLOAD, json!({"catalog_id": id}))
        .await?;
    let status_params = wire::status_params(&reply)?;
    let mut last: Option<ModelProgress> = None;
    loop {
        match wire::job_status(&reply)? {
            wire::Status::Installed => return Ok(()),
            wire::Status::Waiting(update) if last.as_ref() != Some(&update) => {
                let redraw_terminal = last
                    .as_ref()
                    .is_none_or(|last| last.phrase != update.phrase);
                last = Some(update.clone());
                report(update, redraw_terminal);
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
