use super::*;

use std::{
    fs::OpenOptions,
    io::{self, BufRead, BufReader},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};

use crate::setup::release_index::{unix_now_ms, INDEX_FRESHNESS, SIGNATURE_HEADER};

const VERSION: &str = "1.2.3";
const ARCHIVE: &[u8] = b"signed archive payload";
const EXECUTABLE_SHA256: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const ARCHIVE_PATH: &str = "/subc-core-v1.2.3/ck-linux-x64.zip";
const DEADLINE: Duration = Duration::from_secs(10);

struct Fixture {
    base: String,
    stage: ScratchDir,
    requests: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    fn serve<H: Fn(&str, TcpStream) + Send + 'static>(handler: impl FnOnce(&str) -> H) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let handler = handler(&base);
        let server = {
            let requests = Arc::clone(&requests);
            let done = Arc::clone(&done);
            thread::spawn(move || {
                while !done.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            // Windows inherits the listener's nonblocking mode. Only
                            // accept needs polling; the HTTP reads use timeouts.
                            socket.set_nonblocking(false).unwrap();
                            socket.set_read_timeout(Some(DEADLINE)).unwrap();
                            socket.set_write_timeout(Some(DEADLINE)).unwrap();
                            let mut reader = BufReader::new(&socket);
                            let mut request = String::new();
                            reader.read_line(&mut request).unwrap();
                            let path = request.split_ascii_whitespace().nth(1).unwrap();
                            let mut header = String::new();
                            while reader.read_line(&mut header).unwrap() > 0 && header != "\r\n" {
                                header.clear();
                            }
                            requests.lock().unwrap().push(path.into());
                            handler(path, socket);
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("fixture listener failed: {error}"),
                    }
                }
            })
        };
        Self {
            base,
            stage: ScratchDir::new("bootstrap-archive"),
            requests,
            done,
            server: Some(server),
        }
    }

    fn source(&self, deadline: Duration) -> Source {
        fixture_source(
            Some(&format!("{}/index", self.base)),
            Some(&key()),
            deadline,
        )
        .unwrap()
    }

    fn fetch(
        &self,
        target: AlphaTarget,
        deadline: Duration,
    ) -> Result<VerifiedArchive, BootstrapError> {
        fetch_for_target(
            staging(&self.stage),
            &self.source(deadline),
            target,
            VERSION,
            &mut |_, _| {},
        )
    }

    fn assert_requests(&self, expected: &[&str]) {
        assert_eq!(*self.requests.lock().unwrap(), expected);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Err(panic) = self.server.take().unwrap().join() {
            // A second panic during unwinding aborts the entire test binary.
            if !thread::panicking() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

fn staging(root: &ScratchDir) -> File {
    OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(root.join("archive"))
        .unwrap()
}

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 32])
}

fn key() -> String {
    STANDARD.encode(signing_key().verifying_key())
}

fn fixture_source(
    url: Option<&str>,
    key: Option<&str>,
    deadline: Duration,
) -> Result<Source, BootstrapError> {
    Source::select(true, deadline, |name| match name {
        "CK_RELEASE_INDEX_URL" => url.map(Into::into),
        "CK_TEST_RELEASE_INDEX_PUBKEY" => key.map(Into::into),
        _ => panic!("unexpected environment lookup: {name}"),
    })
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn asset(url: String, data: &[u8]) -> Value {
    json!({
        "url": url, "bytes": data.len(), "sha256": digest(data),
        "executable_sha256": EXECUTABLE_SHA256,
    })
}

fn index(base: &str) -> Value {
    json!({
        "schema": 1,
        "channel": "alpha",
        "generated_at_ms": unix_now_ms(),
        "components": {"core": {"version": VERSION, "release": "subc-core-v1.2.3", "assets": {
            "linux-x64": {"ck": asset(format!("{base}{ARCHIVE_PATH}"), ARCHIVE)},
        }}},
    })
}

fn row(doc: &mut Value) -> &mut Value {
    &mut doc["components"]["core"]["assets"]["linux-x64"]["ck"]
}

fn sign(bytes: &[u8]) -> String {
    STANDARD.encode(signing_key().sign(bytes).to_bytes())
}

fn respond(socket: &mut TcpStream, body: &[u8], extra: &str) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
}

