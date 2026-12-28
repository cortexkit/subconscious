//! Setup from the beginning, for a person who has neither the vault's password
//! nor the recovery key.
//!
//! CortexKit's data folder moves aside under a name with the date, and nothing
//! in it is deleted. A new folder takes its place in the same step: with this
//! run's `ck`, so that the installed command goes on working, and with the
//! record of what setup keeps outside the folder, so that the next setup
//! recognizes the service's start file, the settings and the shell profile as
//! its own. Then `ck setup` starts again from there.
//!
//! What `ck account` noted about its sign-in lies in another folder and names a
//! key of the old vault, so that folder moves aside, too. It goes first: a run
//! that is killed between the two moves leaves the old installation, and starting
//! from the beginning once more then finishes the work.
//!
//! The new folder is complete before it gets the usual name. A run that is
//! killed at any moment therefore leaves either the old installation, stopped,
//! or a new one in which `ck setup` and the install script both work.

use std::{
    convert::Infallible,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value};

use super::{
    apply::{data_directory, keep_named_broca_key},
    bus,
    components::{digest_file, OWNED_BINARY_KINDS},
    desktop::LAUNCHER_KIND,
    file_modes,
    install_journal::bootstrap,
    install_lock::InstallLock,
    inventory::Inventory,
    model::PlatformObservation,
    presentation,
};
use crate::stack::{
    LockedStack, LoginStartPolicy, ManagerState, Stack, StopIntent, WindowCheck, STATUS_TIMEOUT,
    STOP_TIMEOUT,
};

/// Whether this system has what a fresh start needs. A vault with a password is
/// only on Linux.
pub const AVAILABLE: bool = cfg!(unix);

const MANIFEST: &str = "installer-manifest.json";
/// Rows about files outside the data folder. They stay where they are, so the
/// new installation has to know that they are setup's.
const KEPT_KINDS: [&str; 5] = [
    "configuration",
    LAUNCHER_KIND,
    "runtime-definition",
    "runtime-registration",
    "settings-receipt",
];
/// Programs that were just told to stop can need a moment to end.
const ENDING: Duration = Duration::from_secs(5);
/// A locked vault never lets every module get well, so this is only the time in
/// which the service itself comes up again.
const START_TIMEOUT: Duration = Duration::from_secs(15);
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// How another command that has to wait names this one.
const COMMAND: &str = "ck setup";

const NOT_LOCKED: &str = "Another CortexKit command is at work, or the service needs a repair.";
const NOT_STOPPED: &str = "CortexKit couldn't be stopped. `ck stack stop` says why.";
const NOT_LISTED: &str = "Setup couldn't check which programs run.";
const NOT_PREPARED: &str = "Setup couldn't prepare the new folder.";
const NOT_MOVED: &str = "CortexKit's folder couldn't be moved.";
const NOT_CONTINUED: &str = "Setup couldn't start again.";

/// Where the data folder goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreshStart {
    from: PathBuf,
    to: PathBuf,
    /// The settings file of Model Runner, which can name a key of the vault.
    broca: PathBuf,
    /// The folder of `ck account`, if there is one.
    account: Option<Account>,
}

/// Where the folder with the sign-in to the CortexKit account goes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Account {
    from: PathBuf,
    to: PathBuf,
}

/// Why there is no fresh start.
struct Failure {
    sentence: String,
    /// The old folder has its usual name.
    in_place: bool,
    /// The folder with the account's sign-in couldn't be put back.
    changed: bool,
}

impl From<String> for Failure {
    fn from(sentence: String) -> Self {
        Self {
            sentence,
            in_place: true,
            changed: false,
        }
    }
}

/// The service and the programs of this installation.
trait Programs {
    /// Stop the service with everything it runs.
    fn stop(&mut self) -> Result<(), String>;
    /// Start the service again if it ran before. Whether its modules are well
    /// doesn't matter. The answer says whether it runs.
    fn start(&mut self) -> Result<bool, String>;
    /// The names of the programs that run from the data folder, without this one.
    fn running(&mut self) -> Result<Vec<String>, String>;
}

