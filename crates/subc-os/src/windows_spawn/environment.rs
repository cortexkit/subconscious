use std::{
    cmp::Ordering,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::OsStrExt,
};

use windows_sys::Win32::Globalization::{
    CompareStringOrdinal, CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN,
};

struct Key(Vec<u16>);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        // Windows (and std's Windows Command) compare keys by case-insensitive
        // UTF-16 ordinal order, both for replacement and for block ordering.
        // SAFETY: Each length fits i32 and describes the corresponding buffer.
        match unsafe {
            CompareStringOrdinal(
                self.0.as_ptr(),
                self.0.len() as i32,
                other.0.as_ptr(),
                other.0.len() as i32,
                1,
            )
        } {
            CSTR_EQUAL => Ordering::Equal,
            CSTR_GREATER_THAN => Ordering::Greater,
            CSTR_LESS_THAN => Ordering::Less,
            _ => unreachable!("CompareStringOrdinal failed for valid UTF-16 buffers"),
        }
    }
}

/// A complete, case-insensitively sorted UTF-16 child environment block.
#[derive(Debug)]
pub struct Environment(pub(super) Vec<u16>);

impl Environment {
    /// Resolve inherited entries and then apply explicit changes. `None`
    /// removes the inherited entry; a present empty value is not a removal.
    pub fn from_entries<'a>(
        inherited: impl IntoIterator<Item = (OsString, OsString)>,
        changes: impl IntoIterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
    ) -> io::Result<Self> {
        fn key(name: &OsStr) -> io::Result<Key> {
            let name = wide_without_nul(name)?;
            // Windows keeps per-drive current directories in names like =C:.
            if name.is_empty() || name.len() > i32::MAX as usize || name[1..].contains(&EQUAL) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid environment name",
                ));
            }
            Ok(Key(name))
        }

        const EQUAL: u16 = b'=' as u16;
        let mut entries = BTreeMap::new();
        for (name, value) in inherited {
            entries.insert(key(&name)?, wide_without_nul(&value)?);
        }
        for (name, value) in changes {
            let name = key(name)?;
            match value {
                Some(value) => {
                    entries.insert(name, wide_without_nul(value)?);
                }
                None => {
                    entries.remove(&name);
                }
            }
        }
        let mut block = Vec::new();
        for (name, value) in entries {
            block.extend(name.0);
            block.push(EQUAL);
            block.extend(value);
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(Self(block))
    }
}

impl Environment {
    /// Names, with their effective spelling, in the encoded child block.
    pub fn names(&self) -> impl Iterator<Item = OsString> + '_ {
        use std::os::windows::ffi::OsStringExt as _;
        self.encoded_entries()
            .map(|(name, _)| OsString::from_wide(name))
    }

    /// The block's entries in order, for tests that check what a child gets.
    #[cfg(any(test, feature = "test-support"))]
    pub fn entries(&self) -> Vec<(OsString, OsString)> {
        use std::os::windows::ffi::OsStringExt as _;
        self.encoded_entries()
            .map(|(name, value)| (OsString::from_wide(name), OsString::from_wide(value)))
            .collect()
    }

    fn encoded_entries(&self) -> impl Iterator<Item = (&[u16], &[u16])> + '_ {
        self.0.split(|unit| *unit == 0).filter_map(|entry| {
            // Skip the first unit: names such as `=C:` start with '='.
            let split = entry
                .iter()
                .skip(1)
                .position(|unit| *unit == u16::from(b'='))?
                + 1;
            Some((&entry[..split], &entry[split + 1..]))
        })
    }
}

/// The Windows folder, as the system names it. `SystemRoot` in the environment
/// belongs to whoever started this program.
pub fn windows_folder() -> io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buffer = vec![0u16; 1024];
    // SAFETY: buffer is writable for its length in UTF-16 units.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if length == 0 || length as usize >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&buffer[..length as usize]).into())
}

/// The folder of Windows PowerShell, which is part of every Windows, below the
/// Windows folder.
pub fn powershell_folder(windows: &std::path::Path) -> std::path::PathBuf {
    windows
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
}

/// The Windows system locations a desktop app's environment names, read from
/// the system rather than inherited: `SystemRoot` and `windir` from
/// `GetSystemWindowsDirectoryW`, `SystemDrive` and `ComSpec` from it, and the
/// program-files, common-files and `ProgramData` folders from
/// `HKEY_LOCAL_MACHINE`. A per-user environment override (for example in
/// `HKCU\Environment`) changes none of them. Values that cannot be read are
/// left out.
pub fn system_locations() -> io::Result<Vec<(OsString, OsString)>> {
    let windows_path = windows_folder()?;
    let windows = windows_path.clone().into_os_string();
    let drive = match windows_path.components().next() {
        Some(std::path::Component::Prefix(prefix)) => prefix.as_os_str().to_owned(),
        _ => return Err(io::Error::other("the Windows folder has no drive")),
    };
    let mut locations = vec![
        ("SystemRoot".into(), windows.clone()),
        ("windir".into(), windows),
        ("SystemDrive".into(), drive.clone()),
        (
            "ComSpec".into(),
            windows_path
                .join("System32")
                .join("cmd.exe")
                .into_os_string(),
        ),
    ];
    const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion";
    for (name, value) in [
        ("ProgramFiles", "ProgramFilesDir"),
        ("ProgramFiles(x86)", "ProgramFilesDir (x86)"),
        ("ProgramW6432", "ProgramW6432Dir"),
        ("CommonProgramFiles", "CommonFilesDir"),
        ("CommonProgramFiles(x86)", "CommonFilesDir (x86)"),
        ("CommonProgramW6432", "CommonW6432Dir"),
    ] {
        if let Some(found) = machine_string(CURRENT_VERSION, value) {
            locations.push((name.into(), found));
        }
    }
    // Stored as `%SystemDrive%\ProgramData`; expand only that variable, from
    // the system drive above, never from the environment.
    if let Some(data) = machine_string(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList",
        "ProgramData",
    ) {
        let data = data.to_string_lossy();
        let expanded = match data.get(..13) {
            Some(head) if head.eq_ignore_ascii_case("%SystemDrive%") => {
                format!("{}{}", drive.to_string_lossy(), &data[13..])
            }
            _ => data.into_owned(),
        };
        if !expanded.contains('%') {
            locations.push(("ProgramData".into(), expanded.clone().into()));
            locations.push(("ALLUSERSPROFILE".into(), expanded.into()));
        }
    }
    Ok(locations)
}

/// A `REG_SZ` or unexpanded `REG_EXPAND_SZ` value under `HKEY_LOCAL_MACHINE`.
fn machine_string(key: &str, value: &str) -> Option<OsString> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    let key: Vec<u16> = OsStr::new(key).encode_wide().chain([0]).collect();
    let value: Vec<u16> = OsStr::new(value).encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 1024];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: key and value are NUL-terminated; buffer is writable for
    // `bytes` bytes, which the call updates to the bytes written.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let units = (bytes as usize / 2).min(buffer.len());
    let text = &buffer[..units];
    let end = text
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(text.len());
    (end > 0).then(|| OsString::from_wide(&text[..end]))
}

pub(super) fn wide_without_nul(value: &OsStr) -> io::Result<Vec<u16>> {
    let wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows string contains NUL",
        ));
    }
    Ok(wide)
}