fn respond_index(socket: &mut TcpStream, bytes: &[u8], signature: Option<&str>) {
    let header = signature.map_or_else(String::new, |sig| format!("{SIGNATURE_HEADER}: {sig}\r\n"));
    respond(socket, bytes, &header);
}

fn redirect(socket: &mut TcpStream, location: &str) {
    write!(socket, "HTTP/1.1 302 Found\r\nConnection: close\r\nContent-Length: 0\r\nLocation: {location}\r\n\r\n").unwrap();
}

fn serve_index(
    build: impl FnOnce(&str) -> (Vec<u8>, Option<String>),
    send_archive: impl Fn(&mut TcpStream) + Send + 'static,
) -> Fixture {
    Fixture::serve(|base| {
        let (bytes, signature) = build(base);
        move |path, mut socket| match path {
            "/index" => respond_index(&mut socket, &bytes, signature.as_deref()),
            ARCHIVE_PATH => send_archive(&mut socket),
            _ => panic!("unexpected request {path}"),
        }
    })
}

fn signed(doc: Value) -> (Vec<u8>, Option<String>) {
    let bytes = serde_json::to_vec(&doc).unwrap();
    let signature = sign(&bytes);
    (bytes, Some(signature))
}

fn small_archive(socket: &mut TcpStream) {
    respond(socket, ARCHIVE, "");
}

#[test]
fn desktop_bootstrap_archive_fallback_replaces_the_unverified_download() {
    let fixture = Fixture::serve(|base| {
        let mut doc = index(base);
        row(&mut doc)["source_url"] = json!(format!("{base}/other"));
        let (bytes, signature) = signed(doc);
        move |path, mut socket| match path {
            "/index" => respond_index(&mut socket, &bytes, signature.as_deref()),
            ARCHIVE_PATH => respond(&mut socket, &vec![0; ARCHIVE.len()], ""),
            "/other" => small_archive(&mut socket),
            _ => panic!("unexpected request {path}"),
        }
    });
    let (mut downloaded, _) = fixture
        .fetch(AlphaTarget::LinuxX64, DEADLINE)
        .unwrap()
        .into_parts();
    let mut bytes = Vec::new();
    downloaded.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, ARCHIVE);
    fixture.assert_requests(&["/index", ARCHIVE_PATH, "/other"]);
}

pub(super) fn signed_zip_fetch(
    archive: Vec<u8>,
    executable_sha256: &str,
    target: AlphaTarget,
) -> impl FnOnce(File) -> Result<VerifiedArchive, BootstrapError> {
    let fixture = Fixture::serve(|base| {
        let mut doc = index(base);
        let mut ck = asset(format!("{base}{ARCHIVE_PATH}"), &archive);
        ck["executable_sha256"] = json!(executable_sha256);
        doc["components"]["core"]["assets"] = json!({ (target.to_string()): { "ck": ck } });
        let (bytes, signature) = signed(doc);
        move |path, mut socket| match path {
            "/index" => respond_index(&mut socket, &bytes, signature.as_deref()),
            ARCHIVE_PATH => respond(&mut socket, &archive, ""),
            _ => panic!("unexpected request {path}"),
        }
    });
    move |file| {
        let verified = fetch_for_target(
            file,
            &fixture.source(DEADLINE),
            target,
            VERSION,
            &mut |_, _| {},
        );
        fixture.assert_requests(&["/index", ARCHIVE_PATH]);
        verified
    }
}

fn assert_class(error: &BootstrapError, class: BootstrapErrorClass) {
    assert_eq!(error.class(), class, "{error}");
    assert!(!error.detail().is_empty());
}

