//! A native exec target used only by the daemon upgrade integration tests.

use std::{ffi::OsString, os::unix::fs::FileTypeExt};

pub(crate) fn run(args: &[OsString]) -> bool {
    if args == ["--build-info"] && std::env::var_os("SUBC_TEST_UPGRADE_FORMAT_3").is_some() {
        // Keep the real daemon identity, but negotiate as if the replacement
        // only knew the pre-evidence schema. Still run real resume on exec.
        let mut info = super::build_info();
        info["handover_versions"] = serde_json::json!([2, 3]);
        println!("{info}");
        return true;
    }
    let Some(marker) = std::env::var_os("SUBC_TEST_UPGRADE_TARGET_MARKER") else {
        return false;
    };
    if args == ["--build-info"] {
        println!(
            "{}",
            serde_json::json!({
                "core_version":"1.2.3",
                "build_git_sha":null,
                "handover_versions":subc_daemon::bootstrap::HANDOVER_VERSIONS,
            })
        );
        return true;
    }
    let [handover_flag, path, key_flag, fd] = args else {
        return false;
    };
    if handover_flag != "--resume-handover" || key_flag != "--handover-key-fd" {
        return false;
    }
    let fd = fd
        .to_str()
        .and_then(|fd| fd.parse::<u32>().ok())
        .expect("numeric handover descriptor");
    assert!(std::fs::metadata(path).unwrap().len() > 0);
    assert!(std::fs::metadata(format!("/dev/fd/{fd}"))
        .unwrap()
        .file_type()
        .is_fifo());
    std::fs::write(marker, std::process::id().to_string()).unwrap();
    true
}
