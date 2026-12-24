//! The list of names (hard links) that Windows returns for one file, and the
//! comparison of a name with a folder. Nothing here calls the system, so the
//! tests run on every platform.

/// One name: the file ID of the folder it lies in, and its last part.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LinkName {
    pub(crate) parent: i64,
    pub(crate) leaf: Vec<u16>,
}

// FILE_LINKS_INFORMATION starts with two 32-bit numbers: the bytes that the
// whole list needs, and the number of entries that were returned.
const FIRST_ENTRY: usize = 8;
// FILE_LINK_ENTRY_INFORMATION: the distance to the next entry (32 bits, then
// 32 bits of padding), the parent's file ID (64 bits), the length of the name
// in UTF-16 units (32 bits), and the name.
const PARENT: usize = 8;
const LENGTH: usize = 16;
const NAME: usize = 20;

/// Read a `FILE_LINKS_INFORMATION` list. It must hold exactly `links` names,
/// the file's own link count, because the caller decides from the list that no
/// name lies in a refused folder. A name that is missing here would go unseen.
pub(crate) fn parse(list: &[u8], links: u32) -> Result<Vec<LinkName>, &'static str> {
    const CUT_SHORT: &str = "the list of the file's names is cut short";
    const WRONG_COUNT: &str = "the file's names do not match its link count";

    let number = |at: usize| {
        let bytes = list.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    if number(0).ok_or(CUT_SHORT)? as usize > list.len() {
        return Err(CUT_SHORT);
    }
    if number(4).ok_or(CUT_SHORT)? != links {
        return Err(WRONG_COUNT);
    }
    let mut names = Vec::new();
    let mut at = FIRST_ENTRY;
    for remaining in (0..links).rev() {
        let next = number(at).ok_or(CUT_SHORT)? as usize;
        // Only the last entry has no next one.
        if (next == 0) != (remaining == 0) {
            return Err(WRONG_COUNT);
        }
        let parent = list
            .get(at + PARENT..at + PARENT + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(i64::from_le_bytes)
            .ok_or(CUT_SHORT)?;
        let length = number(at + LENGTH).ok_or(CUT_SHORT)? as usize;
        let leaf: Vec<u16> = length
            .checked_mul(2)
            .and_then(|bytes| (at + NAME).checked_add(bytes))
            .and_then(|end| list.get(at + NAME..end))
            .ok_or(CUT_SHORT)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        if leaf.is_empty() {
            return Err("one of the file's names is empty");
        }
        names.push(LinkName { parent, leaf });
        at = at.checked_add(next).ok_or(CUT_SHORT)?;
    }
    Ok(names)
}

/// Whether `path` is `root` or lies below it. Compares whole path parts, so
/// `Data Other` does not count as lying below `Data`.
pub(crate) fn is_beneath<T>(
    path: impl IntoIterator<Item = T>,
    root: impl IntoIterator<Item = T>,
    same: impl Fn(&T, &T) -> bool,
) -> bool {
    let mut path = path.into_iter();
    root.into_iter()
        .all(|part| path.next().is_some_and(|candidate| same(&part, &candidate)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list as Windows lays it out, with each entry aligned to eight bytes.
    fn list(names: &[(i64, &str)]) -> Vec<u8> {
        let mut bytes = vec![0; FIRST_ENTRY];
        for (index, (parent, name)) in names.iter().enumerate() {
            let start = bytes.len();
            bytes.extend([0; 8]);
            bytes.extend(parent.to_le_bytes());
            let units: Vec<u16> = name.encode_utf16().collect();
            bytes.extend((units.len() as u32).to_le_bytes());
            bytes.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
            if index + 1 < names.len() {
                bytes.resize(bytes.len().next_multiple_of(8), 0);
                let next = (bytes.len() - start) as u32;
                bytes[start..start + 4].copy_from_slice(&next.to_le_bytes());
            }
        }
        let needed = bytes.len() as u32;
        bytes[..4].copy_from_slice(&needed.to_le_bytes());
        bytes[4..8].copy_from_slice(&(names.len() as u32).to_le_bytes());
        bytes
    }

    #[test]
    fn hard_link_names_reads_every_entry() {
        let bytes = list(&[(5, "notepad.exe"), (-7, "Bücher.exe"), (9, "n")]);
        let names: Vec<_> = parse(&bytes, 3)
            .unwrap()
            .into_iter()
            .map(|name| (name.parent, String::from_utf16(&name.leaf).unwrap()))
            .collect();
        assert_eq!(
            names,
            [
                (5, "notepad.exe".to_owned()),
                (-7, "Bücher.exe".to_owned()),
                (9, "n".to_owned())
            ]
        );
    }

    #[test]
    fn hard_link_names_refuses_a_count_that_does_not_fit() {
        let bytes = list(&[(5, "one.exe"), (6, "two.exe")]);
        for links in [0, 1, 3] {
            assert!(parse(&bytes, links).is_err(), "accepted for {links} links");
        }
        // The number at the start agrees with the link count, but the entries
        // after it are fewer or more.
        for (entries, claimed) in [(2, 3u32), (3, 2)] {
            let mut bytes = list(&[(5, "one.exe"), (6, "two.exe"), (7, "six.exe")][..entries]);
            bytes[4..8].copy_from_slice(&claimed.to_le_bytes());
            assert!(
                parse(&bytes, claimed).is_err(),
                "accepted {entries} entries as {claimed}"
            );
        }
    }

    #[test]
    fn hard_link_names_refuses_a_name_it_cannot_read() {
        let bytes = list(&[(5, "one.exe"), (6, "two.exe")]);
        for length in 0..bytes.len() {
            assert!(
                parse(&bytes[..length], 2).is_err(),
                "accepted {length} bytes"
            );
        }
        let mut short = bytes.clone();
        let last_name = short.len() - "two.exe".len() * 2;
        short[last_name - 4..last_name].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&short, 2).is_err());
        assert!(parse(&list(&[(5, "one.exe"), (6, "")]), 2).is_err());
    }

    #[test]
    fn hard_link_names_compares_whole_path_parts() {
        let beneath = |path: &str, root: &str| {
            is_beneath(path.split('\\'), root.split('\\'), |left, right| {
                left.eq_ignore_ascii_case(right)
            })
        };
        let root = r"\Device\HarddiskVolume3\Data";
        assert!(beneath(r"\Device\HarddiskVolume3\Data\app.exe", root));
        assert!(beneath(r"\device\harddiskvolume3\DATA\sub\app.exe", root));
        assert!(!beneath(
            r"\Device\HarddiskVolume3\Data Other\app.exe",
            root
        ));
        assert!(!beneath(r"\Device\HarddiskVolume4\Data\app.exe", root));
        assert!(!beneath(r"\Device\HarddiskVolume3", root));
    }
}
