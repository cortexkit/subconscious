use std::time::Duration;

use serde_json::{json, Value};
use tokio::time;

use super::{
    pages::{Event, Presentation},
    protocol::{self, OwnAppsParts, Refusal},
};
use crate::setup::marked_search_embedding;

const REPLY: Duration = Duration::from_secs(10);
const MODEL_LIMIT: Duration = Duration::from_secs(60 * 60);

/// Approximate download for the two Qwen models on CUDA; the engine's
/// selection and the actual download size can differ by backend.
pub const MODEL_PAIR_ESTIMATED_BYTES: u64 = 2_400_000_000;

struct Model {
    id: String,
    bytes: Option<u64>,
    job: Option<String>,
}

pub(super) struct Models {
    embedding: Model,
    reranker: Option<Model>,
}

pub(super) struct Offer {
    pub(super) bytes: u64,
    pub(super) has_reranker: bool,
}

impl Models {
    pub(super) fn offer(&self) -> Offer {
        Offer {
            bytes: self.embedding.bytes.unwrap_or(0).saturating_add(
                self.reranker
                    .as_ref()
                    .and_then(|model| model.bytes)
                    .unwrap_or(0),
            ),
            has_reranker: self.reranker.is_some(),
        }
    }
}

async fn request(
    parts: &mut impl OwnAppsParts,
    method: &str,
    body: Value,
) -> Result<Value, Refusal> {
    protocol::decode(parts.call("synapse", method, body, REPLY).await?)
}

pub(super) async fn models(parts: &mut impl OwnAppsParts) -> Result<Option<Models>, Refusal> {
    let response = match request(parts, "models.catalog", json!({"runnable_here":true})).await {
        Err(error)
            if matches!(
                error.code.as_str(),
                "unknown_module" | "target_unavailable" | "module_disabled" | "module_warming"
            ) =>
        {
            return Ok(None)
        }
        response => response?,
    };
    let rows = response["models"].as_array().ok_or_else(unreadable)?;
    let embeddings = ["qwen3-embedding-0.6b", "gte-modernbert-base"];
    // Between these two, this order stands, whichever of them the engine marks.
    let marked = marked_search_embedding(rows)
        .map(|(id, _)| id)
        .filter(|id| !embeddings.contains(id));
    let embedding = select(rows, marked.into_iter().chain(embeddings))?;
    let rerank = if cfg!(target_os = "macos") {
        ["gte-reranker-modernbert-base", "qwen3-reranker-0.6b"]
    } else {
        ["qwen3-reranker-0.6b", "gte-reranker-modernbert-base"]
    };
    let reranker = select(rows, rerank)?;
    Ok(embedding.map(|embedding| Models {
        embedding,
        reranker,
    }))
}

fn select<'a>(
    rows: &[Value],
    ordered: impl IntoIterator<Item = &'a str>,
) -> Result<Option<Model>, Refusal> {
    let mut available = None;
    for id in ordered {
        let Some(row) = rows.iter().find(|row| row["id"] == id) else {
            continue;
        };
        let backends = row["backends"].as_array().ok_or_else(unreadable)?;
        if !backends.iter().any(|backend| backend["runnable"] == true) {
            continue;
        }
        match row["install_state"].as_str() {
            Some("installed") => {
                return Ok(Some(Model {
                    id: id.into(),
                    bytes: None,
                    job: None,
                }))
            }
            Some("not_installed" | "stale") => {
                available.get_or_insert(Model {
                    id: id.into(),
                    job: row["download_job_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned),
                    bytes: Some(row["download_bytes"].as_u64().ok_or_else(unreadable)?),
                });
            }
            _ => return Err(unreadable()),
        }
    }
    Ok(available)
}

pub(super) async fn download(
    parts: &mut impl OwnAppsParts,
    ui: &impl Presentation,
    models: Models,
) -> Result<(), Refusal> {
    for model in std::iter::once(models.embedding)
        .chain(models.reranker)
        .filter(|model| model.bytes.is_some())
    {
        let job = if let Some(job) = model.job {
            job
        } else {
            // requests for the same catalog manifest attach to one download.
            let start = request(parts, "models.download", json!({"catalog_id":model.id})).await?;
            start["job_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(Refusal::unconfirmed)?
        };
        time::timeout(MODEL_LIMIT, async {
            loop {
                let state = request(parts, "model.status", json!({"job_id":job})).await?;
                match state["state"].as_str() {
                    Some("committed") => return Ok(()),
                    Some("queued" | "downloading" | "verifying") => {
                        ui.event(Event::ConnectModelDownload {
                            done_bytes: state["bytes_done"].as_u64(),
                            total_bytes: state["bytes_total"].as_u64(),
                        });
                    }
                    Some("failed" | "cancelled") => {
                        return Err(Refusal::from_wire(&state["error"])
                            .with_part("synapse", "model.status"));
                    }
                    _ => return Err(unreadable()),
                }
                time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .map_err(|_| Refusal::unconfirmed())??;
    }
    Ok(())
}

fn unreadable() -> Refusal {
    Refusal::new("unreadable_reply", protocol::UNREADABLE)
}
