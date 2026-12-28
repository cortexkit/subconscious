//! Ends this process at a numbered point of a restore, so that a test can show
//! what is left when the power goes. Only programs built for tests have it.

use std::{
    fs,
    io::Write as _,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
};

/// Count one point. `<CK_TEST_RESTORE_CUTS>/<who>` has a number on each line: the
/// point at which one process ends. A process takes the first line away when it
/// passes its first point, so the next process gets the next line. `<who>-points`
/// says how many points this process has passed, and `fired` who was ended.
pub fn pass(who: &str) {
    static CUT: OnceLock<Option<(PathBuf, u64)>> = OnceLock::new();
    static PASSED: AtomicU64 = AtomicU64::new(0);
    let cut = CUT.get_or_init(|| {
        let folder = PathBuf::from(std::env::var_os("CK_TEST_RESTORE_CUTS")?);
        let cuts = fs::read_to_string(folder.join(who)).unwrap_or_default();
        let (first, rest) = cuts.split_once('\n').unwrap_or_default();
        if !cuts.is_empty() {
            fs::write(folder.join(who), rest).ok()?;
        }
        Some((folder, first.parse().unwrap_or(0)))
    });
    let Some((folder, at)) = cut else {
        return;
    };
    let passed = PASSED.fetch_add(1, Ordering::SeqCst) + 1;
    // Renamed into place, so that the test never reads half a number.
    let making = folder.join(format!("{who}-{}", std::process::id()));
    let _ = fs::write(&making, passed.to_string());
    let _ = fs::rename(making, folder.join(format!("{who}-points")));
    if passed == *at {
        let fired = folder.join("fired");
        let fired = fs::OpenOptions::new().create(true).append(true).open(fired);
        let _ = fired.and_then(|mut file| file.write_all(format!("{who}\n").as_bytes()));
        // No destructor runs, as when the process is killed.
        std::process::exit(9);
    }
}
