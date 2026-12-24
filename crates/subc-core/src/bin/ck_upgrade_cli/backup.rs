use std::io::{self, IsTerminal, Write};

use subc_core::setup::{presentation::rough_size, UpgradeBackupPlan};

use super::CkError;

pub(super) const NO_BACKUP: &str = "No backup was taken, so this upgrade can't be undone.";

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
            "A backup could not be taken: {reason}. Run `ck upgrade --undo` to use the open backup, or `ck upgrade --no-backup` to upgrade without one."
        )));
    }
    Ok(())
}

pub(super) fn question(bytes: u64, fits: bool, open: usize) -> String {
    let size = rough_size(bytes);
    let close = if open == 0 {
        ""
    } else {
        " Without a backup, earlier updates can't be undone any more either."
    };
    if fits {
        format!("Back up before upgrading? It takes about {size}, and `ck upgrade --undo` works only with a backup.{close} [Y/n]")
    } else {
        format!("The backup doesn't fit ({size} needed, plus 1 GB to leave free).{close} Upgrade without a backup or stop? [y/N]")
    }
}

pub(super) fn choose(
    plan: &UpgradeBackupPlan,
    flag: Option<bool>,
    open: usize,
) -> Result<bool, CkError> {
    let fits = plan.fits();
    let terminal = io::stdin().is_terminal() && io::stderr().is_terminal();
    let bytes = if fits {
        plan.bytes
    } else {
        plan.needed_bytes()
    };
    decide(bytes, fits, flag, terminal, |fits| {
        eprint!("{} ", question(bytes, fits, open));
        io::stderr()
            .flush()
            .map_err(|error| CkError::Message(error.to_string()))?;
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
    })
}

fn decide(
    bytes: u64,
    fits: bool,
    flag: Option<bool>,
    terminal: bool,
    ask: impl FnOnce(bool) -> Result<String, CkError>,
) -> Result<bool, CkError> {
    match (fits, flag, terminal) {
        (_, Some(false), _) => Ok(false),
        (true, Some(true), _) | (true, None, false) => Ok(true),
        (false, Some(true), _) | (false, None, false) => Err(CkError::rejected(format!("The backup does not fit: it needs {bytes} bytes while leaving 1 GiB free. Run ck upgrade --no-backup to upgrade without a backup."))),
        (fits, None, true) => {
            let answer = ask(fits)?;
            let answer = answer.trim().to_ascii_lowercase();
            match (fits, answer.as_str()) {
                (true, "" | "y" | "yes") => Ok(true),
                (true, "n" | "no") | (false, "y" | "yes") => Ok(false),
                _ => Err(CkError::rejected("Upgrade stopped before any change.".into())),
            }
        }
    }
}

/// The way back from an update whose backup was finished at `finished`, or
/// `refusal`, the reason why there is none.
pub(super) fn undo_line(finished: u64, refusal: Option<String>) -> String {
    if let Some(refusal) = refusal {
        return refusal;
    }
    format!(
        "If something breaks, `ck upgrade --undo` puts the previous versions back at least until {}.",
        subc_core::setup::undo_deadline(finished)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_backup_protection_error_does_not_override_consent() {
        let reason = "the daemon timed out";
        assert!(require_backup_consent(Some(true), 0, reason).is_err());
        assert!(require_backup_consent(None, 1, reason).is_err());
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
            assert!(decide(83, true, Some(true), terminal, unexpected).unwrap());
            assert!(!decide(83, false, Some(false), terminal, unexpected).unwrap());
            assert!(decide(83, false, Some(true), terminal, unexpected)
                .unwrap_err()
                .to_string()
                .contains("83 bytes"));
        }
        assert!(decide(83, true, None, false, |_| panic!("a pipe must not prompt")).unwrap());
        assert!(decide(83, false, None, false, |_| panic!("a pipe must not prompt")).is_err());
        assert!(decide(83, true, None, true, |_| Ok("\n".into())).unwrap());
        assert!(!decide(83, true, None, true, |_| Ok("no\n".into())).unwrap());
        assert!(!decide(83, false, None, true, |_| Ok("yes\n".into())).unwrap());
        assert!(decide(83, false, None, true, |_| Ok("\n".into())).is_err());
    }

    #[test]
    fn upgrade_backup_questions_name_the_choices_and_cascade() {
        assert_eq!(question(83, true, 0), "Back up before upgrading? It takes about 1 MB, and `ck upgrade --undo` works only with a backup. [Y/n]");
        assert_eq!(question(83, true, 1), "Back up before upgrading? It takes about 1 MB, and `ck upgrade --undo` works only with a backup. Without a backup, earlier updates can't be undone any more either. [Y/n]");
        assert_eq!(question(83, false, 0), "The backup doesn't fit (1 MB needed, plus 1 GB to leave free). Upgrade without a backup or stop? [y/N]");
        assert_eq!(question(83, false, 2), "The backup doesn't fit (1 MB needed, plus 1 GB to leave free). Without a backup, earlier updates can't be undone any more either. Upgrade without a backup or stop? [y/N]");
    }

    #[test]
    fn upgrade_backup_final_lines_match_the_contract() {
        use chrono::{Local, TimeZone};

        let deadline = Local.with_ymd_and_hms(2024, 1, 2, 12, 34, 0).unwrap();
        let finished = u64::try_from(deadline.timestamp_millis()).unwrap() - 86_400_000;
        assert_eq!(undo_line(finished, None), "If something breaks, `ck upgrade --undo` puts the previous versions back at least until Tuesday 12:34.");
        assert_eq!(
            NO_BACKUP,
            "No backup was taken, so this upgrade can't be undone."
        );
    }
}
