//! Sends a legacy search key through a pipe to the installed credential tool.
//! The caller retains only the identifier returned by a successful deposit.

use std::{path::Path, process::Stdio};

use tokio::{io::AsyncWriteExt, process::Command};

use super::protocol::Refusal;

pub(super) enum Source<'a> {
    Text(&'a [u8]),
    Env { name: &'a str, value: &'a [u8] },
}

pub(super) async fn put(program: &Path, id: &str, source: Source<'_>) -> Result<(), Refusal> {
    let mut command = Command::new(program);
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
        return Err(Refusal::new(
            "missing_search_key",
            "CortexKit didn't receive a key for the search service.",
        ));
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
    let status = Command::new(program)
        .args(["remove", "--id", id])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|_| error())?;
    status.success().then_some(()).ok_or_else(error)
}

fn error() -> Refusal {
    Refusal::new(
        "vault_search_key",
        "Credential Vault couldn't save or remove the search key.",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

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
}
