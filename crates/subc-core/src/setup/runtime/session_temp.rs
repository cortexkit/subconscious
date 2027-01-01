//! Remote sessions of Windows Server.
//!
//! Windows Server gives every remote session a numbered folder of its own inside
//! the account's temporary folder, such as `Temp\2`, and names it in TMP and TEMP.
//! The service has its connection file in `Temp`. `ck` looks there, too, but a
//! program of another part that `ck` starts looks only in the folder of the
//! session. It then takes the service for stopped, and an update never ends.

#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

/// Use the account's own temporary folder in this process and in what it starts,
/// unless the service's file lies in the folder of this session.
///
/// Call it before the first thread starts: other threads may read the variables.
pub fn leave_session_temp() {
    #[cfg(windows)]
    {
        let candidates = subc_transport::connection_file::discovery_candidates(None, None);
        if let Some(folder) = shared(&std::env::temp_dir(), &candidates, Path::is_file) {
            for name in ["TMP", "TEMP"] {
                std::env::set_var(name, &folder);
            }
        }
    }
}

/// The folder above `temp`, if `temp` belongs to a session and the service isn't in it.
/// `candidates` are the places where a program looks for the service.
#[cfg(any(windows, test))]
fn shared(temp: &Path, candidates: &[PathBuf], is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    // The candidates name the folder above only for the folder of a session.
    let above = candidates
        .iter()
        .filter_map(|file| file.parent())
        .find(|folder| same(temp.parent(), folder))?;
    let here = |file: &&PathBuf| file.parent().is_some_and(|folder| same(Some(temp), folder));
    (!candidates.iter().filter(here).any(|file| is_file(file))).then(|| above.to_path_buf())
}

/// Whether both are one folder, whatever separator ends the first.
#[cfg(any(windows, test))]
fn same(one: Option<&Path>, other: &Path) -> bool {
    one.is_some_and(|one| one.components().eq(other.components()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "subc-fern.connection.json";

    #[test]
    fn a_remote_session_uses_the_temp_folder_of_the_account() {
        let account = Path::new("/home/fern/Temp");
        let session = account.join("2");
        let both = [session.join(FILE), account.join(FILE)];
        let found = |there: &[PathBuf], temp: &Path, candidates: &[PathBuf]| {
            shared(temp, candidates, |file| there.iter().any(|one| one == file))
        };
        // The service runs outside of the session, or not at all.
        assert_eq!(found(&both[1..], &session, &both).as_deref(), Some(account));
        assert_eq!(found(&[], &session, &both).as_deref(), Some(account));
        // `temp_dir` can end with a separator.
        assert_eq!(
            found(&[], Path::new("/home/fern/Temp/2/"), &both).as_deref(),
            Some(account)
        );
        // A service that was started in this session stays reachable.
        assert_eq!(found(&both[..1], &session, &both), None);
        // Outside of a remote session there is one temporary folder.
        assert_eq!(found(&[], account, &both[1..]), None);
    }
}
