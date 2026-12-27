//! Whether new program files could start, asked before anything stops for
//! them. Nothing here changes the approved store, and a start checks its files
//! again.

use super::release_rule::{
    by_either_path, installed, judge, kept_lists, needs_approval, refused_with, unchanged,
    updated_records, Programs,
};
use super::*;
use crate::config_gate::{capture::capture_program, CapturedInput, InputKey};
use crate::config_store::StoreBody;
use crate::program_origin::kept_lists::KeptLists;
use crate::program_place::Files;
use cortexkit_release_index::ReleaseIndex;
use std::path::Path;
use subc_control::{
    config::{ConfigProgramCheck, ConfigProgramVerdict},
    StoppedReason,
};

impl RuntimeOwner {
    /// Answer `config.program_check`: whether settings approval is on, and
    /// whether each module could start with its new files.
    pub(crate) fn program_check(
        &self,
        modules: Vec<ConfigProgramCheck>,
    ) -> Result<(bool, Vec<ConfigProgramVerdict>)> {
        // Verify the lists before taking the lock, and read programs after it.
        let lists = kept_lists();
        let (admission, records) = {
            let state = self.lock()?;
            (
                admission::AdmissionCache::from_state(&state),
                updated_records(state.store.loaded_admission_state().1, &lists, None),
            )
        };
        let stamped = !admission.is_unstamped();
        let verdicts = modules
            .into_iter()
            .map(|check| {
                let module = &check.module_id;
                let refused = stamped
                    .then(|| {
                        let approved = admission.programs_to_start(module)?;
                        let actual = with_new_files(&lists, &approved, &check)?;
                        if unchanged(&approved, &actual) {
                            return Ok(());
                        }
                        judge(
                            &lists,
                            &records,
                            module,
                            &approved,
                            &actual,
                            Files::Expected,
                        )
                        .map(|_| ())
                    })
                    .and_then(std::result::Result::err);
                ConfigProgramVerdict::new(module, refused)
            })
            .collect();
        Ok((stamped, verdicts))
    }
}

/// The programs of a module as they are once the new files are installed.
fn with_new_files(
    lists: &KeptLists,
    approved: &Programs,
    check: &ConfigProgramCheck,
) -> std::result::Result<Programs, StoppedReason> {
    let new: Vec<_> = check
        .programs
        .iter()
        .map(|program| {
            let path = Path::new(&program.path);
            // The store has the path of a program after links are followed.
            let resolved = Some(path)
                .filter(|path| !on_a_share(path))
                .and_then(|path| std::fs::canonicalize(path).ok())
                .unwrap_or_else(|| path.to_owned());
            (path, resolved, Path::new(&program.file))
        })
        .collect();
    let mut actual = approved.clone();
    for (key, input) in &mut actual {
        let InputKey::Program { path: named, .. } = key else {
            continue;
        };
        let Some(path) = input.program_member("path").map(str::to_owned) else {
            continue;
        };
        let file = new.iter().find(|(given, resolved, _)| {
            resolved == Path::new(&path) || *given == Path::new(&path) || *given == Path::new(named)
        });
        if let Some((_, _, file)) = file {
            *input = new_file(lists, key, file, &path)?;
        } else if let Ok((_, current)) = capture_program(Path::new(named)) {
            *input = current;
        }
    }
    Ok(actual)
}

/// The program in `file` as it will be once it is installed. `path` is where
/// the program that `key` names is now. An update can bring an app for a plain
/// program and an undo the plain program for an app, so where the new file will
/// lie follows from the folder it comes in.
pub(super) fn new_file(
    lists: &KeptLists,
    key: &InputKey,
    file: &Path,
    path: &str,
) -> std::result::Result<CapturedInput, StoppedReason> {
    let refuse = || needs_approval(key.module().unwrap_or_default());
    if cfg!(target_os = "macos") && macos_guards(file) || on_a_share(file) {
        return Err(refuse());
    }
    let (_, captured) = capture_program(file).map_err(|_| refuse())?;
    let place = installed(lists, key).map_or_else(
        || path.to_owned(),
        |installed| installed.place_of(file, path),
    );
    Ok(captured.with_program_path(&place))
}

/// [`macos_would_ask`] for this service's own user.
pub(super) fn macos_guards(file: &Path) -> bool {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    macos_would_ask(file, home.as_deref())
}

/// Whether macOS might ask the person before this service may read `file`. Any
/// local program can name a file here, and while such a question waits, other
/// programs wait behind it. No update puts its files in these folders.
fn macos_would_ask(file: &Path, home: Option<&Path>) -> bool {
    let resolved = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_owned());
    let guarded = |file: &Path| {
        file.starts_with("/Volumes")
            || home
                .and_then(|home| file.strip_prefix(home).ok())
                .is_some_and(|below| {
                    [
                        "Desktop",
                        "Documents",
                        "Downloads",
                        "Library/CloudStorage",
                        "Library/Containers",
                        "Library/Group Containers",
                        "Library/Mobile Documents",
                    ]
                    .iter()
                    .any(|folder| below.starts_with(folder))
                })
    };
    guarded(file) || guarded(&resolved)
}

/// Whether Windows would have to sign in at another computer to open `file`.
/// The path can name any server, and that server then learns who the person is.
fn on_a_share(file: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        file.components().next(),
        Some(Component::Prefix(prefix))
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

#[cfg(all(test, windows))]
#[test]
fn a_file_on_a_share_is_never_opened() {
    for file in [
        r"\\server\share\a.exe",
        "//server/share/a.exe",
        r"\\?\UNC\server\share\a.exe",
        r"\\.\pipe\a",
    ] {
        assert!(on_a_share(Path::new(file)), "{file}");
    }
    for file in [r"C:\a.exe", r"\\?\C:\a.exe", "C:/a.exe"] {
        assert!(!on_a_share(Path::new(file)), "{file}");
    }
}

#[cfg(all(test, unix))]
#[test]
fn a_file_that_macos_guards_is_never_opened() {
    let root = cortexkit_test_support::ScratchDir::new("program-check-guarded");
    let home = root.canonicalize().unwrap();
    std::fs::create_dir_all(home.join("Downloads")).unwrap();
    std::fs::write(home.join("Downloads/new"), "x").unwrap();
    std::os::unix::fs::symlink(home.join("Downloads/new"), home.join("link")).unwrap();
    let asks = |file: &str| macos_would_ask(&home.join(file), Some(&home));
    assert!(asks("Downloads/new") && asks("link") && asks("Library/Mobile Documents/x"));
    assert!(!asks("new") && !asks(".local/share/cortexkit/new") && !asks("Downloads2/new"));
    assert!(macos_would_ask(Path::new("/Volumes/Disk/new"), None));
}

/// The modules whose new version the daemon would refuse to start, as far as
/// `list` can tell before anything is downloaded. `listed` gives the SHA-256
/// (in hexadecimal) that this list names for a program that will be replaced:
/// `None` for any other file, and `Some(None)` when the list names none.
/// `lists` is the folder with the release lists kept so far.
pub fn refused_by_list(
    body: &StoreBody,
    lists: &Path,
    list: &ReleaseIndex,
    listed: impl Fn(&Path) -> Option<Option<String>>,
) -> Vec<(String, StoppedReason)> {
    let lists = KeptLists::read(lists).with(list.clone());
    refused_with(body, &lists, |key, installed, path| {
        let sha256 = by_either_path(key, path, &listed)?
            .ok_or_else(|| needs_approval(key.module().unwrap_or_default()));
        Some(sha256.map(|sha256| installed.clone().with_listed_content(&sha256)))
    })
}
