//! What stands between CortexKit and the internet on this computer: a proxy that
//! doesn't let it through, or a program on this computer or in its network that
//! opens encrypted connections and closes them again with a certificate of its own.
//!
//! CortexKit's programs accept such a program if its certificate is on the
//! computer's own list, and read that list only when the built-in one doesn't
//! know who signed a certificate. One request with each list tells an inspected
//! network apart from every other network problem.

use std::{sync::mpsc, thread, time::Duration};

use ureq::{http::Uri, tls::RootCerts, Agent};

use super::{
    internet::{self, is_unknown_issuer, root_certs, tls_config},
    proxy::{self, ProxyFailure},
};

const ACCEPTED: &str = "A program on this computer or in its network inspects encrypted connections, and CortexKit accepts it because its certificate is on this computer's list.";
const ACCEPTED_HINT: &str = "Whoever runs that program can read what CortexKit sends to the internet, as with your browser.";
/// Also true when the operating system didn't give its list in time.
const UNKNOWN: &str = "A program on this computer or in its network inspects encrypted connections, but CortexKit can't find that program's certificate on this computer's list, so it can't connect to the internet.";
const UNKNOWN_HINT: &str =
    "Ask the administrator to add the certificate to this computer's list, then try again.";

const SCRIPT: &str = "This computer's network settings leave the choice of a proxy to a script or to automatic detection, which CortexKit doesn't use, and it can't connect to the internet without a proxy.";
const SCRIPT_HINT: &str = "If your network has a proxy, set HTTPS_PROXY to its address, such as http://proxy.example:8080, then try again.";

/// The limit for each of the two requests. `ck doctor` measures the service's
/// CPU use for three seconds anyway, so a network that never answers doesn't
/// make it slower.
const REQUEST_LIMIT: Duration = Duration::from_secs(3);
/// A little less for the way to the server, so that a proxy that never answers is
/// named before the request's own limit ends.
const CONNECT_LIMIT: Duration = Duration::from_millis(2500);
/// Both requests, and between them up to three seconds for the computer's list.
pub(crate) const LIMIT: Duration = Duration::from_secs(10);
const _: () = assert!(3 * REQUEST_LIMIT.as_secs() < LIMIT.as_secs());

/// A program inspects encrypted connections.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Inspected {
    /// Its certificate is on the computer's list, so CortexKit's connections work.
    pub(crate) accepted: bool,
    /// The technical reason, for a log.
    pub(crate) reason: String,
}

impl Inspected {
    /// What the network means for the person, and what to know or do about it.
    pub(crate) fn message(&self) -> (&'static str, &'static str) {
        if self.accepted {
            (ACCEPTED, ACCEPTED_HINT)
        } else {
            (UNKNOWN, UNKNOWN_HINT)
        }
    }
}

/// Why CortexKit doesn't reach the internet in the ordinary way.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Obstacle {
    Inspected(Inspected),
    Proxy(ProxyFailure),
    /// Only a script or automatic detection would choose a proxy, and without one
    /// the request failed.
    Script {
        /// The technical reason, for a log.
        reason: String,
    },
}

impl Obstacle {
    /// What it means for the person, and what to know or do about it.
    pub(crate) fn message(&self) -> (String, &str) {
        match self {
            Self::Inspected(inspected) => {
                let (sentence, hint) = inspected.message();
                (sentence.to_owned(), hint)
            }
            Self::Proxy(failure) => (failure.to_string(), &failure.hint),
            Self::Script { .. } => (SCRIPT.to_owned(), SCRIPT_HINT),
        }
    }

    pub(crate) fn reason(&self) -> &str {
        match self {
            Self::Inspected(Inspected { reason, .. })
            | Self::Proxy(ProxyFailure { reason, .. })
            | Self::Script { reason } => reason,
        }
    }

    /// Whether CortexKit's connections fail because of it.
    pub(crate) fn stops(&self) -> bool {
        !matches!(self, Self::Inspected(Inspected { accepted: true, .. }))
    }
}

