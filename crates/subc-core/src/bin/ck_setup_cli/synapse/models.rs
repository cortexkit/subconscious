use super::{terminal_safe_string, CkError, Value};
use subc_core::setup::presentation::SearchModelChoice;

pub(super) const QWEN_EMBEDDING: &str = "qwen3-embedding-0.6b";
pub(super) const QWEN_RERANKER: &str = "qwen3-reranker-0.6b";
pub(super) const GTE_EMBEDDING: &str = "gte-modernbert-base";
pub(super) const GTE_RERANKER: &str = "gte-reranker-modernbert-base";

const QWEN: &str = "Qwen (Alibaba Cloud)";
const GTE: &str = "Alibaba's NLP group";

struct ModelInfo {
    id: &'static str,
    name: &'static str,
    publisher: &'static str,
    english_only: bool,
}

const MODEL_INFO: [ModelInfo; 4] = [
    ModelInfo {
        id: QWEN_EMBEDDING,
        name: "Qwen3 Embedding 0.6B",
        publisher: QWEN,
        english_only: false,
    },
    ModelInfo {
        id: QWEN_RERANKER,
        name: "Qwen3 Reranker 0.6B",
        publisher: QWEN,
        english_only: false,
    },
    ModelInfo {
        id: GTE_EMBEDDING,
        name: "GTE ModernBERT Base",
        publisher: GTE,
        english_only: true,
    },
    ModelInfo {
        id: GTE_RERANKER,
        name: "GTE Reranker ModernBERT Base",
        publisher: GTE,
        english_only: true,
    },
];

#[derive(Clone, Debug)]
pub(super) struct Model {
    pub id: &'static str,
    pub name: String,
    pub download_bytes: Option<u64>,
    publisher: &'static str,
    english_only: bool,
}

#[derive(Debug)]
pub(super) struct Offer {
    label: &'static str,
    pub embedding: Model,
    pub reranker: Option<Model>,
}

impl Offer {
    pub fn needs_embedding(&self) -> bool {
        self.embedding.download_bytes.is_some()
    }

    fn models(&self) -> impl Iterator<Item = &Model> {
        std::iter::once(&self.embedding).chain(self.reranker.iter())
    }

    pub fn downloads(&self) -> impl Iterator<Item = &Model> {
        self.models().filter(|model| model.download_bytes.is_some())
    }

    pub fn choice(&self) -> SearchModelChoice {
        let embedding = &self.embedding;
        let (label, models) = match &self.reranker {
            Some(reranker) if !self.needs_embedding() => (
                if reranker.english_only {
                    "English-only reranker"
                } else {
                    "Reranker"
                },
                format!(
                    "{}, from huggingface.co, published by {}.",
                    reranker.name, reranker.publisher
                ),
            ),
            Some(reranker) if reranker.download_bytes.is_none() => (
                if embedding.english_only {
                    "English only"
                } else {
                    "Any language"
                },
                embedding_description(embedding),
            ),
            Some(reranker) if embedding.publisher == reranker.publisher => (
                self.label,
                format!(
                    "{} + {}, from huggingface.co, published by {}.",
                    embedding.name, reranker.name, embedding.publisher
                ),
            ),
            Some(reranker) => (
                self.label,
                format!(
                    "{} by {} + {} by {}, both from huggingface.co.",
                    embedding.name, embedding.publisher, reranker.name, reranker.publisher
                ),
            ),
            None => (self.label, embedding_description(embedding)),
        };
        SearchModelChoice {
            label,
            bytes: self
                .downloads()
                .filter_map(|model| model.download_bytes)
                .fold(0, u64::saturating_add),
            models,
            has_reranker: self.reranker.is_some(),
        }
    }
}

fn embedding_description(embedding: &Model) -> String {
    format!(
        "{}, an embedding model from huggingface.co, published by {}.",
        embedding.name, embedding.publisher
    )
}

#[derive(Debug)]
pub(super) enum ModelOptions {
    Unavailable,
    Installed,
    Available(Vec<Offer>),
}

