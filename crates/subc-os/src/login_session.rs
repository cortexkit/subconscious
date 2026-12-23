//! Whether an account has a graphical session on this computer right now.
//!
//! systemd-logind keeps one file per logged-in account and one per session.
//! These are the files that libsystemd reads for `sd_uid_get_display` and
//! `sd_session_get_type`, and with them polkit, when it looks for the session of
//! a program that belongs to none.

use std::path::Path;

/// Whether the account's display session is a graphical one. False without
/// systemd-logind, and whenever it can't be read.
pub fn has_graphical_session(uid: u32) -> bool {
    has_graphical_session_in(Path::new("/run/systemd"), uid)
}

fn has_graphical_session_in(run: &Path, uid: u32) -> bool {
    let user = std::fs::read_to_string(run.join("users").join(uid.to_string()));
    let Some(session) = user.ok().and_then(|user| {
        value(&user, "DISPLAY")
            // The name becomes part of a path.
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .map(str::to_owned)
    }) else {
        return false;
    };
    std::fs::read_to_string(run.join("sessions").join(session)).is_ok_and(|session| {
        matches!(value(&session, "TYPE"), Some("x11" | "wayland" | "mir"))
            && value(&session, "STATE") != Some("closing")
    })
}

fn value<'a>(file: &'a str, key: &str) -> Option<&'a str> {
    file.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        .map(|value| value.trim_matches('"'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_graphical_display_session_counts() {
        let run = cortexkit_test_support::ScratchDir::new("logind");
        std::fs::create_dir_all(run.join("users")).unwrap();
        std::fs::create_dir_all(run.join("sessions")).unwrap();
        let graphical = |user: Option<&str>, session: &str| {
            let file = run.join("users/1000");
            match user {
                Some(user) => std::fs::write(file, user).unwrap(),
                None => drop(std::fs::remove_file(file)),
            }
            std::fs::write(run.join("sessions/2"), session).unwrap();
            has_graphical_session_in(&run, 1000)
        };
        let user = Some("NAME=ada\nSTATE=active\nDISPLAY=2\nSESSIONS=2 5\n");
        assert!(graphical(user, "UID=1000\nTYPE=wayland\nSTATE=active\n"));
        assert!(graphical(user, "TYPE=x11\nSTATE=online\n"));
        // Over SSH, the display session is the login itself.
        assert!(!graphical(user, "TYPE=tty\nREMOTE=1\nSTATE=active\n"));
        assert!(!graphical(user, "TYPE=wayland\nSTATE=closing\n"));
        assert!(!graphical(
            Some("NAME=ada\nSTATE=lingering\n"),
            "TYPE=x11\n"
        ));
        assert!(!graphical(Some("DISPLAY=../sessions/2\n"), "TYPE=x11\n"));
        assert!(!graphical(Some("DISPLAY=7\n"), "TYPE=x11\n"));
        assert!(!graphical(None, "TYPE=x11\n"));
    }
}
