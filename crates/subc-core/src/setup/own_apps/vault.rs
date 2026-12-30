//! Sends a legacy search key through a pipe to the installed credential tool.
//! The caller retains only the identifier returned by a successful deposit.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

use super::pages::Presentation;
use super::protocol::Refusal;

fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    // The vault tool needs its local discovery paths, not the shell's service
    // credentials. This applies to listing and removing keys as well as put.
    command.env_clear();
    for name in [
        "APPDATA",
        "HOME",
        "LOCALAPPDATA",
        "PATH",
        "SUBC_CONNECTION_FILE",
        "SystemRoot",
        "TMP",
        "TEMP",
        "TMPDIR",
        "USERPROFILE",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

pub(super) enum Source<'a> {
    Text(&'a [u8]),
    Env { name: &'a str, value: &'a [u8] },
}

pub(super) fn adjacent() -> Result<PathBuf, Refusal> {
    let exe = std::env::current_exe().map_err(|_| error())?;
    Ok(exe.with_file_name(if cfg!(windows) {
        "ck-auth.exe"
    } else {
        "ck-auth"
    }))
}

/// Each id belongs to just one move. Write it to the move's recovery file and
/// sync that file to disk before any put, so listing can reconcile a put or
/// removal whose reply was lost.
pub(super) fn reserve(slot: &str) -> Result<String, Refusal> {
    let prefix = match slot {
        "embedding" => "apikey:code-search-",
        "rerank" => "apikey:code-search-rerank-",
        _ => return Err(error()),
    };
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(|_| error())?;
    Ok(format!("{prefix}{:016x}", u64::from_ne_bytes(random)))
}

async fn listed(program: &Path) -> Result<BTreeSet<String>, Refusal> {
    #[derive(Deserialize)]
    struct Credential {
        id: String,
    }
    #[derive(Deserialize)]
    struct Listing {
        v: u64,
        credentials: Vec<Credential>,
    }
    const LIMIT: u64 = 1 << 20;

    let mut child = command(program)
        .args(["list", "--json"])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| error())?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .ok_or_else(error)?
        .take(LIMIT + 1)
        .read_to_end(&mut output)
        .await
        .map_err(|_| error())?;
    if output.len() as u64 > LIMIT || !child.wait().await.map_err(|_| error())?.success() {
        return Err(error());
    }
    let list: Listing = serde_json::from_slice(&output).map_err(|_| error())?;
    if list.v != 1 {
        return Err(error());
    }
    Ok(list.credentials.into_iter().map(|row| row.id).collect())
}

pub(super) async fn ensure(
    program: &Path,
    id: &str,
    key: LegacyKey<'_>,
    ui: &impl Presentation,
    yes: bool,
) -> Result<bool, Refusal> {
    if listed(program).await?.contains(id) {
        return Ok(true);
    }
    let result = match key {
        LegacyKey::Literal(text) => put(program, id, Source::Text(text.as_bytes())).await,
        LegacyKey::Environment(name) => {
            let value = std::env::var(name).ok().filter(|value| !value.is_empty());
            if let Some(value) = value {
                put(
                    program,
                    id,
                    Source::Env {
                        name,
                        value: value.as_bytes(),
                    },
                )
                .await
            } else if !yes && ui.terminal() {
                if let Some(value) = ui
                    .search_key(name)
                    .await
                    .filter(|val| !val.as_bytes().is_empty())
                {
                    put(
                        program,
                        id,
                        Source::Env {
                            name,
                            value: value.as_bytes(),
                        },
                    )
                    .await
                } else {
                    return Ok(false);
                }
            } else {
                return Ok(false);
            }
        }
    };
    match result {
        Ok(()) => Ok(true),
        Err(failure) => {
            if listed(program).await?.contains(id) {
                Ok(true)
            } else {
                Err(failure)
            }
        }
    }
}

/// A key describes where to read its input. Only the resulting vault ID may
/// be put in a staged settings file or an operation record.
pub(super) enum LegacyKey<'a> {
    Literal(&'a str),
    Environment(&'a str),
}

impl<'a> LegacyKey<'a> {
    pub(super) fn read(value: &'a Value) -> Result<Option<Self>, Refusal> {
        if let Some(text) = value.as_str() {
            if let Some(name) = text.strip_prefix("{env:").and_then(|s| s.strip_suffix('}')) {
                return Self::environment(name).map(Some);
            }
            if !text.is_empty() {
                return Ok(Some(Self::Literal(text)));
            }
        } else if let Some(name) = value.get("env").and_then(Value::as_str) {
            return Self::environment(name).map(Some);
        } else if value.get("vault").and_then(Value::as_str).is_some() {
            return Ok(None);
        }
        Err(missing())
    }

    fn environment(name: &'a str) -> Result<Self, Refusal> {
        if name.is_empty()
            || name.len() > 128
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(missing());
        }
        Ok(Self::Environment(name))
    }
}

const AFT_KEY_LOCATIONS: [(&str, &[&str]); 2] = [
    ("embedding", &["semantic", "api_key"]),
    ("rerank", &["search", "rerank", "api_key"]),
];

