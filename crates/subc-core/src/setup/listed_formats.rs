//! What a program of ours can read, from a release list that names it.
//!
//! The row of an installed program says which data formats it reads. An older `ck`
//! didn't write that down, and a row changes only with its program, so on a
//! computer that began with such a `ck` it can be missing for a long time. The
//! signed lists that are kept here know it.

use std::path::Path;

use cortexkit_release_index::{kept, IndexAsset, ReleaseIndex};

use super::{
    release_stores::{decode_named, NamedFormats},
    PlatformObservation,
};

/// The named formats of the release that `is_program` belongs to. `lists` are
/// folders with kept lists, the first match counts. `is_program` gets the names
/// and checksums that a list gives, and has to compare the checksum: a version
/// alone doesn't say that it's the same program. `None` means that no list names it.
pub(crate) fn of_program(
    current: &Path,
    lists: &[&Path],
    is_program: impl Fn(&str, &IndexAsset) -> bool,
) -> Option<NamedFormats> {
    let keys = subc_daemon::release_trust::keys_for_kept(current);
    lists.iter().find_map(|root| {
        let names = kept::generation_names(root).ok()?;
        names.iter().find_map(|name| {
            let pair = super::kept_app::read_generation(root, name, &keys).ok()?;
            in_list(&pair.index, &is_program)
        })
    })
}

fn in_list(
    list: &ReleaseIndex,
    is_program: &impl Fn(&str, &IndexAsset) -> bool,
) -> Option<NamedFormats> {
    let platform = PlatformObservation::current().to_string();
    let part = list.components.values().find(|part| {
        part.assets
            .get(&platform)
            .is_some_and(|assets| assets.iter().any(|(name, asset)| is_program(name, asset)))
    })?;
    match part.formats.as_deref() {
        Some(formats) => decode_named(formats).ok(),
        None => Some(NamedFormats::new()),
    }
}
