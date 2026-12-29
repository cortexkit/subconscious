//! Checked stdout for operator commands, including setup's library renderers.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

static CLOSED: AtomicBool = AtomicBool::new(false);

/// Whether nobody reads this command's output any more. Only a command that follows
/// something stops then. Every other one goes on to its end: `ck upgrade | head -5` must
/// not leave an update half done.
pub fn is_closed() -> bool {
    CLOSED.load(Ordering::Relaxed) || cortexkit_cli_output::is_closed()
}

/// A reader that closes early has all it wants, on every OS. That's no error.
pub fn stdout_result(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            CLOSED.store(true, Ordering::Relaxed);
            Ok(())
        }
        other => other,
    }
}

/// `print!` for `ck`, which Setup's screens can take over.
pub fn print(args: std::fmt::Arguments<'_>) {
    if crate::setup::presentation::is_listening() {
        let rendered = args.to_string();
        if !rendered.is_empty() {
            crate::setup::presentation::log(rendered);
        }
        return;
    }
    cortexkit_cli_output::out!("{args}");
}

macro_rules! checked_println {
    () => { $crate::cli_output::print(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::cli_output::print(format_args!("{}\n", format_args!($($arg)*))) };
}

pub(crate) use checked_println as println;
