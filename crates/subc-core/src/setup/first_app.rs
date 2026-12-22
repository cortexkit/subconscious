//! The app download that a first install keeps, and the one check that uses it.
//!
//! The release list names a checksum for the whole archive, not for each file in
//! it. Setup therefore keeps the verified archive until the person presses
//! Continue in the small Alfonso. Continue compares the installed app with it,
//! opens the app and deletes the archive. The check finds damage and mix-ups; it
//! can't stop a program that runs as the same person from changing the app later.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read as _, Seek as _},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, SystemTime},
};

use cortexkit_release_index::{kept, ReleaseIndex};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{
    components::FetchedCandidate,
    desktop::{self, Place},
    file_modes, index_publication,
    install_journal::directory,
    install_lock::InstallHold,
    inventory::Inventory,
    model::{AlphaTarget, Component, PlatformObservation},
    release_index::SignedIndex,
};

mod compare;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(test)]
mod tests;

pub(crate) use compare::{compare_installed_app, Compared};
#[cfg(target_os = "macos")]
pub use macos::MacApp;

const APP: &str = Component::AlfonsoDesktop.label();
const ARCHIVE: &str = "app.zip";
const RECORD: &str = "app.json";
const RECORD_LIMIT: u64 = 64 * 1024;
const REPAIR: &str = "ck setup alfonso-desktop";

/// What the setup stream's last line says about an app placed in this run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct InstalledApp {
    pub app: &'static str,
    pub version: String,
    pub index_pair_sha256: String,
}

/// The record beside the kept archive.
#[derive(Debug, Deserialize, Serialize)]
struct Record {
    version: String,
    target: String,
    archive_sha256: String,
    index_pair_sha256: String,
    app_path: PathBuf,
    /// Continue opened the app, so the archive is no longer needed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    opened: bool,
}

fn pair_sha256(bytes: &[u8], signature: &str) -> String {
    kept::pair_digest(bytes, signature.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The release list kept by the install at `root`, if it is the one `pair` names.
pub(super) fn kept_list(root: &Path, pair: &str) -> Result<ReleaseIndex, String> {
    let list = index_publication::root(&root.join("installer-manifest.json"));
    let kept = kept::read_kept_pair(&list).map_err(|error| error.to_string())?;
    if pair_sha256(&kept.bytes, &kept.signature) != pair {
        return Err("the kept release list is another one".into());
    }
    Ok(kept.index)
}

fn folder(root: &Path) -> PathBuf {
    root.join("setup").join("first-app")
}

/// Describe the app that `index` placed.
pub(super) fn installed_app(index: &SignedIndex) -> Result<InstalledApp, String> {
    Ok(InstalledApp {
        app: APP,
        version: super::desktop::version(index)?.to_owned(),
        index_pair_sha256: pair_sha256(&index.bytes, &index.signature),
    })
}

/// Keep the archive that `app` was placed from. This is an install transaction
/// of its own, after the app's: a crash leaves all of the kept download or none
/// of it, and a failure here can't undo the installed app.
pub(super) fn keep(
    inventory: &mut Inventory,
    fetched: &FetchedCandidate,
    app: &InstalledApp,
    target: AlphaTarget,
) -> Result<(), String> {
    let root = inventory
        .manifest()
        .parent()
        .ok_or("the install manifest has no folder")?
        .to_owned();
    let staged = fetched.archive.with_file_name("kept");
    file_modes::create_private_directory(&staged)?;
    fs::rename(&fetched.archive, staged.join(ARCHIVE)).map_err(|error| error.to_string())?;
    let record = Record {
        version: app.version.clone(),
        target: target.label().into(),
        archive_sha256: fetched.archive_sha256.clone(),
        index_pair_sha256: app.index_pair_sha256.clone(),
        app_path: Place::from_env()?.app,
        opened: false,
    };
    let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
    fs::write(staged.join(RECORD), bytes).map_err(|error| error.to_string())?;
    let transaction = inventory
        .transaction()
        .ok_or("keeping the app download requires an install transaction")?;
    directory::place(
        transaction.journal(),
        &folder(&root).join(&app.index_pair_sha256),
        &staged,
        None,
    )?;
    Ok(())
}

/// Forget the kept download. Every later setup, update and removal does this
/// under the install lock. The folder moves aside first, so an interrupted
/// removal can't leave part of a download where Continue would read it.
pub(crate) fn discard(root: &Path) {
    let folder = folder(root);
    let removing = folder.with_file_name(".first-app-removing");
    let run = || -> io::Result<()> {
        remove_tree(&removing)?;
        match fs::rename(&folder, &removing) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            moved => moved?,
        }
        #[cfg(feature = "test-support")]
        super::install_journal::crash_hook("first-app-moved-aside");
        remove_tree(&removing)?;
        // This works only for an empty folder. On Windows setup's logs are in
        // it too, and they stay.
        let _ = fs::remove_dir(root.join("setup"));
        Ok(())
    };
    if let Err(error) = run() {
        super::presentation::log(format!("could not remove the kept app download: {error}"));
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Err(error)
        }
        _ => Ok(()),
    }
}

