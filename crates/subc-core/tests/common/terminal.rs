use std::{
    io::{Read, Write},
    process::Command,
};

/// How long a command under the terminal may run before the helper kills it.
const TERMINAL_EXIT_SECS: u64 = 60;

// A real terminal is needed here: setting a width or a color variable alone
// would never exercise stdout's terminal/pipe dispatch boundary.
pub fn screen(command: &Command) -> vt100::Parser {
    run(command, None, None)
}

pub fn answer_prompt(
    command: &Command,
    prompt: &'static str,
    answer: &'static str,
) -> vt100::Parser {
    run(command, Some((prompt, answer)), None)
}

type Visible = (&'static str, Box<dyn FnOnce() + Send>);

#[cfg(target_os = "linux")]
pub fn when_visible(
    command: &Command,
    line: &'static str,
    then: impl FnOnce() + Send + 'static,
) -> vt100::Parser {
    run(command, None, Some((line, Box::new(then))))
}

pub fn write_answer(writer: &mut impl Write, input: &str) -> std::io::Result<()> {
    // ConPTY processes each pipe read under the console lock. If the answer
    // and Enter arrive separately, a line-buffered read can echo the answer and
    // miss the Enter wakeup before registering its wait (microsoft/terminal#18816).
    let mut line = Vec::with_capacity(input.len() + 1);
    line.extend_from_slice(input.as_bytes());
    line.push(if cfg!(windows) { b'\r' } else { b'\n' });
    writer.write_all(&line)?;
    writer.flush()
}

fn run(
    command: &Command,
    answer: Option<(&'static str, &'static str)>,
    visible: Option<Visible>,
) -> vt100::Parser {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    let cols = if answer.is_some() { 180 } else { 100 };
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut builder = CommandBuilder::new(command.get_program());
    builder.args(command.get_args());
    builder.env("TERM", "xterm-256color");
    builder.env("CK_THEME", "light");
    builder.env_remove("NO_COLOR");
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            builder.env(name, value);
        } else {
            builder.env_remove(name);
        }
    }
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let read = std::thread::spawn(move || {
        // On Windows, portable-pty creates the pseudoconsole with
        // PSEUDOCONSOLE_INHERIT_CURSOR, so conhost first asks the hosting
        // terminal for the cursor position (ESC [ 6 n) and holds the child's
        // output until it gets an answer. Answer once, as a terminal would.
        // Unix terminals never send the request.
        const REQUEST: &[u8] = b"\x1b[6n";
        let mut bytes = Vec::new();
        let mut parser = vt100::Parser::new(30, cols, 0);
        let mut answer = answer;
        let mut visible = visible;
        let mut answered = false;
        let mut chunk = [0u8; 4096];
        loop {
            let n = match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            bytes.extend_from_slice(&chunk[..n]);
            if !answered && bytes.windows(REQUEST.len()).any(|w| w == REQUEST) {
                answered = true;
                let _ = writer.write_all(b"\x1b[1;1R");
                let _ = writer.flush();
            }
            parser.process(&chunk[..n]);
            if visible
                .as_ref()
                .is_some_and(|(line, _)| parser.screen().contents().contains(line))
            {
                let (_, then) = visible.take().unwrap();
                then();
            }
            if let Some((prompt, input)) = answer {
                if parser.screen().contents().contains(prompt) {
                    write_answer(&mut writer, input).unwrap();
                    answer = None;
                }
            }
        }
        (parser, answer.is_none() && visible.is_none())
    });
    let mut child = pair.slave.spawn_command(builder).unwrap();
    #[cfg(windows)]
    drop(pair.slave);
    // A loaded Windows runner can take several seconds to start the command
    // under ConPTY and draw its prompt; the bound only catches a command that
    // never exits, so it is generous rather than tight.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(TERMINAL_EXIT_SECS);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            drop(pair.master);
            let (parser, _) = read.join().unwrap();
            panic!(
                "terminal command did not exit within {TERMINAL_EXIT_SECS} seconds:\n{}",
                parser.screen().contents()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    #[cfg(unix)]
    close_after_reading(pair.slave, &*pair.master);
    drop(pair.master);
    let (parser, reached_prompt) = read.join().unwrap();
    assert_eq!(status.exit_code(), 0, "{}", parser.screen().contents());
    assert!(
        reached_prompt,
        "terminal did not show the expected line:\n{}",
        parser.screen().contents()
    );
    parser
}

/// Close the terminal of a command that has ended, once its output is read. When
/// the last one closes it before, macOS throws away what nobody has read yet.
#[cfg(unix)]
pub fn close_after_reading(
    slave: Box<dyn portable_pty::SlavePty + Send>,
    master: &dyn portable_pty::MasterPty,
) {
    use std::os::unix::fs::OpenOptionsExt;
    let terminal = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
        .open(master.tty_name().unwrap())
        .unwrap();
    rustix::termios::tcdrain(&terminal).unwrap();
    drop(slave);
}
