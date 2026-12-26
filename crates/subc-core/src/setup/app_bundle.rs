//! The macOS apps that CortexKit installs, and which file is a program.
//!
//! macOS asks for permissions with the name of the app a program lies in. The
//! service, the menu and Alfonso have one fixed app each. A module's release
//! can bring its program inside an app too, with a name of its own choice.
//! That app lies at `<data home>/apps/<module id>/<Name>.app`, and
//! `<data home>/bin/<program>` is a relative link to the program in it, so
//! that settings, scripts and people keep one path for both forms.

use std::{
    fs,
    path::{Component as Part, Path, PathBuf},
};

use super::{
    components::{self, MENU_BINARY},
    daemon_bundle,
    inventory::Inventory,
    model::{AlphaTarget, Component},
    runtime::CommandRunner,
};
#[cfg(unix)]
use super::{desktop, menu_bundle};

mod condition;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod known;
mod module_app;
mod package;
#[cfg(all(test, unix))]
pub(super) mod test_apps;

#[cfg(all(test, unix))]
pub(super) use condition::damaged_in;
pub(super) use condition::{damage, placed_tree, TREE_DIGEST};
pub use condition::{damaged_apps, AppDamage, DamagedApp};

#[cfg(target_os = "macos")]
pub(crate) use known::introduce_new;
#[cfg(target_os = "macos")]
pub(super) use known::{installed, make_known};
pub(super) use module_app::linked_app;
pub(crate) use module_app::{
    is_module_app, launch_path, module_app_program, program_file, remove_empty_home,
};

/// Matches a program signed with a Developer ID Application certificate of the
/// CortexKit release team.
#[cfg(unix)]
pub(super) const RELEASE_TEAM: &str = concat!(
    "anchor apple generic",
    " and certificate 1[field.1.2.840.113635.100.6.2.6] exists",
    " and certificate leaf[field.1.2.840.113635.100.6.1.13] exists",
    " and certificate leaf[subject.OU] = \"5R5846NBPW\"",
);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum AppBundle {
    Daemon,
    Menu,
    /// Alfonso, which lives in the person's own Applications folder.
    Desktop,
    /// The app of a module's program. Its name comes from the release.
    Module(module_app::ModuleApp),
}

// The regular ZIP extractor does not preserve the symlinks and extended
// attributes of signed macOS app bundles.
pub(super) fn extract<R: CommandRunner + ?Sized>(
    archive: &Path,
    destination: &Path,
    runner: &mut R,
) -> Result<(), String> {
    let result = runner.run(
        "ditto",
        &[
            "-x".into(),
            "-k".into(),
            archive.to_string_lossy().into_owned(),
            destination.to_string_lossy().into_owned(),
        ],
    )?;
    if !result.success {
        return Err(format!("ditto: {}", result.explanation()));
    }
    Ok(())
}

/// Refuse a module's app whose place is taken by something that setup doesn't
/// own. `launch` is the program's path in `bin/`.
pub(super) fn check_place(
    launch: &Path,
    candidate: &Path,
    binary: &str,
    inventory: &Inventory,
) -> Result<(), String> {
    match AppBundle::around(candidate, binary) {
        Some(app @ AppBundle::Module(_)) => app.check_destination(launch, inventory),
        _ => Ok(()),
    }
}

/// Whether the installed program at `launch` lies in the same app as the
/// unpacked `candidate`, or neither lies in one.
pub(super) fn same_form(launch: &Path, candidate: &Path, binary: &str) -> Result<bool, String> {
    let released = match AppBundle::around(candidate, binary) {
        Some(app @ AppBundle::Module(_)) => app.containing_bundle(candidate).map(Path::to_owned),
        _ => None,
    };
    let installed = linked_app(launch);
    match (installed, released) {
        (None, None) => Ok(true),
        #[cfg(unix)]
        (Some(installed), Some(released)) => {
            use super::install_journal::bundle::tree_digest;
            Ok(installed.bundle.file_name() == released.file_name()
                && tree_digest(&installed.bundle)? == tree_digest(&released)?)
        }
        _ => Ok(false),
    }
}

impl AppBundle {
    /// The app that `binary` always ships in. A module's program can ship
    /// either way, so only its package tells: see [`Self::in_package`].
    pub(super) fn for_release(platform: AlphaTarget, binary: &str) -> Option<Self> {
        if platform != AlphaTarget::DarwinArm64 {
            return None;
        }
        match binary {
            "ck-subc" => Some(Self::Daemon),
            MENU_BINARY => Some(Self::Menu),
            _ if binary == Component::AlfonsoDesktop.label() => Some(Self::Desktop),
            _ => None,
        }
    }

    /// The app in a downloaded and checked package, or `None` if the package
    /// holds the plain program.
    pub(super) fn in_package(
        platform: AlphaTarget,
        binary: &str,
        archive: &Path,
    ) -> Result<Option<Self>, String> {
        if let Some(fixed) = Self::for_release(platform, binary) {
            return Ok(Some(fixed));
        }
        if platform != AlphaTarget::DarwinArm64 {
            return Ok(None);
        }
        let Some(program) = module_app::module_program(binary) else {
            return Ok(None);
        };
        Ok(package::app_name(archive, binary)?
            .map(|name| Self::Module(module_app::ModuleApp::new(name, program))))
    }

