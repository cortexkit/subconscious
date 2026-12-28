#![allow(unsafe_code)]

use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY},
};

pub(super) fn current() -> io::Result<Option<String>> {
    let key: Vec<u16> = "SOFTWARE\\Microsoft\\Cryptography\0"
        .encode_utf16()
        .collect();
    let name: Vec<u16> = "MachineGuid\0".encode_utf16().collect();
    let mut buffer = [0_u16; 64];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: both names are NUL-terminated. The writable buffer has at least
    // the recorded byte length; the optional type pointer is not needed.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    match status {
        ERROR_FILE_NOT_FOUND => return Ok(None),
        ERROR_SUCCESS => {}
        error => return Err(io::Error::from_raw_os_error(error as i32)),
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid MachineGuid encoding");
    let units = buffer.get(..size as usize / 2).ok_or_else(invalid)?;
    let units = units.strip_suffix(&[0]).ok_or_else(invalid)?;
    if !size.is_multiple_of(2) || units.contains(&0) {
        return Err(invalid());
    }
    String::from_utf16(units)
        .map(|id| (!id.is_empty()).then_some(id))
        .map_err(|_| invalid())
}
