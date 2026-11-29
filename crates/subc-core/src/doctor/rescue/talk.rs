use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde_json::{json, Map, Value};

pub use super::auth::{TALK_API_KEY_PROVIDERS, TALK_PROVIDERS};
use super::{
    auth,
    files::{absent, at, lock_file, remove_entry, Directory, Stage, AUTH},
    host::{Host, System},
    tools::{self, Tools},
    RescueError, Roots,
};

const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_AUTH_BYTES: u64 = 1024 * 1024;

pub const TALK_EVENTS_ENV: &str = "CK_DOCTOR_TALK_EVENTS";
pub const TALK_TOKEN_ENV: &str = "CK_DOCTOR_TALK_TOKEN";
pub const TALK_WINDOW_ENV: &str = "CK_DOCTOR_PARENT_WINDOW";
pub const TALK_EVENTS_FILE: &str = "fix.events";

/// The managed profile and tool folders, opened without downloading anything.
pub struct TalkSetup(Roots);

impl TalkSetup {
    pub fn open() -> Result<Self, RescueError> {
        Roots::open(&System).map(Self).map_err(Into::into)
    }

    /// Lease the already installed tools, if both Pi and a suitable Node are present.
    pub fn installed(&self) -> Result<Option<TalkTools>, RescueError> {
        let context = self.0.context(&System);
        tools::installed(&context, &self.0.tools)
            .map(|tools| tools.map(TalkTools))
            .map_err(Into::into)
    }

    /// Install through the same verified path as the interactive rescue agent.
    pub fn install(&self) -> Result<TalkTools, RescueError> {
        tools::prepare(&self.0.context(&System), &self.0.tools)
            .map(TalkTools)
            .map_err(Into::into)
    }

    pub fn install_root(&self) -> &Path {
        &self.0.install_root
    }

    pub fn daemon_run_dir(&self) -> &Path {
        &self.0.daemon_run_dir
    }

    /// Read only the API keys needed to redact output from a verified profile.
    pub fn saved_api_keys(&self) -> Result<Vec<String>, RescueError> {
        let path = self.0.profile.path().join(AUTH);
        let bytes = read_login_bytes(&path)?;
        let login = parse_login(bytes.as_deref())?;
        Ok(login
            .values()
            .filter(|entry| entry["type"] == "api_key")
            .filter_map(|entry| entry["key"].as_str().map(str::to_owned))
            .collect())
    }

    /// Create a private working directory removed when the talk ends.
    pub fn session(&self) -> Result<TalkSession, RescueError> {
        self.0
            .session(&System)
            .map(|directory| TalkSession(Some(directory)))
            .map_err(Into::into)
    }
}

/// A lease holding the pinned Pi and its Node version for one talk.
pub struct TalkTools(pub(super) Tools);

impl TalkTools {
    pub fn provider(&self, setup: &TalkSetup) -> Result<Option<&'static str>, RescueError> {
        let context = setup.0.context(&System);
        context.check_auth()?;
        let mut checked = false;
        for &provider in TALK_PROVIDERS {
            match self.auth_status(&setup.0, &System, provider) {
                Ok("ready") => return Ok(Some(provider)),
                Ok(_) => checked = true,
                // Other advertised providers can still be usable.
                Err(_) => (),
            }
        }
        if checked {
            Ok(None)
        } else {
            Err("Pi sign-in could not be checked".to_owned().into())
        }
    }

    fn auth_status(
        &self,
        roots: &Roots,
        host: &impl Host,
        provider: &str,
    ) -> Result<&'static str, String> {
        let context = roots.context(host);
        auth::check_status(
            host,
            |args| {
                let mut child = self.0.pi_command(
                    &context.children,
                    roots.profile.path(),
                    args.iter().map(OsString::from),
                )?;
                child.timeout = Some(AUTH_TIMEOUT);
                Ok(child)
            },
            provider,
        )
    }

    /// Check a literal key in the profile and restore the previous login on rejection.
    pub fn api_key(
        &self,
        setup: &TalkSetup,
        provider: &str,
        key: &str,
    ) -> Result<bool, RescueError> {
        self.api_key_with(&setup.0, &System, provider, key)
            .map_err(Into::into)
    }

    pub(super) fn api_key_with(
        &self,
        roots: &Roots,
        host: &impl Host,
        provider: &str,
        key: &str,
    ) -> Result<bool, String> {
        update_key(&roots.profile, provider, key, || {
            self.auth_status(roots, host, provider)
        })
    }

    /// Build a piped Pi command. No credentials enter argv or the environment.
    pub fn rpc_command(
        &self,
        setup: &TalkSetup,
        session: &TalkSession,
        provider: &str,
        parent_window: Option<u64>,
        token: &str,
    ) -> Result<Command, RescueError> {
        let context = setup.0.context(&System);
        context.check_auth()?;
        let mut child = self.0.pi_command(
            &context.children,
            session.path(),
            [
                "--mode",
                "rpc",
                "--no-session",
                "--no-extensions",
                "--no-context-files",
                "--no-skills",
                "--provider",
                provider,
            ]
            .map(OsString::from),
        )?;
        if let Some(handle) = parent_window {
            context
                .children
                .set(&mut child.env, TALK_WINDOW_ENV, handle.to_string().into());
        }
        context.children.set(
            &mut child.env,
            TALK_EVENTS_ENV,
            session.path().join(TALK_EVENTS_FILE).into_os_string(),
        );
        context
            .children
            .set(&mut child.env, TALK_TOKEN_ENV, token.into());
        let mut command = Command::new(child.program);
        command
            .args(child.args)
            .current_dir(child.cwd)
            .env_clear()
            .envs(child.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Child diagnostics aren't part of the protocol. Do not let stderr
            // bypass the talk's output redaction, even during startup.
            .stderr(Stdio::null());
        Ok(command)
    }
}

