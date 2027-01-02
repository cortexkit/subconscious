//! `ck setup join` in a real terminal, with a stand-in for `ck account`: a program
//! from before the code, and one that shows it and then has to end with setup.

use std::{
    io::{Read, Write},
    sync::mpsc,
    time::Instant,
};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use rustix::process::{kill_process, test_kill_process, Pid, Signal};

use super::{vault_password::in_terminal, *};

const DIGITS: &str = "471183025519";
const ACCOUNT: &str = r#"#!/bin/sh
case "$*" in
  --version) echo 'ck-account 0.1.0'; exit 0 ;;
  --ck-domain) echo 'Manage the CortexKit account'; exit 0 ;;
esac
echo "$*" >> "$STAND_IN/calls"
case "$*" in
  'login --methods --new') cat "$STAND_IN/methods"; exit "$(cat "$STAND_IN/exit")" ;;
  'login --pair --json --new')
    echo $$ > "$STAND_IN/pid"
    if [ -f "$STAND_IN/asks" ]; then
      # As the real one does: Connected Devices asks, for a step in a program of its own.
      echo '{"event":"confirm"}'
      echo '{}' | "$CK_BIN" callosum join new-start > /dev/null 2>&1 || exit 3
    fi
    cat "$STAND_IN/lines"
    cat > /dev/null
    echo closed >> "$STAND_IN/calls" ;;
esac
"#;

struct StandIn {
    fixture: SetupFixture,
    /// Outside of the home folder, which must not have a code in it.
    files: TempDir,
}

impl StandIn {
    fn new(name: &str, methods: &str, exit: i32) -> Self {
        let fixture = SetupFixture::installed(name);
        let bin = fixture.data_home.join("cortexkit/bin");
        write_executable(&fixture_binary_path(&bin, "ck-account"), ACCOUNT);
        let files = TempDir::new(&format!("{name}-account"));
        fs::write(files.join("methods"), format!("{methods}\n")).unwrap();
        fs::write(files.join("exit"), exit.to_string()).unwrap();
        fs::write(files.join("calls"), "").unwrap();
        let add = json!({
            "event": "add", "digits": DIGITS, "sensitive": true,
            "qr": "https://cortexkit.io/add#4711.SAMPLE1NOTAREALCODEAAAAAAAAAAAAAAAAAAAAAAAA",
            "expires_at_ms": 9_000_000_000_000_u64,
        });
        fs::write(files.join("lines"), format!("{add}\n")).unwrap();
        Self { fixture, files }
    }

    fn command(&self) -> Command {
        let index = serve_signed_index(|base| setup_index(base, None));
        self.command_with(&index, &["setup", "join"])
    }

    fn command_with(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let mut command = self.fixture.command(index, args);
        command.env("STAND_IN", self.files.path());
        command
    }

    /// What it was asked to do. Setup also reads whether an earlier addition waits.
    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.files.join("calls")).unwrap();
        let calls = calls.lines().filter(|call| *call != "status --json");
        calls.map(str::to_owned).collect()
    }
}

