//! The object file around the resources: one `.rsrc` section, one symbol for
//! it, and a relocation for each address inside it.

use crate::Machine;

const HEADER: usize = 20;
const SECTION_HEADER: usize = 40;
const RELOCATION: usize = 10;

/// Readable, initialized data, aligned to 8 bytes.
const SECTION_FLAGS: u32 = 0x4000_0000 | 0x0000_0040 | 0x0040_0000;
/// The storage class of a symbol that only this file sees.
const STATIC: u8 = 3;

/// An object file whose `.rsrc` section is `section`. `addresses` are the
/// offsets in it that hold an offset from the section's start; the linker turns
/// each into an address from the program's start.
pub(crate) fn object(section: &[u8], addresses: &[u32], machine: Machine) -> Vec<u8> {
    let (machine, image_relative) = match machine {
        // IMAGE_FILE_MACHINE_AMD64 with IMAGE_REL_AMD64_ADDR32NB.
        Machine::X64 => (0x8664_u16, 3_u16),
        // IMAGE_FILE_MACHINE_ARM64 with IMAGE_REL_ARM64_ADDR32NB.
        Machine::Arm64 => (0xAA64, 2),
    };
    let data_at = HEADER + SECTION_HEADER;
    let relocations_at = data_at + section.len();
    let symbols_at = relocations_at + addresses.len() * RELOCATION;

    let mut out = Vec::new();
    out.extend(machine.to_le_bytes());
    out.extend(1_u16.to_le_bytes()); // sections
    out.extend(0_u32.to_le_bytes()); // no time, so equal input gives equal bytes
    out.extend(offset(symbols_at).to_le_bytes());
    out.extend(1_u32.to_le_bytes()); // symbols
    out.extend(0_u16.to_le_bytes()); // no optional header
    out.extend(0_u16.to_le_bytes()); // flags

    out.extend(b".rsrc\0\0\0");
    out.extend(0_u32.to_le_bytes()); // size in memory, only for programs
    out.extend(0_u32.to_le_bytes()); // address, only for programs
    out.extend(offset(section.len()).to_le_bytes());
    out.extend(offset(data_at).to_le_bytes());
    out.extend(offset(relocations_at).to_le_bytes());
    out.extend(0_u32.to_le_bytes()); // no line numbers
    out.extend((addresses.len() as u16).to_le_bytes());
    out.extend(0_u16.to_le_bytes());
    out.extend(SECTION_FLAGS.to_le_bytes());

    out.extend(section);
    for address in addresses {
        out.extend(address.to_le_bytes());
        out.extend(0_u32.to_le_bytes()); // the section's symbol
        out.extend(image_relative.to_le_bytes());
    }

    out.extend(b".rsrc\0\0\0");
    out.extend(0_u32.to_le_bytes()); // value: the section's start
    out.extend(1_u16.to_le_bytes()); // in section 1
    out.extend(0_u16.to_le_bytes()); // type
    out.push(STATIC);
    out.push(0); // no auxiliary records
    out.extend(4_u32.to_le_bytes()); // an empty string table: only its size
    out
}

fn offset(value: usize) -> u32 {
    u32::try_from(value).expect("the resources are far below 4 GiB")
}
