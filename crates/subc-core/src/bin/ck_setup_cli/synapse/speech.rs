use super::super::super::{CONTROL_RESPONSE_TIMEOUT, OPERATOR_RESPONSE_BUDGET};
use super::{
    ask, catalog_check, catalog_interrupted, discover_connection_file, json, later_command,
    presentation, summary_note, terminal_safe_string, time, wire, CkClient, CkError, Duration,
    ModelCalls, Path, Question, SetupSession, StreamQuestion, Value, POLL_INTERVAL,
};
use subc_control::{
    config::{
        ConfigControlRequest as Request, ConfigControlResponse as Response, ConfigEdit,
        ConfigEditAction,
    },
    ClientControlRequest,
};
use subc_core::setup::Component;

const MODULE: Component = Component::Colliculus;
const SETTING: &str = "/local_speech_model";
const NOT_NOW: &str = "Not now";

pub(super) fn unavailable(reason: &str) {
    presentation::log(format!("Voice messages model not offered: {reason}"));
}

pub(super) async fn choose(
    session: &SetupSession,
    connection: Option<&Path>,
    may_ask: bool,
) -> Result<Option<Selection>, CkError> {
    if !may_ask {
        unavailable("this run cannot ask a person");
        return Ok(None);
    }
    let (client, offers) =
        match catalog_check(available(connection), catalog_interrupted(session)).await {
            Ok(available) => available,
            Err(error @ CkError::RenderedExit { exit_code: 130 }) => return Err(error),
            Err(error) => {
                unavailable(&error.to_string());
                return Ok(None);
            }
        };
    let picked = ask(
        session,
        question(&offers.models),
        StreamQuestion::new("speech_models", NOT_NOW),
    )
    .and_then(|index| offers.models.into_iter().nth(index));
    Ok(picked.map(|model| Selection {
        client,
        model,
        default: offers.default,
        names: offers.names,
    }))
}

async fn available(connection: Option<&Path>) -> Result<(CkClient, Offers), CkError> {
    let mut client = CkClient::connect(discover_connection_file(connection)?).await?;
    let module_id = MODULE.label();
    let health = client
        .rpc_value(ClientControlRequest::SupervisorHealthProbe {
            module_id: module_id.into(),
        })
        .await?;
    if health["status"] != "ok" {
        return Err(CkError::Message("Voice and Media is not healthy".into()));
    }

    let mut settings = settings_client(connection).await?;
    let reply = settings
        .rpc_value_with_timeout(
            Request::Schema {
                module_id: module_id.into(),
            },
            CONTROL_RESPONSE_TIMEOUT,
        )
        .await?;
    let Response::Schema {
        module_id: schema_id,
        schema,
        ..
    } = serde_json::from_value(reply)?
    else {
        return Err(CkError::Message(
            "unexpected Voice and Media schema response".into(),
        ));
    };
    if schema_id != module_id {
        return Err(CkError::Message(
            "unexpected Voice and Media schema module".into(),
        ));
    }
    let setting = Setting::from_schema(&schema)?;

    let catalog = loop {
        match client
            .model_call(
                wire::CATALOG,
                json!({"task":"transcribe", "runnable_here":true}),
            )
            .await
        {
            Err(CkError::Rejected {
                code: Some(code), ..
            }) if code == "module_warming" => {
                time::sleep(POLL_INTERVAL).await;
            }
            result => break result?,
        }
    };
    Ok((client, Offers::from_catalog(&catalog, setting)?))
}

struct Setting<'a> {
    ids: Vec<&'a str>,
    default: Option<&'a str>,
}

impl<'a> Setting<'a> {
    fn from_schema(schema: &'a Value) -> Result<Self, CkError> {
        let setting = &schema["properties"]["local_speech_model"];
        let missing = || {
            CkError::Message(
                "Voice and Media has no local speech model setting with choices".into(),
            )
        };
        // The two forms of a choice: plain values, or `oneOf` with a title for each.
        let values: Vec<_> = match (setting["enum"].as_array(), setting["oneOf"].as_array()) {
            (Some(plain), _) => plain.iter().collect(),
            (None, Some(titled)) => titled.iter().map(|choice| &choice["const"]).collect(),
            (None, None) => return Err(missing()),
        };
        let ids: Vec<_> = values.iter().filter_map(|value| value.as_str()).collect();
        if setting["type"] != "string" || ids.is_empty() {
            return Err(missing());
        }
        Ok(Self {
            ids,
            default: setting["default"].as_str(),
        })
    }
}

