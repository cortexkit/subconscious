use std::io::{Cursor, Write as _};

use cortexkit_test_support::ScratchDir;
use sha2::{Digest as _, Sha256};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use super::*;
use crate::setup::{bootstrap_archive::tests::signed_zip_fetch, model::AlphaTarget};

const CK: &[u8] = b"the signed ck payload for this fixture";
const LINUX: AlphaTarget = AlphaTarget::LinuxX64;
const WINDOWS: AlphaTarget = AlphaTarget::WindowsX64;

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn archive(
    name: &str,
    method: CompressionMethod,
    extend: impl FnOnce(&mut ZipWriter<Cursor<Vec<u8>>>),
) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(method)
        .unix_permissions(0o755);
    zip.start_file(name, options).unwrap();
    zip.write_all(CK).unwrap();
    extend(&mut zip);
    zip.finish().unwrap().into_inner()
}

fn deflated() -> Vec<u8> {
    archive("ck", CompressionMethod::Deflated, |_| {})
}

fn prepare_signed(
    parent: &ScratchDir,
    zip: Vec<u8>,
    executable_sha256: &str,
    target: AlphaTarget,
) -> Result<PreparedBootstrap, BootstrapError> {
    let stage = Stage::create(parent.path()).unwrap();
    prepare_in(stage, signed_zip_fetch(zip, executable_sha256, target))
}

fn accept(zip: Vec<u8>, target: AlphaTarget, name: &str) {
    let parent = ScratchDir::new("bootstrap-content");
    let unrelated = parent.path().join(name);
    fs::write(&unrelated, b"leave untouched").unwrap();
    let archive_sha256 = digest(&zip);
    let prepared = prepare_signed(&parent, zip, &digest(CK), target).unwrap();
    let path = prepared.path();
    let stage = path.parent().unwrap();
    assert!(stage.starts_with(parent.path().canonicalize().unwrap()));
    assert_ne!(stage, parent.path());
    assert_eq!(path.file_name().unwrap(), name);
    assert_eq!(fs::read(&path).unwrap(), CK);
    assert_eq!(prepared.metadata().archive_sha256, archive_sha256);
    assert_eq!(prepared.metadata().executable_sha256, digest(CK));
    assert!(prepared.metadata().preserve_test_source);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(stage).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::verify_private_dir(stage).unwrap();
        subc_os::windows_acl::verify_owner_only(&File::open(&path).unwrap()).unwrap();
    }
    prepared.close().unwrap();
    assert!(!stage.exists());
    assert_eq!(fs::read(unrelated).unwrap(), b"leave untouched");
}

fn refuse(zip: Vec<u8>, target: AlphaTarget, digest: &str, reason: &str) {
    let parent = ScratchDir::new("bootstrap-content-refusal");
    let error = prepare_signed(&parent, zip, digest, target).unwrap_err();
    assert!(
        error.detail().contains(reason),
        "expected {reason:?}, got {error:?}"
    );
    assert_eq!(
        fs::read_dir(parent.path()).unwrap().count(),
        0,
        "staging survived refusal"
    );
}

fn mark(zip: &[u8], signature: &[u8; 4]) -> usize {
    zip.windows(4).position(|bytes| bytes == signature).unwrap()
}

fn central(zip: &[u8]) -> usize {
    mark(zip, b"PK\x01\x02")
}

