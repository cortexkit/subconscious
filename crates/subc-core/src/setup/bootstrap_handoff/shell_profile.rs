use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Read as _},
    os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use super::super::{install_journal::profile, user_home};

pub(super) fn checked(installed: &Path) -> Result<(PathBuf, &'static str), String> {
    let home = user_home()?;
    let shell = env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            use nix::unistd::{getuid, User};
            User::from_uid(getuid())
                .ok()
                .flatten()
                .map(|user| user.shell)
        });
    let zdotdir = env::var_os("ZDOTDIR");
    let config_home = env::var_os("XDG_CONFIG_HOME");
    let (path, kind) = select(
        &home,
        shell.as_deref(),
        zdotdir.as_deref(),
        config_home.as_deref(),
    );
    let command_dir = installed
        .parent()
        .ok_or("installed ck has no command directory")?;
    profile::check(&path, command_dir, kind == "fish")?;
    Ok((path, kind))
}

fn select(
    home: &Path,
    shell: Option<&Path>,
    zdotdir: Option<&OsStr>,
    config_home: Option<&OsStr>,
) -> (PathBuf, &'static str) {
    match shell.and_then(Path::file_name).and_then(OsStr::to_str) {
        Some("zsh") => {
            let path = shell
                .and_then(|shell| probe_zsh(shell, Duration::from_secs(5)).ok())
                .or_else(|| {
                    zdotdir
                        .filter(|dir| !dir.is_empty())
                        .map(|dir| Path::new(dir).join(".zshrc"))
                })
                .unwrap_or_else(|| home.join(".zshrc"));
            (path, "posix")
        }
        Some("fish") => {
            let config = config_home
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            (config.join("fish/config.fish"), "fish")
        }
        _ => (bash_profile(home), "posix"),
    }
}

fn bash_profile(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        // Login bash reads only the first of these files. Creating a new file
        // ahead of an existing one would hide the person's startup commands.
        [".bash_profile", ".bash_login", ".profile"]
            .map(|name| home.join(name))
            .into_iter()
            .find(|path| path.exists())
            .unwrap_or_else(|| home.join(".bash_profile"))
    } else {
        home.join(".bashrc")
    }
}

fn probe_zsh(shell: &Path, timeout: Duration) -> io::Result<PathBuf> {
    if !shell.is_absolute()
        || !fs::metadata(shell)
            .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
    {
        return Err(io::Error::other(
            "zsh path is not an absolute executable file",
        ));
    }
    let deadline = Instant::now() + timeout;
    // Noninteractive zsh still reads .zshenv. The marker separates the answer
    // from anything the person's startup file prints.
    let mut child = Command::new(shell)
        .args([
            "-c",
            r#"dir=${ZDOTDIR-$HOME}; printf '\nck-profile:%s/.zshrc\n' "${${dir:-.}:a}""#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let output = probe_output(&mut child, deadline).inspect_err(|_| {
        if matches!(child.try_wait(), Ok(None)) {
            use rustix::process::{kill_process_group, Pid, Signal};
            if let Some(group) = Pid::from_raw(child.id() as i32) {
                let _ = kill_process_group(group, Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    })?;
    output
        .split(|&byte| byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"ck-profile:"))
        .next_back()
        .filter(|path| !path.contains(&0))
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .filter(|path| path.is_absolute() && path.file_name() == Some(OsStr::new(".zshrc")))
        .ok_or_else(|| io::Error::other("zsh did not report its startup file"))
}

fn probe_output(child: &mut Child, deadline: Instant) -> io::Result<Vec<u8>> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let mut stdout = child.stdout.take().expect("piped zsh stdout");
    fcntl_setfl(&stdout, fcntl_getfl(&stdout)? | OFlags::NONBLOCK)?;
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "zsh startup timed out",
            ));
        }
        let status = child.try_wait()?;
        if let Some(failed) = status.filter(|status| !status.success()) {
            return Err(io::Error::other(format!("zsh startup ended with {failed}")));
        }
        match stdout.read(&mut buffer) {
            Ok(n) if n != 0 => {
                output.extend_from_slice(&buffer[..n]);
                if output.len() > 128 * 1024 {
                    return Err(io::Error::other("too much zsh startup output"));
                }
                continue;
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        // A background job that inherited stdout need not close it first.
        if status.is_some() {
            return Ok(output);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

#[cfg(test)]
mod tests;