pub(super) fn aft_keys(settings: &Value) -> Result<Vec<(&'static str, LegacyKey<'_>)>, Refusal> {
    let mut keys = Vec::new();
    for (name, path) in AFT_KEY_LOCATIONS {
        let value = path
            .iter()
            .try_fold(settings, |parent, key| parent.get(key));
        if let Some(value) = value {
            if let Some(key) = LegacyKey::read(value)? {
                keys.push((name, key));
            }
        }
    }
    Ok(keys)
}

/// An alternate AFT file replaces the whole original, not only its search
/// section. A copy containing an old key must never be given to the writer.
pub(super) fn aft_alternate(
    mut settings: Value,
    id_for: impl Fn(&str) -> Option<String>,
) -> Result<Value, Refusal> {
    for (name, path) in AFT_KEY_LOCATIONS {
        let slot = path
            .iter()
            .try_fold(&mut settings, |parent, key| parent.get_mut(key));
        if let Some(slot) = slot {
            if LegacyKey::read(slot)?.is_some() {
                let id = id_for(name).ok_or_else(missing)?;
                *slot = json!({"vault": id});
            }
        }
    }
    Ok(settings)
}

pub(super) async fn put(program: &Path, id: &str, source: Source<'_>) -> Result<(), Refusal> {
    let mut command = command(program);
    command.args([
        "put",
        "--id",
        id,
        "--payload-file",
        "-",
        "--this-computer-only",
    ]);
    let bytes = match source {
        Source::Text(bytes) => bytes,
        Source::Env { name, value } => {
            // The input pipe is sufficient, even when Setup itself inherited
            // the key from the shell that launched it.
            command.env_remove(name);
            value
        }
    };
    if bytes.is_empty() {
        return Err(missing());
    }
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| error())?;
    let mut pipe = child.stdin.take().ok_or_else(error)?;
    let wrote = pipe.write_all(bytes).await;
    drop(pipe);
    let status = child.wait().await.map_err(|_| error())?;
    if status.success() && wrote.is_ok() {
        Ok(())
    } else {
        Err(error())
    }
}

pub(super) async fn remove_created(program: &Path, id: &str) -> Result<(), Refusal> {
    if !listed(program).await?.contains(id) {
        return Ok(());
    }
    let status = command(program)
        .args(["remove", "--id", id])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|_| error())?;
    if status.success() || !listed(program).await?.contains(id) {
        Ok(())
    } else {
        Err(error())
    }
}

fn error() -> Refusal {
    Refusal::new(
        "vault_search_key",
        "Credential Vault couldn't save or remove the search key.",
    )
}

fn missing() -> Refusal {
    Refusal::new(
        "missing_search_key",
        "CortexKit didn't receive a key for the search service.",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[test]
    fn alternate_retains_every_other_aft_setting() {
        let original = json!({
            "disabled_tools": ["bash"],
            "semantic": {"provider":"openai-compatible", "api_key":"synthetic-only", "model":"small"},
            "search": {"rerank":{"api_key":{"env":"RERANK_KEY"}, "threshold":0.6}, "limit":42},
            "other_section": {"nested":[false, {}, "setting"]},
        });
        let mut expected = original.clone();
        expected["semantic"]["api_key"] = json!({"vault":"apikey:embedding"});
        expected["search"]["rerank"]["api_key"] = json!({"vault":"apikey:rerank"});
        let alternate =
            aft_alternate(original.clone(), |slot| Some(format!("apikey:{slot}"))).unwrap();
        assert_eq!(alternate, expected);
        assert_eq!(original["semantic"]["api_key"], "synthetic-only");
        assert_eq!(aft_keys(&original).unwrap().len(), 2);
        assert!(aft_keys(&alternate).unwrap().is_empty());
        assert!(aft_alternate(original, |_| None).is_err());
    }

    #[tokio::test]
    async fn puts_key_only_on_stdin_and_never_relays_the_programs_output() {
        let directory = tempfile::tempdir().unwrap();
        let auth = directory.path().join("ck-auth");
        fs::write(&auth, b"#!/bin/sh\ncd -- \"$(dirname -- \"$0\")\"\nprintf '%s\\n' \"$@\" > args\npayload=$(cat)\nprintf '%s' \"${#payload}\" > size\nprintf '%s' \"$payload\" >&2\nexit 1\n").unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o700)).unwrap();
        let key = b"example-secret-value";
        let error = put(&auth, "apikey:aft-embedding", Source::Text(key))
            .await
            .unwrap_err();
        assert_eq!(error.code, "vault_search_key");
        assert!(!error.sentence.contains(std::str::from_utf8(key).unwrap()));
        assert_eq!(
            fs::read_to_string(directory.path().join("args")).unwrap(),
            "put\n--id\napikey:aft-embedding\n--payload-file\n-\n--this-computer-only\n"
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("size")).unwrap(),
            key.len().to_string()
        );
    }

    #[tokio::test]
    async fn environment_key_is_not_inherited_by_the_vault_child() {
        let directory = tempfile::tempdir().unwrap();
        let auth = directory.path().join("ck-auth");
        fs::write(&auth, b"#!/bin/sh\n[ -z \"${HOME+x}\" ] || exit 1\nIFS= read -r line || :\n[ \"$line\" = synthetic-only ]\n").unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o700)).unwrap();
        put(
            &auth,
            "apikey:test",
            Source::Env {
                name: "HOME",
                value: b"synthetic-only",
            },
        )
        .await
        .unwrap();
    }
}
