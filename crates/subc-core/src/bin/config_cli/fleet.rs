use std::{collections::BTreeMap, fmt::Write as _};

use serde::Deserialize;
use subc_config::{Layer, Schema};
use subc_control::config::ConfigControlResponse as Response;

use super::*;

#[derive(Serialize)]
struct Report {
    op: &'static str,
    record_status_available: bool,
    modules: Vec<Module>,
}

#[derive(Serialize)]
struct Module {
    module_id: String,
    settings: Vec<Setting>,
}

#[derive(Serialize)]
struct Setting {
    pointer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored_record: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_record: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    AllComputers,
    ThisComputer,
    Default,
}

impl Source {
    fn text(self) -> &'static str {
        match self {
            Self::AllComputers => "all computers",
            Self::ThisComputer => "this computer",
            Self::Default => "default",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op")]
enum StatusReply {
    #[serde(rename = "config.fleet_status")]
    Status { subjects: Vec<Subject> },
}

#[derive(Deserialize)]
struct Subject {
    module_id: String,
    pointer: String,
    state: String,
    pending: Option<Pending>,
}

#[derive(Deserialize)]
struct Pending {
    state: String,
}

pub(super) async fn run(
    client: &mut CkClient,
    module_id: Option<String>,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let report = read(client, module_id).await?;
    println!("{}", report.render(json_output)?);
    Ok(())
}

async fn request(client: &mut CkClient, body: Request) -> Result<Value, CkError> {
    client
        .rpc_value_with_timeout(body, CONTROL_RESPONSE_TIMEOUT)
        .await
}

fn unexpected(op: &str) -> CkError {
    CkError::Message(format!("unexpected reply to {op}"))
}

async fn read(client: &mut CkClient, module_id: Option<String>) -> Result<Report, CkError> {
    let ids = if let Some(id) = &module_id {
        vec![id.clone()]
    } else {
        let reply = request(client, Request::Modules {}).await?;
        let Response::Modules { modules, .. } = serde_json::from_value(reply)? else {
            return Err(unexpected("config.modules"));
        };
        let mut ids = modules
            .into_iter()
            .filter(|module| module.schema_digest.is_some() && module.project_id.is_none())
            .map(|module| module.module_id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids
    };

    let mut subjects = match request(client, Request::FleetStatus { module_id }).await {
        Ok(reply) => {
            let StatusReply::Status { subjects } = serde_json::from_value(reply)?;
            Some(
                subjects
                    .into_iter()
                    .map(|row| {
                        (
                            (row.module_id, row.pointer),
                            (row.state, row.pending.map(|pending| pending.state)),
                        )
                    })
                    .collect::<BTreeMap<_, _>>(),
            )
        }
        Err(CkError::Rejected {
            code: Some(ref code),
            ..
        }) if code == "unknown_control_op" => None,
        Err(error) => return Err(error),
    };
    let mut report = Report {
        op: "config.fleet",
        record_status_available: subjects.is_some(),
        modules: Vec::new(),
    };
    for module_id in ids {
        let mut module = read_module(client, module_id).await?;
        if let Some(subjects) = &mut subjects {
            for setting in &mut module.settings {
                if let Some((stored, pending)) =
                    subjects.remove(&(module.module_id.clone(), setting.pointer.clone()))
                {
                    setting.stored_record = Some(stored);
                    setting.pending_record = pending;
                }
            }
        }
        report.modules.push(module);
    }
    Ok(report)
}

async fn read_module(client: &mut CkClient, module_id: String) -> Result<Module, CkError> {
    let reply = request(
        client,
        Request::Schema {
            module_id: module_id.clone(),
        },
    )
    .await?;
    let Response::Schema {
        schema,
        module_id: schema_id,
        ..
    } = serde_json::from_value(reply)?
    else {
        return Err(unexpected("config.schema"));
    };
    if module_id != schema_id {
        return Err(unexpected("config.schema"));
    }
    let schema = Schema::new(schema).map_err(|_| {
        CkError::Message(format!(
            "could not read the settings schema for {module_id}"
        ))
    })?;
    let mut module = Module {
        module_id,
        settings: Vec::new(),
    };
    let pointers = schema.fleet_settings();
    if pointers.is_empty() {
        return Ok(module);
    }

    let reply = request(
        client,
        Request::Show {
            module_id: module.module_id.clone(),
            project_id: None,
            through: None,
        },
    )
    .await?;
    let Response::Show {
        module_id,
        project_id: None,
        through: None,
        effective,
        sources,
        ..
    } = serde_json::from_value(reply)?
    else {
        return Err(unexpected("config.show"));
    };
    if module_id != module.module_id {
        return Err(unexpected("config.show"));
    }
    module.settings = pointers
        .into_iter()
        .map(|pointer| Setting {
            value: effective.pointer(&pointer).cloned(),
            source: source(&pointer, &sources),
            pointer,
            stored_record: None,
            pending_record: None,
        })
        .collect();
    Ok(module)
}

fn source(pointer: &str, sources: &BTreeMap<String, Layer>) -> Source {
    // A marked setting may be an object; the highest source among its leaves
    // is the setting's source. A defaulted leaf does not cancel a set value.
    let top = sources
        .iter()
        .filter(|(path, _)| {
            path.as_str() == pointer
                || path
                    .strip_prefix(pointer)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
        .map(|(_, layer)| *layer)
        .max()
        .unwrap_or(Layer::Default);
    match top {
        Layer::Default => Source::Default,
        Layer::Fleet => Source::AllComputers,
        _ => Source::ThisComputer,
    }
}

impl Report {
    fn render(&self, json_output: JsonOutput) -> Result<String, CkError> {
        if json_output.enabled {
            return format_json_output(&serde_json::to_value(self)?);
        }
        let mut output = String::new();
        if !self.record_status_available {
            output.push_str(
                "Record status unavailable: this CortexKit service is too old to report it.\n",
            );
        }
        if self.modules.is_empty() {
            output.push_str("No modules declare settings.\n");
        }
        for module in &self.modules {
            writeln!(output, "{}:", module.module_id.escape_debug()).unwrap();
            if module.settings.is_empty() {
                output.push_str("  No settings for all computers.\n");
            }
            for setting in &module.settings {
                let value = setting
                    .value
                    .as_ref()
                    .map_or_else(|| "not set".to_owned(), Value::to_string);
                write!(
                    output,
                    "  {} = {value} ({})",
                    setting.pointer.escape_debug(),
                    setting.source.text()
                )
                .unwrap();
                if self.record_status_available {
                    write!(
                        output,
                        "; stored record: {}",
                        setting
                            .stored_record
                            .as_deref()
                            .map_or_else(|| "none".into(), state_text)
                    )
                    .unwrap();
                }
                if let Some(pending) = &setting.pending_record {
                    write!(output, "; newer record: {}", state_text(pending)).unwrap();
                }
                output.push('\n');
            }
        }
        Ok(output.trim_end().to_owned())
    }
}

fn state_text(state: &str) -> String {
    match state {
        "applied" => "applied".into(),
        "applied_overridden" => "overridden on this computer".into(),
        "waiting" => "waiting".into(),
        "refused" => "refused".into(),
        "superseded" => "superseded".into(),
        _ => format!("unrecognized state ({})", state.escape_debug()),
    }
}

#[cfg(test)]
mod tests;
