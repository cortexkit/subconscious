//! Requests that `ck` itself sends to the internet.
//!
//! Some antivirus programs and company networks open encrypted connections and
//! close them again with a certificate of their own, which only the computer's
//! own list knows. A request uses the built-in list first. Only if nobody on it
//! signed the certificate, it's sent once more with both lists, so on an
//! ordinary computer the operating system's certificate service is never asked.
//!
//! Every connection takes the proxy that is set on this computer, if one is.
//!
//! Setup's other downloads run the system's `curl` or PowerShell instead.

use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use cortexkit_tls::proxy::{connect_over, ProxyError, ProxyKind};
use rustls::{pki_types::CertificateDer, CertificateError};
use ureq::{
    config::Config,
    http::{HeaderName, Response, Uri},
    tls::{Certificate, RootCerts, TlsConfig, TlsProvider},
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{
            time::Duration as WaitTime, Buffers, ConnectionDetails, Connector, NextTimeout,
            RustlsConnector, TcpConnector, Transport, TransportAdapter,
        },
    },
    Agent, Body,
};

use super::proxy::{self, ProxyFailure};

/// Gives the built-in list and the computer's list as one.
type BothLists = fn() -> Vec<CertificateDer<'static>>;

pub fn tls_config(roots: RootCerts) -> TlsConfig {
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(roots)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .build()
}

/// An agent whose connections take the proxy that is set on this computer.
///
/// `config` has to say `proxy(None)`: `ureq` would read the variables by itself, take
/// the same proxy for every server and know nothing of the computer's settings.
pub fn agent(config: Config) -> Agent {
    agent_with_names(config, DefaultResolver::default())
}

/// `names` finds the addresses of proxies and of servers that go direct.
pub(super) fn agent_with_names(config: Config, names: impl Resolver) -> Agent {
    debug_assert!(config.proxy().is_none());
    Agent::with_parts(config, connector(names), NamesLater)
}

/// Like [`agent`], and no connection stands still for longer than `still`.
pub(super) fn agent_that_notices_silence(config: Config, still: Duration) -> Agent {
    debug_assert!(config.proxy().is_none());
    Agent::with_parts(
        config,
        connector(DefaultResolver::default()).chain(NoticeSilence(still)),
        NamesLater,
    )
}

fn connector(names: impl Resolver) -> impl Connector {
    ProxyConnector {
        names: Box::new(names),
        tcp: TcpConnector::default(),
    }
    .chain(RustlsConnector::default())
}

/// Gives up on a connection that delivers or takes nothing for this long. The
/// limits of `ureq` count the whole answer, and nobody knows how long a slow
/// connection needs for that.
#[derive(Debug)]
pub(super) struct NoticeSilence(pub(super) Duration);

impl<In: Transport> Connector<In> for NoticeSilence {
    type Out = NoticingSilence<In>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        connection: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(connection.map(|connection| NoticingSilence {
            connection,
            still: self.0,
        }))
    }
}

#[derive(Debug)]
pub(super) struct NoticingSilence<In> {
    connection: In,
    still: Duration,
}

impl<In> NoticingSilence<In> {
    fn limit(&self, mut timeout: NextTimeout) -> NextTimeout {
        let still = WaitTime::from(self.still);
        if timeout.after > still {
            timeout.after = still;
        }
        timeout
    }
}

impl<In: Transport> Transport for NoticingSilence<In> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.connection.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = self.limit(timeout);
        self.connection.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = self.limit(timeout);
        self.connection.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.connection.is_open()
    }

    fn is_tls(&self) -> bool {
        self.connection.is_tls()
    }
}

/// `ureq` looks for the server's address before it connects. Behind a proxy that
/// often fails, because only the proxy knows the internet's names, so the connector
/// does it, and only for a direct connection.
#[derive(Debug)]
struct NamesLater;

impl Resolver for NamesLater {
    fn resolve(
        &self,
        _: &Uri,
        _: &Config,
        _: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        Ok(self.empty())
    }
}

/// Asks for the proxy of each connection, so a redirect to another server gets the
/// one of that server. If the proxy fails, so does the connection.
#[derive(Debug)]
struct ProxyConnector {
    names: Box<dyn Resolver>,
    tcp: TcpConnector,
}

impl ProxyConnector {
    fn open(&self, details: &ConnectionDetails, uri: &Uri) -> Result<impl Transport, ureq::Error> {
        let addrs = self.names.resolve(uri, details.config, details.timeout)?;
        let there = ConnectionDetails {
            uri,
            addrs,
            config: details.config,
            request_level: details.request_level,
            resolver: details.resolver,
            now: details.now,
            timeout: details.timeout,
            current_time: Arc::clone(&details.current_time),
            run_connector: Arc::clone(&details.run_connector),
        };
        self.tcp
            .connect(&there, None::<()>)?
            .ok_or(ureq::Error::ConnectionFailed)
    }
}