#[test]
fn download_failure_class_comes_from_a_real_fixture_response() {
    let fixture = Fixture::serve(|_| {
        |path, mut socket| {
            assert_eq!(path, "/index");
            socket
                .write_all(
                    b"HTTP/1.1 503 Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .unwrap();
        }
    });
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert_class(&error, BootstrapErrorClass::DownloadFailed);
    fixture.assert_requests(&["/index"]);
}

#[test]
fn list_unusable_class_comes_from_a_real_signed_index() {
    let fixture = serve_index(
        |base| {
            let bytes = serde_json::to_vec(&index(base)).unwrap();
            let signature = SigningKey::from_bytes(&[7; 32]).sign(&bytes).to_bytes();
            (bytes, Some(STANDARD.encode(signature)))
        },
        small_archive,
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert_class(&error, BootstrapErrorClass::ListUnusable);
    fixture.assert_requests(&["/index"]);
}

#[test]
fn setup_too_new_class_comes_from_a_real_signed_index() {
    let fixture = serve_index(
        |base| {
            let mut doc = index(base);
            doc["components"]["core"]["version"] = json!("1.2.2");
            doc["components"]["core"]["release"] = json!("subc-core-v1.2.2");
            signed(doc)
        },
        small_archive,
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert_class(&error, BootstrapErrorClass::SetupTooNew);
    fixture.assert_requests(&["/index"]);
}

#[test]
fn download_damaged_class_comes_from_real_archive_verification() {
    let fixture = serve_index(
        |base| {
            let mut doc = index(base);
            row(&mut doc)["sha256"] = json!("0".repeat(64));
            signed(doc)
        },
        small_archive,
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert_class(&error, BootstrapErrorClass::DownloadDamaged);
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);
}

struct FailingWriter(Option<i32>);

impl io::Write for FailingWriter {
    fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
        Err(self.0.map_or_else(
            || io::Error::new(io::ErrorKind::PermissionDenied, "read-only fixture"),
            io::Error::from_raw_os_error,
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn selected_archive() -> SelectedArchive {
    SelectedArchive {
        url: http_uri("http://localhost/unused").unwrap(),
        source_url: None,
        version: VERSION.into(),
        root_name: "ck",
        bytes: ARCHIVE.len() as u64,
        archive_sha256: digest(ARCHIVE),
        executable_sha256: EXECUTABLE_SHA256.into(),
    }
}

#[test]
fn no_space_class_comes_from_the_real_archive_writer() {
    let error = read_archive(
        io::Cursor::new(ARCHIVE),
        FailingWriter(Some(if cfg!(windows) { 112 } else { 28 })),
        None,
        &selected_archive(),
    )
    .unwrap_err();
    assert_class(&error, BootstrapErrorClass::NoSpace);
}

#[test]
fn cannot_write_class_comes_from_the_real_archive_writer() {
    let error = read_archive(
        io::Cursor::new(ARCHIVE),
        FailingWriter(None),
        None,
        &selected_archive(),
    )
    .unwrap_err();
    assert_class(&error, BootstrapErrorClass::CannotWrite);
}

#[test]
fn unsupported_computer_class_comes_from_the_real_fetch_entry() {
    let scratch = ScratchDir::new("bootstrap-unsupported");
    let error = fetch_for_platform(staging(&scratch), false, None, &mut |_, _| {}).unwrap_err();
    assert_class(&error, BootstrapErrorClass::UnsupportedComputer);
    assert!(!error.retry());
}

#[test]
fn selects_each_signed_target_and_root_with_decoys() {
    for (target, label, name, root) in [
        (
            AlphaTarget::DarwinArm64,
            "darwin-arm64",
            "ck-darwin-arm64.zip",
            "ck",
        ),
        (AlphaTarget::LinuxX64, "linux-x64", "ck-linux-x64.zip", "ck"),
        (
            AlphaTarget::LinuxArm64,
            "linux-arm64",
            "ck-linux-arm64.zip",
            "ck",
        ),
        (
            AlphaTarget::WindowsX64,
            "windows-x64",
            "ck-windows-x64.zip",
            "ck.exe",
        ),
        (
            AlphaTarget::WindowsArm64,
            "windows-arm64",
            "ck-windows-arm64.zip",
            "ck.exe",
        ),
    ] {
        let path = format!("/subc-core-v1.2.4/{name}");
        let fixture = Fixture::serve(|base| {
            let mut doc = index(base);
            let core = &mut doc["components"]["core"];
            core["version"] = json!("1.2.4");
            core["release"] = json!("subc-core-v1.2.4");
            let decoy_target = if label == "linux-x64" {
                "linux-arm64"
            } else {
                "linux-x64"
            };
            core["assets"] = json!({
                (decoy_target): {"ck": asset(format!("{base}/wrong-target.zip"), b"wrong target")},
                (label): {
                    "ck-subc": asset(format!("{base}/wrong-binary.zip"), b"wrong binary"),
                    "ck": asset(format!("{base}{path}"), ARCHIVE),
                },
            });
            let (bytes, signature) = signed(doc);
            let path = path.clone();
            move |requested, mut socket| match requested {
                "/index" => respond_index(&mut socket, &bytes, signature.as_deref()),
                requested if requested == path => small_archive(&mut socket),
                _ => panic!("selected wrong asset: {requested}"),
            }
        });
        let (mut file, metadata) = fixture.fetch(target, DEADLINE).unwrap().into_parts();
        fixture.assert_requests(&["/index", &path]);
        assert_eq!(metadata.root_name, root);
        assert_eq!(metadata.version, "1.2.4");
        assert_eq!(metadata.archive_sha256, digest(ARCHIVE));
        assert_eq!(metadata.executable_sha256, EXECUTABLE_SHA256);
        assert!(metadata.preserve_test_source);
        assert_eq!(file.stream_position().unwrap(), 0);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, ARCHIVE);
    }
}

#[test]
fn refuses_untrusted_or_unusable_index_before_any_archive_fetch() {
    let control = serve_index(|base| signed(index(base)), small_archive);
    assert!(control.fetch(AlphaTarget::LinuxX64, DEADLINE).is_ok());
    control.assert_requests(&["/index", ARCHIVE_PATH]);

    for (case, expected) in [
        ("stale", "index_stale"),
        ("bad signature", "index_signature_invalid"),
        ("missing signature", "no valid signature"),
        ("malformed signature", "index_signature_invalid"),
        ("wrong target", "has no ck for linux-x64"),
        ("downgrade", "older than this bootstrap"),
        ("prerelease downgrade", "older than this bootstrap"),
        ("wrong tag", "tag does not match"),
        ("ambiguous ck", "duplicate field `ck`"),
    ] {
        let fixture = serve_index(
            |base| {
                let mut doc = index(base);
                match case {
                    "stale" => {
                        doc["generated_at_ms"] =
                            json!(unix_now_ms() - INDEX_FRESHNESS.as_millis() as u64 - 1000);
                    }
                    "wrong target" => {
                        let ck = row(&mut doc).take();
                        doc["components"]["core"]["assets"] = json!({"linux-arm64": {"ck": ck}});
                    }
                    "downgrade" | "prerelease downgrade" => {
                        let version = if case == "downgrade" {
                            "1.2.2"
                        } else {
                            "1.2.3-rc.1"
                        };
                        doc["components"]["core"]["version"] = json!(version);
                        doc["components"]["core"]["release"] =
                            json!(format!("subc-core-v{version}"));
                    }
                    "wrong tag" => doc["components"]["core"]["release"] = json!("subc-core-v9.0.0"),
                    "ambiguous ck" => {
                        let ck = row(&mut doc).to_string();
                        let bytes = doc
                            .to_string()
                            .replacen("\"ck\":", &format!("\"ck\":{ck},\"ck\":"), 1)
                            .into_bytes();
                        let signature = sign(&bytes);
                        return (bytes, Some(signature));
                    }
                    _ => {}
                }
                let (bytes, signature) = signed(doc);
                let signature = match case {
                    "bad signature" => Some(
                        STANDARD.encode(SigningKey::from_bytes(&[7; 32]).sign(&bytes).to_bytes()),
                    ),
                    "missing signature" => None,
                    "malformed signature" => Some("not-base64".into()),
                    _ => signature,
                };
                (bytes, signature)
            },
            small_archive,
        );
        let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
        assert!(error.detail().contains(expected), "{case}: {error}");
        fixture.assert_requests(&["/index"]);
    }
}

#[test]
fn refuses_missing_malformed_or_oversized_signed_asset_fields_before_fetch() {
    for (field, invalid_values) in [
        (
            "url",
            vec![
                json!("../ck.zip"),
                json!("http://localhost:65536/ck.zip"),
                json!("file:///ck.zip"),
                json!(3),
            ],
        ),
        ("sha256", vec![json!("0"), json!("AB".repeat(32)), json!(9)]),
        (
            "bytes",
            vec![json!(0), json!("12"), json!(-1), json!(134_217_729)],
        ),
        ("executable_sha256", vec![json!("gg".repeat(32)), json!(3)]),
    ] {
        for value in std::iter::once(None).chain(invalid_values.into_iter().map(Some)) {
            let fixture = serve_index(
                |base| {
                    let mut doc = index(base);
                    let row = row(&mut doc).as_object_mut().unwrap();
                    if let Some(value) = &value {
                        row.insert(field.into(), value.clone());
                    } else {
                        row.remove(field);
                    }
                    signed(doc)
                },
                small_archive,
            );
            assert!(
                fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).is_err(),
                "{field}={value:?}"
            );
            fixture.assert_requests(&["/index"]);
        }
    }
    let control = serve_index(|base| signed(index(base)), small_archive);
    assert!(control.fetch(AlphaTarget::LinuxX64, DEADLINE).is_ok());
    control.assert_requests(&["/index", ARCHIVE_PATH]);
}

#[test]
fn allows_loopback_redirects_but_refuses_off_loopback_sources_and_redirects() {
    let control = Fixture::serve(|base| {
        let (bytes, signature) = signed(index(base));
        let redirected_index = format!("{}/signed-index", base.replace("127.0.0.1", "localhost"));
        move |path, mut socket| match path {
            "/index" => redirect(&mut socket, &redirected_index),
            "/signed-index" => respond_index(&mut socket, &bytes, signature.as_deref()),
            ARCHIVE_PATH => redirect(&mut socket, "/archive"),
            "/archive" => small_archive(&mut socket),
            _ => panic!("unexpected request {path}"),
        }
    });
    assert!(control.fetch(AlphaTarget::LinuxX64, DEADLINE).is_ok());
    control.assert_requests(&["/index", "/signed-index", ARCHIVE_PATH, "/archive"]);

    // Use a host forbidden by the fixture policy. The resolver must reject it
    // itself, rather than passing it to system name resolution or a proxy.
    let off_loopback = "http://127.0.0.2:1/forbidden";
    assert!(fixture_source(Some(off_loopback), Some(&key()), DEADLINE).is_err());
    assert!(fixture_source(Some(&format!("{}/index", control.base)), None, DEADLINE).is_err());
    assert!(fixture_source(None, Some(&key()), DEADLINE).is_err());
    assert!(fixture_source(
        Some(&format!("{}/index", control.base)),
        Some("bad key"),
        DEADLINE
    )
    .is_err());
    control.assert_requests(&["/index", "/signed-index", ARCHIVE_PATH, "/archive"]);

    let fixture = serve_index(
        |base| {
            let mut doc = index(base);
            row(&mut doc)["url"] = json!(off_loopback);
            signed(doc)
        },
        small_archive,
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(error.detail().contains("must be loopback"), "{error}");
    fixture.assert_requests(&["/index"]);

    let fixture = Fixture::serve(|_| {
        move |path, mut socket| {
            assert_eq!(path, "/index");
            redirect(&mut socket, off_loopback);
        }
    });
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(error.detail().contains("redirect left loopback"), "{error}");
    fixture.assert_requests(&["/index"]);

    let fixture = serve_index(
        |base| signed(index(base)),
        move |socket| redirect(socket, off_loopback),
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(error.detail().contains("redirect left loopback"), "{error}");
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);
}

#[test]
fn redirect_limit_and_index_failure_refuse_without_fallback() {
    let fixture = Fixture::serve(|_| {
        |path, mut socket| {
            assert_eq!(path, "/index");
            redirect(&mut socket, "/index");
        }
    });
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(error.detail().contains("too many redirects"), "{error}");
    fixture.assert_requests(&["/index"; 11]);

    let fixture = Fixture::serve(|_| {
        |path, mut socket| {
            assert_eq!(path, "/index");
            socket
                .write_all(
                    b"HTTP/1.1 503 Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .unwrap();
        }
    });
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(error.detail().contains("503"), "{error}");
    fixture.assert_requests(&["/index"]);
}

fn start_chunked(socket: &mut TcpStream) {
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
}

fn chunk(socket: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    write!(socket, "{:x}\r\n", data.len())?;
    socket.write_all(data)?;
    socket.write_all(b"\r\n")
}

#[test]
fn checks_actual_length_and_hash_after_one_fetch_and_accepts_chunked() {
    let fixture = serve_index(
        |base| signed(index(base)),
        |socket| {
            start_chunked(socket);
            chunk(socket, ARCHIVE).unwrap();
            chunk(socket, b"").unwrap();
        },
    );
    assert!(fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).is_ok());
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);

    for (field, value, expected) in [
        ("bytes", json!(ARCHIVE.len() + 1), "signed byte count"),
        ("sha256", json!("0".repeat(64)), "signed SHA-256"),
    ] {
        let fixture = serve_index(
            |base| {
                let mut doc = index(base);
                row(&mut doc)[field] = value;
                signed(doc)
            },
            small_archive,
        );
        let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
        assert!(error.detail().contains(expected), "{field}: {error}");
        fixture.assert_requests(&["/index", ARCHIVE_PATH]);
    }

    let fixture = serve_index(
        |base| signed(index(base)),
        |socket| {
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                ARCHIVE.len() + 1
            )
            .unwrap();
            socket.write_all(ARCHIVE).unwrap();
        },
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(
        error.detail().contains("could not read the ck archive"),
        "{error}"
    );
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);

    let fixture = serve_index(
        |base| signed(index(base)),
        |socket| {
            write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            chunk(socket, ARCHIVE).unwrap();
            chunk(socket, b"").unwrap();
        },
    );
    let error = fixture.fetch(AlphaTarget::LinuxX64, DEADLINE).unwrap_err();
    assert!(
        error.detail().contains("does not match Content-Length"),
        "{error}"
    );
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);
}

/// The first `ck` has 17 MB. A connection that needs minutes for it is slow, not broken.
#[test]
fn a_slow_download_may_take_longer_than_a_silent_one() {
    const STILL: Duration = Duration::from_millis(900);
    let fixture = serve_index(
        |base| signed(index(base)),
        |socket| {
            start_chunked(socket);
            for part in ARCHIVE.chunks(ARCHIVE.len().div_ceil(10)) {
                thread::sleep(STILL / 6);
                chunk(socket, part).unwrap();
            }
            chunk(socket, b"").unwrap();
        },
    );
    let started = std::time::Instant::now();
    fixture.fetch(AlphaTarget::LinuxX64, STILL).unwrap();
    assert!(started.elapsed() > STILL);
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);
}

#[test]
fn a_long_download_is_reported_at_most_twice_a_second() {
    let fixture = serve_index(
        |base| signed(index(base)),
        |socket| {
            start_chunked(socket);
            for part in ARCHIVE.chunks(1) {
                thread::sleep(Duration::from_millis(60));
                chunk(socket, part).unwrap();
            }
            chunk(socket, b"").unwrap();
        },
    );
    let mut heard = Vec::new();
    let started = std::time::Instant::now();
    fetch_for_target(
        staging(&fixture.stage),
        &fixture.source(DEADLINE),
        AlphaTarget::LinuxX64,
        VERSION,
        &mut |done, total| heard.push((done, total)),
    )
    .unwrap();
    let half_seconds = started.elapsed().as_millis() / 500;
    let all = ARCHIVE.len() as u64;
    assert_eq!(heard.first(), Some(&(0, all)));
    assert_eq!(heard.last(), Some(&(all, all)));
    assert!(heard.is_sorted(), "{heard:?}");
    assert!(
        heard.iter().any(|(done, _)| (1..all).contains(done)),
        "{heard:?}"
    );
    // One at zero and one at the end come in any case.
    assert!(heard.len() as u128 <= half_seconds + 2, "{heard:?}");
}

#[test]
fn a_download_that_broke_off_starts_again() {
    let tries = std::sync::atomic::AtomicU32::new(0);
    let fixture = serve_index(
        |base| signed(index(base)),
        move |socket| {
            if tries.fetch_add(1, Ordering::Relaxed) == 0 {
                start_chunked(socket);
                chunk(socket, &ARCHIVE[..1]).unwrap();
                thread::sleep(Duration::from_millis(650));
            } else {
                small_archive(socket);
            }
        },
    );
    let mut source = fixture.source(Duration::from_millis(300));
    source.retries = 1;
    let mut heard = Vec::new();
    let fetched = fetch_for_target(
        staging(&fixture.stage),
        &source,
        AlphaTarget::LinuxX64,
        VERSION,
        &mut |done, total| heard.push((done, total)),
    );
    let (mut file, _) = fetched.unwrap().into_parts();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, ARCHIVE, "nothing of the first try is left");
    let all = ARCHIVE.len() as u64;
    assert_eq!(heard, [(0, all), (0, all), (all, all)]);
    fixture.assert_requests(&["/index", ARCHIVE_PATH, ARCHIVE_PATH]);
}