/// A `ck account` that can't add a computer with a code gets the questions from
/// before, word for word, and nothing on the terminal speaks of a code.
#[test]
fn without_the_new_way_setup_join_is_what_it_was() {
    let mut seen: Vec<String> = Vec::new();
    for (name, methods, exit) in [
        ("join-old-usage", "usage: ck account login", 2),
        ("join-old-member", r#"{"methods":["google"]}"#, 0),
    ] {
        let stand_in = StandIn::new(name, methods, exit);
        let (code, shown) = in_terminal(&stand_in.command(), &[("Choose an answer [1]: ", "2\n")]);
        assert_eq!(code, 0, "{shown}");
        assert_eq!(stand_in.calls(), ["login --methods --new"]);
        let question = "Sign in to your CortexKit account now to join your other computers?\r\n  1. Sign in now\r\n  2. Skip for now\r\nChoose an answer [1]: 2\r\nJoin your other computers: sign in / pair with your other computers / choose the main computer. Run `ck setup join` to finish.\r\n";
        let at = shown.find("Sign in to your").expect(&shown);
        assert_eq!(&shown[at..], question);
        seen.push(shown[..at].to_owned());
    }
    assert_eq!(seen[0], seen[1]);
    for word in ["Add this computer", "Getting a code"] {
        assert!(!seen[0].contains(word), "{}", seen[0]);
    }
}

struct Terminal {
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
    input: Box<dyn Write + Send>,
    output: mpsc::Receiver<Vec<u8>>,
    screen: vt100::Parser,
}

impl Terminal {
    fn start(command: &Command) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 36,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut builder = CommandBuilder::new(command.get_program());
        builder.args(command.get_args());
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => builder.env(name, value),
                None => builder.env_remove(name),
            }
        }
        builder.env("TERM", "xterm-256color");
        builder.env("CK_THEME", "light");
        builder.env_remove("NO_COLOR");
        let child = pair.slave.spawn_command(builder).unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (send, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = reader.read(&mut bytes) {
                if send.send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input: pair.master.take_writer().unwrap(),
            _master: pair.master,
            output,
            screen: vt100::Parser::new(36, 120, 200),
        }
    }

    fn wait_for(&mut self, text: &str) {
        let end = Instant::now() + Duration::from_secs(60);
        while !self.screen.screen().contents().contains(text) {
            assert!(
                Instant::now() < end,
                "{text}:\n{}",
                self.screen.screen().contents()
            );
            if let Ok(bytes) = self.output.recv_timeout(Duration::from_millis(50)) {
                self.screen.process(&bytes);
            }
        }
    }

    fn press(&mut self, keys: &str) {
        self.input.write_all(keys.as_bytes()).unwrap();
        self.input.flush().unwrap();
    }

    fn end(mut self, way: &str) -> String {
        let end = Instant::now() + Duration::from_secs(60);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < end,
                "{way}: setup goes on:\n{}",
                self.screen.screen().contents()
            );
            while let Ok(bytes) = self.output.try_recv() {
                self.screen.process(&bytes);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        while let Ok(bytes) = self.output.recv_timeout(Duration::from_secs(1)) {
            self.screen.process(&bytes);
        }
        self.screen.screen().contents()
    }
}

/// Every file below `folder` as text.
fn all_text(folder: &Path) -> String {
    let mut text = String::new();
    for entry in fs::read_dir(folder).unwrap().map(Result::unwrap) {
        let path = entry.path();
        if path.is_dir() {
            text += &all_text(&path);
        } else if let Ok(bytes) = fs::read(&path) {
            text += &String::from_utf8_lossy(&bytes);
        }
    }
    text
}

