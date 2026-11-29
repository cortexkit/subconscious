use std::{
    io::{self, BufRead},
    sync::mpsc::{self, Receiver, SyncSender},
};

use serde::Deserialize;
use serde_json::Value;

const MAX_COMMAND_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Setup,
    ApiKey { provider: String, key: String },
    Consent { accept: bool },
    Ask { text: String },
    Stop,
}

pub(super) enum Input {
    App(Option<Command>),
    Eof,
    Pi(u64, Value),
    PiClosed(u64),
}

pub(super) fn start() -> io::Result<(SyncSender<Input>, Receiver<Input>)> {
    let (tx, rx) = mpsc::sync_channel(32);
    let app = tx.clone();
    std::thread::Builder::new()
        .name("doctor-talk-stdin".into())
        .spawn(move || read_app(io::stdin().lock(), &app))?;
    Ok((tx, rx))
}

pub(super) fn read_app(mut reader: impl BufRead, tx: &SyncSender<Input>) {
    while let Ok(Some(line)) = line(&mut reader, MAX_COMMAND_BYTES) {
        let command = line.and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if tx.send(Input::App(command)).is_err() {
            return;
        }
    }
    let _ = tx.send(Input::Eof);
}

/// Read a bounded LF record. Discard oversized records through their LF so the
/// next command is still aligned. A partial last record is not a command.
pub(super) fn line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> io::Result<Option<Option<Vec<u8>>>> {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok((oversized || !line.is_empty()).then_some(None));
        }
        let lf = bytes.iter().position(|&byte| byte == b'\n');
        let end = lf.unwrap_or(bytes.len());
        oversized |= end > max_bytes.saturating_sub(line.len());
        if !oversized {
            line.extend_from_slice(&bytes[..end]);
        }
        reader.consume(end + usize::from(lf.is_some()));
        if lf.is_some() {
            return Ok(Some((!oversized).then_some(line)));
        }
    }
}
