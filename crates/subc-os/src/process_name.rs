//! The name that `ps` and `top` show for a module on Linux.
//!
//! The CortexKit service starts a module through the open file it has checked,
//! so that nobody can put another program in its place in between. Linux names
//! a process after the last part of the path it was started by, and that path
//! ends in the file's number: every module would be called `20` or `77`.

#[cfg(target_os = "linux")]
use std::{ffi::OsString, os::unix::ffi::OsStrExt, path::Path};

/// Linux keeps 15 bytes of a process name.
#[cfg(target_os = "linux")]
const LONGEST: usize = 15;

/// The name to set, if the current one is only a number.
#[cfg(target_os = "linux")]
fn better(current: &[u8], program: Option<OsString>) -> Option<Vec<u8>> {
    let current = current.trim_ascii_end();
    if current.is_empty() || !current.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let program = program?;
    let mut name = Path::new(&program).file_name()?.as_bytes().to_vec();
    name.truncate(LONGEST);
    Some(name)
}

/// Give this process the name of its program, if the service's way of starting
/// it left a number there. It names the process as a whole, from whichever thread
/// it is called. A program that closed its `/proc` files to its own account, as
/// the Credential Vault does, keeps the number.
///
/// [`take_registration_channel`](crate::registration_channel::take_registration_channel)
/// calls it. A module that signs in without that channel calls it at its start.
/// It does nothing on macOS and Windows, which name a process after its file.
pub fn restore() {
    #[cfg(target_os = "linux")]
    {
        const NAME: &str = "/proc/self/comm";
        if let Some(name) = std::fs::read(NAME)
            .ok()
            .and_then(|current| better(&current, std::env::args_os().next()))
        {
            let _ = std::fs::write(NAME, name);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        fs::File,
        os::{fd::AsRawFd, unix::process::CommandExt},
        process::Command,
    };

    #[test]
    fn only_a_number_is_replaced_and_long_names_are_cut() {
        let program = |path: &str| Some(OsString::from(path));
        assert_eq!(
            better(b"20\n", program("/x/bin/ck-broca")).unwrap(),
            b"ck-broca"
        );
        assert_eq!(
            better(b"208\n", program("/x/bin/ck-mcp-stdio-adapter")).unwrap(),
            b"ck-mcp-stdio-ad"
        );
        assert_eq!(better(b"ck-broca\n", program("/x/bin/other")), None);
        assert_eq!(better(b"", program("/x/bin/other")), None);
        assert_eq!(better(b"20\n", None), None);
    }

    /// Runs in the child of the next test and does nothing in a normal run.
    #[test]
    fn child_prints_its_name() {
        let Some(way) = std::env::var_os("CK_TEST_PROCESS_NAME") else {
            return;
        };
        let before = std::fs::read_to_string("/proc/self/comm").unwrap();
        if way == "channel" {
            let _ = crate::registration_channel::take_registration_channel();
        } else {
            restore();
        }
        let after = std::fs::read_to_string("/proc/self/comm").unwrap();
        println!("name:{}>{}", before.trim(), after.trim());
    }

    #[test]
    fn a_program_started_through_an_open_file_gets_its_name_back() {
        name_comes_back("restore");
    }

    /// Modules that don't use the client library's `serve` only do this.
    #[test]
    fn taking_the_registration_channel_gives_the_name_back() {
        name_comes_back("channel");
    }

    #[track_caller]
    fn name_comes_back(way: &str) {
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        // The child opens the file through the parent's list, because this
        // descriptor closes when the child starts.
        let path = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
        let output = Command::new(path)
            .arg0("/somewhere/bin/ck-module")
            .args([
                "--exact",
                "process_name::tests::child_prints_its_name",
                "--nocapture",
            ])
            .env("CK_TEST_PROCESS_NAME", way)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let expected = format!("name:{}>ck-module", file.as_raw_fd());
        assert!(text.contains(&expected), "{text}");
    }
}
