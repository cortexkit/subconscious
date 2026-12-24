use super::install_journal::{files, Journal};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct PromptSnapshot(BTreeMap<PathBuf, Option<String>>);

impl PromptSnapshot {
    pub(super) fn capture(
        manifest: &Path,
        paths: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, String> {
        [manifest.to_owned(), Journal::path(manifest)]
            .into_iter()
            .chain(paths)
            .map(|path| stamp(&path).map(|digest| (path, digest)))
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map(Self)
    }

    pub(super) fn check(&self) -> Result<(), String> {
        let mut changed = Vec::new();
        for (path, expected) in &self.0 {
            if stamp(path)? != *expected {
                changed.push(path.display().to_string());
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        Err(format!("refusal: {} changed while waiting for confirmation; rerun the installer command to review the new plan", changed.join(", ")))
    }
}

fn stamp(path: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => {
            let target = std::fs::read_link(path)
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            // A module's app can be replaced while its link stays the same.
            let program = super::app_bundle::program_file(path);
            let digest = if program == path {
                None
            } else {
                files::digest(&program)?
            };
            Ok(Some(match digest {
                Some(digest) => format!("symlink:{target:?}:{digest}"),
                None => format!("symlink:{target:?}"),
            }))
        }
        _ => files::digest(path),
    }
}