impl FreshStart {
    /// Name the folder that the data folder of this account would move to. Nothing
    /// is changed.
    pub fn plan() -> Result<Self, String> {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let settings = subc_daemon::daemon_config::default_config_path();
        let stamp = stamp.to_string();
        Ok(Self::with_stamp(data_directory()?, &settings, &stamp)?
            .with_account(account_folder()?, &stamp))
    }

    fn with_stamp(from: PathBuf, settings: &Path, stamp: &str) -> Result<Self, String> {
        let from = std::path::absolute(&from)
            .map_err(|error| format!("could not resolve {}: {error}", from.display()))?;
        Ok(Self {
            to: aside(&from, stamp)?,
            from,
            broca: settings.with_file_name("broca.jsonc"),
            account: None,
        })
    }

    fn with_account(mut self, from: PathBuf, stamp: &str) -> Self {
        self.account = fs::symlink_metadata(&from)
            .ok()
            .and_then(|_| aside(&from, stamp).ok())
            .map(|to| Account { from, to });
        self
    }

    pub fn moves_to(&self) -> &Path {
        &self.to
    }

    /// Where the folder with the sign-in to the CortexKit account goes, if there
    /// is one.
    pub fn account_moves_to(&self) -> Option<&Path> {
        self.account.as_ref().map(|account| account.to.as_path())
    }

    /// Do it, and start `ck setup` again with the arguments `args`. Returns only
    /// when that didn't work, with a sentence for the person. The old folder is
    /// in its place again then, and the service runs.
    ///
    /// It waits synchronously; call it off the async executor.
    pub fn run(&self, ck: &Path, args: Vec<OsString>, connection: Option<&Path>) -> String {
        presentation::log(format!(
            "starting from the beginning: {} moves to {}",
            self.from.display(),
            self.to.display()
        ));
        if let Some(Account { from, to }) = &self.account {
            presentation::log(format!("{} moves to {}", from.display(), to.display()));
        }
        let stack = match Stack::current(connection) {
            Ok(stack) => stack,
            Err(error) => return nothing_changed(NOT_STOPPED, &error),
        };
        if let Some(sentence) = self.cannot_move() {
            return sentence;
        }
        let service = match Service::lock(&stack, &self.from) {
            Ok(service) => service,
            Err(sentence) => return sentence,
        };
        let mut installed = Installed {
            folder: &self.from,
            service,
            ran: false,
        };
        self.run_with(ck, &mut installed, |ck| start_setup(ck, args))
    }