fn put16(zip: &mut [u8], at: usize, value: u16) {
    zip[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(zip: &mut [u8], at: usize, value: u32) {
    zip[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn end(zip: &[u8]) -> usize {
    mark(zip, b"PK\x05\x06")
}

#[test]
fn stages_unix_and_windows_packager_layouts() {
    // Info-ZIP includes UT timestamps and Unix UID/GID records in both headers.
    let mut unix = deflated();
    let extra = [
        0x55, 0x54, 5, 0, 1, 0, 0, 0, 0, 0x75, 0x78, 5, 0, 1, 1, 0, 1, 0,
    ];
    let central_at = central(&unix) + extra.len();
    put16(&mut unix, 28, extra.len() as u16);
    unix.splice(32..32, extra);
    put16(&mut unix, central_at + 30, extra.len() as u16);
    unix.splice(central_at + 48..central_at + 48, extra);
    let footer = end(&unix);
    put32(&mut unix, footer + 12, (48 + extra.len()) as u32);
    put32(&mut unix, footer + 16, central_at as u32);
    accept(unix, LINUX, "ck");

    // Compress-Archive can produce a stored DOS entry with no Unix type bits.
    let mut windows = archive("ck.exe", CompressionMethod::Stored, |_| {});
    let central_at = central(&windows);
    put16(&mut windows, central_at + 4, 20);
    put32(&mut windows, central_at + 38, 0x20);
    accept(windows, WINDOWS, "ck.exe");
}

/// Our own releases: the program first, then the license texts.
#[test]
fn stages_the_license_texts_beside_ck() {
    const TEXTS: &str = "the licenses of what is built in";
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let notices = |zip: &mut ZipWriter<Cursor<Vec<u8>>>, name: &str| {
        zip.start_file(name, options).unwrap();
        zip.write_all(TEXTS.as_bytes()).unwrap();
    };
    for notices_first in [false, true] {
        for (target, name) in [(LINUX, "ck"), (WINDOWS, "ck.exe")] {
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            if notices_first {
                notices(&mut zip, release_notices::NAME);
            }
            zip.start_file(name, options).unwrap();
            zip.write_all(CK).unwrap();
            if !notices_first {
                notices(&mut zip, release_notices::NAME);
            }
            let zip = zip.finish().unwrap().into_inner();
            accept(zip.clone(), target, name);

            let parent = ScratchDir::new("bootstrap-content-notices");
            let prepared = prepare_signed(&parent, zip, &digest(CK), target).unwrap();
            let read =
                release_notices::read_file(&prepared.path().with_file_name(release_notices::NAME));
            assert_eq!(read.unwrap().as_deref(), Some(TEXTS));
            prepared.close().unwrap();
        }
    }

    let three = archive("ck", CompressionMethod::Deflated, |zip| {
        notices(zip, release_notices::NAME);
        notices(zip, "LICENSE");
    });
    refuse(three, LINUX, &digest(CK), "at most its license texts");
    let nested = archive("ck", CompressionMethod::Deflated, |zip| {
        notices(zip, "nested/THIRD-PARTY-NOTICES.md");
    });
    refuse(nested, LINUX, &digest(CK), "at most its license texts");
    let mut link = archive("ck", CompressionMethod::Deflated, |zip| {
        notices(zip, release_notices::NAME);
    });
    let second_central = central(&link) + 48;
    put32(&mut link, second_central + 38, 0xa1ff_0000);
    refuse(link, LINUX, &digest(CK), "not a regular file");
    // Nothing may lie between the two members.
    let mut gap = archive("ck", CompressionMethod::Deflated, |zip| {
        notices(zip, release_notices::NAME);
    });
    let central_at = central(&gap);
    let second_local = u32::from_le_bytes(
        gap[central_at + 48 + 42..central_at + 48 + 46]
            .try_into()
            .unwrap(),
    );
    gap.insert(second_local as usize, 0);
    let central_at = central(&gap);
    put32(&mut gap, central_at + 48 + 42, second_local + 1);
    let footer = end(&gap);
    put32(&mut gap, footer + 16, central_at as u32);
    refuse(gap, LINUX, &digest(CK), "unexpected data between");
}

#[test]
fn rejects_siblings_and_duplicate_physical_root_entries() {
    accept(deflated(), LINUX, "ck");
    for sibling in [
        "docs/readme",
        "nested/another.exe",
        "../escaped",
        "..\\escaped",
        "CK",
    ] {
        let zip = archive("ck", CompressionMethod::Stored, |zip| {
            zip.start_file(sibling, SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"sibling").unwrap();
        });
        refuse(zip, LINUX, &digest(CK), "at most its license texts");
    }
    let mut duplicate = archive("ck", CompressionMethod::Stored, |zip| {
        zip.start_file("c2", SimpleFileOptions::default()).unwrap();
        zip.write_all(CK).unwrap();
    });
    let second_local = 32 + CK.len();
    let second_central = central(&duplicate) + 48;
    duplicate[second_local + 31] = b'k';
    duplicate[second_central + 47] = b'k';
    assert_eq!(
        zip::ZipArchive::new(Cursor::new(&duplicate)).unwrap().len(),
        1
    );
    refuse(
        duplicate.clone(),
        LINUX,
        &digest(CK),
        "at most its license texts",
    );

    // Lying in the footer about the count cannot hide the second record.
    let footer = end(&duplicate);
    put16(&mut duplicate, footer + 8, 1);
    put16(&mut duplicate, footer + 10, 1);
    refuse(
        duplicate,
        LINUX,
        &digest(CK),
        "doesn't count every central entry",
    );
}

#[test]
fn rejects_wrong_root_local_aliases_links_and_reparse_attributes() {
    accept(deflated(), LINUX, "ck");
    for name in ["./ck", "/ck", "foo\\ck", "nested/ck", "ck\0", "ck.exe"] {
        let zip = archive(name, CompressionMethod::Stored, |_| {});
        refuse(zip, LINUX, &digest(CK), "root ck executable");
    }
    let mut local_alias = deflated();
    local_alias[31] = b'K';
    refuse(
        local_alias,
        LINUX,
        &digest(CK),
        "local ZIP header has another name",
    );
    for attributes in [0xa1ff_0000, 0x11a4_0000, 0x81ed_0400, 0x0000_0010] {
        let mut special = deflated();
        let central_at = central(&special);
        put32(&mut special, central_at + 38, attributes);
        refuse(special, LINUX, &digest(CK), "not a regular file");
    }
}

#[test]
fn verifies_digest_crc_and_both_declared_sizes() {
    accept(deflated(), LINUX, "ck");
    refuse(
        deflated(),
        LINUX,
        &digest(b"not ck"),
        "signed executable digest",
    );
    let base = deflated();
    let central_at = central(&base);
    for (size, reason) in [
        (0, "size is missing or out of range"),
        (u32::MAX, "size is missing or out of range"),
        (CK.len() as u32 - 1, "does not match its ZIP size"),
        (CK.len() as u32 + 1, "does not match its ZIP size"),
    ] {
        let mut zip = base.clone();
        put32(&mut zip, 22, size);
        put32(&mut zip, central_at + 24, size);
        refuse(zip, LINUX, &digest(CK), reason);
    }
    let mut local_mismatch = base.clone();
    put32(&mut local_mismatch, 22, 0);
    refuse(
        local_mismatch,
        LINUX,
        &digest(CK),
        "local sizes or CRC disagree",
    );
    let mut crc_mismatch = base;
    put32(&mut crc_mismatch, 14, 0);
    put32(&mut crc_mismatch, central_at + 16, 0);
    refuse(crc_mismatch, LINUX, &digest(CK), "CRC does not match");
    let mut stored = archive("ck", CompressionMethod::Stored, |_| {});
    let central_at = central(&stored);
    put32(&mut stored, central_at + 16, 0);
    put32(&mut stored, 14, 0);
    refuse(stored, LINUX, &digest(CK), "CRC does not match");
}

#[test]
fn validates_descriptors_and_rejects_redundant_zip64() {
    let base = deflated();
    for signed_descriptor in [false, true] {
        let mut zip = base.clone();
        let central_at = central(&zip);
        let member_values = zip[central_at + 16..central_at + 28].to_vec();
        zip[6] |= 8;
        zip[central_at + 8] |= 8;
        zip[14..26].fill(0);
        let mut descriptor = Vec::new();
        if signed_descriptor {
            descriptor.extend_from_slice(b"PK\x07\x08");
        }
        descriptor.extend_from_slice(&member_values);
        let new_central_at = central_at + descriptor.len();
        zip.splice(central_at..central_at, descriptor);
        let footer = end(&zip);
        put32(&mut zip, footer + 16, new_central_at as u32);
        accept(zip.clone(), LINUX, "ck");
        zip[new_central_at - 4] ^= 1;
        refuse(zip, LINUX, &digest(CK), "data descriptor disagrees");
    }
    let mut zip64 = ZipWriter::new(Cursor::new(Vec::new()));
    zip64
        .start_file("ck", SimpleFileOptions::default().large_file(true))
        .unwrap();
    zip64.write_all(CK).unwrap();
    let zip64 = zip64.finish().unwrap().into_inner();
    assert_eq!(zip::ZipArchive::new(Cursor::new(&zip64)).unwrap().len(), 1);
    refuse(zip64, LINUX, &digest(CK), "size is missing or out of range");
}

#[test]
fn refuses_shadow_local_records_and_incomplete_deflate_streams() {
    let base = deflated();
    accept(base.clone(), LINUX, "ck");
    let central_at = central(&base);
    let second_local = archive("ck", CompressionMethod::Stored, |_| {});
    let orphan = &second_local[..central(&second_local)];
    let mut shadow = base.clone();
    shadow.splice(central_at..central_at, orphan.iter().copied());
    let footer = end(&shadow);
    let next_central_at = central_at + orphan.len();
    put32(&mut shadow, footer + 16, next_central_at as u32);
    refuse(
        shadow.clone(),
        LINUX,
        &digest(CK),
        "unexpected data between",
    );

    // Hide the orphan inside the claimed compressed range. Only the exact
    // decompressor input count, not the output digest or CRC, exposes it.
    let compressed = (next_central_at - 32) as u32;
    put32(&mut shadow, 18, compressed);
    put32(&mut shadow, next_central_at + 20, compressed);
    refuse(
        shadow,
        LINUX,
        &digest(CK),
        "does not consume its declared ZIP size",
    );

    let mut truncated = base;
    truncated.remove(central_at - 1);
    let central_at = central_at - 1;
    let footer = end(&truncated);
    put32(&mut truncated, footer + 16, central_at as u32);
    put32(&mut truncated, 18, (central_at - 32) as u32);
    put32(&mut truncated, central_at + 20, (central_at - 32) as u32);
    refuse(truncated, LINUX, &digest(CK), "no complete end of stream");
}

fn large_deflated(expanded: u64) -> (Vec<u8>, String) {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file("ck", options).unwrap();
    let mut remaining = expanded;
    let chunk = [0; 32 * 1024];
    let mut hash = Sha256::new();
    while remaining != 0 {
        let chunk = &chunk[..remaining.min(chunk.len() as u64) as usize];
        zip.write_all(chunk).unwrap();
        hash.update(chunk);
        remaining -= chunk.len() as u64;
    }
    (
        zip.finish().unwrap().into_inner(),
        format!("{:x}", hash.finalize()),
    )
}

#[test]
fn expands_exactly_256_mib_but_refuses_one_byte_more_even_with_a_smaller_declared_size() {
    let parent = ScratchDir::new("bootstrap-content-limit");
    let (at_limit, hash) = large_deflated(MAX_BOOTSTRAP_EXECUTABLE_BYTES);
    let prepared = prepare_signed(&parent, at_limit, &hash, LINUX).unwrap();
    assert_eq!(fs::metadata(prepared.path()).unwrap().len(), 268435456);
    prepared.close().unwrap();

    let (mut over, hash) = large_deflated(MAX_BOOTSTRAP_EXECUTABLE_BYTES + 1);
    refuse(
        over.clone(),
        LINUX,
        &hash,
        "size is missing or out of range",
    );
    let central_at = central(&over);
    put32(&mut over, 22, 1);
    put32(&mut over, central_at + 24, 1);
    refuse(over, LINUX, &hash, "exceeds 256 MiB");
}
