use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ck_ui::{live, model::ServiceStatus, time::Timestamp, RunExit};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

use super::{confirm_question, part, Component, PartState, ScratchDir, SetupEvent, SetupSession};

#[test]
fn the_terminal_handoff_runs_setup_full_screen_and_reopens_the_app() {
    const CHILD: &str = "CK_TEST_TERMINAL_HANDOFF_CHILD";
    const TEST: &str = concat!(
        module_path!(),
        "::the_terminal_handoff_runs_setup_full_screen_and_reopens_the_app"
    );
    if std::env::var_os(CHILD).is_some() {
        run_screens();
        return;
    }

    let scratch = ScratchDir::new("setup-terminal-handoff");
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new(std::env::current_exe().unwrap());
    command.args(["--exact", TEST.split_once("::").unwrap().1, "--nocapture"]);
    command.env(CHILD, "1");
    command.env("TERM", "xterm-256color");
    command.env("CK_THEME", "dark");
    command.env("HOME", scratch.path());
    command.env("XDG_STATE_HOME", scratch.path());

    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut input = pair.master.take_writer().unwrap();
    let (send, receive) = mpsc::channel();
    let read = std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(n @ 1..) = reader.read(&mut bytes) {
            if send.send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut terminal = vt100::Parser::new(30, 100, 0);
    let mut responses: std::iter::Peekable<_> = [
        ("Set up now", b"\r".as_slice()),
        ("Install CortexKit?", b"\r"),
        ("Foreground command input:", b"Z\r"),
        ("Continue setup?", b"\r"),
        ("Skip for now", b"jj\r"),
        ("Done. 1 of 1 parts are installed and healthy.", b"\r"),
        ("Set up now", b"q"),
    ]
    .into_iter()
    .peekable();
    let mut transcript = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let bytes = match receive.recv_timeout(remaining) {
            Ok(bytes) => bytes,
            Err(mpsc::RecvTimeoutError::Disconnected) => break child.wait().unwrap(),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                break child.wait().unwrap();
            }
        };
        for &byte in &bytes {
            transcript.push(byte);
            // The Windows console asks for the cursor's place itself. Our own
            // screens must not: a slow connection may never bring the answer.
            if cfg!(windows) && transcript.ends_with(b"\x1b[6n") {
                let _ = input.write_all(b"\x1b[1;1R").and_then(|()| input.flush());
            }
        }
        terminal.process(&bytes);
        if let Some(&(prompt, keys)) = responses.peek() {
            let contents = terminal.screen().contents();
            if contents.contains(prompt) {
                if prompt == "Skip for now" {
                    assert!(contents.contains("downloading 112 MB"), "{contents}");
                }
                input.write_all(keys).unwrap();
                input.flush().unwrap();
                responses.next();
            }
        }
    };
    drop(input);
    drop(pair.master);
    drop(receive);
    read.join().unwrap();
    assert!(status.success(), "{}", String::from_utf8_lossy(&transcript));
    assert!(responses.next().is_none(), "did not reach all screens");
    #[cfg(not(windows))]
    assert!(!transcript.windows(4).any(|bytes| bytes == b"\x1b[6n"));
}

fn run_screens() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let mut state = live::State::empty("This computer");
    state.connection = live::Connection::Down {
        lost_at: None,
        reason: "not installed".into(),
    };
    state.service = ServiceStatus::NotInstalled;
    let (_sender, snapshot) =
        tokio::sync::watch::channel(live::assemble(&state, Timestamp::from_unix_millis(0)));
    assert_eq!(
        runtime.block_on(ck_ui::run(snapshot.clone())).unwrap(),
        RunExit::Setup
    );

    let session = SetupSession::start(false, true).unwrap();
    let screen = session
        .screen()
        .expect("setup fell back to the plain renderer");
    assert_eq!(
        screen.ask(confirm_question(false)),
        Some(0),
        "setup did not receive Enter"
    );
    session
        .with_terminal(|| {
            println!("Foreground command input:");
            std::io::stdout().flush().unwrap();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer).unwrap();
            assert_eq!(answer.trim(), "Z");
        })
        .unwrap();
    assert_eq!(
        screen.ask(ck_ui::setup::Question::new(
            "Continue setup?",
            &[],
            &["Continue"]
        )),
        Some(0)
    );
    skip_recovery_during_download(&session);
    session.finish(None);
    drop(session);

    assert_eq!(
        runtime.block_on(ck_ui::run(snapshot)).unwrap(),
        RunExit::Quit
    );
}

fn skip_recovery_during_download(session: &SetupSession) {
    use crate::setup::presentation::{done, emit, working};

    let _events = session.event_scope();
    emit(SetupEvent::Started {
        parts: vec![part(Component::AlfonsoDesktop, "Alfonso", 112_000_000)],
        total_download_bytes: 112_000_000,
        dry_run: false,
        removing: false,
    });
    let (release, download) = mpsc::channel();
    let (announce, announced) = mpsc::channel();
    let installer = std::thread::spawn(move || {
        working(Component::AlfonsoDesktop, "downloading");
        announce.send(()).unwrap();
        download.recv().unwrap();
        done(Component::AlfonsoDesktop, "installed");
    });
    announced.recv().unwrap();
    let screen = session.screen().unwrap();
    assert_eq!(
        screen.ask(ck_ui::setup::Question::new(
            "Your recovery key",
            &[],
            &[
                "Show my recovery key",
                "Save a protected file",
                "Skip for now",
            ],
        )),
        Some(2)
    );
    assert!(matches!(
        super::lock(&screen.shared.renderer).states[&Component::AlfonsoDesktop],
        PartState::Working { .. }
    ));
    // The question has closed; only the installer can complete the download.
    release.send(()).unwrap();
    installer.join().unwrap();
    emit(SetupEvent::Summary {
        settings_path: "subc.jsonc".into(),
    });
}