#[test]
fn silence_ends_the_archive_download() {
    let fixture = serve_index(
        |base| signed(index(base)),
        |socket| {
            start_chunked(socket);
            chunk(socket, &ARCHIVE[..1]).unwrap();
            thread::sleep(Duration::from_millis(650));
        },
    );
    let error = fixture
        .fetch(AlphaTarget::LinuxX64, Duration::from_millis(300))
        .unwrap_err();
    assert!(
        error.detail().contains("could not read the ck archive") && error.detail().contains("time"),
        "{error}"
    );
    fixture.assert_requests(&["/index", ARCHIVE_PATH]);
}

#[test]
fn accepts_exactly_128_mib_and_stops_chunked_oversend_at_the_actual_byte_cap() {
    const LIMIT: u64 = 134_217_728;
    const BLOCK: &[u8] = &[0; 128 * 1024];
    let mut sha = Sha256::new();
    for _ in 0..LIMIT / BLOCK.len() as u64 {
        sha.update(BLOCK);
    }
    let expected = format!("{:x}", sha.finalize());

    for oversend in [false, true] {
        let fixture = serve_index(
            |base| {
                let mut doc = index(base);
                let ck = row(&mut doc);
                ck["bytes"] = json!(LIMIT);
                ck["sha256"] = json!(expected);
                signed(doc)
            },
            move |socket| {
                start_chunked(socket);
                for _ in 0..LIMIT / BLOCK.len() as u64 {
                    chunk(socket, BLOCK).unwrap();
                }
                if oversend {
                    // The client must stop even though the response still has payload.
                    let _ = chunk(socket, BLOCK);
                } else {
                    chunk(socket, b"").unwrap();
                }
            },
        );
        // A debug build on a loaded machine can need more than DEADLINE to hash this much.
        let result = fixture.fetch(AlphaTarget::LinuxX64, 6 * DEADLINE);
        if oversend {
            assert!(result
                .unwrap_err()
                .detail()
                .contains("exceeds the download limit"));
        } else {
            let (mut file, metadata) = result.unwrap().into_parts();
            assert_eq!(file.metadata().unwrap().len(), LIMIT);
            assert_eq!(file.stream_position().unwrap(), 0);
            assert_eq!(metadata.archive_sha256, expected);
        }
        fixture.assert_requests(&["/index", ARCHIVE_PATH]);
    }

    let selected = SelectedArchive {
        url: http_uri("http://localhost/unused").unwrap(),
        source_url: None,
        version: VERSION.into(),
        root_name: "unused",
        bytes: LIMIT,
        archive_sha256: expected,
        executable_sha256: EXECUTABLE_SHA256.into(),
    };
    let mut source = io::repeat(0).take(LIMIT + 2);
    let error = read_archive(&mut source, io::sink(), None, &selected).unwrap_err();
    assert!(
        error.detail().contains("exceeds the download limit"),
        "{error}"
    );
    assert_eq!(source.limit(), 1, "the (cap + 2)th byte must remain unread");
}

