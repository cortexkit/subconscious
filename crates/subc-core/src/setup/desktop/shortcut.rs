//! A Windows shortcut file (`.lnk`), written as bytes so the install journal
//! can place, recover and remove it like any other file.
//!
//! The layout is Microsoft's published Shell Link format, MS-SHLLINK. The
//! target is stored only as an environment-variable path, which Windows expands
//! when the person opens the shortcut.

const HAS_WORKING_DIR: u32 = 1 << 4;
const HAS_ICON_LOCATION: u32 = 1 << 6;
const IS_UNICODE: u32 = 1 << 7;
const FORCE_NO_LINK_INFO: u32 = 1 << 8;
const HAS_EXP_STRING: u32 = 1 << 9;
const HAS_EXP_ICON: u32 = 1 << 14;
const PREFER_ENVIRONMENT_PATH: u32 = 1 << 25;
const SHOW_NORMAL: u32 = 1;
const ENVIRONMENT_BLOCK: u32 = 0xA000_0001;
const ICON_ENVIRONMENT_BLOCK: u32 = 0xA000_0007;
/// The fixed character capacity of each target field, final zero included.
const TARGET_CHARS: usize = 260;

/// A shortcut to `program` in `folder`, with an optional icon path, all ASCII.
pub(super) fn to_program(folder: &str, program: &str, icon: Option<&str>) -> Vec<u8> {
    let target = format!("{folder}\\{program}");
    let mut link = Vec::with_capacity(1024);
    let u32s = |link: &mut Vec<u8>, values: &[u32]| {
        link.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    let wide = |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };

    u32s(&mut link, &[0x4c]);
    // The shell link class, 00021401-0000-0000-C000-000000000046.
    link.extend([1, 0x14, 2, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
    let mut flags = HAS_WORKING_DIR
        | IS_UNICODE
        | FORCE_NO_LINK_INFO
        | HAS_EXP_STRING
        | PREFER_ENVIRONMENT_PATH;
    if icon.is_some() {
        flags |= HAS_ICON_LOCATION | HAS_EXP_ICON;
    }
    u32s(&mut link, &[flags, 0]);
    link.extend([0; 24]); // creation, access and write times
    u32s(&mut link, &[0, 0, SHOW_NORMAL]); // file size, icon index, window
    link.extend([0; 12]); // hot key and reserved fields

    link.extend((folder.len() as u16).to_le_bytes());
    link.extend(wide(folder));
    if let Some(icon) = icon {
        link.extend((icon.len() as u16).to_le_bytes());
        link.extend(wide(icon));
    }

    let environment_block = |link: &mut Vec<u8>, signature, path: &str| {
        assert!(path.is_ascii() && path.len() < TARGET_CHARS);
        u32s(link, &[(8 + TARGET_CHARS * 3) as u32, signature]);
        let end = link.len() + TARGET_CHARS;
        link.extend(path.as_bytes());
        link.resize(end, 0);
        link.extend(wide(path));
        link.resize(end + TARGET_CHARS * 2, 0);
    };
    environment_block(&mut link, ENVIRONMENT_BLOCK, &target);
    if let Some(icon) = icon {
        environment_block(&mut link, ICON_ENVIRONMENT_BLOCK, icon);
    }
    u32s(&mut link, &[0]); // end of the extra data
    link
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_holds_the_target_and_folder_at_the_published_offsets() {
        let link = to_program(
            r"%LOCALAPPDATA%\Programs\Alfonso",
            "alfonso-launcher.exe",
            None,
        );
        let target = r"%LOCALAPPDATA%\Programs\Alfonso\alfonso-launcher.exe";
        let u32_at = |at: usize| u32::from_le_bytes(link[at..at + 4].try_into().unwrap());
        assert_eq!(u32_at(0), 76);
        assert_eq!(u32_at(20) & (0x40 | 0x4000), 0);
        let folder = u16::from_le_bytes([link[76], link[77]]) as usize;
        let block = 78 + folder * 2;
        assert_eq!((u32_at(block), u32_at(block + 4)), (0x314, 0xA000_0001));
        assert_eq!(&link[block + 8..][..target.len()], target.as_bytes());
        assert_eq!(link[block + 8 + target.len()], 0);
        assert_eq!(u32_at(block + 0x314), 0);
        assert_eq!(link.len(), block + 0x314 + 4);
    }

    #[test]
    fn a_shortcut_stores_icon_index_zero_and_an_icon_environment_block() {
        let folder = r"%LOCALAPPDATA%\Programs\Alfonso";
        let icon = r"%LOCALAPPDATA%\Alfonso\app-icon.ico";
        let link = to_program(folder, "alfonso-launcher.exe", Some(icon));
        let u32_at = |at: usize| u32::from_le_bytes(link[at..at + 4].try_into().unwrap());
        let wide: Vec<_> = icon.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(u32_at(20) & (0x40 | 0x4000), 0x40 | 0x4000);
        assert_eq!(u32_at(56), 0);
        let icon_string = 78 + folder.len() * 2;
        assert_eq!(
            &link[icon_string..][..2],
            &(icon.len() as u16).to_le_bytes()
        );
        assert_eq!(&link[icon_string + 2..][..wide.len()], wide);
        let target_block = icon_string + 2 + wide.len();
        assert_eq!(
            (u32_at(target_block), u32_at(target_block + 4)),
            (0x314, 0xA000_0001)
        );
        let block = target_block + 0x314;
        assert_eq!((u32_at(block), u32_at(block + 4)), (0x314, 0xA000_0007));
        assert_eq!(&link[block + 8..][..icon.len()], icon.as_bytes());
        assert_eq!(link[block + 8 + icon.len()], 0);
        assert_eq!(&link[block + 8 + 260..][..wide.len()], wide);
        assert_eq!(u32_at(block + 0x314), 0);
    }
}