/// Why Continue opened nothing. The code is part of the answer's format.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    Busy,
    TimedOut,
    NotThisInstall,
    AlreadyOpened,
    DownloadMissing,
    DownloadChanged,
    /// Up to five paths inside the app's folder.
    FilesDiffer(Vec<String>),
    SignatureRejected,
    OtherCopyRunning,
    OpenFailed,
}

impl Refusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::TimedOut => "timed_out",
            Self::NotThisInstall => "not_this_install",
            Self::AlreadyOpened => "already_opened",
            Self::DownloadMissing => "download_missing",
            Self::DownloadChanged => "download_changed",
            Self::FilesDiffer(_) => "files_differ",
            Self::SignatureRejected => "signature_rejected",
            Self::OtherCopyRunning => "other_copy_running",
            Self::OpenFailed => "open_failed",
        }
    }

    /// The sentence for the person, on the system named as in `std::env::consts::OS`.
    fn sentence_on(&self, system: &str) -> String {
        let by_hand = match system {
            "macos" => "Open Alfonso from the Applications folder in your home folder.",
            "windows" => "Open Alfonso from the Start menu.",
            _ => "Open Alfonso from your applications menu.",
        };
        let what = match self {
            Self::Busy => {
                "CortexKit is being installed or updated right now. Wait until that is done, then try again.".into()
            }
            Self::TimedOut => "Checking Alfonso took too long. Try again.".into(),
            Self::NotThisInstall => format!(
                "This isn't the installation that setup just finished. {by_hand}"
            ),
            Self::AlreadyOpened => format!("Alfonso was already opened once. {by_hand}"),
            Self::DownloadMissing => format!(
                "Setup no longer has the download it needs to check Alfonso. {by_hand}"
            ),
            Self::DownloadChanged => format!(
                "The download that setup kept to check Alfonso was changed. Run `{REPAIR}` to install Alfonso again."
            ),
            Self::FilesDiffer(paths) => format!(
                "Alfonso isn't the way setup installed it: {}. Run `{REPAIR}` to repair it.",
                paths.join(", ")
            ),
            Self::SignatureRejected => {
                "Alfonso's signature wasn't accepted, so it wasn't opened.".into()
            }
            Self::OtherCopyRunning => {
                "Another copy of Alfonso is open. Quit it, then try again.".into()
            }
            Self::OpenFailed => "Alfonso didn't open. Try again.".into(),
        };
        format!("{what} Nothing was changed.")
    }

    pub fn sentence(&self) -> String {
        self.sentence_on(std::env::consts::OS)
    }
}

/// The answer of `ck app open alfonso-desktop --after-setup`.
pub fn answer(result: &Result<(), Refusal>) -> serde_json::Value {
    answer_on(result, std::env::consts::OS)
}

