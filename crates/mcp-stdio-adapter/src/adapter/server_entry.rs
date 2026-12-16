use std::{collections::BTreeMap, path::Path};

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_client_rs::{HandlerOutcome, RouteHandle};

use super::{AdapterHandler, AdapterRefusal};
use crate::registry::{validate_server_name, EnvironmentValue, ServerConfig};

impl AdapterHandler {
    pub(super) fn server_entry(
        &self,
        route: Option<RouteHandle>,
        request: &Value,
    ) -> HandlerOutcome {
        // The bind principal comes from the daemon. Never use a caller name in the body.
        if !route.is_some_and(|handle| {
            self.server_entry_routes
                .lock()
                .expect("server entry routes lock")
                .contains(&handle)
        }) {
            return HandlerOutcome::Error {
                code: "not admitted".to_string(),
                message: "mcp.server_entry answers only reserved:plexus".to_string(),
            };
        }

        let Some(server) = request["server"]
            .as_str()
            .filter(|server| validate_server_name(server).is_ok())
        else {
            return invalid_params(
                "server",
                "server must contain 1 to 64 lowercase ASCII letters, digits, or hyphens",
            );
        };
        if request.as_object().is_some_and(|object| object.len() != 2) {
            return invalid_params("params", "mcp.server_entry accepts only op and server");
        }

        // Use the immutable entry installed for tool calls, including any settings fallback.
        let configured = self
            .registry
            .read()
            .expect("server registry lock")
            .get(server)
            .cloned();
        let Some(configured) = configured else {
            return HandlerOutcome::Error {
                code: "server_not_configured".to_string(),
                message: "MCP server is not configured".to_string(),
            };
        };

        let entry = ServerEntry::from(&configured.config);
        let canonical = serde_jcs::to_vec(&entry).expect("server entry canonicalizes");
        let reply = ServerEntryReply {
            server,
            entry,
            server_digest: format!("{:x}", Sha256::digest(canonical)),
        };
        HandlerOutcome::Response(serde_json::to_vec(&reply).expect("server entry reply serializes"))
    }
}

fn invalid_params(field: &'static str, message: &'static str) -> HandlerOutcome {
    AdapterRefusal::with_detail("invalid_params", message, json!({ "field": field }))
        .into_handler_outcome()
}

#[derive(Serialize)]
struct ServerEntryReply<'a> {
    server: &'a str,
    entry: ServerEntry<'a>,
    server_digest: String,
}

// Review covers the program, not its separately approved filesystem access.
#[derive(Serialize)]
struct ServerEntry<'a> {
    command: &'a str,
    args: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a Path>,
    env: BTreeMap<&'a str, EntryBinding<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum EntryBinding<'a> {
    CredentialRef { vault_ref: &'a str },
    Value(&'a str),
}

impl<'a> From<&'a ServerConfig> for ServerEntry<'a> {
    fn from(config: &'a ServerConfig) -> Self {
        Self {
            command: &config.command,
            args: &config.args,
            cwd: config.cwd.as_deref(),
            env: config
                .env
                .iter()
                .map(|(name, binding)| {
                    let binding = match binding {
                        EnvironmentValue::CredentialRef(vault_ref) => {
                            EntryBinding::CredentialRef { vault_ref }
                        }
                        EnvironmentValue::Literal(value) => EntryBinding::Value(value),
                    };
                    (name.as_str(), binding)
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests;