impl Connector<()> for ProxyConnector {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        _: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let set = proxy::for_uri(details.uri);
        let (Some(set), Some((_, host, port))) = (set, proxy::target_of(details.uri)) else {
            return Ok(Some(Box::new(self.open(details, details.uri)?)));
        };
        let failed = |error: ProxyError| ureq::Error::Other(Box::new(set.failure(&error)));
        let not_reached = |error: io::Error| failed(ProxyError::not_reached(&set.proxy, error));

        let address = set.proxy.address();
        if !matches!(address.kind(), ProxyKind::Http | ProxyKind::Socks5) {
            return Err(not_reached(io::ErrorKind::Unsupported.into()));
        }
        let place = if address.host().contains(':') {
            format!("http://[{}]:{}", address.host(), address.port())
        } else {
            format!("http://{}:{}", address.host(), address.port())
        };
        let place = place
            .parse::<Uri>()
            .map_err(|error| not_reached(io::Error::other(error)))?;
        let stream = self
            .open(details, &place)
            .map_err(|error| not_reached(error.into_io()))?;
        let mut stream = TransportAdapter::new(stream);
        stream.set_timeout(details.timeout);
        connect_over(&mut stream, &set.proxy, host, port).map_err(failed)?;
        Ok(Some(Box::new(stream.into_inner())))
    }
}

/// What was wrong with the proxy, if that is why a request failed.
pub(super) fn proxy_failure(error: &ureq::Error) -> Option<&ProxyFailure> {
    match error {
        ureq::Error::Other(error) => error.downcast_ref(),
        _ => None,
    }
}