struct Model {
    id: String,
    name: String,
    note: String,
    publisher: String,
    languages: usize,
    bytes: u64,
}

struct Offers {
    models: Vec<Model>,
    default: Option<String>,
    names: Vec<(String, String)>,
}

impl Offers {
    fn from_catalog(catalog: &Value, setting: Setting<'_>) -> Result<Self, CkError> {
        let rows = catalog["models"]
            .as_array()
            .ok_or_else(|| CkError::Message("missing speech model catalog".into()))?;
        let mut models = Vec::new();
        let mut names = Vec::new();
        for row in rows {
            let Some(id) = row["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if row["task"] != "transcribe" || !setting.ids.contains(&id) {
                continue;
            }
            if let Some(name) = model_text(&row["name"]) {
                names.push((id.into(), name));
            }
            let Some(model) = Model::from_row(id, row) else {
                continue;
            };
            match row["install_state"].as_str() {
                Some("installed") => {
                    return Err(CkError::Message(
                        "an eligible speech model is already installed".into(),
                    ))
                }
                Some("not_installed" | "stale") => models.push(model),
                _ => {}
            }
        }
        if models.is_empty() {
            return Err(CkError::Message(
                "no runnable speech model matched the settings schema and catalog".into(),
            ));
        }
        // The default comes from the settings schema. Keep the catalog's order for the rest.
        models.sort_by_key(|model| Some(model.id.as_str()) != setting.default);
        Ok(Self {
            models,
            default: setting.default.map(str::to_owned),
            names,
        })
    }
}

impl Model {
    fn from_row(id: &str, row: &Value) -> Option<Self> {
        if !row["backends"]
            .as_array()?
            .iter()
            .any(|backend| backend["runnable"] == true)
        {
            return None;
        }
        Some(Self {
            id: id.into(),
            name: model_text(&row["name"])?,
            note: model_text(&row["note"])?,
            publisher: terminal_safe_string(nonempty(&row["publisher"])?),
            languages: row["languages"].as_array().map_or(0, Vec::len),
            bytes: row["download_bytes"].as_u64()?,
        })
    }

