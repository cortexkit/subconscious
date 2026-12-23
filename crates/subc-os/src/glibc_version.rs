//! Which GNU C library this process runs with.

/// The version of the running GNU C library, such as `2.35`.
///
/// `None` in a program that was built for another C library, such as musl.
/// Such a program can't ask for the version, and it is used where there is no
/// glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn glibc_version() -> Option<String> {
    // SAFETY: gnu_get_libc_version takes nothing and returns a pointer to a
    // constant, NUL-terminated string inside the C library, which stays loaded
    // as long as the process runs.
    let version = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
    Some(version.to_string_lossy().into_owned())
}

/// See the version for glibc programs.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn glibc_version() -> Option<String> {
    None
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
#[test]
fn glibc_version_is_the_one_the_system_reports() {
    let output = std::process::Command::new("getconf")
        .arg("GNU_LIBC_VERSION")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("glibc {}", glibc_version().unwrap())
    );
}
