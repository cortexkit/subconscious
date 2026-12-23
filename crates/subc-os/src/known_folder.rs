//! Folders that Windows names for this account, without environment input.

use std::{ffi::OsString, io, os::windows::ffi::OsStringExt as _, path::PathBuf};

use windows_sys::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath},
};

/// The account's roaming application data folder.
#[allow(unsafe_code)]
pub fn roaming_app_data() -> io::Result<PathBuf> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: the folder id is a constant and `raw` is writable. The result is a
    // terminated string that this function copies and then frees, as the call
    // asks for in every case.
    unsafe {
        let status =
            SHGetKnownFolderPath(&FOLDERID_RoamingAppData, 0, std::ptr::null_mut(), &mut raw);
        let path = if status == 0 && !raw.is_null() {
            let length = (0..).take_while(|&index| *raw.add(index) != 0).count();
            let units = std::slice::from_raw_parts(raw, length);
            Ok(PathBuf::from(OsString::from_wide(units)))
        } else {
            Err(io::Error::other(format!(
                "Windows did not name the roaming application data folder ({status:#x})"
            )))
        };
        CoTaskMemFree(raw.cast());
        path
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_roaming_folder_is_a_folder_of_this_account() {
        let folder = super::roaming_app_data().unwrap();
        assert!(folder.is_absolute() && folder.is_dir(), "{folder:?}");
    }
}