fn answer_on(result: &Result<(), Refusal>, system: &str) -> serde_json::Value {
    // Sorted, so the bytes are the same whether or not another crate in the
    // build turns on serde_json's `preserve_order`.
    let mut answer = BTreeMap::from([
        ("schema", "ck.app.open_after_setup/v1".into()),
        ("opened", serde_json::Value::from(result.is_ok())),
    ]);
    if let Err(refusal) = result {
        answer.insert("reason", refusal.reason().into());
        answer.insert("sentence", refusal.sentence_on(system).into());
        if let Refusal::FilesDiffer(paths) = refusal {
            answer.insert("files", paths.as_slice().into());
        }
    }
    answer
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Which Alfonso runs now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Running {
    No,
    /// The installed one.
    Installed,
    /// Only a copy from another folder. macOS would bring that one forward.
    Elsewhere,
}

/// How this system finds, checks and opens the app.
pub trait App {
    fn running(&mut self) -> Running;
    /// The platform's own rule for the installed app, before it is opened.
    /// Windows and Linux apply theirs in the service, while it opens the app.
    fn check(&self) -> fn(&Path) -> Result<(), String> {
        |_| Ok(())
    }
    /// Open exactly the installed app, or bring it to the front.
    fn open(&mut self) -> Result<(), String>;
    /// Runs between the check and the opening, for tests that change the app there.
    fn before_open(&mut self) {}
}

/// How long each part of Continue may take. The opening limits itself.
pub struct Limits {
    pub lock: Duration,
    pub checks: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            lock: Duration::from_secs(10),
            checks: Duration::from_secs(40),
        }
    }
}

/// Check the app that a first install placed, open it and delete the kept
/// download. `pair` names the signed release list that install used.
pub fn open_after_setup(pair: &str, app: &mut impl App, limits: &Limits) -> Result<(), Refusal> {
    let root = super::data_directory().map_err(|error| refuse(Refusal::NotThisInstall, error))?;
    let manifest = root.join("installer-manifest.json");
    if !root.join(super::install_lock::LOCK_NAME).is_file() {
        return Err(refuse(Refusal::NotThisInstall, "nothing is installed here"));
    }
    let _hold = InstallHold::take_existing_within(&manifest, "ck app open", limits.lock)
        .map_err(|error| refuse(Refusal::Busy, error))?;
    // The checks only read, so a run that is out of time can leave them behind.
    let rule = app.check();
    let running = app.running();
    let (send, checked) = mpsc::channel();
    let (thread_root, thread_pair) = (root.clone(), pair.to_owned());
    std::thread::spawn(move || {
        let _ = send.send(check(&thread_root, &thread_pair, running, rule));
    });
    let checked = checked
        .recv_timeout(limits.checks)
        .map_err(|error| refuse(Refusal::TimedOut, error))??;

    app.before_open();
    if let Some((path, stamp)) = &checked.program {
        if Stamp::of(path).as_ref() != Some(stamp) {
            return Err(refuse(
                Refusal::FilesDiffer(vec![checked.main.into()]),
                "the main program changed after it was compared",
            ));
        }
    }
    if app.running() == Running::Elsewhere {
        return Err(Refusal::OtherCopyRunning);
    }
    app.open()
        .map_err(|error| refuse(Refusal::OpenFailed, error))?;
    if let Some(folder) = checked.kept {
        finish(&folder, checked.record);
    }
    Ok(())
}

/// Print the technical cause where the person doesn't have to read it.
pub(super) fn refuse(refusal: Refusal, cause: impl std::fmt::Display) -> Refusal {
    eprintln!("ck app open: {}: {cause}", refusal.reason());
    refusal
}

struct Checked {
    kept: Option<PathBuf>,
    record: Option<Record>,
    /// The main program as it was compared. A running app has none: its files
    /// are in use and it is only brought forward.
    program: Option<(PathBuf, Stamp)>,
    /// That program's path inside the app's folder.
    main: &'static str,
}

