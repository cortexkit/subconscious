//! A small web server with release archives, for tests of downloads.

use std::{
    collections::BTreeMap,
    io::{BufRead as _, BufReader, Cursor, Write as _},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
};

use sha2::{Digest as _, Sha256};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use super::{components::host_alpha_target, model::Component, release_index::ReleaseIndex};

pub(super) struct Archive {
    pub(super) component: Component,
    pub(super) binary: &'static str,
    pub(super) bytes: Vec<u8>,
}

/// An uncompressed archive of `binary`, with `program` in it as `entry`.
pub(super) fn archive(
    component: Component,
    binary: &'static str,
    entry: &str,
    program: &[u8],
) -> Archive {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o755);
    zip.start_file(entry, options).unwrap();
    zip.write_all(program).unwrap();
    Archive {
        component,
        binary,
        bytes: zip.finish().unwrap().into_inner(),
    }
}

/// Serves archives at `/<binary>` and notes who asked for what.
pub(super) struct Server {
    pub(super) index: ReleaseIndex,
    asked: Arc<Mutex<Vec<String>>>,
    address: std::net::SocketAddr,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// `on_request` runs before a file is sent.
    pub(super) fn new(archives: &[Archive], on_request: impl Fn(&str) + Send + 'static) -> Self {
        Self::pausing(archives, on_request, |_| ())
    }

    /// `halfway` runs when half of a file has been sent.
    pub(super) fn pausing(
        archives: &[Archive],
        on_request: impl Fn(&str) + Send + 'static,
        halfway: impl Fn(&str) + Send + 'static,
    ) -> Self {
        Self::serving(archives, move |serve| {
            let (listener, files, asked, stop) = serve;
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let mut stream = stream.unwrap();
                let name = read_name(&stream);
                asked.lock().unwrap().push(name.clone());
                on_request(&name);
                send_file(&mut stream, &files[&name], || halfway(&name));
            }
        })
    }

    pub(super) fn concurrent(
        archives: &[Archive],
        respond: impl Fn(&mut TcpStream, &str, &[u8]) + Sync + Send + 'static,
    ) -> Self {
        Self::serving(archives, move |serve| {
            let (listener, files, asked, stop) = serve;
            std::thread::scope(|scope| {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let (files, asked, respond) = (&files, &asked, &respond);
                    scope.spawn(move || {
                        let mut stream = stream.unwrap();
                        let name = read_name(&stream);
                        asked.lock().unwrap().push(name.clone());
                        respond(&mut stream, &name, &files[&name]);
                    });
                }
            });
        })
    }

    fn serving(archives: &[Archive], serve: impl FnOnce(ServerParts) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut components = serde_json::Map::new();
        for archive in archives {
            let component = components.entry(archive.component.label()).or_insert_with(
                || serde_json::json!({"release": "v1.0.0", "version": "1.0.0", "assets": {}}),
            );
            component["assets"][host_alpha_target().label()][archive.binary] = serde_json::json!({
                "url": format!("http://{address}/{}", archive.binary),
                "sha256": format!("{:x}", Sha256::digest(&archive.bytes)),
                "bytes": archive.bytes.len(),
            });
        }
        let index = serde_json::from_value(serde_json::json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 0, "components": components,
        }))
        .unwrap();
        let files: BTreeMap<String, Vec<u8>> = archives
            .iter()
            .map(|archive| (archive.binary.to_owned(), archive.bytes.clone()))
            .collect();
        let asked = Arc::<Mutex<Vec<String>>>::default();
        let stopped = Arc::new(AtomicBool::new(false));
        let (log, stop) = (asked.clone(), stopped.clone());
        let thread = std::thread::spawn(move || serve((listener, files, log, stop)));
        Self {
            index,
            asked,
            address,
            stopped,
            thread: Some(thread),
        }
    }

    pub(super) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

type ServerParts = (
    TcpListener,
    BTreeMap<String, Vec<u8>>,
    Arc<Mutex<Vec<String>>>,
    Arc<AtomicBool>,
);

pub(super) fn send_file(stream: &mut TcpStream, body: &[u8], halfway: impl FnOnce()) {
    let (first, rest) = body.split_at(body.len() / 2);
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len());
    // A download that was ended doesn't read its answer.
    let _ = write!(stream, "{head}Connection: close\r\n\r\n")
        .and_then(|()| stream.write_all(first))
        .map(|()| halfway())
        .and_then(|()| stream.write_all(rest));
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        let _ = self.thread.take().unwrap().join();
    }
}

fn read_name(stream: &TcpStream) -> String {
    let mut lines = BufReader::new(stream).lines();
    let first = lines.next().unwrap().unwrap();
    while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
    first.split(' ').nth(1).unwrap()[1..].to_owned()
}

/// The size of everything in a folder that other threads change meanwhile.
#[cfg(unix)]
pub(super) fn size(path: &std::path::Path) -> u64 {
    let Ok(info) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !info.is_dir() {
        return info.len();
    }
    std::fs::read_dir(path).map_or(0, |entries| {
        entries.flatten().map(|entry| size(&entry.path())).sum()
    })
}
