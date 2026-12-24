//! Whether this computer could ask a person now. Nobody is asked for it.

/// What stands between this account and a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// Nothing that can be seen without asking. macOS and Windows bring their own
    /// prompt, so it is always this there.
    Ready,
    RuleMissing,
    /// The rule works only at the computer's own screen, and this account has no
    /// graphical session.
    RuleOutdated,
    /// The account's name, as the system writes it.
    PasswordMissing {
        account: String,
    },
    NoPolkit,
    RootUser,
}

/// The facts that decide it on Linux.
#[cfg(any(target_os = "linux", test))]
struct Facts<'a> {
    root: bool,
    polkit: bool,
    rule: crate::polkit::RuleState,
    graphical: bool,
    password: &'a Password,
}

/// What the system tells an account about its own password, without rights.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Password {
    Present,
    /// Nobody can log in with one: there is none, or it is locked.
    Missing {
        account: String,
    },
    Unknown,
}

#[cfg(any(target_os = "linux", test))]
fn decide(facts: &Facts<'_>) -> Readiness {
    use crate::polkit::RuleState;
    if facts.root {
        return Readiness::RootUser;
    }
    if !facts.polkit {
        return Readiness::NoPolkit;
    }
    // Before the rule: without a password, installing the rule changes nothing.
    if let Password::Missing { account } = facts.password {
        return Readiness::PasswordMissing {
            account: account.clone(),
        };
    }
    match facts.rule {
        RuleState::Missing => Readiness::RuleMissing,
        RuleState::Outdated if !facts.graphical => Readiness::RuleOutdated,
        RuleState::Outdated | RuleState::Current => Readiness::Ready,
    }
}

/// What `passwd -S` says: `ada L 2026-01-31 0 99999 7 -1`. `L` or `LK` is a locked
/// password, `NP` none, and `P` or `PS` one that works.
#[cfg(any(target_os = "linux", test))]
fn password_in_status(status: &str) -> Password {
    let mut words = status.lines().next().unwrap_or("").split_whitespace();
    match (words.next(), words.next()) {
        (Some(_), Some("P" | "PS")) => Password::Present,
        (Some(account), Some("L" | "LK" | "NP")) => without_password(account),
        _ => Password::Unknown,
    }
}

/// The name becomes part of a command that the person types.
#[cfg(any(target_os = "linux", test))]
fn without_password(account: &str) -> Password {
    let plain = account
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '$' | '\\'))
        && !account.starts_with('-')
        && !account.is_empty();
    if plain {
        Password::Missing {
            account: account.to_owned(),
        }
    } else {
        Password::Unknown
    }
}

/// `passwd -S` first. Red Hat's and Fedora's answers an ordinary account "Only
/// root can do that.", even about itself. There, the accounts service of the
/// desktop tells it: the login screen reads the same from it. If neither knows,
/// polkit asks and then refuses.
#[cfg(target_os = "linux")]
fn own_password(uid: u32) -> Password {
    match own_password_status().map_or(Password::Unknown, |status| password_in_status(&status)) {
        Password::Unknown => match crate::linux::account_on_the_bus(uid) {
            Some(account) if account.has_password => Password::Present,
            Some(account) => without_password(&account.name),
            None => Password::Unknown,
        },
        known => known,
    }
}

/// Whether nothing on this computer tells this account if it has a password.
/// Setup then says what an account without one has to do. This can take up to
/// three seconds.
pub fn password_is_unknown() -> bool {
    #[cfg(target_os = "linux")]
    return own_password(rustix::process::geteuid().as_raw()) == Password::Unknown;
    #[cfg(not(target_os = "linux"))]
    false
}

/// Read it now. `graphical` is whether the account has a graphical session here.
/// This can take up to three seconds, so it belongs on a blocking thread.
pub fn readiness(graphical: bool) -> Readiness {
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::geteuid().as_raw();
        let password = own_password(uid);
        decide(&Facts {
            root: uid == 0,
            polkit: crate::linux::polkit_available(),
            rule: crate::polkit::rule_state(uid),
            graphical,
            password: &password,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = graphical;
        Readiness::Ready
    }
}

/// What `passwd -S` prints about this account, if it does.
#[cfg(target_os = "linux")]
fn own_password_status() -> Option<String> {
    use std::{
        io::Read,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let mut child = Command::new("/usr/bin/passwd")
        .arg("-S")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;
    let mut line = String::new();
    // One short line, so the pipe can't have filled up before the end.
    child
        .stdout
        .take()?
        .take(4096)
        .read_to_string(&mut line)
        .ok()?;
    status.success().then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::RuleState;

    const HAS_ONE: Password = Password::Present;

    fn facts(rule: RuleState, graphical: bool, password: &Password) -> Facts<'_> {
        Facts {
            root: false,
            polkit: true,
            rule,
            graphical,
            password,
        }
    }

    #[test]
    fn a_rule_and_a_password_are_ready() {
        for password in [HAS_ONE, Password::Unknown] {
            assert_eq!(
                decide(&facts(RuleState::Current, false, &password)),
                Readiness::Ready
            );
        }
        assert_eq!(
            decide(&facts(RuleState::Missing, true, &HAS_ONE)),
            Readiness::RuleMissing
        );
    }

    #[test]
    fn an_old_rule_is_enough_only_with_a_graphical_session() {
        assert_eq!(
            decide(&facts(RuleState::Outdated, true, &HAS_ONE)),
            Readiness::Ready
        );
        assert_eq!(
            decide(&facts(RuleState::Outdated, false, &HAS_ONE)),
            Readiness::RuleOutdated
        );
    }

    #[test]
    fn root_and_a_missing_polkit_are_never_ready() {
        let mut root = facts(RuleState::Current, true, &HAS_ONE);
        root.root = true;
        assert_eq!(decide(&root), Readiness::RootUser);
        let mut bare = facts(RuleState::Current, true, &HAS_ONE);
        bare.polkit = false;
        assert_eq!(decide(&bare), Readiness::NoPolkit);
    }

    #[test]
    fn an_account_without_a_password_is_named() {
        let missing = without_password("ada");
        for rule in [RuleState::Missing, RuleState::Current] {
            assert_eq!(
                decide(&facts(rule, false, &missing)),
                Readiness::PasswordMissing {
                    account: "ada".into()
                }
            );
        }
        for (status, expected) in [
            ("ada L 2026-01-31 0 99999 7 -1\n", missing.clone()),
            ("ada NP 2026-01-31", missing.clone()),
            ("ada LK 2026-01-31 0 99999 7 -1 (Locked.)", missing.clone()),
            ("ada P 2026-01-31 0 99999 7 -1\n", Password::Present),
            ("ada PS 2026-01-31", Password::Present),
            // Unknown words, other lines and a name that isn't one: say nothing.
            ("ada X 2026-01-31", Password::Unknown),
            ("Only root can do that.", Password::Unknown),
            ("ada;reboot L 2026-01-31", Password::Unknown),
            ("-x L 2026-01-31", Password::Unknown),
            ("ada", Password::Unknown),
            ("", Password::Unknown),
        ] {
            assert_eq!(password_in_status(status), expected, "{status}");
        }
        assert_eq!(without_password(""), Password::Unknown);
    }
}