/// Sends a GET request with `agent`, whose own list decides first. Both requests
/// together, and the reading of the computer's list between them, stay within
/// the agent's global time limit.
pub fn get(
    agent: &Agent,
    url: &Uri,
    header: (HeaderName, &'static str),
) -> Result<Response<Body>, ureq::Error> {
    get_with(agent, url, header, cortexkit_tls::all_roots)
}

fn get_with(
    agent: &Agent,
    url: &Uri,
    (name, value): (HeaderName, &'static str),
    both_lists: BothLists,
) -> Result<Response<Body>, ureq::Error> {
    let start = Instant::now();
    let request = || agent.get(url.clone()).header(&name, value);
    let refused = match request().call() {
        Err(error) if is_unknown_issuer(&error) => error,
        answer => return answer,
    };
    let roots = root_certs(&both_lists());
    let left = match agent.config().timeouts().global {
        Some(limit) => match limit.checked_sub(start.elapsed()) {
            Some(left) if !left.is_zero() => Some(left),
            _ => return Err(refused),
        },
        None => None,
    };
    request()
        .config()
        .tls_config(tls_config(roots))
        .timeout_global(left)
        .build()
        .call()
}

pub(super) fn root_certs(certificates: &[CertificateDer<'_>]) -> RootCerts {
    certificates
        .iter()
        .map(|der| Certificate::from_der(der).to_owned())
        .into()
}

/// Whether the certificate was refused only because nobody on the list signed
/// it. A wrong name, or an expired or damaged certificate, is another error.
pub(super) fn is_unknown_issuer(error: &ureq::Error) -> bool {
    matches!(
        rustls_error(error),
        Some(rustls::Error::InvalidCertificate(
            CertificateError::UnknownIssuer
        ))
    )
}

pub(super) fn rustls_error(error: &ureq::Error) -> Option<&rustls::Error> {
    match error {
        ureq::Error::Rustls(error) => Some(error),
        // rustls reports a failed handshake as an I/O error around its own.
        ureq::Error::Io(error) => error.get_ref().and_then(|inner| inner.downcast_ref()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        thread,
        time::{Duration, Instant},
    };

    use ureq::http::header::ACCEPT;

    use super::*;
    use crate::setup::inspected_network::inspecting_program::{Server, AUTHORITY, EXPIRED, VALID};

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
    const LIMIT: Duration = Duration::from_secs(20);

    fn never_asked() -> Vec<CertificateDer<'static>> {
        panic!("the computer's list was read")
    }

    /// The computer's administrator has added the authority.
    fn with_the_authority() -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(AUTHORITY)]
    }

    /// Nobody has added it. The built-in list, which would be here, doesn't know
    /// it either.
    fn without_the_authority() -> Vec<CertificateDer<'static>> {
        Vec::new()
    }

    fn agent(roots: RootCerts) -> Agent {
        let config = Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(LIMIT))
            .tls_config(tls_config(roots))
            .build();
        super::agent(config)
    }

    fn trusting_the_authority() -> RootCerts {
        root_certs(&[CertificateDer::from(AUTHORITY)])
    }

    fn ask(agent: &Agent, url: &str, both: BothLists) -> Result<Response<Body>, ureq::Error> {
        get_with(
            agent,
            &url.parse().unwrap(),
            (ACCEPT, "application/json"),
            both,
        )
    }

    fn assert_refused(answer: Result<Response<Body>, ureq::Error>, reason: &str) {
        let error = answer.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(is_unknown_issuer(&error), reason == "UnknownIssuer");
    }

    #[test]
    fn an_ordinary_computer_never_reads_its_own_list() {
        let trusted = agent(trusting_the_authority());
        let server = Server::start(VALID, OK);
        assert_eq!(
            ask(&trusted, &server.url, never_asked).unwrap().status(),
            200
        );

        let failing = Server::start(
            VALID,
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        assert!(matches!(
            ask(&trusted, &failing.url, never_asked),
            Err(ureq::Error::StatusCode(503))
        ));
        assert_eq!((server.connections(), failing.connections()), (1, 1));
    }

    #[test]
    fn an_authority_on_the_computers_list_is_accepted_at_the_second_request() {
        let server = Server::start(VALID, OK);
        let answer = ask(&agent(RootCerts::WebPki), &server.url, with_the_authority);
        assert_eq!(answer.unwrap().status(), 200);
        assert_eq!(server.connections(), 2);
    }

    #[test]
    fn an_authority_nobody_knows_is_refused_after_one_more_request() {
        let server = Server::start(VALID, OK);
        assert_refused(
            ask(
                &agent(RootCerts::WebPki),
                &server.url,
                without_the_authority,
            ),
            "UnknownIssuer",
        );
        assert_eq!(server.connections(), 2);
    }

    #[test]
    fn an_expired_certificate_stays_refused() {
        let server = Server::start(EXPIRED, OK);
        assert_refused(
            ask(&agent(trusting_the_authority()), &server.url, never_asked),
            "certificate expired",
        );
        assert_refused(
            ask(&agent(RootCerts::WebPki), &server.url, never_asked),
            "certificate expired",
        );
    }

    /// Sends every name to one server, whose certificate is for 127.0.0.1 and
    /// localhost only.
    #[derive(Debug)]
    struct Everywhere(SocketAddr);

    impl Resolver for Everywhere {
        fn resolve(
            &self,
            _: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            let mut addresses = self.empty();
            addresses.push(self.0);
            Ok(addresses)
        }
    }

    /// Sends the first request to one server and every later one to another.
    #[derive(Debug)]
    struct FirstThen(std::sync::atomic::AtomicBool, SocketAddr, SocketAddr);

    impl Resolver for FirstThen {
        fn resolve(
            &self,
            _: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            let later = self.0.swap(true, std::sync::atomic::Ordering::SeqCst);
            let mut addresses = self.empty();
            addresses.push(if later { self.2 } else { self.1 });
            Ok(addresses)
        }
    }

    #[test]
    fn both_requests_together_keep_the_limit_of_one() {
        let server = Server::start(VALID, OK);
        let url: Uri = server.url.parse().unwrap();
        let first = url.authority().unwrap().as_str().parse().unwrap();
        // It takes connections and never says a word.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let resolver = FirstThen(Default::default(), first, silent.local_addr().unwrap());
        let config = Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(2)))
            .tls_config(tls_config(RootCerts::WebPki))
            .build();
        let agent = agent_with_names(config, resolver);
        let (answer, answered) = std::sync::mpsc::channel();
        let address = server.url.clone();
        thread::spawn(move || {
            let result = ask(&agent, &address, with_the_authority);
            let _ = answer.send(result.map(|_| ()));
        });
        let result = answered
            .recv_timeout(LIMIT)
            .expect("the second request had no limit");
        assert!(matches!(result, Err(ureq::Error::Timeout(_))), "{result:?}");
    }

    #[test]
    fn a_certificate_for_another_name_stays_refused() {
        let server = Server::start(VALID, OK);
        let url: Uri = server.url.parse().unwrap();
        let address = url.authority().unwrap().as_str().parse().unwrap();
        for (roots, both) in [
            (trusting_the_authority(), never_asked as BothLists),
            (RootCerts::WebPki, with_the_authority),
        ] {
            let agent = agent_with_names(agent(roots).config().clone(), Everywhere(address));
            assert_refused(
                ask(&agent, "https://another.example/", both),
                "not valid for name",
            );
        }
    }

    #[test]
    fn both_requests_share_one_time_limit() {
        fn slow() -> Vec<CertificateDer<'static>> {
            thread::sleep(Duration::from_millis(1500));
            with_the_authority()
        }
        let server = Server::start(VALID, OK);
        let config = Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(1)))
            .tls_config(tls_config(RootCerts::WebPki))
            .build();
        let start = Instant::now();
        assert_refused(
            ask(&super::agent(config), &server.url, slow),
            "UnknownIssuer",
        );
        assert!(start.elapsed() < LIMIT);
        assert_eq!(server.connections(), 1);
    }
}
