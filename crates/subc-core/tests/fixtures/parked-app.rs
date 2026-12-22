#![forbid(unsafe_code)]

//! Stands in for the main program of an installed app: it stays running for a
//! while and, where a test asked for it, counts its starts in the home folder.

use std::{env, fs, io::Write as _, path::PathBuf, thread, time::Duration};

fn main() {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    // Only a test's own home folder has this file.
    if let Some(mut count) = home.and_then(|home| {
        fs::OpenOptions::new()
            .append(true)
            .open(home.join("count-app-starts"))
            .ok()
    }) {
        writeln!(count, "started").unwrap();
    }
    thread::sleep(Duration::from_secs(60));
}
