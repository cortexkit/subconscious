use super::{terminal_safe_string, CkError, Value};
use subc_core::setup::{marked_search_embedding, presentation::SearchModelChoice};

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
    pub id: String,
    pub name: String,
    pub download_bytes: Option<u64>,
    publisher: String,
    english_only: bool,
    languages: usize,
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
            Some(reranker) if reranker.download_bytes.is_none() => {
                (embedding.language_label(), embedding_description(embedding))
            }
            Some(reranker) if embedding.publisher == reranker.publisher => (
                self.label,
                format!(
                    "{} + {}, from huggingface.co, published by {}.",
                    embedding.described_name(),
                    reranker.name,
                    embedding.publisher
                ),
            ),
            Some(reranker) => (
                self.label,
                format!(
                    "{} by {} + {} by {}, both from huggingface.co.",
                    embedding.described_name(),
                    embedding.publisher,
                    reranker.name,
                    reranker.publisher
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
        embedding.described_name(),
        embedding.publisher
    )
}

impl Model {
    fn language_label(&self) -> &'static str {
        match (self.english_only, self.languages) {
            (true, _) => "English only",
            (false, 1) => "One language",
            (false, 2..=19) => "Multiple languages",
            (false, _) => "Any language",
        }
    }

    fn described_name(&self) -> String {
        match self.languages {
            2.. => format!("{} ({} languages)", self.name, self.languages),
            _ => self.name.clone(),
        }
    }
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
    // For the models that this table knows, its order and its facts stand. An
    // older engine marks one of them, too, and doesn't say who published it.
    let marked = marked_search_embedding(rows)
        .filter(|(id, _)| MODEL_INFO.iter().all(|info| info.id != *id));
    let mut embeddings = marked
        .map(marked_model)
        .transpose()?
        .into_iter()
        .collect::<Vec<_>>();
    let mut rerankers = Vec::new();
    for info in MODEL_INFO {
        if let Some(model) = runnable_model(rows, info)? {
            if [QWEN_EMBEDDING, GTE_EMBEDDING].contains(&model.id.as_str()) {
                embeddings.push(model);
            } else {
                rerankers.push(model);
            }
        }
    }
    keep_installed(&mut embeddings);
    keep_installed(&mut rerankers);
    let Some(embedding) = embeddings.first().cloned() else {
        return Ok(ModelOptions::Unavailable);
    };
    let recommended = recommended_pair(embedding, &rerankers, macos);
    let english = if recommended.reranker.is_none() || recommended.embedding.id == GTE_EMBEDDING {
        None
    } else {
        find(&embeddings, GTE_EMBEDDING)
            .zip(find(&rerankers, GTE_RERANKER))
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

fn keep_installed(models: &mut Vec<Model>) {
    // Keep what's installed instead of suggesting a replacement.
    if models.iter().any(|model| model.download_bytes.is_none()) {
        models.retain(|model| model.download_bytes.is_none());
    }
}

fn find(models: &[Model], id: &str) -> Option<Model> {
    models.iter().find(|model| model.id == id).cloned()
}

fn recommended_pair(embedding: Model, rerankers: &[Model], macos: bool) -> Offer {
    // On a Mac the Qwen3 reranker runs only on the Neural Engine, where it and the Qwen3
    // embedder evict each other's compiled programs; the GTE reranker runs on Metal.
    const MAC_RERANKERS: [&str; 2] = [GTE_RERANKER, QWEN_RERANKER];
    const LINUX_WINDOWS_RERANKERS: [&str; 2] = [QWEN_RERANKER, GTE_RERANKER];
    let order = if macos {
        MAC_RERANKERS
    } else {
        LINUX_WINDOWS_RERANKERS
    };
    let reranker = order.iter().find_map(|id| find(rerankers, id));
    let label = match (
        embedding.language_label(),
        reranker.as_ref().map(|model| model.english_only),
    ) {
        ("Any language", Some(true)) => "Any language, English-only reranker",
        ("Any language", None) if embedding.languages == 0 => "Any language, embedding only",
        ("English only", None) => "English only, embedding only",
        (label, _) => label,
    };
    Offer {
        label,
        embedding,
        reranker,
    }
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
    let name = model["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback_name);
    Ok(Some(Model {
        id: id.into(),
        name: terminal_safe_string(name),
        download_bytes: download_bytes(id, model)?,
        publisher: publisher.into(),
        english_only,
        languages: 0,
    }))
}

fn marked_model((id, row): (&str, &Value)) -> Result<Model, CkError> {
    let text = |field: &str| {
        row[field]
            .as_str()
            .filter(|text| !text.trim().is_empty() && text.chars().nth(300).is_none())
            .map(terminal_safe_string)
            .ok_or_else(|| CkError::Message(format!("missing or invalid model {field} for {id}")))
    };
    Ok(Model {
        id: id.into(),
        name: text("name")?,
        publisher: text("publisher")?,
        english_only: row["languages"].as_array().map_or(
            id == GTE_EMBEDDING,
            |languages| matches!(languages.as_slice(), [language] if language == "en"),
        ),
        languages: row["languages"].as_array().map_or(0, Vec::len),
        download_bytes: download_bytes(id, row)?,
    })
}

fn download_bytes(id: &str, model: &Value) -> Result<Option<u64>, CkError> {
    match model["install_state"].as_str() {
        Some("installed") => Ok(None),
        Some("not_installed" | "stale") => {
            Ok(Some(model["download_bytes"].as_u64().ok_or_else(|| {
                CkError::Message(format!("missing model download size for {id}"))
            })?))
        }
        _ => Err(CkError::Message(format!(
            "unrecognized install state for {id}"
        ))),
    }
}
