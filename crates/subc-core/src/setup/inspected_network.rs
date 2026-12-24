//! Whether a program on this computer or in its network opens encrypted
//! connections and closes them again with a certificate of its own.
//!
//! The computer's own list of certificates accepts such a program, so Setup's
//! downloads with the system's `curl` work. The modules know only the list
//! built into them, and none of their connections succeed. One request with
//! each list tells this apart from every other network problem.

use std::{
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use rustls::CertificateError;
use ureq::{http::Uri, tls::RootCerts, Agent, Proxy};

use super::{bootstrap_index::tls_config, runtime::powershell_command};

pub(crate) const SENTENCE: &str = "A program on this computer or in its network inspects encrypted connections. CortexKit doesn't support that yet, so signing in and answers from AI providers fail.";
pub(crate) const HINT: &str = "Exclude CortexKit's programs from the inspection (antivirus programs call it \"HTTPS scanning\"), or ask your company's IT for an exception.";

/// `ck doctor` measures the service's CPU use for three seconds anyway, so a
/// network that never answers doesn't make it slower.
const OWN_LIMIT: Duration = Duration::from_secs(3);
const SYSTEM_LIMIT: Duration = Duration::from_secs(5);
/// Both requests, with time to end the second one.
pub(crate) const LIMIT: Duration = Duration::from_secs(10);
const _: () = assert!(OWN_LIMIT.as_secs() + SYSTEM_LIMIT.as_secs() < LIMIT.as_secs());

/// The technical reason, for a log, if encrypted connections are inspected.
/// `None` also when that can't be told, for example without a network.
pub(crate) fn find() -> Option<String> {
    // Setup's `curl` and the modules use a proxy from the environment, so ask
    // over the same way.
    let own = own_client(RootCerts::WebPki, Proxy::try_from_env());
    probe(address()?, own, |url| {
        answers_within(&mut system_request(url), SYSTEM_LIMIT)
    })
}

#[cfg(not(feature = "test-support"))]
fn address() -> Option<Uri> {
    super::bootstrap_index::http_uri("https://cortexkit.io/releases/v1/health").ok()
}

/// Test builds never ask the real server. Without an address from the test
/// they ask nobody.
#[cfg(feature = "test-support")]
fn address() -> Option<Uri> {
    let url = std::env::var("CK_TEST_INSPECTED_NETWORK_URL").ok()?;
    super::bootstrap_index::http_uri(&url)
        .ok()
        .filter(|url| super::bootstrap_index::loopback_host(url).is_some())
}

fn own_client(roots: RootCerts, proxy: Option<Proxy>) -> Agent {
    Agent::new_with_config(
        Agent::config_builder()
            .proxy(proxy)
            .max_redirects(0)
            .timeout_global(Some(OWN_LIMIT))
            .tls_config(tls_config(roots))
            .build(),
    )
}

fn probe(url: Uri, own: Agent, system_answers: impl FnOnce(&str) -> bool) -> Option<String> {
    let error = unknown_issuer(own, url.clone())?;
    let url = url.to_string();
    system_answers(&url).then(|| {
        format!(
            "{url}: {error}; the system's download program accepts the certificate, \
             so a program inspects encrypted connections"
        )
    })
}

fn unknown_issuer(own: Agent, url: Uri) -> Option<String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    // ureq applies its limit to each read of the handshake. Waiting here bounds
    // the whole request. The answer's body is never read.
    thread::spawn(move || {
        let _ = sender.send(own.get(url).call().err());
    });
    let error = receiver.recv_timeout(OWN_LIMIT).ok()??;
    is_unknown_issuer(&error).then(|| error.to_string())
}

fn is_unknown_issuer(error: &ureq::Error) -> bool {
    let error = match error {
        ureq::Error::Rustls(error) => Some(error),
        // rustls reports a failed handshake as an I/O error around its own.
        ureq::Error::Io(error) => error.get_ref().and_then(|inner| inner.downcast_ref()),
        _ => None,
    };
    matches!(
        error,
        Some(rustls::Error::InvalidCertificate(
            CertificateError::UnknownIssuer
        ))
    )
}

fn system_request(url: &str) -> Command {
    if cfg!(windows) {
        windows_request(url)
    } else {
        unix_request(url)
    }
}

/// Every HTTP status counts as an answer: it proves that `curl` accepted the
/// certificate.
fn unix_request(url: &str) -> Command {
    let mut command = Command::new("curl");
    // The person's `.curlrc` could name a file to write to.
    command
        .args(["--disable", "--silent", "--max-time"])
        .arg(SYSTEM_LIMIT.as_secs().to_string())
        .arg(url);
    command
}

/// `Invoke-WebRequest` throws on an HTTP error status, which is an answer too.
const WINDOWS_SCRIPT: &str = "$ProgressPreference = 'SilentlyContinue'; try { $null = Invoke-WebRequest -Uri $env:CK_URL -UseBasicParsing -MaximumRedirection 0 -TimeoutSec ([int]$env:CK_TIMEOUT_SECS) } catch { if (-not $_.Exception.Response) { exit 1 } }; exit 0";

