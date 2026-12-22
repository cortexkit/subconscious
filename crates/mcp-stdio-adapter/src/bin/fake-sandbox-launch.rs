//! Stands in for the sandbox launcher in tests of how the adapter treats its
//! answers. It confines nothing.
//!
//! What it does comes from `FAKE_LAUNCH_MODE`, or from a file named like the
//! launcher with `.mode` added, or else it starts the program:
//! - `run`: read the profile and start the program.
//! - `answer:<text>`: read the profile, write `<text>` and a newline, exit 78.
//! - `silent:<code>`: exit with `<code>` and write nothing.
//! - `hang`: never answer.

#[cfg(unix)]
fn main() {
    use std::{
        fs::File,
        io::{Read, Write},
        os::{
            fd::{FromRawFd, RawFd},
            unix::process::CommandExt,
        },
    };

    let args: Vec<_> = std::env::args_os().collect();
    let descriptor = |position: usize, flag: &str| -> RawFd {
        assert_eq!(args[position], flag);
        args[position + 1].to_str().unwrap().parse().unwrap()
    };
    let (profile, failure) = (descriptor(1, "--profile-fd"), descriptor(3, "--failure-fd"));
    assert_eq!(args[5], "--");
    // SAFETY: the adapter passes both descriptors for this process to own, and
    // each is wrapped once.
    let (mut profile, mut failure) =
        unsafe { (File::from_raw_fd(profile), File::from_raw_fd(failure)) };

    if let Some(log) = std::env::var_os("FAKE_LAUNCH_LOG") {
        std::fs::write(log, std::process::id().to_string()).unwrap();
    }
    let beside = std::path::PathBuf::from(&args[0]).with_extension("mode");
    let mode = std::env::var("FAKE_LAUNCH_MODE")
        .or_else(|_| std::fs::read_to_string(beside))
        .unwrap_or_else(|_| "run".to_string());
    if mode == "hang" {
        loop {
            std::thread::park();
        }
    }
    if let Some(code) = mode.strip_prefix("silent:") {
        std::process::exit(code.trim().parse().unwrap());
    }
    let mut bytes = Vec::new();
    profile.read_to_end(&mut bytes).unwrap();
    if let Some(answer) = mode.strip_prefix("answer:") {
        failure.write_all(format!("{answer}\n").as_bytes()).unwrap();
        std::process::exit(78);
    }
    if let Some(copy) = std::env::var_os("FAKE_LAUNCH_PROFILE") {
        std::fs::write(copy, bytes).unwrap();
    }
    drop((profile, failure));
    let error = std::process::Command::new(&args[6]).args(&args[7..]).exec();
    panic!("cannot start the program: {error}");
}

#[cfg(not(unix))]
fn main() {
    std::process::exit(78);
}
