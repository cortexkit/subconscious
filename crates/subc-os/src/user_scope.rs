//! Give a process a systemd scope of its own in the person's session, so that
//! it doesn't end with the scope or service it was started in.

use std::{
    fs, io,
    os::unix::fs::{FileTypeExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The system's `busctl`, if only root can change it.
pub fn trusted_busctl(paths: &[&Path]) -> Option<PathBuf> {
    paths.iter().find_map(|path| {
        let resolved = path.canonicalize().ok()?;
        // Validate from the root down: a writable parent could otherwise
        // replace a child after that child's ownership was checked.
        let chain = resolved.ancestors().collect::<Vec<_>>();
        for entry in chain.into_iter().rev() {
            let metadata = entry.symlink_metadata().ok()?;
            if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return None;
            }
            if entry == resolved {
                if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
                    return None;
                }
            } else if !metadata.is_dir() {
                return None;
            }
        }
        Some(resolved)
    })
}

/// `busctl` for the person's own bus, without output and with an empty
/// environment. The caller adds the environment that names the bus.
fn user_bus_command(busctl: &Path) -> Command {
    let mut command = Command::new(busctl);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(["--user", "--timeout=2s"]);
    command
}

/// Ask the person's service manager to put process `pid` into the new scope
/// `unit`. The caller adds the environment that names the session's bus.
pub fn scope_command(busctl: &Path, unit: &str, pid: u32) -> Command {
    let mut command = user_bus_command(busctl);
    command.args([
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        unit,
        "fail",
        "1",
        "PIDs",
        "au",
        "1",
        &pid.to_string(),
        "0",
    ]);
    command
}

/// [`scope_command`] for this session's bus, if it has one.
pub fn session_scope_command(unit: &str, pid: u32) -> Option<Command> {
    on_the_session_bus(|busctl| scope_command(busctl, unit, pid))
}

/// Ask the person's service manager for its present environment, as JSON:
/// `{"type":"as","data":["NAME=value"]}`. `None` when the session has no bus.
///
/// A desktop puts its variables there when it starts. A service that already
/// runs never gets them.
pub fn manager_environment_command() -> Option<Command> {
    on_the_session_bus(|busctl| {
        let mut command = user_bus_command(busctl);
        command.stdout(Stdio::piped()).args([
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Environment",
        ]);
        command
    })
}

/// `None` when the session has no bus: an explicitly isolated runtime folder
/// must not fall through to a real bus under `/run/user`.
fn on_the_session_bus(command: impl FnOnce(&Path) -> Command) -> Option<Command> {
    let bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR");
    if bus.is_none()
        && runtime.as_ref().is_some_and(|path| {
            !Path::new(path)
                .join("bus")
                .metadata()
                .is_ok_and(|info| info.file_type().is_socket())
        })
    {
        return None;
    }
    let busctl = trusted_busctl(&[Path::new("/usr/bin/busctl"), Path::new("/bin/busctl")])?;
    let mut command = command(&busctl);
    if let Some(address) = bus {
        command.env("DBUS_SESSION_BUS_ADDRESS", address);
    }
    if let Some(path) = runtime {
        command.env("XDG_RUNTIME_DIR", path);
    }
    Some(command)
}

/// Whether process `pid` is in the scope `unit` by now.
pub fn is_in_scope(pid: u32, unit: &str) -> io::Result<bool> {
    Ok(fs::read_to_string(format!("/proc/{pid}/cgroup"))?
        .lines()
        .any(|line| line.rsplit('/').next() == Some(unit)))
}

/// Move this process into the new scope `unit`, for at most `limit`. Returns
/// whether it is there: a session without a service manager has no scopes, and
/// then the process stays where it is.
pub fn enter(unit: &str, limit: Duration) -> io::Result<bool> {
    place(unit, std::process::id(), limit)
}

/// Put a retained child in a new scope and wait for evidence of its placement.
pub fn place(unit: &str, pid: u32, limit: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + limit;
    let Some(mut command) = session_scope_command(unit, pid) else {
        return Ok(false);
    };
    let mut starter = crate::child_spawn::spawn(&mut command)?;
    let status = loop {
        if let Some(status) = starter.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = starter.kill();
            let _ = starter.wait();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // The reply names a job and doesn't prove that the process moved.
    while status.success() && !is_in_scope(pid, unit)? {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(status.success())
}
