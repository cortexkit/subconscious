//! Which graphical sessions an account has on this computer right now.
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

/// Whether X11 display `number` belongs to a session of the account. False without
/// systemd-logind, for a session that is ending, and for a session whose display
/// logind doesn't know, as one that was started from a text console.
pub fn has_x11_display(uid: u32, number: u32) -> bool {
    has_x11_display_in(Path::new("/run/systemd"), uid, number)
}

fn has_x11_display_in(run: &Path, uid: u32, number: u32) -> bool {
    let user = std::fs::read_to_string(run.join("users").join(uid.to_string()));
    let Ok(user) = user else {
        return false;
    };
    let sessions = value(&user, "SESSIONS").unwrap_or_default();
    sessions
        .split_whitespace()
        // The name becomes part of a path.
        .filter(|id| id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .filter_map(|id| std::fs::read_to_string(run.join("sessions").join(id)).ok())
        .any(|session| {
            value(&session, "STATE") != Some("closing")
                && value(&session, "DISPLAY")
                    .and_then(|display| display.strip_prefix(':'))
                    .and_then(|display| display.split('.').next()?.parse().ok())
                    == Some(number)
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

    #[test]
    fn a_display_belongs_to_the_account_whose_session_names_it() {
        let run = cortexkit_test_support::ScratchDir::new("logind-display");
        std::fs::create_dir_all(run.join("users")).unwrap();
        std::fs::create_dir_all(run.join("sessions")).unwrap();
        std::fs::write(run.join("users/1000"), "NAME=ada\nSESSIONS=4 c2\n").unwrap();
        std::fs::write(run.join("users/1001"), "NAME=bob\nSESSIONS=7\n").unwrap();
        std::fs::write(run.join("sessions/4"), "TYPE=tty\nSTATE=online\n").unwrap();
        std::fs::write(run.join("sessions/7"), "DISPLAY=:0\nSTATE=active\n").unwrap();
        let session = |text: &str| std::fs::write(run.join("sessions/c2"), text).unwrap();
        let has = |number| has_x11_display_in(&run, 1000, number);

        session("TYPE=x11\nDISPLAY=:1\nSTATE=active\n");
        assert!(has(1));
        assert!(!has(0), "that one is Bob's");
        assert!(has_x11_display_in(&run, 1001, 0));
        session("DISPLAY=:12.0\nSTATE=online\n");
        assert!(has(12) && !has(1));
        session("DISPLAY=:1\nSTATE=closing\n");
        assert!(!has(1));
        session("TYPE=x11\nSTATE=active\n");
        assert!(!has(0) && !has(1));
        assert!(!has_x11_display_in(&run, 1002, 0));
    }
}