fn windows_request(url: &str) -> Command {
    let mut command = powershell_command();
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", WINDOWS_SCRIPT])
        .env("CK_URL", url)
        .env("CK_TIMEOUT_SECS", SYSTEM_LIMIT.as_secs().to_string());
    command
}

/// `powershell.exe` alone can need longer to start than the request may take,
/// so the limit covers the program and not only its request.
fn answers_within(command: &mut Command, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/common/inspecting_program/mod.rs"]
mod inspecting_program;

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, net::TcpListener};

    use ureq::tls::Certificate;

    use super::{
        inspecting_program::{Server, AUTHORITY, EXPIRED, VALID},
        *,
    };

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

    /// The probe's answer, and the addresses that the system's client was asked for.
    fn run(url: &str, roots: RootCerts, system_answers: bool) -> (Option<String>, Vec<String>) {
        let asked = RefCell::new(Vec::new());
        let found = probe(url.parse().unwrap(), own_client(roots, None), |url| {
            asked.borrow_mut().push(url.to_owned());
            system_answers
        });
        (found, asked.into_inner())
    }

    fn trusting_the_authority() -> RootCerts {
        RootCerts::from(vec![Certificate::from_der(AUTHORITY).to_owned()])
    }

    fn assert_silent(url: &str, roots: RootCerts) {
        assert_eq!(run(url, roots, true), (None, Vec::new()), "{url}");
    }

    #[test]
    fn an_issuer_only_the_system_knows_is_an_inspected_network() {
        let server = Server::start(VALID, OK);
        let (found, asked) = run(&server.url, RootCerts::WebPki, true);
        assert_eq!(asked, [server.url.as_str()]);
        let found = found.expect("the network is inspected");
        assert!(found.contains(&server.url), "{found}");
        assert!(found.contains("UnknownIssuer"), "{found}");
    }

    #[test]
    fn an_issuer_the_system_does_not_know_either_is_not_a_finding() {
        let server = Server::start(VALID, OK);
        let (found, asked) = run(&server.url, RootCerts::WebPki, false);
        assert_eq!(found, None);
        assert_eq!(asked, [server.url.as_str()]);
    }

    #[test]
    fn an_expired_certificate_never_asks_the_system() {
        let server = Server::start(EXPIRED, OK);
        assert_silent(&server.url, trusting_the_authority());
        assert_silent(&server.url, RootCerts::WebPki);
    }

    #[test]
    fn a_trusted_server_never_asks_the_system() {
        let server = Server::start(VALID, OK);
        assert_silent(&server.url, trusting_the_authority());
        let failing = Server::start(
            VALID,
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        assert_silent(&failing.url, trusting_the_authority());
    }

    #[test]
    fn a_redirect_is_an_answer_and_is_not_followed() {
        let elsewhere = Server::start(VALID, OK);
        let redirecting = Server::start(
            VALID,
            &format!(
                "HTTP/1.1 302 Found\r\nlocation: {}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                elsewhere.url
            ),
        );
        assert_silent(&redirecting.url, trusting_the_authority());
        assert_eq!((redirecting.connections(), elsewhere.connections()), (1, 0));
    }

    #[test]
    fn a_refused_connection_never_asks_the_system() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        drop(listener);
        assert_silent(&url, RootCerts::WebPki);
    }

    #[test]
    fn a_server_that_never_answers_ends_the_probe_in_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let start = Instant::now();
        assert_silent(
            &format!("https://{}/", listener.local_addr().unwrap()),
            RootCerts::WebPki,
        );
        assert!(start.elapsed() < LIMIT, "{:?}", start.elapsed());
    }

    #[test]
    fn a_name_that_does_not_resolve_never_asks_the_system() {
        // A label may have 63 characters. The system refuses a longer one by
        // itself, so this test sends no question to a name server.
        let url = format!("https://{}.invalid/", "a".repeat(64));
        assert_silent(&url, RootCerts::WebPki);
    }

    #[test]
    fn a_test_build_asks_nobody_unless_the_test_names_an_address() {
        assert_eq!(address(), None);
    }

    #[test]
    fn the_system_request_is_bounded_and_names_no_file() {
        let url = "https://127.0.0.1/health";
        let arguments = |command: &Command| {
            command
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let unix = unix_request(url);
        assert_eq!(unix.get_program(), "curl");
        assert_eq!(
            arguments(&unix),
            ["--disable", "--silent", "--max-time", "5", url]
        );

        let windows = windows_request(url);
        assert_eq!(windows.get_program(), "powershell.exe");
        assert!(!WINDOWS_SCRIPT.contains("-OutFile"));
        let environment = windows
            .get_envs()
            .map(|(name, value)| (name.to_str().unwrap(), value.unwrap().to_str().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(environment, [("CK_TIMEOUT_SECS", "5"), ("CK_URL", url)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_system_request_is_ended() {
        let start = Instant::now();
        assert!(!answers_within(
            Command::new("/bin/sleep").arg("60"),
            Duration::from_millis(200)
        ));
        assert!(start.elapsed() < Duration::from_secs(30));
        assert!(answers_within(&mut Command::new("true"), SYSTEM_LIMIT));
        assert!(!answers_within(&mut Command::new("false"), SYSTEM_LIMIT));
    }
}