#[cfg(unix)]
#[test]
fn real_fixture_source_fetches_without_path_tools_or_environment_proxy() {
    const TARGET: &str = "BOOTSTRAP_ARCHIVE_TEST_TARGET";
    if let Some(target) = std::env::var_os(TARGET) {
        let target = AlphaTarget::ALL
            .into_iter()
            .find(|t| t.label() == target)
            .unwrap();
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open("archive")
            .unwrap();
        let verified = if PlatformObservation::current() == PlatformObservation::Supported(target) {
            fetch(file, true, &mut |_, _| {})
        } else {
            fetch_for_platform(file, true, Some(target), &mut |_, _| {})
        };
        let (_, metadata) = verified.unwrap().into_parts();
        assert_eq!(metadata.version, env!("CARGO_PKG_VERSION"));
        assert!(metadata.preserve_test_source);
        return;
    }
    let PlatformObservation::Supported(host) = PlatformObservation::current() else {
        return;
    };
    real_fixture_fetch(host, TARGET);
    // Rosetta selects the Mac's native arm64 packages. Exercise the Intel
    // bootstrap's stricter inventory check even on a non-Intel host.
    if host != AlphaTarget::DarwinX64 {
        real_fixture_fetch(AlphaTarget::DarwinX64, TARGET);
    }
}

