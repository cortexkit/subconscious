//! Whether this is a Windows computer with an Arm processor.

/// Whether Windows runs on an Arm processor here, also when this program was
/// built for x64 and only runs emulated. Such a program and the shells it starts
/// see an x64 computer in their environment (`PROCESSOR_ARCHITECTURE`).
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn windows_on_arm() -> bool {
    use windows_sys::Win32::System::{
        SystemInformation::IMAGE_FILE_MACHINE_ARM64,
        Threading::{GetCurrentProcess, IsWow64Process2},
    };

    let (mut process, mut native) = (0, 0);
    // SAFETY: the pseudo handle of this process is always valid, and both
    // outputs point to initialized values that outlive the call.
    let answered = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
    answered != 0 && native == IMAGE_FILE_MACHINE_ARM64
}

/// See the version for Windows.
#[cfg(not(windows))]
pub fn windows_on_arm() -> bool {
    false
}

#[cfg(test)]
#[test]
fn windows_on_arm_is_what_the_system_was_installed_with() {
    #[cfg(windows)]
    {
        // The machine-wide value, which emulation doesn't change.
        let output = std::process::Command::new("reg")
            .args([
                "query",
                r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                "/v",
                "PROCESSOR_ARCHITECTURE",
            ])
            .output()
            .unwrap();
        let recorded = String::from_utf8_lossy(&output.stdout).contains("ARM64");
        assert_eq!(windows_on_arm(), recorded);
    }
    #[cfg(not(windows))]
    assert!(!windows_on_arm());
}
