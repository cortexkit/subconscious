//! `ck` on a terminal that a test reads, types into and interrupts.

use std::{
    io::{Read as _, Write},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

const LIMIT: Duration = Duration::from_secs(40);

pub struct Terminal {
    child: Box<dyn Child + Send + Sync>,
    keys: Box<dyn Write + Send>,
    written: Arc<Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    slave: Option<Box<dyn portable_pty::SlavePty + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
}

impl Terminal {
    pub fn start(command: &Command) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut builder = CommandBuilder::new(command.get_program());
        builder.args(command.get_args());
        builder.env("TERM", "xterm");
        // A desktop session of whoever runs the tests must not take the question.
        for name in ["DISPLAY", "WAYLAND_DISPLAY", "CORTEXKIT_TERMINAL_CONFIRM"] {
            builder.env_remove(name);
        }
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => builder.env(name, value),
                None => builder.env_remove(name),
            }
        }
        let mut reader = pair.master.try_clone_reader().unwrap();
        let keys = pair.master.take_writer().unwrap();
        let child = pair.slave.spawn_command(builder).unwrap();
        let written = Arc::new(Mutex::new(Vec::new()));
        let screen = Arc::clone(&written);
        let reader = std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = reader.read(&mut chunk) {
                screen.lock().unwrap().extend_from_slice(&chunk[..read]);
            }
        });
        Self {
            child,
            keys,
            written,
            reader: Some(reader),
            slave: Some(pair.slave),
            master: Some(pair.master),
        }
    }

    /// Everything that was written so far, in one piece.
    pub fn screen(&self) -> String {
        String::from_utf8_lossy(&self.written.lock().unwrap()).replace('\r', "")
    }

    pub fn expect(&self, text: &str) {
        let deadline = Instant::now() + LIMIT;
        while !self.screen().contains(text) {
            assert!(
                Instant::now() < deadline,
                "no {text:?} in:\n{}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn press(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).unwrap();
        self.keys.flush().unwrap();
    }

    /// Waits for the end of `ck`.
    pub fn end(mut self) -> (u32, String) {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("ck did not end:\n{}", self.screen());
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let master = self.master.take().unwrap();
        crate::common::terminal::close_after_reading(self.slave.take().unwrap(), &*master);
        self.reader.take().unwrap().join().unwrap();
        (status.exit_code(), self.screen())
    }
}
