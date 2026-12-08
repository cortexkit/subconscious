use std::io;
use subc_core::setup;

use super::super::{CkError, CKNI_SETUP_WOULD_ASK};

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
