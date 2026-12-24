//! The contents of a `.rsrc` section: a directory of three levels (type, id,
//! language), then an entry with place and size for each resource, then the
//! resources themselves.

use crate::Program;

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;

const US_ENGLISH: u16 = 0x0409;
const UTF_16: u16 = 1200;

/// Marks a directory entry that leads to another directory.
const SUBDIRECTORY: u32 = 0x8000_0000;
const DIRECTORY: usize = 16;
const DIRECTORY_ENTRY: usize = 8;
const DATA_ENTRY: usize = 16;

struct Resource {
    kind: u32,
    id: u32,
    data: Vec<u8>,
}

/// The section, and the offsets in it that hold an offset from its start.
pub(crate) fn section(program: &Program<'_>, icon: &[u8]) -> (Vec<u8>, Vec<u32>) {
    // Ordered by type and then id, as the directory has to be.
    let (mut resources, group) = icon_resources(icon);
    resources.push(group);
    resources.push(Resource {
        kind: RT_VERSION,
        id: 1,
        data: version_info(program),
    });
    lay_out(&resources)
}

fn lay_out(resources: &[Resource]) -> (Vec<u8>, Vec<u32>) {
    let kinds: Vec<&[Resource]> = resources.chunk_by(|a, b| a.kind == b.kind).collect();
    let directory = |entries: usize| DIRECTORY + entries * DIRECTORY_ENTRY;
    let ids_at = directory(kinds.len());
    let languages_at = ids_at + kinds.iter().map(|k| directory(k.len())).sum::<usize>();
    let entries_at = languages_at + resources.len() * directory(1);
    let data_at = entries_at + resources.len() * DATA_ENTRY;

    let mut out = Vec::new();
    push_directory(&mut out, kinds.len());
    let mut at = ids_at;
    for kind in &kinds {
        push_u32s(&mut out, &[kind[0].kind, SUBDIRECTORY | at as u32]);
        at += directory(kind.len());
    }
    let mut at = languages_at;
    for kind in &kinds {
        push_directory(&mut out, kind.len());
        for resource in *kind {
            push_u32s(&mut out, &[resource.id, SUBDIRECTORY | at as u32]);
            at += directory(1);
        }
    }
    for index in 0..resources.len() {
        push_directory(&mut out, 1);
        let entry = entries_at + index * DATA_ENTRY;
        push_u32s(&mut out, &[u32::from(US_ENGLISH), entry as u32]);
    }
    let mut addresses = Vec::new();
    let mut at = data_at;
    for resource in resources {
        addresses.push(out.len() as u32);
        push_u32s(&mut out, &[at as u32, resource.data.len() as u32, 0, 0]);
        at += resource.data.len().next_multiple_of(8);
    }
    for resource in resources {
        out.extend(&resource.data);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    (out, addresses)
}

fn push_directory(out: &mut Vec<u8>, entries: usize) {
    // Flags, time, version (2 × 16 bits), and how many entries have a name.
    out.extend([0; 14]);
    out.extend((entries as u16).to_le_bytes());
}

fn push_u32s(out: &mut Vec<u8>, values: &[u32]) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

/// The pictures of an `.ico` file, and the group that lists them. The two
/// lists differ only in the last field of an entry: a file gives the picture's
/// offset, a program its resource id.
fn icon_resources(ico: &[u8]) -> (Vec<Resource>, Resource) {
    const FILE_HEADER: usize = 6;
    const FILE_ENTRY: usize = 16;
    let u32_at = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap()) as usize;
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    let mut group = ico[..FILE_HEADER].to_vec();
    let mut pictures = Vec::new();
    for index in 0..count {
        let entry = FILE_HEADER + index * FILE_ENTRY;
        let (size, offset) = (u32_at(entry + 8), u32_at(entry + 12));
        let id = index as u16 + 1;
        group.extend(&ico[entry..entry + 12]);
        group.extend(id.to_le_bytes());
        pictures.push(Resource {
            kind: RT_ICON,
            id: u32::from(id),
            data: ico[offset..offset + size].to_vec(),
        });
    }
    let group = Resource {
        kind: RT_GROUP_ICON,
        id: 1,
        data: group,
    };
    (pictures, group)
}

/// The `VS_VERSIONINFO` structure.
fn version_info(program: &Program<'_>) -> Vec<u8> {
    let file = format!("{}.exe", program.file);
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "CortexKit"),
        ("FileDescription", program.description),
        ("FileVersion", program.version),
        ("InternalName", program.file),
        ("OriginalFilename", &file),
        ("ProductName", "CortexKit"),
        ("ProductVersion", program.version),
    ]
    .into_iter()
    .map(|(key, value)| {
        let value: Vec<u8> = utf16(value);
        block(key, Value::Text(&value), &[])
    })
    .collect();
    let table = format!("{US_ENGLISH:04X}{UTF_16:04X}");
    let strings = block(&table, Value::Text(&[]), &strings);
    let strings = block("StringFileInfo", Value::Text(&[]), &[strings]);
    let translation = [US_ENGLISH.to_le_bytes(), UTF_16.to_le_bytes()].concat();
    let translation = block("Translation", Value::Binary(&translation), &[]);
    let translation = block("VarFileInfo", Value::Text(&[]), &[translation]);
    block(
        "VS_VERSION_INFO",
        Value::Binary(&fixed_info(program.version)),
        &[strings, translation],
    )
}

/// `VS_FIXEDFILEINFO`: the version as numbers, and that this is a program.
fn fixed_info(version: &str) -> Vec<u8> {
    let mut parts = version
        .split(['.', '-', '+'])
        .map_while(|part| part.parse::<u16>().ok())
        .chain(std::iter::repeat(0));
    let mut pair = || {
        let high = parts.next().unwrap_or(0);
        u32::from(high) << 16 | u32::from(parts.next().unwrap_or(0))
    };
    let (high, low) = (pair(), pair());
    let mut out = Vec::new();
    push_u32s(
        &mut out,
        &[
            0xFEEF_04BD, // signature
            0x0001_0000, // version of this structure
            high,        // file version
            low,
            high, // product version
            low,
            0x3F,        // which flags mean something
            0,           // none of them is set
            0x0004_0004, // Windows NT, 32-bit interface
            1,           // an application
            0,           // no further kind
            0,           // no date
            0,
        ],
    );
    out
}

enum Value<'a> {
    /// UTF-16 with its closing zero, or nothing.
    Text(&'a [u8]),
    Binary(&'a [u8]),
}

/// One node of the version structure: length, value length, whether the value
/// is text, key, value, and then the nodes below it. Each part starts at a
/// multiple of 4.
fn block(key: &str, value: Value<'_>, children: &[Vec<u8>]) -> Vec<u8> {
    let (value, value_length, text) = match value {
        // The length of text counts characters, that of anything else bytes.
        Value::Text(value) => (value, value.len() / 2, 1_u16),
        Value::Binary(value) => (value, value.len(), 0),
    };
    let mut out = vec![0; 2];
    out.extend((value_length as u16).to_le_bytes());
    out.extend(text.to_le_bytes());
    out.extend(utf16(key));
    pad(&mut out);
    out.extend(value);
    for child in children {
        pad(&mut out);
        out.extend(child);
    }
    let length = u16::try_from(out.len()).expect("version information is below 64 KiB");
    out[..2].copy_from_slice(&length.to_le_bytes());
    out
}

fn pad(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

/// `text` as UTF-16 with a closing zero.
fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
