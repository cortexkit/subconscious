//! The first download where a program inspects encrypted connections. The real
//! `ck` asks a local server whose authority the built-in list doesn't know.
//! `SSL_CERT_FILE` stands in for the computer's own list.

use super::*;
use inspecting_program::{Server, AUTHORITY_FILE, EXPIRED, VALID};

const SENTENCE: &str = "CortexKit couldn't be downloaded. A program on this computer or in its network inspects encrypted connections, but its certificate can't be found on this computer's list. Ask the administrator to add it there, then try again.";

/// The error of a download from a server with this certificate.
fn error(certificate: &'static [u8], computers_list: &Path) -> Value {
    let server = Server::start(
        certificate,
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
    );
    let mut fixture = EntryFixture::new();
    fixture.index.url = server.url.clone();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
    command
        .env("SSL_CERT_FILE", computers_list)
        .env_remove("SSL_CERT_DIR");
    let output = fixture.run_with(&mut command, &ENTRY);
    assert_exit(&output, 2);
    text(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["type"] == "error")
        .unwrap()
}

#[test]
fn a_certificate_from_the_computers_list_lets_the_download_through() {
    // The answer came through; it just isn't a signed list.
    let error = error(VALID, Path::new(AUTHORITY_FILE));
    assert_eq!(error["code"], "list_unusable", "{error}");
    assert_eq!(
        error["detail"], "the release index has no valid signature header",
        "{error}"
    );
}

#[test]
fn an_expired_certificate_is_refused_whatever_the_computers_list_says() {
    let error = error(EXPIRED, Path::new(AUTHORITY_FILE));
    assert_eq!(error["code"], "download_failed", "{error}");
    assert_ne!(error["sentence"], SENTENCE);
    assert!(
        error["detail"].as_str().unwrap().contains("expired"),
        "{error}"
    );
}

#[test]
fn an_authority_nobody_knows_stops_the_download_and_names_the_administrator() {
    let folder = TempDir::new("setup-without-certificates");
    let error = error(VALID, &folder.path().join("missing.pem"));
    assert_eq!(error["code"], "download_failed", "{error}");
    assert_eq!(error["retry"], true, "{error}");
    assert_eq!(error["sentence"], SENTENCE);
}

/// Opening a FIFO that nobody writes to waits forever, as macOS's certificate
/// service can.
#[cfg(unix)]
#[test]
fn a_computers_list_that_never_answers_stops_the_download_in_time() {
    use std::time::{Duration, Instant};

    let folder = TempDir::new("setup-hanging-certificates");
    let fifo = folder.path().join("hanging.pem");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let start = Instant::now();
    let error = error(VALID, &fifo);
    let waited = start.elapsed();
    assert!(waited >= Duration::from_secs(3), "{waited:?}");
    assert!(waited < Duration::from_secs(20), "{waited:?}");
    assert_eq!(error["sentence"], SENTENCE);
}
