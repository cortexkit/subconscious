//! A verified download of the app that setup keeps in a folder of its own,
//! with a record beside it. A first install keeps one for its Continue button,
//! and an upgrade keeps the new version until the app is closed.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Seek as _},
    path::{Path, PathBuf},
};

use cortexkit_release_index::{
    kept::{self, KeptPairWithNext, ReadError, SettledError},
    ReleaseIndex,
};
use sha2::{Digest as _, Sha256};
use subc_daemon::release_trust;
pub(super) use subc_daemon::waiting_app::{read_record, Record, ARCHIVE, RECORD};

use super::{
    file_modes, index_publication, install_journal::directory, inventory::Inventory,
    release_index::SignedIndex,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn pair_sha256(bytes: &[u8], signature: &str) -> String {
    hex(&kept::pair_digest(bytes, signature.as_bytes()))
}

/// The release lists that the install at `root` keeps.
fn lists(root: &Path) -> PathBuf {
    index_publication::root(&root.join("installer-manifest.json"))
}

/// The current release list of the install at `root`.
pub(crate) fn current_list(root: &Path) -> Result<ReleaseIndex, String> {
    read_current(&lists(root))
        .map(|(_, index)| index)
        .map_err(|error| error.to_string())
}

/// The current release list, if it is the one `pair` names.
pub(super) fn current_list_named(root: &Path, pair: &str) -> Result<ReleaseIndex, String> {
    let (kept, index) = read_current(&lists(root)).map_err(|error| error.to_string())?;
    let kept = kept.primary;
    if pair_sha256(&kept.bytes, &kept.signature) != pair {
        return Err("the kept release list is another one".into());
    }
    Ok(index)
}

/// The kept release list that `pair` names, current or older.
pub(super) fn list_named(root: &Path, pair: &str) -> Result<SignedIndex, String> {
    let lists = lists(root);
    let keys = release_trust::keys_for_kept(&lists);
    for name in kept::generation_names(&lists).map_err(|error| error.to_string())? {
        if let Ok(kept) = read_generation(&lists, &name, &keys) {
            if pair_sha256(&kept.bytes, &kept.signature) == pair {
                return Ok(kept);
            }
        }
    }
    Err("the release list that names the kept download is gone".into())
}

pub(crate) fn read_current(lists: &Path) -> Result<(KeptPairWithNext, ReleaseIndex), ReadError> {
    let (_, pair) = kept::read_current_with_next(lists)?;
    let index = release_trust::verify_kept(&pair, &release_trust::keys_for_kept(lists))
        .map_err(SettledError::Verification)?;
    Ok((pair, index))
}

pub(super) fn read_generation(
    root: &Path,
    name: &Path,
    keys: &[[u8; 32]],
) -> Result<SignedIndex, ReadError> {
    let pair = kept::read_generation_with_next(root, name)?;
    let index = release_trust::verify_kept(&pair, keys).map_err(SettledError::Verification)?;
    Ok(SignedIndex {
        bytes: pair.primary.bytes,
        signature: pair.primary.signature,
        next_signature: pair.next_signature,
        index,
    })
}

/// Release lists that kept downloads still need, by their digests.
pub(super) fn pair_bytes<'a>(pairs: impl IntoIterator<Item = &'a str>) -> HashSet<[u8; 32]> {
    pairs
        .into_iter()
        .filter_map(|pair| {
            let mut bytes = [0; 32];
            if pair.len() != 64 || !pair.is_ascii() {
                return None;
            }
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&pair[index * 2..index * 2 + 2], 16).ok()?;
            }
            Some(bytes)
        })
        .collect()
}

/// Keep the verified archive in `folder` with its record, in the inventory's
/// open install transaction: a crash leaves all of the kept download or none
/// of it.
pub(super) fn keep(
    inventory: &mut Inventory,
    archive: &Path,
    record: &Record,
    folder: &Path,
) -> Result<(), String> {
    let staged = archive.with_file_name("kept");
    file_modes::create_private_directory(&staged)?;
    fs::rename(archive, staged.join(ARCHIVE)).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    fs::write(staged.join(RECORD), bytes).map_err(|error| error.to_string())?;
    let transaction = inventory
        .transaction()
        .ok_or("keeping the app download requires an install transaction")?;
    directory::place(transaction.journal(), folder, &staged, None)?;
    Ok(())
}

/// Forget everything kept in `folder`. It moves aside first, so an interrupted
/// removal can't leave part of a download where another command would read it.
pub(super) fn discard(root: &Path, folder: &Path, _crash_point: &str) {
    let removing = removing_path(folder);
    let run = || -> io::Result<()> {
        remove_tree(&removing)?;
        match fs::rename(folder, &removing) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            moved => moved?,
        }
        #[cfg(feature = "test-support")]
        super::install_journal::crash_hook(_crash_point);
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

pub(super) fn removing_path(folder: &Path) -> PathBuf {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    folder.with_file_name(format!(".{name}-removing"))
}

pub(super) fn remove_tree(path: &Path) -> io::Result<()> {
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

pub(super) fn digest(file: &mut File) -> io::Result<String> {
    let mut digest = Sha256::new();
    io::copy(file, &mut digest)?;
    file.rewind()?;
    Ok(format!("{:x}", digest.finalize()))
}
