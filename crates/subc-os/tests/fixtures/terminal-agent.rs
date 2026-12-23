//! Stands for a command that lets another program ask in its terminal. Run by
//! `tests/terminal_agent.rs`, which gives it a terminal of its own.

#[cfg(target_os = "linux")]
fn main() {
    use std::{
        io::Read,
        os::unix::process::CommandExt,
        process::{exit, Command},
        time::Duration,
    };
    use subc_os::terminal_agent::{BoundHelper, ForegroundTerminal};

    let mode = std::env::args().nth(1).unwrap();
    // Stands for pkttyagent: hides typing, says so, and then waits. SIGKILL and
    // SIGTERM end it without showing typing again, as old polkit versions do. It
    // ignores the hangup that a terminal sends when its first process ends: this
    // command is that process here, but under a shell it isn't.
    let mut helper = Command::new("/bin/sh");
    helper.args([
        "-c",
        "trap '' HUP; stty -echo < /dev/tty; echo \"HELPER $$\" > /dev/tty; exec sleep 60",
    ]);
    match mode.as_str() {
        "exec" => {
            let _helper = BoundHelper::spawn(helper, &[]).unwrap();
            let mut program = Command::new("/bin/sh");
            program.args(["-c", "echo \"PROGRAM $$\" > /dev/tty; read line"]);
            panic!("{}", program.exec());
        }
        "wait" => {
            let _helper = BoundHelper::spawn(helper, &[]).unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        "end" => {
            let terminal = ForegroundTerminal::open().expect("a terminal in the foreground");
            let mut helper = BoundHelper::spawn(helper, &[]).unwrap();
            // The test closes this pipe when it has seen the hidden typing.
            let _ = std::io::stdin().read(&mut [0]);
            assert!(terminal.is_reading_password());
            terminal.discard_unsent_password();
            helper.stop();
            assert!(helper.has_ended());
            terminal.restore_echo();
            assert!(!terminal.is_reading_password());
            println!("ENDED");
        }
        "thread" => {
            let refused = std::thread::spawn(move || BoundHelper::spawn(helper, &[]).is_err())
                .join()
                .unwrap();
            println!("REFUSED {refused}");
        }
        "background" => println!("OPENED {}", ForegroundTerminal::open().is_some()),
        _ => exit(64),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}
