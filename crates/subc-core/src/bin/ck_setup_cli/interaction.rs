use std::io;
use subc_core::setup;

use super::super::{CkError, CKNI_SETUP_WOULD_ASK};

pub(super) const CKNI_CHOOSE: &str =
    "ckni can't choose modules; run ck setup --choose in a terminal";

pub(super) fn check_choice_terminal(
    ckni: bool,
    stdin_terminal: bool,
    stdout_terminal: bool,
) -> Result<(), CkError> {
    if ckni {
        Err(CkError::Usage(CKNI_CHOOSE.into()))
    } else if !(stdin_terminal && stdout_terminal) {
        Err(CkError::Usage(
            "ck setup --choose needs stdin and stdout to be terminals; use --stream for JSON lines"
                .into(),
        ))
    } else {
        Ok(())
    }
}

pub(in super::super) fn confirm_setup_if_interactive(
    request: &setup::SetupRequest,
    stdin_terminal: bool,
    stdout_terminal: bool,
    confirm: impl FnOnce() -> Result<bool, CkError>,
) -> Result<bool, CkError> {
    if setup_would_ask(request, stdin_terminal, stdout_terminal) {
        confirm()
    } else {
        Ok(true)
    }
}

/// Setup asks only when both ends are terminals and `--yes` wasn't given.
pub(in super::super) fn setup_would_ask(
    request: &setup::SetupRequest,
    stdin_terminal: bool,
    stdout_terminal: bool,
) -> bool {
    !request.yes && stdin_terminal && stdout_terminal
}

/// The noninteractive `ckni` command directs the caller to pass `--yes`.
pub(in super::super) fn ckni_refuses_to_ask(
    ckni: bool,
    request: &setup::SetupRequest,
    stdin_terminal: bool,
    stdout_terminal: bool,
) -> Result<(), CkError> {
    if ckni && setup_would_ask(request, stdin_terminal, stdout_terminal) {
        return Err(CkError::Usage(CKNI_SETUP_WOULD_ASK.to_string()));
    }
    Ok(())
}

pub(in super::super) fn confirm_setup(
    input: &mut impl io::BufRead,
    output: &mut impl io::Write,
) -> io::Result<bool> {
    write!(output, "Continue? [y/N] ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_choose_requires_two_terminals_and_ckni_never_asks() {
        for (stdin, stdout) in [(true, false), (false, true), (false, false), (true, true)] {
            assert_eq!(
                check_choice_terminal(false, stdin, stdout).is_ok(),
                stdin && stdout
            );
            assert!(matches!(check_choice_terminal(true, stdin, stdout),
                Err(CkError::Usage(message)) if message ==
                    "ckni can't choose modules; run ck setup --choose in a terminal"));
        }
    }
}