fn check(
    root: &Path,
    pair: &str,
    running: Running,
    rule: fn(&Path) -> Result<(), String>,
) -> Result<Checked, Refusal> {
    let other = |cause: &str| refuse(Refusal::NotThisInstall, cause);
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        return Err(other("this computer has no supported release"));
    };
    let main = desktop::main_program(target);
    let place = Place::from_env().map_err(|error| other(&error))?;
    let list = kept_list(root, pair).map_err(|error| other(&error))?;
    let component = list.components.get(APP);
    let asset = component
        .and_then(|component| component.assets.get(target.label())?.get(APP))
        .ok_or_else(|| other("the kept release list has no app for this computer"))?;

    let kept_folder = folder(root).join(pair);
    let record = read_record(&kept_folder.join(RECORD)).map_err(|error| other(&error))?;
    if let Some(record) = &record {
        if record.index_pair_sha256 != pair
            || record.target != target.label()
            || !record.archive_sha256.eq_ignore_ascii_case(&asset.sha256)
            || Some(&record.version) != component.and_then(|component| component.version.as_ref())
            || record.app_path != place.app
        {
            return Err(other("the record of the kept download doesn't match"));
        }
    }
    let folder = place.folder();
    let accepted = || rule(folder).map_err(|error| refuse(Refusal::SignatureRejected, error));
    match running {
        Running::Elsewhere => return Err(Refusal::OtherCopyRunning),
        // A second Continue after a lost answer finds the app open. It needs
        // the platform's rule but no comparison, and maybe the archive is gone.
        Running::Installed => {
            accepted()?;
            return Ok(Checked {
                kept: record.is_some().then_some(kept_folder),
                record,
                program: None,
                main,
            });
        }
        Running::No => {}
    }

    let mut archive = match subc_os::open_regular_nofollow(&kept_folder.join(ARCHIVE)) {
        Ok(archive) => archive,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Err(if record.is_some_and(|record| record.opened) {
                Refusal::AlreadyOpened
            } else {
                Refusal::DownloadMissing
            });
        }
        Err(error) => return Err(refuse(Refusal::DownloadChanged, error)),
    };
    let Some(record) = record else {
        return Err(refuse(
            Refusal::DownloadMissing,
            "the kept download has no record",
        ));
    };
    let changed = |error: String| refuse(Refusal::DownloadChanged, error);
    let digest = digest(&mut archive).map_err(|error| changed(error.to_string()))?;
    if !digest.eq_ignore_ascii_case(&asset.sha256) {
        return Err(changed(format!("the archive's checksum is {digest}")));
    }
    let program = match compare_installed_app(&mut archive, folder, target).map_err(changed)? {
        Compared::Equal(program) => program,
        Compared::Different(paths) => return Err(Refusal::FilesDiffer(paths)),
    };
    accepted()?;
    Ok(Checked {
        kept: Some(kept_folder),
        record: Some(record),
        program: Some((place.app, program)),
        main,
    })
}

fn read_record(path: &Path) -> Result<Option<Record>, String> {
    let file = match subc_os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(RECORD_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn digest(file: &mut File) -> io::Result<String> {
    let mut digest = Sha256::new();
    io::copy(file, &mut digest)?;
    file.rewind()?;
    Ok(format!("{:x}", digest.finalize()))
}

/// Note that the app was opened, then delete the archive. The app is already
/// open, so nothing here can turn the answer into a refusal; the next setup or
/// update removes whatever stays.
fn finish(folder: &Path, record: Option<Record>) {
    let run = || -> Result<(), String> {
        if let Some(record) = record.filter(|record| !record.opened) {
            let noted = Record {
                opened: true,
                ..record
            };
            let bytes = serde_json::to_vec(&noted).map_err(|error| error.to_string())?;
            file_modes::write_atomic(&folder.join(RECORD), &bytes, 0o600, 0o600, "json.tmp")?;
        }
        #[cfg(feature = "test-support")]
        super::install_journal::crash_hook("first-app-noted");
        match fs::remove_file(folder.join(ARCHIVE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        }
    };
    if let Err(error) = run() {
        eprintln!("ck app open: the kept download could not be removed: {error}");
    }
}

/// Which file was compared, as far as the system can tell without reading it.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Stamp {
    file: subc_os::RetainedFileIdentity,
    bytes: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of_file(file: &File) -> io::Result<Self> {
        let info = file.metadata()?;
        Ok(Self {
            file: subc_os::retained_file_identity(file)?,
            bytes: info.len(),
            modified: info.modified().ok(),
        })
    }

    fn of(path: &Path) -> Option<Self> {
        Self::of_file(&subc_os::open_regular_nofollow(path).ok()?).ok()
    }
}
