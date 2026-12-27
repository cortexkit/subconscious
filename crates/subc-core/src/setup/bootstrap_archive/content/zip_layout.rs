//! Check the physical layout of the release ZIP with `ck` before expanding it.

use std::io::{self, Read, Seek, SeekFrom};

use super::MAX_BOOTSTRAP_EXECUTABLE_BYTES;
use crate::setup::release_notices;

const LOCAL: &[u8; 4] = b"PK\x03\x04";
const CENTRAL: &[u8; 4] = b"PK\x01\x02";
const END: &[u8; 4] = b"PK\x05\x06";
const DESCRIPTOR: &[u8; 4] = b"PK\x07\x08";
const END_LEN: usize = 22;

#[derive(Clone, Copy)]
pub(super) enum Method {
    Stored,
    Deflated,
}

#[derive(Clone, Copy)]
pub(super) struct Member {
    pub method: Method,
    /// Where its data begins in the archive.
    pub data_at: u64,
    pub compressed: u64,
    pub expanded: u64,
    pub crc: u32,
}

/// The members of a release ZIP with `ck`.
#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub program: Member,
    /// The license texts of what is built into the program.
    pub notices: Option<Member>,
}

struct Central {
    name: Vec<u8>,
    offset: u64,
    /// The fields that the local header has to repeat: flags and method.
    shared: [u8; 4],
    has_descriptor: bool,
    method: Method,
    sizes: [u32; 3],
}

/// Verify that the entire archive consists of the program, at most the texts of
/// its licenses, one central entry for each, and the end record. The general ZIP
/// reader indexes members by name, which can hide a second physical entry with
/// the same name.
pub(super) fn inspect(zip: &mut (impl Read + Seek), root_name: &str) -> io::Result<Layout> {
    let (end_at, end) = read_end(zip)?;
    let central_at = u64::from(u32_at(&end, 16));
    let central_len = u64::from(u32_at(&end, 12));
    let count = u16_at(&end, 10);
    if u32_at(&end, 4) != 0 || u16_at(&end, 8) != count || !matches!(count, 1 | 2) {
        return Err(invalid(
            "expected ck and at most its license texts in a single-disk ZIP",
        ));
    }
    if central_at + central_len != end_at {
        return Err(invalid(
            "the central directory does not end at the ZIP footer",
        ));
    }
    zip.seek(SeekFrom::Start(central_at))?;
    let mut entries = Vec::new();
    for _ in 0..count {
        entries.push(central_entry(zip)?);
    }
    if zip.stream_position()? != end_at {
        return Err(invalid("the ZIP footer doesn't count every central entry"));
    }
    let named = |name: &str| entries.iter().filter(|e| e.name == name.as_bytes()).count();
    if named(root_name) != 1 || named(root_name) + named(release_notices::NAME) != entries.len() {
        return Err(invalid(
            "the bootstrap ZIP must hold the root ck executable and at most its license texts",
        ));
    }

    entries.sort_by_key(|entry| entry.offset);
    if entries[0].offset != 0 {
        return Err(invalid(
            "the central entries do not point to the local headers",
        ));
    }
    let mut layout = (None, None);
    for (at, entry) in entries.iter().enumerate() {
        let next = entries.get(at + 1).map_or(central_at, |next| next.offset);
        let member = local_member(zip, entry, next)?;
        if entry.name == root_name.as_bytes() {
            layout.0 = Some(member);
        } else {
            layout.1 = Some(member);
        }
    }
    Ok(Layout {
        program: layout.0.expect("the program was counted above"),
        notices: layout.1,
    })
}

fn central_entry(zip: &mut impl Read) -> io::Result<Central> {
    let central = read_block::<46>(zip)?;
    if &central[..4] != CENTRAL || u16_at(&central, 34) != 0 {
        return Err(invalid("a central entry is missing or damaged"));
    }
    let mut name = vec![0; usize::from(u16_at(&central, 28))];
    zip.read_exact(&mut name)?;
    inspect_extra(zip, u16_at(&central, 30))?;
    let mut comment = vec![0; usize::from(u16_at(&central, 32))];
    zip.read_exact(&mut comment)?;
    let attributes = u32_at(&central, 38);
    // The upper bits carry the Unix file type; the lower bits can carry DOS or
    // Windows directory, device, volume-label or reparse-point attributes.
    if !matches!((attributes >> 16) & 0xf000, 0 | 0x8000) || attributes & 0x0458 != 0 {
        return Err(invalid("the bootstrap ZIP member is not a regular file"));
    }
    let flags = u16_at(&central, 8);
    if flags & !0x080e != 0 {
        return Err(invalid("unsupported bootstrap ZIP member flags"));
    }
    let method = match u16_at(&central, 10) {
        0 => Method::Stored,
        8 => Method::Deflated,
        _ => return Err(invalid("unsupported bootstrap ZIP compression")),
    };
    let sizes = member_values(&central, 16);
    if sizes[1] == 0
        || sizes[2] == 0
        || u64::from(sizes[2]) > MAX_BOOTSTRAP_EXECUTABLE_BYTES
        || matches!(method, Method::Stored) && sizes[1] != sizes[2]
    {
        return Err(invalid(
            "the bootstrap ZIP member size is missing or out of range",
        ));
    }
    Ok(Central {
        name,
        offset: u64::from(u32_at(&central, 42)),
        shared: central[8..12].try_into().expect("four bytes"),
        has_descriptor: flags & 8 != 0,
        method,
        sizes,
    })
}

