use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::VerifyingKey;
use subc_control::policy_root::{RecoverPolicyRoot, SetPolicyRoot};
use subc_protocol::policy_root::{
    decode_public_key, fingerprint, key_id, GetPolicyRoot, PolicyRootChange,
};

pub(super) const HELP: &str = "Usage:
  ck policy-root show
  ck policy-root set --vault-key <name>
  ck policy-root set --public-key <64 lowercase hex> --key-id <16 lowercase hex>
  ck policy-root recover --body <file>

Set and recover prepare a plan. Apply its digest with ck config apply.";

#[derive(Debug)]
pub(super) enum Action {
    Show,
    Set(String),
    SetPublicKey(SetPolicyRoot),
    Recover(PathBuf),
}

pub(super) fn parse(args: &[OsString]) -> Result<Command, CkError> {
    let action = match args {
        [] => return Ok(Command::Help(HELP.into())),
        [verb] if matches!(verb.to_str(), Some("help" | "-h" | "--help")) => {
            return Ok(Command::Help(HELP.into()))
        }
        [verb] if verb == "show" => Action::Show,
        [verb, help]
            if verb == "set" && matches!(help.to_str(), Some("help" | "-h" | "--help")) =>
        {
            return Ok(Command::Help(HELP.into()));
        }
        [verb, rest @ ..] if verb == "set" => parse_set(rest)?,
        [verb, option, path] if verb == "recover" && option == "--body" => {
            Action::Recover(path.into())
        }
        _ => return Err(CkError::Usage(HELP.into())),
    };
    Ok(Command::PolicyRoot(action))
}

fn parse_set(args: &[OsString]) -> Result<Action, CkError> {
    let has_option = |name: &str| args.iter().step_by(2).any(|arg| arg == name);
    if has_option("--vault-key") && (has_option("--public-key") || has_option("--key-id")) {
        return Err(CkError::Message(
            "Use either --vault-key or --public-key with --key-id, not both.".into(),
        ));
    }
    match args {
        [option, name] if option == "--vault-key" => {
            let name = name
                .to_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| CkError::Usage(HELP.into()))?;
            Ok(Action::Set(name.into()))
        }
        [first, public, second, id] if first == "--public-key" && second == "--key-id" => {
            parse_public_key(public, id).map(Action::SetPublicKey)
        }
        [first, id, second, public] if first == "--key-id" && second == "--public-key" => {
            parse_public_key(public, id).map(Action::SetPublicKey)
        }
        _ => Err(CkError::Usage(HELP.into())),
    }
}

fn parse_public_key(public: &OsStr, id: &OsStr) -> Result<SetPolicyRoot, CkError> {
    let public = public.to_str().unwrap_or_default();
    let raw = decode_public_key(public).ok_or_else(|| {
        CkError::Message("--public-key must be exactly 64 lowercase hexadecimal characters.".into())
    })?;
    let id = id.to_str().unwrap_or_default();
    if id.len() != 16
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(CkError::Message(
            "--key-id must be exactly 16 lowercase hexadecimal characters.".into(),
        ));
    }
    if key_id(&raw) != id {
        return Err(CkError::Message(
            "The key id does not match the public key.".into(),
        ));
    }
    VerifyingKey::from_bytes(&raw)
        .ok()
        .filter(|key| !key.is_weak() && key.to_edwards().compress().to_bytes() == raw)
        .ok_or_else(|| {
            CkError::Message("--public-key must be a valid Ed25519 public key.".into())
        })?;
    Ok(SetPolicyRoot {
        key_id: id.into(),
        public_key_hex: public.into(),
    })
}

pub(super) async fn run(
    client: &mut CkClient,
    action: Action,
    output: JsonOutput,
) -> Result<(), CkError> {
    let typed_key_id = match &action {
        Action::SetPublicKey(key) => Some(key.key_id.clone()),
        _ => None,
    };
    let request = match action {
        Action::Show => {
            let value = client
                .rpc_value(ClientControlRequest::PolicyRoot(GetPolicyRoot {}))
                .await?;
            let ClientControlResponse::PolicyRoot(view) = serde_json::from_value(value)? else {
                return Err(CkError::Message("unexpected policy_root.get reply".into()));
            };
            if output.enabled {
                return print_json(&serde_json::to_value(&view)?);
            }
            if let Some(pin) = view.pin {
                let public = decode_public_key(&pin.public_key_hex).ok_or_else(|| {
                    CkError::Message(
                        "the CortexKit service returned an invalid policy root public key".into(),
                    )
                })?;
                println!(
                    "Key id: {}\nFingerprint: {}\nRetired key ids: {}",
                    pin.key_id,
                    fingerprint(&public),
                    if pin.retired_key_ids.is_empty() {
                        "none".into()
                    } else {
                        pin.retired_key_ids.join(", ")
                    }
                );
            } else {
                println!("no pin");
            }
            return Ok(());
        }
        Action::Set(name) => ClientControlRequest::PolicyRootSet(read_key(name).await?),
        Action::SetPublicKey(key) => ClientControlRequest::PolicyRootSet(key),
        Action::Recover(path) => {
            ClientControlRequest::PolicyRootRecover(read_recovery(path).await?)
        }
    };
    let reply = client.rpc_value(request).await?;
    let change = match serde_json::from_value::<ClientControlResponse>(reply)? {
        ClientControlResponse::PolicyRootSet(change)
        | ClientControlResponse::PolicyRootRecover(change) => change,
        _ => return Err(CkError::Message("unexpected policy root plan reply".into())),
    };
    print_plan(client, change, typed_key_id.as_deref(), output).await
}

