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
    /// What `passwd -S` printed, if it worked.
    account: Option<&'a str>,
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
    if let Some(account) = facts.account.and_then(account_without_password) {
        return Readiness::PasswordMissing { account };
    }
    match facts.rule {
        RuleState::Missing => Readiness::RuleMissing,
        RuleState::Outdated if !facts.graphical => Readiness::RuleOutdated,
        RuleState::Outdated | RuleState::Current => Readiness::Ready,
    }
}

/// The account's name if `passwd -S` says that nobody can log in with a
/// password: `ada L 2026-01-31 0 99999 7 -1`. `L` or `LK` is a locked password
/// and `NP` none. Everything else, also a word nobody knows, leaves the answer to
/// polkit, which asks and then refuses.
#[cfg(any(target_os = "linux", test))]
fn account_without_password(status: &str) -> Option<String> {
    let mut words = status.lines().next()?.split_whitespace();
    let (account, state) = (words.next()?, words.next()?);
    // The name becomes part of a command that the person types.
    let plain = account
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '$' | '\\'))
        && !account.starts_with('-');
    (matches!(state, "L" | "LK" | "NP") && plain).then(|| account.to_owned())
}

/// Read it now. `graphical` is whether the account has a graphical session here.
/// This can take up to three seconds, so it belongs on a blocking thread.
pub fn readiness(graphical: bool) -> Readiness {
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::geteuid().as_raw();
        let account = own_password_status();
        decide(&Facts {
            root: uid == 0,
            polkit: crate::linux::polkit_available(),
            rule: crate::polkit::rule_state(uid),
            graphical,
            account: account.as_deref(),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = graphical;
        Readiness::Ready
    }
}

/// `passwd -S` may show an account its own state without any rights. Fedora
/// refuses even that; then nothing is known.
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

    const HAS_ONE: &str = "ada P 2026-01-31 0 99999 7 -1\n";
    const LOCKED: &str = "ada L 2026-01-31 0 99999 7 -1\n";

    fn facts(rule: RuleState, graphical: bool, account: Option<&str>) -> Facts<'_> {
        Facts {
            root: false,
            polkit: true,
            rule,
            graphical,
            account,
        }
    }

    #[test]
    fn a_rule_and_a_password_are_ready() {
        for account in [Some(HAS_ONE), None] {
            assert_eq!(
                decide(&facts(RuleState::Current, false, account)),
                Readiness::Ready
            );
        }
        assert_eq!(
            decide(&facts(RuleState::Missing, true, Some(HAS_ONE))),
            Readiness::RuleMissing
        );
    }

    #[test]
    fn an_old_rule_is_enough_only_with_a_graphical_session() {
        assert_eq!(
            decide(&facts(RuleState::Outdated, true, Some(HAS_ONE))),
            Readiness::Ready
        );
        assert_eq!(
            decide(&facts(RuleState::Outdated, false, Some(HAS_ONE))),
            Readiness::RuleOutdated
        );
    }

    #[test]
    fn root_and_a_missing_polkit_are_never_ready() {
        let mut root = facts(RuleState::Current, true, Some(HAS_ONE));
        root.root = true;
        assert_eq!(decide(&root), Readiness::RootUser);
        let mut bare = facts(RuleState::Current, true, Some(HAS_ONE));
        bare.polkit = false;
        assert_eq!(decide(&bare), Readiness::NoPolkit);
    }

    #[test]
    fn an_account_without_a_password_is_named() {
        for rule in [RuleState::Missing, RuleState::Current] {
            assert_eq!(
                decide(&facts(rule, false, Some(LOCKED))),
                Readiness::PasswordMissing {
                    account: "ada".into()
                }
            );
        }
        for (status, expected) in [
            ("ada NP 2026-01-31", Some("ada")),
            ("ada LK 2026-01-31 0 99999 7 -1 (Locked.)", Some("ada")),
            ("ada PS 2026-01-31", None),
            // Unknown words, other lines and a name that isn't one: say nothing.
            ("ada X 2026-01-31", None),
            ("Only root can do that.", None),
            ("ada;reboot L 2026-01-31", None),
            ("-x L 2026-01-31", None),
            ("ada", None),
            ("", None),
        ] {
            assert_eq!(
                account_without_password(status).as_deref(),
                expected,
                "{status}"
            );
        }
    }
}
