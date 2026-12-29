use std::io::{self, IsTerminal, Write};

use subc_core::setup::{presentation::rough_size, update_run::UpdateRun, UpgradeBackupPlan};

use super::CkError;

pub(super) fn require_backup_consent(
    flag: Option<bool>,
    open: usize,
    reason: &str,
) -> Result<(), CkError> {
    if flag == Some(true) {
        return Err(CkError::rejected(format!(
            "A backup could not be taken: {reason}."
        )));
    }
    if flag.is_none() && open != 0 {
        return Err(CkError::rejected(format!(
            "A backup could not be taken: {reason}. To upgrade without one, run `ck upgrade --no-backup`; the backups of earlier updates are then deleted."
        )));
    }
    Ok(())
}

pub(super) fn question(bytes: u64, fits: bool, open: usize) -> String {
    let size = rough_size(bytes);
    let close = if open == 0 {
        ""
    } else {
        " Without a new backup, the backups of earlier updates are deleted."
    };
    if fits {
        format!("Back up before upgrading? It takes about {size}.{close} [Y/n]")
    } else {
        format!("The backup doesn't fit ({size} needed, plus 1 GB to leave free).{close} Upgrade without a backup or stop? [y/N]")
    }
}

pub(super) fn choose(
    plan: &UpgradeBackupPlan,
    flag: Option<bool>,
    open: usize,
    run: Option<&UpdateRun>,
) -> Result<bool, CkError> {
    let fits = plan.fits();
    let terminal = io::stdin().is_terminal() && io::stderr().is_terminal();
    let bytes = if fits {
        plan.bytes
    } else {
        plan.needed_bytes()
    };
    decide(bytes, fits, open, flag, terminal, |fits| {
        eprint!("{} ", question(bytes, fits, open));
        io::stderr()
            .flush()
            .map_err(|error| CkError::Message(error.to_string()))?;
        if let Some(run) = run {
            let (send, receive) = std::sync::mpsc::channel();
            // A terminal read waits for a complete line and can't be interrupted
            // portably. When stopped, it exits with the terminal command.
            std::thread::spawn(move || {
                let _ = send.send(answer());
            });
            loop {
                run.check_stop().map_err(CkError::rejected)?;
                match receive.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(answer) => return answer,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(CkError::Message("could not read the backup answer".into()));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
        }
        answer()
    })
}

fn answer() -> Result<String, CkError> {
    let mut answer = String::new();
    let len = io::stdin()
        .read_line(&mut answer)
        .map_err(|error| CkError::Message(error.to_string()))?;
    if len == 0 {
        return Err(CkError::rejected(
            "Upgrade stopped before any change.".into(),
        ));
    }
    Ok(answer)
}

/// Why nothing was changed, for somebody who may read it in a mail from cron. The
/// advice names its price, as the question in a terminal does.
fn does_not_fit(bytes: u64, open: usize) -> String {
    let earlier = if open == 0 {
        ""
    } else {
        " The backups of earlier updates are then deleted, too."
    };
    format!(
        "The backup doesn't fit: it needs {}, and 1 GB has to stay free. Nothing was changed. Free some space, then try again. You can also run `ck upgrade --no-backup`, but if the update damages your data, nothing can bring it back then.{earlier}",
        rough_size(bytes)
    )
}

fn decide(
    bytes: u64,
    fits: bool,
    open: usize,
    flag: Option<bool>,
    terminal: bool,
    ask: impl FnOnce(bool) -> Result<String, CkError>,
) -> Result<bool, CkError> {
    match (fits, flag, terminal) {
        (_, Some(false), _) => Ok(false),
        (true, Some(true), _) | (true, None, false) => Ok(true),
        (false, Some(true), _) | (false, None, false) => {
            Err(CkError::rejected(does_not_fit(bytes, open)))
        }
        (fits, None, true) => {
            let answer = ask(fits)?;
            let answer = answer.trim().to_ascii_lowercase();
            match (fits, answer.as_str()) {
                (true, "" | "y" | "yes") => Ok(true),
                (true, "n" | "no") | (false, "y" | "yes") => Ok(false),
                _ => Err(CkError::rejected(
                    "Upgrade stopped before any change.".into(),
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_backup_protection_error_does_not_override_consent() {
        let reason = "the daemon timed out";
        assert!(require_backup_consent(Some(true), 0, reason).is_err());
        let refused = require_backup_consent(None, 1, reason)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("To upgrade without one, run `ck upgrade --no-backup`; the backups of earlier updates are then deleted."),
            "{refused}"
        );
        assert!(!refused.contains("undo"), "{refused}");
        assert!(require_backup_consent(Some(false), 1, reason).is_ok());
        assert!(require_backup_consent(None, 0, reason).is_ok());
    }

    #[test]
    fn upgrade_backup_grammar_rejects_conflicting_and_misplaced_flags() {
        use super::super::{parse, Command, Undo};
        use std::ffi::OsString;
        let parse_flags = |flags: &[&str]| {
            parse(
                &flags
                    .iter()
                    .copied()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        for flags in [
            &["--backup", "--no-backup"][..],
            &["--check", "--dry-run"],
            &["--undo", "--check"],
            &["--undo", "--dry-run"],
            &["--undo", "--backup"],
            &["--undo", "--no-backup"],
            &["--undo", "--list", "--forget"],
            &["--list"],
            &["--forget"],
            &["--backup", "--backup"],
            &["--json"],
        ] {
            assert!(
                matches!(parse_flags(flags), Err(CkError::Usage(_))),
                "{flags:?}"
            );
        }
        assert!(matches!(
            parse_flags(&["--check", "--backup"]),
            Ok(Command::Upgrade {
                check: true,
                backup: Some(true),
                ..
            })
        ));
        assert!(matches!(
            parse_flags(&["--undo", "--list"]),
            Ok(Command::Upgrade {
                undo: Some(Undo::List),
                ..
            })
        ));
    }

    #[test]
    fn upgrade_backup_flag_and_terminal_answers() {
        for terminal in [false, true] {
            let unexpected = |_| panic!("a flag must not prompt");
            assert!(decide(83, true, 0, Some(true), terminal, unexpected).unwrap());
            assert!(!decide(83, false, 0, Some(false), terminal, unexpected).unwrap());
            assert!(decide(83, false, 0, Some(true), terminal, unexpected)
                .unwrap_err()
                .to_string()
                .contains("it needs 1 MB, and 1 GB has to stay free"));
        }
        assert!(decide(83, true, 0, None, false, |_| panic!(
            "a pipe must not prompt"
        ))
        .unwrap());
        assert!(decide(83, false, 0, None, false, |_| panic!(
            "a pipe must not prompt"
        ))
        .is_err());
        assert!(decide(83, true, 0, None, true, |_| Ok("\n".into())).unwrap());
        assert!(!decide(83, true, 0, None, true, |_| Ok("no\n".into())).unwrap());
        assert!(!decide(83, false, 0, None, true, |_| Ok("yes\n".into())).unwrap());
        assert!(decide(83, false, 0, None, true, |_| Ok("\n".into())).is_err());
    }

    /// The line that somebody without a terminal gets, for example from cron.
    #[test]
    fn the_advice_to_upgrade_without_a_backup_names_what_it_costs() {
        let advice = |open| {
            let asked = |_| panic!("a pipe must not prompt");
            decide(3_400_000_000, false, open, None, false, asked)
                .unwrap_err()
                .to_string()
        };
        let one = advice(0);
        assert!(one.contains("it needs 3.4 GB"), "{one}");
        assert!(one.contains("`ck upgrade --no-backup`, but if the update damages your data, nothing can bring it back then."), "{one}");
        assert!(!one.contains("earlier updates"), "{one}");
        assert!(advice(1).ends_with("The backups of earlier updates are then deleted, too."));
    }

    #[test]
    fn upgrade_backup_questions_name_the_choices_and_cascade() {
        assert_eq!(
            question(83, true, 0),
            "Back up before upgrading? It takes about 1 MB. [Y/n]"
        );
        assert_eq!(question(83, true, 1), "Back up before upgrading? It takes about 1 MB. Without a new backup, the backups of earlier updates are deleted. [Y/n]");
        assert_eq!(question(83, false, 0), "The backup doesn't fit (1 MB needed, plus 1 GB to leave free). Upgrade without a backup or stop? [y/N]");
        assert_eq!(question(83, false, 2), "The backup doesn't fit (1 MB needed, plus 1 GB to leave free). Without a new backup, the backups of earlier updates are deleted. Upgrade without a backup or stop? [y/N]");
    }
}
