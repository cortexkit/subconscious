#![forbid(unsafe_code)]

//! Stands in for the main program of an installed app: it stays running for a
//! while and, where a test asked for it, counts its starts in the home folder.
//! With `CK_TEST_HOLD_APP_LOCK` it holds the lock file that this names, as the
//! app does, and ends when its input ends.

use std::{
    env, fs,
    io::{Read as _, Write as _},
    path::PathBuf,
    thread,
    time::Duration,
};

fn main() {
    if let Some(path) = env::var_os("CK_TEST_HOLD_APP_LOCK") {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap();
        lock.try_lock().unwrap();
        println!("locked");
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
        return;
    }
    if env::args_os().nth(1).is_some_and(|arg| arg == "--park") {
        println!("parked");
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
        return;
    }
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