/// Check the local record of `entry`, which has to end exactly at `next`.
fn local_member(zip: &mut (impl Read + Seek), entry: &Central, next: u64) -> io::Result<Member> {
    let sizes = entry.sizes;
    zip.seek(SeekFrom::Start(entry.offset))?;
    let local = read_block::<30>(zip)?;
    if &local[..4] != LOCAL || local[6..10] != entry.shared {
        return Err(invalid(
            "the local ZIP header disagrees with the central entry",
        ));
    }
    if member_values(&local, 14)
        .into_iter()
        .zip(sizes)
        .any(|(local, central)| local != central && !(entry.has_descriptor && local == 0))
    {
        return Err(invalid(
            "the ZIP member's local sizes or CRC disagree with the central entry",
        ));
    }
    let mut name = vec![0; usize::from(u16_at(&local, 26))];
    zip.read_exact(&mut name)?;
    if name != entry.name {
        return Err(invalid("the local ZIP header has another name"));
    }
    inspect_extra(zip, u16_at(&local, 28))?;
    let data_at = zip.stream_position()?;
    let compressed = u64::from(sizes[1]);
    let data_end = data_at + compressed;
    let gap = next.checked_sub(data_end);
    match (entry.has_descriptor, gap) {
        (false, Some(0)) => {}
        (true, Some(12 | 16)) => {
            zip.seek(SeekFrom::Start(data_end))?;
            if gap == Some(16) && &read_block::<4>(zip)? != DESCRIPTOR {
                return Err(invalid("invalid ZIP data descriptor signature"));
            }
            if member_values(&read_block::<12>(zip)?, 0) != sizes {
                return Err(invalid(
                    "the ZIP data descriptor disagrees with the central entry",
                ));
            }
        }
        _ => {
            return Err(invalid(
                "unexpected data between the local members and the central entries",
            ))
        }
    }
    Ok(Member {
        method: entry.method,
        data_at,
        compressed,
        expanded: u64::from(sizes[2]),
        crc: sizes[0],
    })
}

/// How many entries the archive says it has. The general ZIP reader keeps only
/// one entry per name, so a smaller count there means a repeated name.
pub(in crate::setup) fn entry_count(zip: &mut (impl Read + Seek)) -> io::Result<usize> {
    let (_, end) = read_end(zip)?;
    if u32_at(&end, 4) != 0 || end[8..10] != end[10..12] {
        return Err(invalid("expected a single-disk ZIP"));
    }
    Ok(usize::from(u16_at(&end, 10)))
}

fn read_end(zip: &mut (impl Read + Seek)) -> io::Result<(u64, [u8; END_LEN])> {
    let len = zip.seek(SeekFrom::End(0))?;
    let start = len.saturating_sub((END_LEN + usize::from(u16::MAX)) as u64);
    zip.seek(SeekFrom::Start(start))?;
    let mut tail = vec![0; (len - start) as usize];
    zip.read_exact(&mut tail)?;
    let (offset, record) = tail
        .windows(END_LEN)
        .enumerate()
        .rev()
        .find(|&(i, block)| {
            &block[..4] == END && i + END_LEN + usize::from(u16_at(block, 20)) == tail.len()
        })
        .ok_or_else(|| invalid("missing ZIP end record"))?;
    Ok((
        start + offset as u64,
        record.try_into().expect("fixed ZIP footer length"),
    ))
}

fn inspect_extra(zip: &mut impl Read, len: u16) -> io::Result<()> {
    let mut bytes = vec![0; usize::from(len)];
    zip.read_exact(&mut bytes)?;
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let Some((header, data)) = rest.split_at_checked(4) else {
            return Err(invalid("truncated ZIP extra field"));
        };
        let Some((field, next)) = data.split_at_checked(usize::from(u16_at(header, 2))) else {
            return Err(invalid("truncated ZIP extra field"));
        };
        // Recognize only the packagers' inert timestamps and Unix UID/GID
        // records, not extensions that can change names, sizes or file types.
        match u16_at(header, 0) {
            0x5455 | 0x7855 | 0x7875 => {}
            // NTFS timestamps: four reserved bytes, then tag 1 of length 24.
            0x000a if field.len() == 32 && field[..8] == [0, 0, 0, 0, 1, 0, 24, 0] => {}
            _ => return Err(invalid("unsupported bootstrap ZIP extra field")),
        }
        rest = next;
    }
    Ok(())
}

fn member_values(bytes: &[u8], offset: usize) -> [u32; 3] {
    [
        u32_at(bytes, offset),
        u32_at(bytes, offset + 4),
        u32_at(bytes, offset + 8),
    ]
}

fn read_block<const N: usize>(zip: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    zip.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    let [a, b, c, d] = [
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ];
    u32::from_le_bytes([a, b, c, d])
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