pub(super) fn offers(catalog: &Value, macos: bool) -> Result<ModelOptions, CkError> {
    let rows = catalog["models"]
        .as_array()
        .ok_or_else(|| CkError::Message("missing model catalog".into()))?;
    let models = MODEL_INFO
        .into_iter()
        .map(|info| runnable_model(rows, info))
        .collect::<Result<Vec<_>, _>>()?;
    let mut models = models.into_iter().flatten().collect::<Vec<_>>();
    // Keep an installed model in each role instead of suggesting a replacement
    // just because a different model would be recommended on a new installation.
    for role in [
        [QWEN_EMBEDDING, GTE_EMBEDDING],
        [QWEN_RERANKER, GTE_RERANKER],
    ] {
        if models
            .iter()
            .any(|model| role.contains(&model.id) && model.download_bytes.is_none())
        {
            models.retain(|model| !role.contains(&model.id) || model.download_bytes.is_none());
        }
    }
    let Some(recommended) = recommended_pair(&models, macos) else {
        return Ok(ModelOptions::Unavailable);
    };
    let english = if recommended.embedding.id == GTE_EMBEDDING {
        None
    } else {
        find(&models, GTE_EMBEDDING)
            .zip(find(&models, GTE_RERANKER))
            .map(|(embedding, reranker)| Offer {
                label: "English only, smaller",
                embedding,
                reranker: Some(reranker),
            })
    };
    let offers = std::iter::once(recommended)
        .chain(english)
        .collect::<Vec<_>>();
    if offers[0].downloads().next().is_none() {
        Ok(ModelOptions::Installed)
    } else {
        Ok(ModelOptions::Available(offers))
    }
}

fn find(models: &[Model], id: &str) -> Option<Model> {
    models.iter().find(|model| model.id == id).cloned()
}

fn recommended_pair(models: &[Model], macos: bool) -> Option<Offer> {
    // On a Mac the Qwen3 reranker runs only on the Neural Engine, where it and the Qwen3
    // embedder evict each other's compiled programs; the GTE reranker runs on Metal.
    const MAC_RERANKERS: [&str; 2] = [GTE_RERANKER, QWEN_RERANKER];
    const LINUX_WINDOWS_RERANKERS: [&str; 2] = [QWEN_RERANKER, GTE_RERANKER];
    let embedding = find(models, QWEN_EMBEDDING).or_else(|| find(models, GTE_EMBEDDING))?;
    let order = if macos {
        MAC_RERANKERS
    } else {
        LINUX_WINDOWS_RERANKERS
    };
    let reranker = order.iter().find_map(|id| find(models, id));
    let label = match (
        embedding.english_only,
        reranker.as_ref().map(|model| model.english_only),
    ) {
        (false, Some(false)) => "Any language",
        (false, Some(true)) => "Any language, English-only reranker",
        (false, None) => "Any language, embedding only",
        (true, Some(_)) => "English only",
        (true, None) => "English only, embedding only",
    };
    Some(Offer {
        label,
        embedding,
        reranker,
    })
}

fn runnable_model(rows: &[Value], info: ModelInfo) -> Result<Option<Model>, CkError> {
    let ModelInfo {
        id,
        name: fallback_name,
        publisher,
        english_only,
    } = info;
    let Some(model) = rows.iter().find(|model| model["id"] == id) else {
        return Ok(None);
    };
    let backends = model["backends"]
        .as_array()
        .ok_or_else(|| CkError::Message(format!("missing backends for {id}")))?;
    if !backends.iter().any(|backend| backend["runnable"] == true) {
        return Ok(None);
    }
    let download_bytes = match model["install_state"].as_str() {
        Some("installed") => None,
        Some("not_installed" | "stale") => Some(
            model["download_bytes"]
                .as_u64()
                .ok_or_else(|| CkError::Message(format!("missing model download size for {id}")))?,
        ),
        _ => {
            return Err(CkError::Message(format!(
                "unrecognized install state for {id}"
            )))
        }
    };
    let name = model["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback_name);
    Ok(Some(Model {
        id,
        name: terminal_safe_string(name),
        download_bytes,
        publisher,
        english_only,
    }))
}
