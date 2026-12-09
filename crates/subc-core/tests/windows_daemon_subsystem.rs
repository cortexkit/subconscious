#![forbid(unsafe_code)]
#![cfg(windows)]

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    process::Command,
};

const DAEMON: &str = env!("CARGO_BIN_EXE_ck-subc");

#[test]
fn windows_daemon_uses_the_gui_subsystem() {
    let mut image = File::open(DAEMON).expect("open the built ck-subc.exe");
    let mut dos = [0; 64];
    image.read_exact(&mut dos).unwrap();
    assert_eq!(&dos[..2], b"MZ");
    let pe_offset = u32::from_le_bytes(dos[0x3c..].try_into().unwrap());
    image.seek(SeekFrom::Start(u64::from(pe_offset))).unwrap();

    // The PE signature and COFF header take 24 bytes. Subsystem is at
    // offset 68 in the optional header for both PE32 and PE32+.
    const SUBSYSTEM_OFFSET: usize = 24 + 68;
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    let mut pe = [0; SUBSYSTEM_OFFSET + 2];
    image.read_exact(&mut pe).unwrap();
    assert_eq!(&pe[..4], b"PE\0\0");
    let subsystem = u16::from_le_bytes(pe[SUBSYSTEM_OFFSET..].try_into().unwrap());
    assert_eq!(subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI);
}

#[test]
fn windows_daemon_offline_probes_write_to_pipes() {
    let probe = |flag| Command::new(DAEMON).arg(flag).output().unwrap();

    let version = probe("--version");
    assert!(version.status.success(), "{version:?}");
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        concat!("ck-subc ", env!("CARGO_PKG_VERSION"))
    );

    let build = probe("--build-info");
    assert!(build.status.success(), "{build:?}");
    let info: serde_json::Value = serde_json::from_slice(&build.stdout).unwrap();
    assert_eq!(info["core_version"], env!("CARGO_PKG_VERSION"));

    let help = probe("--help");
    assert!(help.status.success(), "{help:?}");
    assert!(String::from_utf8_lossy(&help.stdout).contains("--build-info"));

    let invalid = probe("--not-a-daemon-option");
    assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("--not-a-daemon-option"));
}