/// Access to regular owner-only files in a private talk directory. Reopening
/// it in a nested command does not transfer responsibility for deleting it.
pub struct TalkFiles(Directory);

impl TalkFiles {
    pub fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "relative talk folder",
            ));
        }
        Directory::open_talk(path).map(Self)
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn create(&self, name: &str) -> io::Result<File> {
        Self::check_name(name)?;
        self.0.new_file(name)
    }

    pub fn file(&self, name: &str, write: bool) -> io::Result<File> {
        Self::check_name(name)?;
        self.0.talk_file(name, write)
    }

    fn check_name(name: &str) -> io::Result<()> {
        if super::single_name(name) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid talk file name",
            ))
        }
    }
}

/// A fresh owner-only directory, including the consent text and any talk files.
pub struct TalkSession(Option<Directory>);

impl TalkSession {
    fn directory(&self) -> &Directory {
        self.0.as_ref().expect("live talk directory")
    }

    pub fn path(&self) -> &Path {
        self.directory().path()
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, RescueError> {
        if !super::single_name(name) {
            return Err("Invalid talk file name".to_owned().into());
        }
        let path = self.path().join(name);
        at(
            &path,
            self.directory()
                .new_file(name)
                .and_then(|mut file| file.write_all(bytes)),
        )?;
        Ok(path)
    }
}

impl Drop for TalkSession {
    fn drop(&mut self) {
        if let Some(directory) = self.0.take() {
            let path = directory.path().to_owned();
            drop(directory);
            if let Err(error) = absent(remove_entry(&path)) {
                eprintln!("Could not remove the doctor talk directory: {error}");
            }
        }
    }
}

fn read_login_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let open = subc_os::open_regular_nofollow(path).map_err(|error| match error {
        subc_os::OpenRegularError::Io(error) => error,
        other => io::Error::other(other),
    });
    at(path, absent(open))?
        .map(|file| {
            let mut bytes = Vec::new();
            file.take(MAX_AUTH_BYTES + 1).read_to_end(&mut bytes)?;
            Ok::<_, io::Error>(bytes)
        })
        .transpose()
        .map_err(|_| "Could not read the Pi login file".into())
}

fn parse_login(bytes: Option<&[u8]>) -> Result<Map<String, Value>, String> {
    match bytes {
        Some(bytes) if bytes.len() as u64 <= MAX_AUTH_BYTES => serde_json::from_slice(bytes)
            .map_err(|_| "The Pi login file is not a JSON object".into()),
        Some(_) => Err("The Pi login file is too large".into()),
        None => Ok(Map::new()),
    }
}

fn update_key(
    profile: &Directory,
    provider: &str,
    key: &str,
    check: impl FnOnce() -> Result<&'static str, String>,
) -> Result<bool, String> {
    // Pi interprets a leading `!` as a command, not a literal credential.
    if !TALK_API_KEY_PROVIDERS.contains(&provider)
        || key.is_empty()
        || key.starts_with('!')
        || key.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Ok(false);
    }

    let lock = lock_file(profile, ".doctor-talk-auth.lock")?;
    lock.lock()
        .map_err(|_| "Could not lock the Pi login file")?;
    let path = profile.path().join(AUTH);
    at(&path, profile.check_auth())?;
    let previous = read_login_bytes(&path)?;
    let mut login = parse_login(previous.as_deref())?;
    login.insert(provider.into(), json!({"type":"api_key","key":key}));
    let candidate = Stage::new(profile)?;
    let staging = profile
        .managed(
            candidate
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid staging name")?,
            false,
        )
        .map_err(|_| "Could not open the Pi login staging directory")?;
    let backup = staging.path().join("previous.json");
    if let Some(bytes) = &previous {
        at(
            &backup,
            staging
                .new_file("previous.json")
                .and_then(|mut file| file.write_all(bytes)),
        )?;
    }
    let staged_login = staging.path().join(AUTH);
    let mut file = at(&staged_login, staging.new_file(AUTH))?;
    serde_json::to_writer(&mut file, &login).map_err(|_| "Could not write the Pi login file")?;
    drop(file);
    at(&path, fs::rename(&staged_login, &path))?;

    // Check status without ever surfacing child stdout, even on an invalid response.
    if check().is_ok_and(|status| status == "ready") && profile.check_auth().is_ok() {
        return Ok(true);
    }
    if previous.is_some() {
        at(&path, fs::rename(&backup, &path))?;
    } else {
        at(&path, profile.forget())?;
    }
    Ok(false)
}