#[cfg(unix)]
fn real_fixture_fetch(target: AlphaTarget, target_env: &str) {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    let version = env!("CARGO_PKG_VERSION");
    let path = format!("/subc-core-v{version}/ck-{}.zip", target.label());
    let fixture = Fixture::serve(|base| {
        let mut doc = index(base);
        if target == AlphaTarget::DarwinX64 {
            list_intel_setup_assets(&mut doc, base);
        }
        let core = &mut doc["components"]["core"];
        core["version"] = json!(version);
        core["release"] = json!(format!("subc-core-v{version}"));
        core["assets"]
            .as_object_mut()
            .unwrap()
            .entry(target.label())
            .or_insert_with(|| json!({}))["ck"] = asset(format!("{base}{path}"), ARCHIVE);
        let (bytes, signature) = signed(doc);
        let path = path.clone();
        move |request, mut socket| match request {
            "/index" => respond_index(&mut socket, &bytes, signature.as_deref()),
            request if request == path => small_archive(&mut socket),
            _ => panic!("unexpected request {request}"),
        }
    });
    for tool in ["curl", "powershell.exe"] {
        let path = fixture.stage.join(tool);
        fs::write(&path, "#!/bin/sh\nprintf invoked > sentinel\nexit 19\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            &format!(
                "{}::real_fixture_source_fetches_without_path_tools_or_environment_proxy",
                module_path!().split_once("::").unwrap().1
            ),
        ])
        .current_dir(fixture.stage.path())
        .env(target_env, target.label())
        .env("HOME", fixture.stage.path())
        .env("XDG_DATA_HOME", fixture.stage.join("data"))
        .env("XDG_CONFIG_HOME", fixture.stage.join("config"))
        .env("PATH", fixture.stage.path())
        .env("CK_RELEASE_INDEX_URL", format!("{}/index", fixture.base))
        .env("CK_TEST_RELEASE_INDEX_PUBKEY", key());
    for proxy in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        child.env(proxy, "http://127.0.0.1:1");
    }
    let output = child
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}: {output:?}", target.label());
    fixture.assert_requests(&["/index", &path]);
    assert!(!fixture.stage.join("sentinel").exists());
}

#[cfg(unix)]
fn list_intel_setup_assets(doc: &mut Value, base: &str) {
    use crate::setup::{components, local_mcp};
    let target = AlphaTarget::DarwinX64;
    // Intel preflight expects these packages in the list, but the bootstrap
    // must not fetch any of them except ck.
    let placeholder = |name| asset(format!("{base}/unused/{name}.zip"), b"not downloaded");
    for part in Component::ALL {
        if part == Component::Synapse {
            continue;
        }
        let assets = components::required_setup_assets(part, target)
            .map(|name| (name.to_owned(), placeholder(name)))
            .collect::<serde_json::Map<_, _>>();
        doc["components"][part.label()] = json!({
            "version": VERSION, "release": format!("v{VERSION}"),
            "assets": { (target.label()): assets },
        });
    }
    for &name in local_mcp::programs(target) {
        doc["components"]["core"]["assets"][target.label()][name] = placeholder(name);
    }
}