    fn size(&self) -> String {
        presentation::rough_size(self.bytes)
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn model_text(value: &Value) -> Option<String> {
    let text = nonempty(value)?;
    (text.chars().nth(300).is_none()).then(|| terminal_safe_string(text))
}

fn question(models: &[Model]) -> Question {
    let mut question = Question::new(
        "Voice messages",
        &["A model on this computer can turn your voice messages into text, so that your voice stays here. Without one, CortexKit uses an online speech service, if you have set one up."],
        &[],
    );
    for model in models {
        question
            .body
            .push(format!("{}: {}", model.name, model.note));
        question.body.push(format!(
            "From huggingface.co, published by {}. {} languages.",
            model.publisher, model.languages
        ));
        question
            .choices
            .push(format!("{} — about {}", model.name, model.size()));
    }
    question.selected = question.choices.len();
    question.choices.push(NOT_NOW.into());
    question
}

pub(super) struct Selection {
    client: CkClient,
    model: Model,
    default: Option<String>,
    names: Vec<(String, String)>,
}

impl Selection {
    pub(super) async fn start(mut self, connection: Option<&Path>) {
        let model = &self.model;
        let name = &model.name;
        if let Err(error) = queue(&mut self.client, &model.id).await {
            presentation::log(format!("Voice messages download request: {error}"));
            let command = retry_command(&model.id);
            summary_note(
                format!("{name}: download could not start. To try later, run `{command}`."),
                format!(
                    "{name}: download could not start. See the log, then try the download again."
                ),
            );
            return;
        }

        let downloading = format!(
            "{name} is downloading in the background (about {}).",
            model.size()
        );
        let mut current = self.default.clone();
        let line = match self.select_model(connection, &mut current).await {
            Ok(()) => format!("{downloading} Voice messages use it as soon as it is ready."),
            Err(error) => {
                presentation::log(format!("Voice messages setting: {error}"));
                match self.names.iter().find(|(id, _)| Some(id.as_str()) == current.as_deref()) {
                    Some((_, current)) => format!("{downloading} Voice and Media uses {current} until you choose {name} in its settings."),
                    None => format!("{downloading} Voice and Media keeps its current setting until you choose {name} in its settings."),
                }
            }
        };
        presentation::emit(super::SetupEvent::SummaryNote { line });
    }

    async fn select_model(
        &self,
        connection: Option<&Path>,
        current: &mut Option<String>,
    ) -> Result<(), CkError> {
        let mut client = settings_client(connection).await?;
        set_model(&mut client, &self.model, current).await
    }
}

fn retry_command(id: &str) -> String {
    // Use the direct command only if the catalog ID is a single inert shell word.
    if id.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        later_command(id)
    } else {
        "ck synapse models".into()
    }
}

async fn queue(client: &mut impl ModelCalls, id: &str) -> Result<(), CkError> {
    let reply = client
        .model_call(wire::DOWNLOAD, json!({"catalog_id":id}))
        .await?;
    wire::status_params(&reply)?;
    Ok(())
}

async fn settings_client(connection: Option<&Path>) -> Result<CkClient, CkError> {
    CkClient::connect_config_local(discover_connection_file(connection)?).await
}

async fn set_model(
    client: &mut CkClient,
    model: &Model,
    current: &mut Option<String>,
) -> Result<(), CkError> {
    let module_id = MODULE.label();
    let reply = client
        .rpc_value_with_timeout(
            Request::Show {
                module_id: module_id.into(),
                project_id: None,
                through: None,
            },
            CONTROL_RESPONSE_TIMEOUT,
        )
        .await?;
    let Response::Show {
        module_id: shown,
        stamped,
        base_generation,
        effective,
        ..
    } = serde_json::from_value(reply)?
    else {
        return Err(CkError::Message(
            "unexpected Voice and Media settings response".into(),
        ));
    };
    if shown != module_id {
        return Err(CkError::Message(
            "unexpected Voice and Media settings module".into(),
        ));
    }
    if let Some(value) = effective.pointer(SETTING).and_then(Value::as_str) {
        *current = Some(value.to_owned());
        if value == model.id {
            return Ok(());
        }
    } else if current.as_deref() == Some(model.id.as_str()) {
        return Ok(());
    }

    let reply = client
        .rpc_value_with_timeout(
            Request::Plan {
                base_generations: Some([(module_id.into(), base_generation)].into()),
                edits: Some(vec![ConfigEdit {
                    module_id: module_id.into(),
                    layer: "user".into(),
                    workspace_id: None,
                    project_id: None,
                    path: SETTING.into(),
                    action: ConfigEditAction::Set {
                        set: json!(model.id),
                    },
                }]),
            },
            Duration::from_secs(30),
        )
        .await?;
    let Response::Plan { view } = serde_json::from_value(reply)? else {
        return Err(CkError::Message(
            "unexpected Voice and Media settings plan".into(),
        ));
    };
    let digest = view.digest.clone();
    if !view.refusals.is_empty() || view.nothing_to_approve {
        let _ = client
            .rpc_value_with_timeout(Request::PlanDiscard { digest }, CONTROL_RESPONSE_TIMEOUT)
            .await;
        return Err(CkError::Message(
            "Voice and Media settings plan was refused or had no changes".into(),
        ));
    }

    if stamped {
        presentation::important(format!(
            "If asked, approve the change to use {} for voice messages.",
            model.name
        ));
    }
    let asking = stamped.then(presentation::terminal_for_question).flatten();
    let reply = client
        .rpc_value_with_timeout(
            Request::Apply {
                digest: digest.clone(),
            },
            CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET),
        )
        .await;
    drop(asking);
    if matches!(reply, Err(CkError::Rejected { .. })) {
        let _ = client
            .rpc_value_with_timeout(Request::PlanDiscard { digest }, CONTROL_RESPONSE_TIMEOUT)
            .await;
    }
    let reply = reply?;
    if reply["waiting"] == true
        || !matches!(serde_json::from_value(reply)?, Response::Applied { .. })
    {
        return Err(CkError::Message(
            "Voice and Media settings change was not applied".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
