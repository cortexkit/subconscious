//! Whether this program runs where a person sees windows.

use std::{ffi::c_void, io, mem::size_of};

use windows_sys::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
};

/// `WSF_VISIBLE`: the window station has a display.
const VISIBLE: u32 = 1;

/// Whether this program belongs to a session that shows windows. Services and
/// logins over SSH get a window station that no screen shows.
#[allow(unsafe_code)]
pub fn runs_on_visible_desktop() -> io::Result<bool> {
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: the handle belongs to this process and must not be closed. The
    // buffer is a live structure of the size that is passed.
    let known = unsafe {
        let station = GetProcessWindowStation();
        !station.is_null()
            && GetUserObjectInformationW(
                station.cast(),
                UOI_FLAGS,
                (&raw mut flags).cast::<c_void>(),
                size_of::<USEROBJECTFLAGS>() as u32,
                std::ptr::null_mut(),
            ) != 0
    };
    if known {
        Ok(flags.dwFlags & VISIBLE != 0)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_program_has_a_window_station_that_can_be_asked() {
        super::runs_on_visible_desktop().unwrap();
    }
}