    /// Why this folder can't be moved, before anything is stopped for it.
    fn cannot_move(&self) -> Option<String> {
        let own_folder = || -> io::Result<bool> {
            let folder = fs::symlink_metadata(&self.from)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let parent = self.from.parent().unwrap_or(&self.from);
                if folder.dev() != fs::metadata(parent)?.dev() {
                    return Ok(false);
                }
            }
            Ok(folder.is_dir())
        };
        match own_folder() {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "CortexKit's folder {} is a link or a drive of its own, so Setup can't move it. Nothing was changed.",
                self.from.display()
            )),
            Err(error) => Some(nothing_changed(NOT_MOVED, &error.to_string())),
        }
    }

    fn run_with(
        &self,
        ck: &Path,
        programs: &mut impl Programs,
        start_setup: impl FnOnce(&Path) -> io::Error,
    ) -> String {
        let Err(Failure {
            sentence,
            in_place,
            changed,
        }) = self.steps(ck, programs, start_setup);
        if !in_place {
            return sentence;
        }
        match programs.start() {
            Ok(true) if changed => format!("{sentence} CortexKit runs again."),
            Ok(false) if changed => sentence,
            Ok(true) => format!("{sentence} Nothing was changed, and CortexKit runs again."),
            Ok(false) => format!("{sentence} Nothing was changed."),
            Err(error) => {
                presentation::log(format!("could not start the service again: {error}"));
                format!("{sentence} Your data is where it was, but CortexKit didn't start again. Run `ck stack start`.")
            }
        }
    }

    /// Ends only with an error: a success has become another program.
    fn steps(
        &self,
        ck: &Path,
        programs: &mut impl Programs,
        start_setup: impl FnOnce(&Path) -> io::Error,
    ) -> Result<Infallible, Failure> {
        programs.stop().map_err(because(NOT_STOPPED))?;
        let running = until_ended(programs).map_err(because(NOT_LISTED))?;
        if !running.is_empty() {
            return Err(format!(
                "These programs still run from CortexKit's folder: {}. Close them, then run `ck setup` again.",
                running.join(", ")
            )
            .into());
        }
        let new = self.prepare(ck)?;
        let account = self.move_account()?;
        if let Err(error) = exchange(&self.from, &self.to) {
            return Err(put_back(account, because(NOT_MOVED)(error)));
        }
        let error = start_setup(&bootstrap::destination(&self.from));
        // Back again. The new folder holds only what this run put into it.
        if let Err(back) = exchange(&self.from, &self.to) {
            new.keep();
            presentation::log(format!("moving the old folder back: {back}"));
            return Err(Failure {
                sentence: format!(
                    "{} Your data is in {}. Run `ck setup` again.",
                    because(NOT_CONTINUED)(error),
                    self.to.display()
                ),
                in_place: false,
                changed: true,
            });
        }
        Err(put_back(account, because(NOT_CONTINUED)(error)))
    }

    /// Returns the folder that was moved, if there was one.
    fn move_account(&self) -> Result<Option<&Account>, String> {
        let Some(account) = &self.account else {
            return Ok(None);
        };
        match move_to_free_name(&account.from, &account.to) {
            Ok(()) => Ok(Some(account)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(format!(
                "There is already something at {}.",
                account.to.display()
            )),
            Err(error) => Err(because(NOT_MOVED)(error)),
        }
    }

    /// Make the new data folder, under the name that the old one gets.
    fn prepare(&self, ck: &Path) -> Result<NewFolder, String> {
        subc_os::create_private_directory_exclusive(&self.to).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                format!("There is already something at {}.", self.to.display())
            } else {
                because(NOT_PREPARED)(error)
            }
        })?;
        let mut new = NewFolder {
            folder: self.to.clone(),
            own: Vec::new(),
        };
        self.fill(&mut new, ck).map_err(because(NOT_PREPARED))?;
        Ok(new)
    }

    fn fill(&self, new: &mut NewFolder, ck: &Path) -> Result<(), String> {
        let command = bootstrap::destination(&new.folder);
        let commands = command.parent().ok_or("ck has no folder")?.to_owned();
        file_modes::ensure_owned_directory(&commands, 0o755)?;
        new.own.push(commands);
        file_modes::copy_file_with_mode(ck, &command, 0o755)?;
        new.own.push(command.clone());
        let manifest = new.folder.join(MANIFEST);
        let record = self.record(&command)?;
        file_modes::write_atomic(&manifest, record.serialized().as_bytes(), 0o644, 0o644)?;
        new.own.push(manifest);
        Ok(())
    }

    /// The first record of the new installation, which has the old one's place.
    /// `ck` is the copy that gets the usual name.
    fn record(&self, ck: &Path) -> Result<Inventory, String> {
        let from = &self.from;
        let platform = PlatformObservation::current().to_string();
        let manifest = from.join(MANIFEST);
        let old = Inventory::load_snapshot(manifest.clone(), &platform)?;
        let mut new = Inventory::empty(manifest, &platform);
        let fields = |kind: &str, path: &Path| {
            let mut fields = old.entry_for_path(kind, path)?.as_object()?.clone();
            fields.remove("kind");
            fields.remove("path");
            Some(fields)
        };
        for kind in KEPT_KINDS {
            for path in old.paths_for_kind(kind) {
                if !path.starts_with(from) {
                    new.record(kind, &path, fields(kind, &path).unwrap_or_default());
                }
            }
        }
        for (kind, path, _) in super::path_entries::recorded(&old) {
            if kind == super::path_entries::PROFILE && !path.starts_with(from) {
                new.record(kind, path, fields(kind, path).unwrap_or_default());
            }
        }

        // The install script replaces only a `ck` whose bytes are on record.
        let place = bootstrap::destination(from);
        let digest = digest_file(ck)?;
        let known = OWNED_BINARY_KINDS
            .into_iter()
            .filter_map(|kind| fields(kind, &place))
            .find(|fields| fields.get("sha256").and_then(Value::as_str) == Some(&digest));
        let ck = known.unwrap_or_else(|| {
            Map::from_iter([
                ("component".into(), "core".into()),
                ("sha256".into(), digest.into()),
                ("version".into(), env!("CARGO_PKG_VERSION").into()),
            ])
        });
        new.record("managed-binary", &place, ck);

        bus::keep_entries(&old, &mut new, &from.join("nats"));
        keep_named_broca_key(&self.broca, &mut new);
        Ok(new)
    }
}