    /// The managed app whose place is `bundle`, or whose name it has.
    /// `contents` is the app itself or a copy of it that lies elsewhere.
    #[cfg(unix)]
    pub(super) fn at(bundle: &Path, contents: &Path) -> Option<Self> {
        // The app of a module can have the menu's name, so its place decides.
        if is_module_app(bundle) {
            return module_app::ModuleApp::at(bundle, contents).map(Self::Module);
        }
        [Self::Daemon, Self::Menu, Self::Desktop]
            .into_iter()
            .find(|kind| bundle.file_name().is_some_and(|name| name == kind.name()))
    }

    /// The app around an unpacked program, or `None` for a plain program.
    pub(super) fn around(candidate: &Path, binary: &str) -> Option<Self> {
        if let Some(fixed) = Self::for_release(AlphaTarget::DarwinArm64, binary) {
            return fixed
                .containing_bundle(candidate)
                .is_some()
                .then_some(fixed);
        }
        module_app::ModuleApp::around(candidate, binary).map(Self::Module)
    }

    pub(super) fn name(&self) -> &str {
        match self {
            Self::Daemon => daemon_bundle::NAME,
            Self::Menu => "CortexKit.app",
            Self::Desktop => "Alfonso.app",
            Self::Module(app) => app.name(),
        }
    }

    /// Check the signature of `bundle`, which is this app or a copy of it.
    #[cfg(unix)]
    pub(super) fn verify<R: CommandRunner + ?Sized>(
        &self,
        bundle: &Path,
        runner: &mut R,
    ) -> Result<(), String> {
        match self {
            Self::Daemon => daemon_bundle::verify_bundle(bundle, runner),
            Self::Menu => menu_bundle::verify_bundle(bundle, runner),
            Self::Desktop => desktop::verify_bundle(bundle, runner),
            Self::Module(app) => app.verify(bundle, runner),
        }
    }

    pub(super) fn archive_executable(&self, extracted: &Path) -> PathBuf {
        extracted.join(self.name()).join(self.executable_path())
    }

    pub(super) fn read_notices(&self, extracted: &Path) -> Result<Option<String>, String> {
        use super::release_notices;

        let mut path = extracted.to_owned();
        for directory in [self.name(), "Contents", "Resources"] {
            path.push(directory);
            if !release_notices::directory_exists(&path)? {
                return Ok(None);
            }
        }
        release_notices::read_file(&path.join(release_notices::NAME))
    }

    pub(super) fn destination(&self, binary_home: &Path) -> PathBuf {
        match self {
            Self::Daemon => daemon_bundle::executable(binary_home),
            Self::Menu | Self::Desktop => self.archive_executable(binary_home),
            // The service and everybody else name the link, not the app.
            Self::Module(app) => binary_home.join(app.program()),
        }
    }

    fn executable_path(&self) -> PathBuf {
        match self {
            Self::Daemon => daemon_bundle::EXECUTABLE.into(),
            Self::Menu => "Contents/MacOS/ck-menu".into(),
            Self::Desktop => "Contents/MacOS/alfonso-desktop".into(),
            Self::Module(app) => Path::new("Contents/MacOS").join(app.program()),
        }
    }

    pub(super) fn containing_bundle<'a>(&self, executable: &'a Path) -> Option<&'a Path> {
        let bundle = executable.ancestors().nth(3)?;
        (bundle.file_name().is_some_and(|name| name == self.name())
            && bundle.join(self.executable_path()) == executable)
            .then_some(bundle)
    }

    /// Refuse to replace an app that setup didn't place. `executable` is the
    /// path that the inventory names for the program.
    pub(super) fn check_destination(
        &self,
        executable: &Path,
        inventory: &Inventory,
    ) -> Result<(), String> {
        let bundle = match self {
            Self::Module(app) => app
                .place(executable)
                .ok_or("the module's program has no app folder")?,
            _ => self
                .containing_bundle(executable)
                .ok_or("managed executable path is not inside its app bundle")?
                .to_owned(),
        };
        if let Self::Module(app) = self {
            if let Some(other) = module_app::neighbour(app, executable, &bundle) {
                return Err(format!(
                    "refusal: {} is the app of {other}, so {} can't have the same name",
                    bundle.display(),
                    app.program()
                ));
            }
        }
        match fs::symlink_metadata(&bundle) {
            Ok(metadata) => {
                let mut rows = components::OWNED_BINARY_KINDS
                    .iter()
                    .filter_map(|kind| inventory.entry_for_path(kind, executable));
                let owned = match self {
                    // The row names the program in `bin/`, which can still be a
                    // plain file. Then the app beside it is somebody else's.
                    Self::Module(_) => match linked_app(executable) {
                        Some(installed) => installed.bundle == bundle && rows.next().is_some(),
                        None => rows.any(|row| row.get(TREE_DIGEST).is_some()),
                    },
                    _ => rows.next().is_some(),
                };
                if !owned || !metadata.is_dir() {
                    return Err(format!("refusal: app bundle {} is not owned by setup; move it aside and run ck setup again", bundle.display()));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "could not inspect app bundle {}: {error}",
                bundle.display()
            )),
        }
    }
}
