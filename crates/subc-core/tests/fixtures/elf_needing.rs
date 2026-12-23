//! A small Linux program file with version requirements. It has the tables that
//! the loader reads for them and no code, so it can be read but not run.

/// The file of a program that needs these versions of `libc.so.6`. The flag says
/// whether a requirement is weak. Without versions, the program is static.
pub fn elf_needing(versions: &[(&str, bool)]) -> Vec<u8> {
    let mut names = b"\0libc.so.6\0".to_vec();
    let mut needs = Vec::new();
    // Elf64_Verneed: version, number of entries, library name, first entry, next.
    needs.extend(1u16.to_le_bytes());
    needs.extend((versions.len() as u16).to_le_bytes());
    for number in [1u32, 16, 0] {
        needs.extend(number.to_le_bytes());
    }
    for (at, (name, weak)) in versions.iter().enumerate() {
        // Elf64_Vernaux: hash, flags (2 is weak), index, version name, next.
        needs.extend(0u32.to_le_bytes());
        needs.extend((u16::from(*weak) * 2).to_le_bytes());
        needs.extend((at as u16 + 2).to_le_bytes());
        needs.extend((names.len() as u32).to_le_bytes());
        let next = if at + 1 < versions.len() { 16u32 } else { 0 };
        needs.extend(next.to_le_bytes());
        names.extend(name.bytes().chain([0]));
    }
    names.resize(names.len().next_multiple_of(8), 0);
    needs.resize(needs.len().next_multiple_of(8), 0);

    const HEADER: usize = 64;
    let needs_at = HEADER + names.len();
    // Type, offset, size, linked section, entry count and alignment.
    let mut sections = vec![[0u64; 6], [3, HEADER as u64, names.len() as u64, 0, 0, 1]];
    if !versions.is_empty() {
        sections.push([0x6fff_fffe, needs_at as u64, needs.len() as u64, 1, 1, 8]);
    }

    let mut file = b"\x7fELF\x02\x01\x01".to_vec();
    file.resize(16, 0);
    // A position-independent x86-64 program.
    file.extend(3u16.to_le_bytes());
    file.extend(62u16.to_le_bytes());
    file.extend(1u32.to_le_bytes());
    let sections_at = (needs_at + needs.len()) as u64;
    for number in [0, 0, sections_at] {
        file.extend(u64::to_le_bytes(number));
    }
    file.extend(0u32.to_le_bytes());
    // Header size, no program headers, then the section headers. The names of
    // the sections are looked up in the first section, which has a zero there.
    for number in [HEADER as u16, 56, 0, 64, sections.len() as u16, 1] {
        file.extend(number.to_le_bytes());
    }
    file.extend(names);
    file.extend(needs);
    for [kind, offset, size, link, info, align] in sections {
        file.extend(0u32.to_le_bytes());
        file.extend((kind as u32).to_le_bytes());
        for number in [0, 0, offset, size] {
            file.extend(number.to_le_bytes());
        }
        file.extend((link as u32).to_le_bytes());
        file.extend((info as u32).to_le_bytes());
        for number in [align, 0] {
            file.extend(number.to_le_bytes());
        }
    }
    file
}