/// The folder in which `ck account` notes its sign-in.
fn account_folder() -> Result<PathBuf, String> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    Ok(match state {
        Some(state) => state,
        None => super::user_home()?.join(".local/state"),
    }
    .join("cortexkit/account"))
}

/// The name beside `folder` under which it stays.
fn aside(folder: &Path, stamp: &str) -> Result<PathBuf, String> {
    let mut name = folder
        .file_name()
        .ok_or_else(|| format!("{} has no name", folder.display()))?
        .to_owned();
    name.push(format!(".before-{stamp}"));
    Ok(folder.with_file_name(name))
}

/// The failure with `sentence`, after the account's folder went back.
fn put_back(account: Option<&Account>, sentence: String) -> Failure {
    let Some(Account { from, to }) = account else {
        return sentence.into();
    };
    match move_to_free_name(to, from) {
        Ok(()) => sentence.into(),
        Err(error) => {
            presentation::log(format!("moving the account's folder back: {error}"));
            Failure {
                sentence: format!(
                    "{sentence} The folder with your account's sign-in is in {}.",
                    to.display()
                ),
                in_place: true,
                changed: true,
            }
        }
    }
}

fn nothing_changed(sentence: &str, error: &str) -> String {
    presentation::log(format!("starting from the beginning: {error}"));
    format!("{sentence} Nothing was changed. Run `ck setup` again.")
}

fn because<E: std::fmt::Display>(sentence: &'static str) -> impl FnOnce(E) -> String {
    move |error| {
        presentation::log(format!("starting from the beginning: {error}"));
        sentence.to_owned()
    }
}

fn until_ended(programs: &mut impl Programs) -> Result<Vec<String>, String> {
    let deadline = Instant::now() + ENDING;
    loop {
        let running = programs.running()?;
        if running.is_empty() || Instant::now() >= deadline {
            return Ok(running);
        }
        thread::sleep(LOOK_AGAIN);
    }
}

/// Swap the two folders in one step. It follows no link, replaces nothing and
/// copies nothing: where the system can't do that, it fails.
fn exchange(first: &Path, second: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        super::daemon_bundle::exchange(first, second)
    }
    #[cfg(not(unix))]
    {
        let _ = (first, second);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Move a folder and replace nothing.
fn move_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
    }
    #[cfg(not(unix))]
    {
        let _ = (from, to);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Become `ck setup`, in this terminal.
fn start_setup(ck: &Path, args: Vec<OsString>) -> io::Error {
    let mut command = Command::new(ck);
    command.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let deadline = Instant::now() + ENDING;
        loop {
            let error = command.exec();
            // Another thread of this process can have started a program while the
            // copy of `ck` was open for writing, and that one still has it open.
            if error.kind() != io::ErrorKind::ExecutableFileBusy || Instant::now() >= deadline {
                return error;
            }
            thread::sleep(LOOK_AGAIN);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = command;
        io::ErrorKind::Unsupported.into()
    }
}

/// The new data folder while it still has the other one's future name. Dropping
/// it takes away the files that this run put there, and nothing else.
struct NewFolder {
    folder: PathBuf,
    own: Vec<PathBuf>,
}

impl NewFolder {
    /// Leave it, because it has the name of the data folder now.
    fn keep(mut self) {
        self.own.clear();
        self.folder.clear();
    }
}

impl Drop for NewFolder {
    fn drop(&mut self) {
        if self.folder.as_os_str().is_empty() {
            return;
        }
        // Only empty folders can be removed like this.
        for path in self.own.iter().rev() {
            let _ = fs::remove_file(path).or_else(|_| fs::remove_dir(path));
        }
        let _ = fs::remove_dir(&self.folder);
    }
}

/// The service, held so that no other command changes it meanwhile.
enum Service<'a> {
    Installed {
        stack: &'a Stack,
        locked: LockedStack<'a>,
    },
    /// An uninstall that kept the data has removed the service.
    Removed { _held: InstallLock },
}

