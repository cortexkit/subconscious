//! A Windows shortcut file (`.lnk`), written as bytes so the install journal
//! can place, recover and remove it like any other file.
//!
//! The layout is Microsoft's published Shell Link format, MS-SHLLINK. The
//! target is stored only as an environment-variable path, which Windows expands
//! when the person opens the shortcut.

const HAS_WORKING_DIR: u32 = 1 << 4;
const IS_UNICODE: u32 = 1 << 7;
const FORCE_NO_LINK_INFO: u32 = 1 << 8;
const HAS_EXP_STRING: u32 = 1 << 9;
const PREFER_ENVIRONMENT_PATH: u32 = 1 << 25;
const SHOW_NORMAL: u32 = 1;
const ENVIRONMENT_BLOCK: u32 = 0xA000_0001;
/// The fixed character capacity of each target field, final zero included.
const TARGET_CHARS: usize = 260;

/// A shortcut to `program` in `folder`, both plain ASCII.
pub(super) fn to_program(folder: &str, program: &str) -> Vec<u8> {
    let target = format!("{folder}\\{program}");
    assert!(target.is_ascii() && target.len() < TARGET_CHARS);
    let mut link = Vec::with_capacity(1024);
    let u32s = |link: &mut Vec<u8>, values: &[u32]| {
        link.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    let wide = |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };

    u32s(&mut link, &[0x4c]);
    // The shell link class, 00021401-0000-0000-C000-000000000046.
    link.extend([1, 0x14, 2, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    let flags = HAS_WORKING_DIR
        | IS_UNICODE
        | FORCE_NO_LINK_INFO
        | HAS_EXP_STRING
        | PREFER_ENVIRONMENT_PATH;
    u32s(&mut link, &[flags, 0]);
    link.extend([0; 24]); // creation, access and write times
    u32s(&mut link, &[0, 0, SHOW_NORMAL]); // file size, icon index, window
    link.extend([0; 12]); // hot key and reserved fields

    link.extend((folder.len() as u16).to_le_bytes());
    link.extend(wide(folder));

    u32s(
        &mut link,
        &[(8 + TARGET_CHARS * 3) as u32, ENVIRONMENT_BLOCK],
    );
    let end = link.len() + TARGET_CHARS;
    link.extend(target.as_bytes());
    link.resize(end, 0);
    link.extend(wide(&target));
    link.resize(end + TARGET_CHARS * 2, 0);
    u32s(&mut link, &[0]); // end of the extra data
    link
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_holds_the_target_and_folder_at_the_published_offsets() {
        let link = to_program(r"%LOCALAPPDATA%\Programs\Alfonso", "alfonso-launcher.exe");
        let target = r"%LOCALAPPDATA%\Programs\Alfonso\alfonso-launcher.exe";
        let u32_at = |at: usize| u32::from_le_bytes(link[at..at + 4].try_into().unwrap());
        assert_eq!(u32_at(0), 76);
        let folder = u16::from_le_bytes([link[76], link[77]]) as usize;
        let block = 78 + folder * 2;
        assert_eq!((u32_at(block), u32_at(block + 4)), (0x314, 0xA000_0001));
        assert_eq!(&link[block + 8..][..target.len()], target.as_bytes());
        assert_eq!(link[block + 8 + target.len()], 0);
        assert_eq!(u32_at(block + 0x314), 0);
        assert_eq!(link.len(), block + 0x314 + 4);
    }
}
