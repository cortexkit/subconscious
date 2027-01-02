use std::{
    ffi::OsString,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::Deserialize;

/// Never ask PATH for ck. An executable beside the daemon isn't enough: Setup
/// must have recorded ownership of that exact path in this installation.
pub(super) fn installed_ck(root: &Path) -> io::Result<PathBuf> {
    #[derive(Deserialize)]
    struct Receipt {
        mutations: Vec<Row>,
    }
    #[derive(Deserialize)]
    struct Row {
        kind: String,
        path: PathBuf,
    }
    let path = root.join("installer-manifest.json");
    let file = subc_os::open_regular_nofollow(&path).map_err(io::Error::other)?;
    let receipt: Receipt = serde_json::from_reader(file.take(16 * 1024 * 1024))?;
    let name = if cfg!(windows) { "ck.exe" } else { "ck" };
    [root.join("cmd").join(name), root.join("bin").join(name)]
        .into_iter()
        .find(|candidate| {
            candidate.is_absolute()
                && candidate.is_file()
                && receipt.mutations.iter().any(|row| {
                    matches!(row.kind.as_str(), "managed-binary" | "binary-placement")
                        && row.path == *candidate
                })
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the installation has no recorded ck",
            )
        })
}

fn environment() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(name, _)| passes_to_update(&name.to_string_lossy()))
        .chain(system_path())
        .collect()
}

fn passes_to_update(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    #[cfg(feature = "test-support")]
    if matches!(
        name.as_str(),
        "CK_TEST_RELEASE_INDEX_PUBKEY"
            | "CK_UPDATE_CACHE_PATH"
            | "SUBC_TEST_CONFIG_GATE"
            | "SUBC_PORT"
            | "SUBC_CGROUP_PLACEMENT"
            | "SUBC_TEST_OPERATOR_SCRIPT"
            | "SUBC_TEST_OPERATOR_EVENTS"
            | "CK_TEST_OPERATOR_PROMPT"
    ) {
        return true;
    }
    name.starts_with("LC_")
        || matches!(
            name.as_str(),
            "HOME"
                | "USER"
                | "LOGNAME"
                // On Windows, the name of our connection file is made from it. Without it, the
                // vault's command-line program doesn't find the service.
                | "USERNAME"
                | "USERDOMAIN"
                | "COMPUTERNAME"
                | "USERPROFILE"
                | "HOMEDRIVE"
                | "HOMEPATH"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "SYSTEMROOT"
                | "WINDIR"
                | "PROGRAMDATA"
                | "PATHEXT"
                | "PROCESSOR_ARCHITECTURE"
                | "NUMBER_OF_PROCESSORS"
                | "OS"
                | "LANG"
                | "LANGUAGE"
                | "TZ"
                | "TEMP"
                | "TMP"
                | "TMPDIR"
                | "XDG_RUNTIME_DIR"
                | "XDG_DATA_HOME"
                | "XDG_CONFIG_HOME"
                | "XDG_STATE_HOME"
                | "XDG_CACHE_HOME"
                | "DBUS_SESSION_BUS_ADDRESS"
                | "CK_RELEASE_INDEX_URL"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "NO_PROXY"
        )
}

fn system_path() -> Option<(OsString, OsString)> {
    #[cfg(windows)]
    let path = {
        let root = PathBuf::from(std::env::var_os("SystemRoot")?);
        std::env::join_paths([root.join("System32"), root]).ok()?
    };
    #[cfg(not(windows))]
    let path = std::env::var_os("PATH")
        .unwrap_or_else(|| OsString::from("/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"));
    Some(("PATH".into(), path))
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) async fn detached(program: PathBuf, args: Vec<OsString>) -> io::Result<u32> {
    tokio::task::spawn_blocking(move || {
        // On macOS this uses POSIX_SPAWN_SETSID, so launchd stopping the
        // service's process group cannot signal this worker's new group.
        subc_os::spawn_detached_with_env(&program, &args, environment())
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(target_os = "linux")]
pub(super) async fn detached(program: PathBuf, args: Vec<OsString>) -> io::Result<u32> {
    use std::{
        ffi::CString,
        os::{fd::AsFd, unix::ffi::OsStrExt},
        time::Duration,
    };
    use subc_os::linux_app_child::PendingAppChild;

    let mut child = tokio::task::spawn_blocking(move || {
        let image = subc_os::open_regular_nofollow(&program).map_err(io::Error::other)?;
        let argv = std::iter::once(program.as_os_str())
            .chain(args.iter().map(OsString::as_os_str))
            .map(|arg| CString::new(arg.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let envp = environment()
            .into_iter()
            .map(|(mut key, value)| {
                key.push("=");
                key.push(value);
                CString::new(key.as_bytes())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let child = PendingAppChild::fork(image.as_fd(), &argv, &envp)?;
        let pid = child.pid();
        if in_service_unit()?
            && !subc_os::user_scope::place(
                &format!("cortexkit-update-{pid}.scope"),
                pid,
                Duration::from_secs(3),
            )?
        {
            return Err(io::Error::other(
                "could not place the update outside the service unit",
            ));
        }
        Ok::<_, io::Error>(child)
    })
    .await
    .map_err(io::Error::other)??;
    let pid = child.pid();
    let status = tokio::io::unix::AsyncFd::new(child.take_status_reader())?;
    let end = child.end_watch()?;
    child.release()?;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mut ready = status.readable().await?;
            if let Ok(result) = ready.try_io(|fd| PendingAppChild::read_exec_status(fd.get_ref())) {
                return result?;
            }
        }
    })
    .await
    .map_err(io::Error::other)??;
    if let Ok(child) = child.into_live() {
        tokio::spawn(async move {
            while end.ended().is_none() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            drop(child);
        });
    }
    Ok(pid)
}

#[cfg(target_os = "linux")]
fn in_service_unit() -> io::Result<bool> {
    #[cfg(feature = "test-support")]
    if std::env::var_os("SUBC_TEST_UPDATE_STANDALONE").is_some() {
        // The installation test starts its own service with a fake systemctl.
        // The real systemd scope test does not set this marker.
        return Ok(false);
    }
    if std::env::var_os("INVOCATION_ID").is_some() {
        return Ok(true);
    }
    // A delegated service can have its own subgroup. The user manager can
    // also be an ancestor of ordinary shell sessions, which aren't services.
    Ok(std::fs::read_to_string("/proc/self/cgroup")?
        .lines()
        .any(|line| {
            line.rsplit('/')
                .find(|part| part.ends_with(".service") || part.ends_with(".scope"))
                .is_some_and(|unit| unit.ends_with(".service") && !unit.starts_with("user@"))
        }))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "scope_tests.rs"]
mod tests;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) async fn detached(_program: PathBuf, _args: Vec<OsString>) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "detached update",
    ))
}

/// An update that lacks one of these finishes its parts and then fails at a vault step,
/// because `ck auth` can't work out the connection file's name.
#[cfg(test)]
#[test]
fn an_update_knows_whose_computer_it_runs_on() {
    for name in ["USER", "USERNAME", "UserDomain", "HOME", "USERPROFILE"] {
        assert!(passes_to_update(name), "{name}");
    }
    for name in ["SUBC_CONNECTION_FILE", "PATH", "GITHUB_TOKEN"] {
        assert!(!passes_to_update(name), "{name}");
    }
}