/// However setup ends, the program that made the code is gone right after, and the
/// code is neither in a file nor in the terminal.
#[test]
fn the_program_with_the_code_ends_with_setup() {
    for way in ["later", "ctrl-c", "closed terminal", "killed", "terminated"] {
        let stand_in = StandIn::new("join-code", r#"{"new_computer":1}"#, 0);
        let mut terminal = Terminal::start(&stand_in.command());
        terminal.wait_for("4711 8302 5519");
        let pid = fs::read_to_string(stand_in.files.join("pid")).unwrap();
        let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        test_kill_process(pid).expect("it runs while the code is shown");
        let setup = Pid::from_raw(terminal.child.process_id().unwrap() as i32).unwrap();
        let shown = match way {
            "later" => {
                terminal.press("\x1b[B\r");
                terminal.wait_for("Press Enter to close");
                terminal.press("\r");
                terminal.end(way)
            }
            "ctrl-c" => {
                terminal.press("\x03");
                terminal.end(way)
            }
            signal => {
                let signal = match signal {
                    // The first process of a terminal gets this one when it closes.
                    "closed terminal" => Signal::HUP,
                    "killed" => Signal::KILL,
                    _ => Signal::TERM,
                };
                kill_process(setup, signal).unwrap();
                String::new()
            }
        };
        let end = Instant::now() + Duration::from_secs(20);
        while test_kill_process(pid).is_ok() {
            assert!(Instant::now() < end, "{way}: it still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
        if way == "later" {
            assert_eq!(
                stand_in.calls(),
                [
                    "login --methods --new",
                    "login --pair --json --new",
                    "closed"
                ]
            );
            let last = "Add this computer to your others: run `ck setup join`.";
            assert!(shown.contains(last), "{shown}");
        }
        assert!(!shown.contains("4711"), "{way}:\n{shown}");
        let files = all_text(&stand_in.fixture.home);
        assert!(files.contains("ck-account 0.1.0"), "the search finds files");
        for secret in [DIGITS, "4711 8302", "SAMPLE1"] {
            assert!(!files.contains(secret), "{way}: a file has {secret}");
        }
    }
}

/// A whole setup starts the program by itself, shows the code where the questions
/// about the other computers were, and ends it with everything else.
#[test]
fn a_setup_that_joins_others_shows_the_code_and_ends_the_program() {
    let stand_in = StandIn::new("setup-code", r#"{"new_computer":1}"#, 0);
    let index = serve_signed_index(|base| setup_index(base, None));
    let args = ["setup", "claustrum", "--add-computer"];
    let mut terminal = Terminal::start(&stand_in.command_with(&index, &args));
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        let shown = terminal.screen.screen().contents();
        if shown.contains("4711 8302 5519") {
            break;
        }
        assert!(Instant::now() < end, "{shown}");
        // Setup's own questions come first. Their first answer goes on.
        if shown.contains("❯") && !shown.contains("Add this computer") {
            terminal.press("\r");
        }
        // A spinner draws all the time, so there is no quiet moment to wait for.
        let look_again = Instant::now() + Duration::from_millis(300);
        while Instant::now() < look_again {
            if let Ok(bytes) = terminal.output.recv_timeout(Duration::from_millis(50)) {
                terminal.screen.process(&bytes);
            }
        }
    }
    assert_eq!(
        stand_in.calls(),
        ["login --methods --new", "login --pair --json --new"]
    );
    let pid = fs::read_to_string(stand_in.files.join("pid")).unwrap();
    let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    test_kill_process(pid).expect("it runs while the code is shown");
    terminal.press("\x03");
    let shown = terminal.end("ctrl-c");
    assert!(!shown.contains("4711"), "{shown}");
    let end = Instant::now() + Duration::from_secs(20);
    while test_kill_process(pid).is_ok() {
        assert!(Instant::now() < end, "it still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Answers for `ck callosum` once somebody has typed the password.
#[cfg(target_os = "linux")]
const DEVICES: &str = r#"#!/bin/sh
case "$1" in
  --version) echo 'ck-callosum 0.1.0'; exit 0 ;;
  --ck-domain) echo 'Pairs devices'; exit 0 ;;
esac
echo $$ > "$STAND_IN/asked"
while [ ! -f "$STAND_IN/answer" ]; do sleep 0.02; done
"#;

/// Stands in for polkit's agent: it asks in the terminal of the program it belongs to.
#[cfg(target_os = "linux")]
const AGENT: &str = r#"#!/bin/bash
while [ $# -gt 0 ]; do
  case "$1" in
    --process) program=${2%%,*} ;;
    --notify-fd) eval "exec $2>&-" ;;
  esac
  shift
done
while [ "$(cat "$STAND_IN/asked" 2>/dev/null)" != "$program" ]; do sleep 0.02; done
while [ ! -f "$STAND_IN/room" ]; do sleep 0.02; done
printf 'Password: ' > /dev/tty
IFS= read -rs typed < /dev/tty
printf '\n' > /dev/tty
printf '%s' "$typed" > "$STAND_IN/typed"
mv "$STAND_IN/typed" "$STAND_IN/answer"
while :; do sleep 0.1; done
"#;

/// On a server without a desktop, the password is typed into this terminal. Setup's
/// page is away meanwhile, reads none of it, and comes back with the code.
#[cfg(target_os = "linux")]
#[test]
fn the_password_for_verify_its_you_is_typed_where_setup_was() {
    let stand_in = StandIn::new("join-code-asks", r#"{"new_computer":1}"#, 0);
    let bin = stand_in.fixture.data_home.join("cortexkit/bin");
    write_executable(&fixture_binary_path(&bin, "ck-callosum"), DEVICES);
    write_executable(&stand_in.files.join("agent"), AGENT);
    fs::write(stand_in.files.join("asks"), "").unwrap();
    let mut command = stand_in.command();
    let program = command.get_program().to_owned();
    command
        .env("CK_BIN", program)
        .env("CK_TEST_PKTTYAGENT", stand_in.files.join("agent"))
        .env("SSH_TTY", "/dev/pts/0");
    let mut terminal = Terminal::start(&command);
    // polkit takes a moment before it asks. The stand-in would ask at once, perhaps
    // before Setup has read that its page has to go.
    terminal.wait_for("Verify it's you to show the code.");
    fs::write(stand_in.files.join("room"), "").unwrap();
    terminal.wait_for("Password:");
    let shown = terminal.screen.screen().contents();
    assert!(!shown.contains("CortexKit setup"), "{shown}");
    terminal.press("open sesame\r");
    terminal.wait_for("4711 8302 5519");
    let shown = terminal.screen.screen().contents();
    assert!(shown.contains("CortexKit setup"), "{shown}");
    assert!(!shown.contains("sesame"), "{shown}");
    let typed = fs::read_to_string(stand_in.files.join("answer")).unwrap();
    assert_eq!(typed, "open sesame");
    // The keys are Setup's again.
    terminal.press("\x1b[B\r");
    terminal.wait_for("Press Enter to close");
    terminal.press("\r");
    terminal.end("later");
}
