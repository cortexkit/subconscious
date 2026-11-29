use std::{
    io::{self, BufReader, Write},
    process::{Child, Command},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::input::{self, Input};

// Pi sends complete final messages and tool results as well as small deltas.
const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Pi {
    generation: u64,
    child: Child,
    stdin: Option<SyncSender<Value>>,
}

impl Pi {
    pub(super) fn spawn(
        mut command: Command,
        generation: u64,
        inbox: &SyncSender<Input>,
    ) -> io::Result<Self> {
        let child = command.spawn()?;
        let mut pi = Self {
            generation,
            child,
            stdin: None,
        };
        let mut stdin = pi
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Pi stdin was not piped"))?;
        let stdout = pi
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Pi stdout was not piped"))?;
        let (send, receive) = mpsc::sync_channel::<Value>(4);
        let tx = inbox.clone();
        thread::Builder::new()
            .name("doctor-talk-pi-stdin".into())
            .spawn(move || {
                while let Ok(message) = receive.recv() {
                    let written = serde_json::to_writer(&mut stdin, &message)
                        .map_err(io::Error::from)
                        .and_then(|()| stdin.write_all(b"\n"));
                    if written.is_err() {
                        let _ = tx.send(Input::PiClosed(generation));
                        break;
                    }
                }
            })?;
        let tx = inbox.clone();
        thread::Builder::new()
            .name("doctor-talk-pi-stdout".into())
            .spawn(move || {
                let mut out = BufReader::new(stdout);
                while let Ok(Some(line)) = input::line(&mut out, MAX_RECORD_BYTES) {
                    if let Some(value) = line.and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    {
                        if tx.send(Input::Pi(generation, value)).is_err() {
                            return;
                        }
                    }
                }
                let _ = tx.send(Input::PiClosed(generation));
            })?;
        pi.stdin = Some(send);
        Ok(pi)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn send(&self, message: Value) -> bool {
        self.stdin
            .as_ref()
            .is_some_and(|stdin| stdin.try_send(message).is_ok())
    }

    pub(super) fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) fn shutdown(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_millis(250);
        while !self.exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Pi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
