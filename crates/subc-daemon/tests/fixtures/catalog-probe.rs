//! Windows equivalent of the Unix FIFO lease: a helper holds a file without
//! sharing it, independently of the manifest program's stdout and lifetime.

#[cfg(windows)]
fn main() {
    use std::{
        os::windows::fs::OpenOptionsExt,
        path::PathBuf,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    let root = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("fixture data directory"));
    match std::env::args().nth(1).as_deref() {
        Some("--manifest") => {
            let mut command = Command::new(std::env::current_exe().unwrap());
            for name in ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"] {
                command.env(
                    name,
                    std::env::var_os(name).expect("isolated fixture directory"),
                );
            }
            #[allow(
                clippy::zombie_processes,
                reason = "the fixture exits before the daemon terminates the job containing its helper"
            )]
            let helper = command
                .arg("--helper")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            // Exiting the leader releases this handle, not the helper's lease.
            std::mem::forget(helper);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !root.join("armed").exists() {
                assert!(Instant::now() < deadline, "helper did not take its lease");
                std::thread::sleep(Duration::from_millis(10));
            }
            println!(
                "{}",
                serde_json::json!({
                    "module_id": "probe-job", "display_name": "Probe Job", "module_version": "0.1.0",
                    "protocol_ver": subc_protocol::PROTOCOL_VERSION, "provides": [],
                })
            );
        }
        Some("--helper") => {
            let _lease = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .share_mode(0)
                .open(root.join("helper-lease"))
                .unwrap();
            std::fs::write(root.join("armed"), []).unwrap();
            std::thread::sleep(Duration::from_secs(12));
        }
        _ => panic!("expected a fixture mode"),
    }
}

#[cfg(not(windows))]
fn main() {}