async fn print_plan(
    client: &mut CkClient,
    change: PolicyRootChange,
    typed_key_id: Option<&str>,
    output: JsonOutput,
) -> Result<(), CkError> {
    use subc_control::config::{ConfigControlRequest, ConfigControlResponse};

    let next = format!("ck config apply {}", change.digest);
    let request = ConfigControlRequest::PlanGet {
        digest: change.digest.clone(),
    };
    let view = client
        .rpc_value_with_timeout(request, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    let ConfigControlResponse::PlanGet { view } = serde_json::from_value(view)? else {
        return Err(CkError::Message(format!(
            "unexpected policy root plan detail; review with {next}"
        )));
    };
    let summary = view
        .plan
        .changeset
        .policy_changes
        .iter()
        .find_map(|row| {
            (row.get("path")?.as_str()? == "/agent_policy_root")
                .then(|| row.get("summary")?.as_str())
                .flatten()
        })
        .ok_or_else(|| {
            CkError::Message(format!(
                "the CortexKit service did not return the policy root review; review with {next}"
            ))
        })?;
    let summary = match typed_key_id {
        Some(id) => std::borrow::Cow::Owned(format!(
            "{summary}\nKey id: {id}\nThe key came from a public key typed on the command line, not this computer's vault."
        )),
        None => std::borrow::Cow::Borrowed(summary),
    };
    if output.enabled {
        print_json(
            &json!({"digest":change.digest,"state":change.state,"review":summary,"apply_command":next}),
        )
    } else {
        println!("{summary}\nPlan digest: {}\nNext: {next}", change.digest);
        Ok(())
    }
}

async fn read_key(name: String) -> Result<SetPolicyRoot, CkError> {
    tokio::task::spawn_blocking(move || setup::read_managed_vault_public_key(&name))
        .await
        .map_err(|error| CkError::Message(format!("could not run ck auth public-key: {error}")))?
        .map_err(CkError::Message)
}

async fn read_recovery(path: PathBuf) -> Result<RecoverPolicyRoot, CkError> {
    use tokio::io::AsyncReadExt;

    const LIMIT: u64 = 768;
    let error = |error: io::Error| {
        CkError::Message(format!(
            "read recovery statement {}: {error}",
            path.display()
        ))
    };
    if !tokio::fs::metadata(&path).await.map_err(error)?.is_file() {
        return Err(CkError::Message("recovery statement must be a file".into()));
    }
    let mut body = Vec::new();
    tokio::fs::File::open(&path)
        .await
        .map_err(error)?
        .take(LIMIT + 1)
        .read_to_end(&mut body)
        .await
        .map_err(error)?;
    if body.len() as u64 > LIMIT {
        return Err(CkError::Message("recovery statement is too large".into()));
    }
    Ok(RecoverPolicyRoot {
        body_b64: STANDARD.encode(body),
    })
}

pub(super) async fn open_management(
    client: &mut CkClient,
    module_id: &str,
    purpose: &str,
) -> Result<RouteHandle, CkError> {
    let request = ClientControlRequest::RouteOpen {
        busy_refusals: None,
        target: RouteTarget::ManagementSurface {
            module_id: module_id.to_string(),
        },
        identity: BindIdentity::new(CK_HARNESS, purpose),
        consumer_identity: None,
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: None,
    };
    let value = client.rpc_value(request).await?;
    match serde_json::from_value::<ClientControlResponse>(value)? {
        ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        } => Ok(RouteHandle {
            channel: route_channel,
            epoch: route_epoch,
        }),
        other => Err(CkError::Message(format!(
            "unexpected route.open response: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_root_cli_uses_explicit_set_and_recovery_arguments() {
        let parse =
            |words: &[&str]| super::parse(&words.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(matches!(
            parse(&["show"]).unwrap(),
            Command::PolicyRoot(Action::Show)
        ));
        assert!(
            matches!(parse(&["set", "--vault-key", "signing:demo:1"]).unwrap(), Command::PolicyRoot(Action::Set(name)) if name == "signing:demo:1")
        );
        assert!(
            matches!(parse(&["recover", "--body", "example statement.json"]).unwrap(), Command::PolicyRoot(Action::Recover(path)) if path == Path::new("example statement.json"))
        );
        assert!(parse(&["recover", "example statement.json"]).is_err());
        assert!(parse(&["set", "--vault-key", ""]).is_err());
    }

    #[test]
    fn policy_root_set_help_lists_both_key_sources() {
        let args = ["set", "--help"].map(OsString::from);
        let Command::Help(help) = super::parse(&args).unwrap() else {
            panic!("expected policy-root set help");
        };
        assert!(help.contains("--vault-key <name>"));
        assert!(help.contains("--public-key <64 lowercase hex> --key-id <16 lowercase hex>"));
    }
}
