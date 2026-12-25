use super::*;

const PROGRAM: Program<'_> = Program {
    file: "ck-example",
    description: "CortexKit example",
    version: "1.22.333",
};

fn u16_at(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap()))
}

fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// Follows the section's directory to every resource: (type, id, data).
fn walk(section: &[u8]) -> Vec<(usize, usize, &[u8])> {
    let entries = |at: usize| {
        (0..u16_at(section, at + 14)).map(move |i| {
            let entry = at + 16 + i * 8;
            (u32_at(section, entry), u32_at(section, entry + 4))
        })
    };
    let below = |at: usize| {
        assert_ne!(at & 0x8000_0000, 0, "leads to a directory");
        at & 0x7FFF_FFFF
    };
    let mut found = Vec::new();
    for (kind, ids) in entries(0) {
        for (id, languages) in entries(below(ids)) {
            for (language, entry) in entries(below(languages)) {
                assert_eq!(language, 0x0409);
                let (at, size) = (u32_at(section, entry), u32_at(section, entry + 4));
                found.push((kind, id, &section[at..at + size]));
            }
        }
    }
    found
}

#[test]
fn the_object_holds_the_pictures_their_group_and_the_version() {
    for (machine, number, relocation) in [(Machine::X64, 0x8664, 3), (Machine::Arm64, 0xAA64, 2)] {
        let object = object(&PROGRAM, machine);
        assert_eq!(u16_at(&object, 0), number);
        assert_eq!(&object[20..28], b".rsrc\0\0\0");
        let (size, at) = (u32_at(&object, 36), u32_at(&object, 40));
        let found = walk(&object[at..at + size]);

        let pictures = u16_at(ICON, 4);
        assert!(pictures > 1);
        let kinds: Vec<usize> = found.iter().map(|(kind, ..)| *kind).collect();
        let mut expected = vec![3; pictures];
        expected.extend([14, 16]);
        assert_eq!(kinds, expected);
        // Every picture that the group lists is there with the listed size.
        let group = found[pictures].2;
        for (index, (_, id, data)) in found[..pictures].iter().enumerate() {
            let entry = 6 + index * 14;
            assert_eq!(u16_at(group, entry + 12), *id);
            assert_eq!(u32_at(group, entry + 8), data.len());
        }

        // One relocation for each resource's address, all of the kind that
        // gives an address from the program's start.
        let relocations = u32_at(&object, 44);
        assert_eq!(u16_at(&object, 52), found.len());
        for index in 0..found.len() {
            assert_eq!(u16_at(&object, relocations + index * 10 + 8), relocation);
        }
    }
}

#[test]
fn the_version_information_names_the_program() {
    let (section, _) = resources::section(&PROGRAM, ICON);
    let (_, _, version) = *walk(&section).last().unwrap();
    assert_eq!(u16_at(version, 0), version.len());
    let units: Vec<u16> = version
        .as_chunks()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let text = String::from_utf16_lossy(&units);
    for (key, value) in [
        ("CompanyName", "CortexKit"),
        ("FileDescription", "CortexKit example"),
        ("FileVersion", "1.22.333"),
        ("OriginalFilename", "ck-example.exe"),
        ("ProductName", "CortexKit"),
        ("ProductVersion", "1.22.333"),
    ] {
        let at = text
            .find(&format!("{key}\0"))
            .unwrap_or_else(|| panic!("no {key}"));
        let after = text[at + key.len()..].trim_start_matches('\0');
        assert!(after.starts_with(&format!("{value}\0")), "{key}");
    }
    // The version as numbers, after the signature and the structure's version.
    let signature = version
        .windows(4)
        .position(|bytes| bytes == 0xFEEF_04BD_u32.to_le_bytes())
        .unwrap();
    assert_eq!(u32_at(version, signature + 8), 1 << 16 | 22);
    assert_eq!(u32_at(version, signature + 12), 333 << 16);
}

#[test]
fn module_names_come_from_the_daemons_table() {
    assert_eq!(module_name("ckbus"), "Message Bus");
    assert_eq!(module_name("subc-mcp"), "MCP Gateway");
}

#[test]
#[should_panic(expected = "names no module \"ck-example\"")]
fn a_module_that_the_table_lacks_stops_the_build() {
    module_name("ck-example");
}