impl<'a> Service<'a> {
    /// An error is a sentence for the person.
    fn lock(stack: &'a Stack, folder: &Path) -> Result<Self, String> {
        let definition = fs::symlink_metadata(stack.definition_path());
        if definition.is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            InstallLock::acquire_within(&folder.join(MANIFEST), COMMAND, Duration::ZERO)
                .map(|held| Self::Removed { _held: held })
        } else {
            stack
                .lock(COMMAND)
                .map(|locked| Self::Installed { stack, locked })
        }
        .map_err(|error| nothing_changed(NOT_LOCKED, &error))
    }
}

struct Installed<'a> {
    folder: &'a Path,
    service: Service<'a>,
    /// The service ran before this command stopped it.
    ran: bool,
}

fn runs(stack: &Stack) -> bool {
    stack
        .status(STATUS_TIMEOUT)
        .is_ok_and(|status| status.manager == ManagerState::Running)
}

impl Programs for Installed<'_> {
    fn stop(&mut self) -> Result<(), String> {
        let Service::Installed { stack, locked } = &self.service else {
            return Ok(());
        };
        self.ran = runs(stack);
        // Login start stays as it is: the new installation wants the same.
        let result = locked.stop(STOP_TIMEOUT, StopIntent::Stop, LoginStartPolicy::Preserve);
        if result.exit == 0 {
            Ok(())
        } else {
            Err(result.human(true))
        }
    }

    fn start(&mut self) -> Result<bool, String> {
        let Service::Installed { stack, locked } = &self.service else {
            return Ok(false);
        };
        if !self.ran {
            return Ok(false);
        }
        // The service ran until this command stopped it, under locks that it
        // still holds, so no undo of an update can be in the way.
        let result = locked.start(START_TIMEOUT, LoginStartPolicy::Preserve, || {
            WindowCheck::NoWindow
        });
        if runs(stack) {
            Ok(true)
        } else {
            Err(result.human(false))
        }
    }

    fn running(&mut self) -> Result<Vec<String>, String> {
        let folder = self
            .folder
            .canonicalize()
            .map_err(|error| error.to_string())?;
        let own = own_names(self.folder);
        let programs = subc_os::running_programs().map_err(|error| error.to_string())?;
        let mut names: Vec<_> = programs
            .iter()
            .filter(|program| program.pid != std::process::id())
            .filter(|program| match &program.path {
                Some(path) => path.starts_with(&folder),
                // The vault and the app hide their paths.
                None => own.iter().any(|name| program.is_named(name)),
            })
            .map(|program| program.names.last().cloned().unwrap_or_default())
            .collect();
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }
}

/// The names of the programs in the data folder: those on record, which include
/// the app and its helpers, and whatever else lies beside them.
fn own_names(folder: &Path) -> Vec<String> {
    let platform = PlatformObservation::current().to_string();
    let recorded = Inventory::load_snapshot(folder.join(MANIFEST), &platform)
        .map(|inventory| {
            OWNED_BINARY_KINDS
                .into_iter()
                .flat_map(|kind| inventory.paths_for_kind(kind))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ["bin", "cmd"]
        .into_iter()
        .filter_map(|part| fs::read_dir(folder.join(part)).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .chain(recorded)
        .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .collect()
}

#[cfg(all(test, unix))]
#[path = "fresh_start_tests.rs"]
mod tests;
