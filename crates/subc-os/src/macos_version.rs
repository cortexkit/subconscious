//! Which macOS this computer runs.

/// The version of the running macOS as the system writes it, such as `15.7.1`.
///
/// `None` on other systems, and when macOS doesn't say. A program that was
/// built for macOS 10.15 or older can be told `10.16` instead of the real
/// version.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn macos_version() -> Option<String> {
    let mut bytes = [0_u8; 64];
    let mut length = bytes.len();
    // SAFETY: the name is a NUL-terminated constant, the output points to the
    // initialized buffer whose length is supplied, and no new value is written.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    let value = bytes.get(..length)?;
    let value = value.strip_suffix(&[0]).unwrap_or(value);
    String::from_utf8(value.to_owned()).ok()
}

/// See the version for macOS.
#[cfg(not(target_os = "macos"))]
pub fn macos_version() -> Option<String> {
    None
}

#[cfg(test)]
#[test]
fn macos_version_is_the_one_the_system_reports() {
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .unwrap();
        let reported = String::from_utf8(output.stdout).unwrap();
        assert_eq!(macos_version().as_deref(), Some(reported.trim()));
    }
    #[cfg(not(target_os = "macos"))]
    assert_eq!(macos_version(), None);
}