/// `None` also when it can't be told, for example without a network.
pub(crate) fn find() -> Option<Obstacle> {
    probe(address()?, RootCerts::WebPki, || {
        root_certs(&cortexkit_tls::all_roots())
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
    super::bootstrap_index::http_uri(&url).ok().filter(|url| {
        // A name with this ending is reserved for tests, so only the test's own
        // proxy can lead anywhere.
        super::bootstrap_index::loopback_host(url).is_some()
            || url.host().is_some_and(|host| host.ends_with(".test"))
    })
}

fn probe(
    url: Uri,
    built_in: RootCerts,
    both_lists: impl FnOnce() -> RootCerts,
) -> Option<Obstacle> {
    let Some(answer) = request(url.clone(), built_in) else {
        return without_a_proxy(&url, "no answer in time");
    };
    let error = answer.err()?;
    if let Some(failure) = internet::proxy_failure(&error) {
        let mut failure = failure.clone();
        failure.reason = format!("{url}: {}", failure.reason);
        return Some(Obstacle::Proxy(failure));
    }
    if !is_unknown_issuer(&error) {
        return is_unreachable(&error)
            .then(|| without_a_proxy(&url, &error.to_string()))
            .flatten();
    }
    let accepted = match request(url.clone(), both_lists())? {
        // Every HTTP status proves that the certificate was accepted.
        Ok(()) | Err(ureq::Error::StatusCode(_)) => true,
        Err(error) if is_unknown_issuer(&error) => false,
        Err(_) => return None,
    };
    let list = if accepted {
        "the computer's list has the issuer"
    } else {
        "the computer's list doesn't have the issuer either, or couldn't be read in time"
    };
    Some(Obstacle::Inspected(Inspected {
        accepted,
        reason: format!("{url}: {error}; {list}"),
    }))
}

/// Whether there was no connection to the server at all.
fn is_unreachable(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::HostNotFound | ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed => true,
        // The server was there if its certificate was refused.
        ureq::Error::Io(error) => !error
            .get_ref()
            .is_some_and(|inner| inner.is::<rustls::Error>()),
        _ => false,
    }
}

/// A direct request failed. That's only worth a word if the computer's settings
/// hint at a proxy that CortexKit doesn't find.
fn without_a_proxy(url: &Uri, reason: &str) -> Option<Obstacle> {
    (proxy::only_script() && proxy::for_uri(url).is_none()).then(|| Obstacle::Script {
        reason: format!("{url}: {reason}"),
    })
}

/// `None` without an answer in time.
fn request(url: Uri, roots: RootCerts) -> Option<Result<(), ureq::Error>> {
    let agent = internet::agent(
        Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_LIMIT))
            .timeout_global(Some(REQUEST_LIMIT))
            .tls_config(tls_config(roots))
            .build(),
    );
    let (sender, receiver) = mpsc::sync_channel(1);
    // ureq applies its limit to each read of the handshake. Waiting here bounds
    // the whole request. The answer's body is never read.
    thread::spawn(move || {
        let _ = sender.send(agent.get(url).call().map(drop));
    });
    receiver.recv_timeout(REQUEST_LIMIT).ok()
}

#[cfg(test)]
#[path = "../../tests/common/inspecting_program/mod.rs"]
pub(super) mod inspecting_program;

#[cfg(test)]
mod tests {
    use std::{cell::Cell, net::TcpListener, time::Instant};

    use rustls::pki_types::CertificateDer;

    use super::{
        inspecting_program::{Server, AUTHORITY, EXPIRED, VALID},
        *,
    };

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";

    /// The probe's answer, and whether it read the computer's list.
    fn run(url: &str, built_in: RootCerts, computer: RootCerts) -> (Option<Inspected>, bool) {
        let read = Cell::new(false);
        let found = probe(url.parse().unwrap(), built_in, || {
            read.set(true);
            computer
        });
        let found = found.map(|found| match found {
            Obstacle::Inspected(inspected) => inspected,
            other => panic!("{other:?}"),
        });
        (found, read.get())
    }

    fn trusting_the_authority() -> RootCerts {
        root_certs(&[CertificateDer::from(AUTHORITY)])
    }

    /// Nothing is said, and the computer's list isn't read.
    fn assert_silent(url: &str, built_in: RootCerts) {
        assert_eq!(
            run(url, built_in, trusting_the_authority()),
            (None, false),
            "{url}"
        );
    }

    #[test]
    fn an_issuer_only_the_computer_knows_is_an_accepted_inspection() {
        let server = Server::start(VALID, OK);
        let failing = Server::start(
            VALID,
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        for server in [server, failing] {
            let (found, read) = run(&server.url, RootCerts::WebPki, trusting_the_authority());
            let found = found.expect("the network is inspected");
            assert!(found.accepted && read);
            assert!(found.reason.contains(&server.url), "{found:?}");
            assert!(found.reason.contains("UnknownIssuer"), "{found:?}");
        }
    }

    #[test]
    fn an_issuer_the_computer_does_not_know_either_is_an_unknown_inspection() {
        let server = Server::start(VALID, OK);
        let (found, read) = run(&server.url, RootCerts::WebPki, RootCerts::WebPki);
        let found = found.expect("the network is inspected");
        assert!(!found.accepted && read);
        assert!(found.reason.contains("UnknownIssuer"), "{found:?}");
        assert_eq!(server.connections(), 2);
    }

    #[test]
    fn an_expired_certificate_is_not_a_finding() {
        let server = Server::start(EXPIRED, OK);
        assert_silent(&server.url, trusting_the_authority());
        assert_silent(&server.url, RootCerts::WebPki);
    }

    #[test]
    fn a_trusted_server_never_reads_the_computers_list() {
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
    fn a_refused_connection_is_not_a_finding() {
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
    fn a_name_that_does_not_resolve_is_not_a_finding() {
        // A label may have 63 characters. The system refuses a longer one by
        // itself, so this test sends no question to a name server.
        let url = format!("https://{}.invalid/", "a".repeat(64));
        assert_silent(&url, RootCerts::WebPki);
    }

    #[test]
    fn a_test_build_asks_nobody_unless_the_test_names_an_address() {
        assert_eq!(address(), None);
    }
}
