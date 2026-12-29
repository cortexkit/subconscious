//! `ck` on a real terminal, with a stand-in for polkit's terminal agent.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cortexkit_test_support::ScratchDir;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

struct Rig {
    root: ScratchDir,
}

struct Run {
    pid: u32,
    screen: String,
    shows_typing: bool,
}

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Rig {
    fn new() -> Self {
        let root = ScratchDir::new("terminal-confirm");
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("path")).unwrap();
        // Like the real agent, it says that it is ready by closing the
        // descriptor. Like an old one, it leaves typing hidden when stopped.
        script(
            &root.join("agent"),
            &format!(
                r#"#!/bin/bash
log='{}'
echo "started $$ $*" >> "$log"
trap 'echo stopped >> "$log"; exit' TERM
stty -echo < /dev/tty
while [ $# -gt 0 ]; do
  if [ "$1" = --notify-fd ]; then eval "exec $2>&-"; fi
  shift
done
while :; do sleep 0.02; done
"#,
                root.join("log").display()
            ),
        );
        Self { root }
    }

    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn path(&self) -> PathBuf {
        self.root.join("path")
    }

    fn ck(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Run {
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_ck-under-test"));
        command.args(arguments);
        self.run(command, environment)
    }

    fn run(&self, mut command: CommandBuilder, environment: &[(&str, &str)]) -> Run {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        command.env_clear();
        for (name, value) in [
            ("TERM", "xterm"),
            ("HOME", self.root.join("home").to_str().unwrap()),
            (
                "CK_TEST_PKTTYAGENT",
                self.root.join("agent").to_str().unwrap(),
            ),
            (
                "SUBC_CONNECTION_FILE",
                self.root.join("no-service.json").to_str().unwrap(),
            ),
            ("PATH", &format!("{}:/usr/bin:/bin", self.path().display())),
        ] {
            command.env(name, value);
        }
        for (name, value) in environment {
            command.env(name, value);
        }
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut child = pair.slave.spawn_command(command).unwrap();
        let pid = child.process_id().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ck did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        let settings = std::process::Command::new("stty")
            .arg("-F")
            .arg(pair.master.tty_name().unwrap())
            .arg("-a")
            .output()
            .unwrap();
        let shows_typing = String::from_utf8(settings.stdout)
            .unwrap()
            .split_whitespace()
            .any(|word| word == "echo");
        drop(pair.slave);
        let mut bytes = Vec::new();
        // The terminal reports an error once its last user is gone.
        let _ = reader.read_to_end(&mut bytes);
        Run {
            pid,
            screen: String::from_utf8_lossy(&bytes).into_owned(),
            shows_typing,
        }
    }
}

#[test]
fn a_command_that_may_ask_has_the_terminal_ready_and_leaves_it_as_it_was() {
    let rig = Rig::new();
    let run = rig.ck(&["module", "restart", "aft"], &[]);
    let log = rig.log();
    assert_eq!(log.len(), 2, "{log:?}\n{}", run.screen);
    let words: Vec<_> = log[0].split_whitespace().collect();
    assert_eq!(words[2], "--process");
    assert!(
        words[3].starts_with(&format!("{},", run.pid)),
        "the agent must belong to ck itself: {log:?}"
    );
    assert_eq!(words[4], "--notify-fd");
    assert_eq!(
        words.len(),
        6,
        "without a desktop, the terminal asks: {log:?}"
    );
    assert_eq!(log[1], "stopped");
    assert!(run.shows_typing, "{}", run.screen);
}

#[test]
fn a_join_that_another_program_reads_can_ask_in_its_terminal() {
    // As `ck callosum pair` starts it: in the same terminal, with pipes.
    let join = |stdin: &str| {
        let rig = Rig::new();
        let mut shell = CommandBuilder::new("/bin/bash");
        shell.args([
            "-c",
            &format!(
                "{stdin} '{}' hub join 01f1 --stream --yes-if-empty | cat",
                env!("CARGO_BIN_EXE_ck-under-test")
            ),
        ]);
        let run = rig.run(shell, &[]);
        (rig.log(), run)
    };
    let (log, run) = join("sleep 2 |");
    assert_eq!(log.len(), 2, "{log:?}\n{}", run.screen);
    assert!(log[0].contains("--process"), "{log:?}");
    assert_eq!(log[1], "stopped");
    assert!(run.shows_typing);

    // It reads commands from its stdin, so it must not ask there as well.
    let (log, run) = join("");
    assert!(log.is_empty(), "{log:?}\n{}", run.screen);
}

#[test]
fn a_command_that_only_reads_starts_no_agent() {
    let rig = Rig::new();
    for arguments in [&["module", "list"][..], &["stack", "status"], &["safety"]] {
        rig.ck(arguments, &[]);
        assert_eq!(rig.log(), Vec::<String>::new(), "{arguments:?}");
    }
}

#[test]
fn a_module_command_that_is_not_listed_gets_no_agent_and_hears_of_none() {
    let rig = Rig::new();
    script(
        &rig.path().join("ck-reader"),
        "#!/bin/sh\nif [ \"$1\" = --ck-domain ]; then echo Reads the terminal; exit; fi\n\
         echo \"READER [$CORTEXKIT_TERMINAL_CONFIRM]\"\n",
    );
    let run = rig.ck(&["reader", "pair"], &[("CORTEXKIT_TERMINAL_CONFIRM", "1")]);
    assert!(run.screen.contains("READER []"), "{}", run.screen);
    assert_eq!(rig.log(), Vec::<String>::new());
}

#[test]
fn a_listed_module_command_takes_the_agent_over_and_it_ends_with_the_command() {
    let rig = Rig::new();
    script(
        &rig.path().join("ck-callosum"),
        "#!/bin/sh\nif [ \"$1\" = --ck-domain ]; then echo Pairs devices; exit; fi\n\
         echo \"PAIRING $$ [$CORTEXKIT_TERMINAL_CONFIRM]\"\n",
    );
    let run = rig.ck(&["callosum", "pair"], &[]);
    assert!(
        run.screen.contains(&format!("PAIRING {0} [{0}]", run.pid)),
        "{}",
        run.screen
    );
    let log = rig.log();
    assert!(
        log[0].contains(&format!("--process {},", run.pid)),
        "{log:?}"
    );
    let agent = log[0].split_whitespace().nth(1).unwrap().parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while subc_os::start_time(agent).is_some() {
        assert!(Instant::now() < deadline, "the agent outlived the command");
        std::thread::sleep(Duration::from_millis(5));
    }
}
