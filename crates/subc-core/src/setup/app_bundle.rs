use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{
    components::MENU_BINARY, daemon_bundle, inventory::Inventory, model::AlphaTarget,
    runtime::CommandRunner,
};

#[derive(Clone, Copy)]
pub(super) enum AppBundle {
    Daemon,
    Menu,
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

impl AppBundle {
    pub(super) fn for_release(platform: AlphaTarget, binary: &str) -> Option<Self> {
        if platform != AlphaTarget::DarwinArm64 {
            return None;
        }
        match binary {
            "ck-subc" => Some(Self::Daemon),
            MENU_BINARY => Some(Self::Menu),
            _ => None,
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Daemon => daemon_bundle::NAME,
            Self::Menu => "CortexKit.app",
        }
    }

    pub(super) fn archive_executable(self, extracted: &Path) -> PathBuf {
        extracted.join(self.name()).join(self.executable_path())
    }

    pub(super) fn validate_executable(candidate: &Path) -> Result<(), String> {
        // Signed bundles arrive ready to run; opening the image checks its
        // type without changing the executable's archived permissions.
        subc_os::open_regular_nofollow(candidate)
            .map(drop)
            .map_err(|error| format!("invalid app executable {}: {error}", candidate.display()))
    }

    pub(super) fn read_notices(self, extracted: &Path) -> Result<Option<String>, String> {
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

    pub(super) fn destination(self, binary_home: &Path) -> PathBuf {
        match self {
            Self::Daemon => daemon_bundle::executable(binary_home),
            Self::Menu => self.archive_executable(binary_home),
        }
    }

    fn executable_path(self) -> &'static Path {
        Path::new(match self {
            Self::Daemon => daemon_bundle::EXECUTABLE,
            Self::Menu => "Contents/MacOS/ck-menu",
        })
    }

    pub(super) fn containing_bundle(self, executable: &Path) -> Option<&Path> {
        let bundle = executable.ancestors().nth(3)?;
        (bundle.file_name().is_some_and(|name| name == self.name())
            && bundle.join(self.executable_path()) == executable)
            .then_some(bundle)
    }

    pub(super) fn check_destination(
        self,
        executable: &Path,
        inventory: &Inventory,
    ) -> Result<(), String> {
        let bundle = self
            .containing_bundle(executable)
            .ok_or("managed executable path is not inside its app bundle")?;
        match fs::symlink_metadata(bundle) {
            Ok(metadata) => {
                let owned = super::components::OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, executable));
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
