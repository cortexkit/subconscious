//! Read-only index resolution for the first-install handoff.

use std::{
    ffi::OsString,
    time::{Duration, Instant},
};

use ureq::{
    http::{header, Response, Uri},
    tls::RootCerts,
    Body,
};

use super::{
    archive_source::FailureKind,
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    download_watch::{CONNECT, RETRIES, STILL},
    internet::{self, is_unknown_issuer, tls_config},
    key_list,
    release_index::{
        remaining, unix_now_ms, verify_fresh_index, Signatures, SignedIndex,
        DEFAULT_RELEASE_INDEX_URL, INSTALL_INDEX_DEADLINE, NEXT_SIGNATURE_HEADER, SIGNATURE_HEADER,
    },
};

/// `allow_test_source` is selected by the CLI target, not by an argument or
/// environment variable. The installed and bootstrap executables share the
/// same source and verifier, without reusing ordinary setup's disk downloads.
pub(super) fn fetch(allow_test_source: bool) -> Result<SignedIndex, BootstrapError> {
    Source::current(allow_test_source)?.fetch_index()
}

pub(super) struct Source {
    url: Uri,
    key: Option<[u8; 32]>,
    /// For the list, which is small: its whole answer has a limit.
    agent: ureq::Agent,
    list_deadline: Duration,
    /// For programs: a slow connection may take its time, a silent one may not.
    patient: ureq::Agent,
    /// How often a program's download starts again after it broke off.
    pub(super) retries: u32,
    isolated: bool,
}

#[derive(Clone, Copy)]
struct Waits {
    list: Duration,
    still: Duration,
    retries: u32,
}

impl Source {
    pub(super) fn current(allow_test_source: bool) -> Result<Self, BootstrapError> {
        let waits = Waits {
            list: INSTALL_INDEX_DEADLINE,
            still: STILL,
            retries: RETRIES,
        };
        Self::with_waits(allow_test_source, waits, |name| std::env::var_os(name))
    }

    /// `deadline` holds for the list and for the silence in a download.
    pub(super) fn select(
        allow_test_source: bool,
        deadline: Duration,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, BootstrapError> {
        let waits = Waits {
            list: deadline,
            still: deadline,
            retries: 0,
        };
        Self::with_waits(allow_test_source, waits, env)
    }

    fn with_waits(
        allow_test_source: bool,
        waits: Waits,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, BootstrapError> {
        // `ureq` must not read the proxy variables itself: a test source stays on
        // this computer, and `internet::agent` finds the proxy for the real one.
        let config = || {
            ureq::Agent::config_builder()
                .proxy(None)
                .tls_config(tls_config(RootCerts::WebPki))
        };
        let list = config().timeout_global(Some(waits.list)).build();
        let patient = config().timeout_connect(Some(CONNECT)).build();

        #[cfg(feature = "test-support")]
        if allow_test_source {
            use base64::{engine::general_purpose::STANDARD, Engine as _};
            use ureq::unversioned::transport::Connector as _;
            let url = env("CK_RELEASE_INDEX_URL");
            let key = env("CK_TEST_RELEASE_INDEX_PUBKEY");
            if url.is_some() || key.is_some() {
                let url = url.and_then(|url| url.into_string().ok()).ok_or_else(|| {
                    BootstrapError::unavailable("the test release source needs a loopback URL")
                })?;
                let url = http_uri(url.trim())
                    .map_err(|_| BootstrapError::unavailable("invalid test release index URL"))?;
                if loopback_host(&url).is_none() {
                    return Err(BootstrapError::unavailable(
                        "the test release index URL must be loopback",
                    ));
                }
                let key = key
                    .and_then(|key| STANDARD.decode(key.as_encoded_bytes()).ok())
                    .and_then(|key| key.try_into().ok())
                    .ok_or_else(|| {
                        BootstrapError::unavailable(
                            "the test release source needs a valid test release key",
                        )
                    })?;
                let agent = |config| {
                    ureq::Agent::with_parts(
                        config,
                        ureq::unversioned::transport::DefaultConnector::new()
                            .chain(internet::NoticeSilence(waits.still)),
                        LoopbackResolver,
                    )
                };
                return Ok(Self {
                    url,
                    key: Some(key),
                    agent: agent(list),
                    list_deadline: waits.list,
                    patient: agent(patient),
                    retries: waits.retries,
                    isolated: true,
                });
            }
        }
        #[cfg(not(feature = "test-support"))]
        let _ = (allow_test_source, env);

        Ok(Self {
            url: http_uri(DEFAULT_RELEASE_INDEX_URL).map_err(BootstrapError::unavailable)?,
            key: None,
            agent: internet::agent(list),
            list_deadline: waits.list,
            patient: internet::agent_that_notices_silence(patient, waits.still),
            retries: waits.retries,
            isolated: false,
        })
    }

    pub(super) fn preserves_test_source(&self) -> bool {
        self.isolated
    }

    pub(super) fn fetch_index(&self) -> Result<SignedIndex, BootstrapError> {
        let started = Instant::now();
        let now_ms = unix_now_ms();
        let mut response = self.ask(&self.agent, &self.url)?;
        let url = self.url.to_string();
        let unusable = |error: super::release_index::IndexRefusal| {
            BootstrapError::new(BootstrapErrorClass::ListUnusable, error.to_string())
        };
        let headers = response.headers();
        if !headers.contains_key(SIGNATURE_HEADER) {
            return Err(BootstrapError::new(
                BootstrapErrorClass::ListUnusable,
                "the release index has no valid signature header",
            ));
        }
        let signatures = Signatures::from_headers(
            [SIGNATURE_HEADER, NEXT_SIGNATURE_HEADER]
                .into_iter()
                .flat_map(|name| {
                    headers
                        .get_all(name)
                        .into_iter()
                        .map(move |value| (name, value.to_str().unwrap_or_default()))
                }),
            &url,
        )
        .map_err(unusable)?;
        let bytes = response.body_mut().read_to_vec().map_err(source_error)?;
        if let Some(key) = self.key {
            let index =
                verify_fresh_index(&bytes, &signatures, &url, &[key], now_ms).map_err(unusable)?;
            return Ok(signatures.with_index(bytes, index));
        }
        key_list::index::verify_system(
            bytes,
            signatures,
            &url,
            now_ms,
            remaining(started, self.list_deadline),
        )
        .map_err(unusable)
    }

    /// Starts the download of a program, for as long as something arrives.
    pub(super) fn get(&self, url: &Uri) -> Result<Response<Body>, (FailureKind, BootstrapError)> {
        self.ask_classified(&self.patient, url)
    }

    fn ask(&self, agent: &ureq::Agent, url: &Uri) -> Result<Response<Body>, BootstrapError> {
        self.ask_classified(agent, url).map_err(|(_, error)| error)
    }

    fn ask_classified(
        &self,
        agent: &ureq::Agent,
        url: &Uri,
    ) -> Result<Response<Body>, (FailureKind, BootstrapError)> {
        #[cfg(feature = "test-support")]
        if self.isolated && loopback_host(url).is_none() {
            return Err((
                FailureKind::Final,
                BootstrapError::new(
                    BootstrapErrorClass::ListUnusable,
                    "the test release URL must be loopback",
                ),
            ));
        }
        let response = internet::get(agent, url, (header::ACCEPT_ENCODING, "identity"))
            .map_err(|error| (archive_failure(&error), source_error(error)))?;
        if !response.status().is_success() {
            let status = response.status();
            return Err((
                http_failure(status.as_u16()),
                BootstrapError::new(
                    status_class(status.as_u16()),
                    format!("the release source returned {status}"),
                ),
            ));
        }
        Ok(response)
    }
}

fn http_failure(status: u16) -> FailureKind {
    if status == 407 {
        FailureKind::Final
    } else {
        FailureKind::RetryElsewhere
    }
}

fn archive_failure(error: &ureq::Error) -> FailureKind {
    use ureq::Error;
    if internet::proxy_failure(error).is_some() {
        return FailureKind::Final;
    }
    match error {
        Error::StatusCode(status) => http_failure(*status),
        Error::HostNotFound | Error::ConnectionFailed => FailureKind::Unreachable,
        Error::Timeout(_) | Error::Io(_) | Error::RedirectFailed | Error::TooManyRedirects => {
            FailureKind::RetryElsewhere
        }
        _ => FailureKind::Final,
    }
}

fn source_error(error: ureq::Error) -> BootstrapError {
    use ureq::Error;
    if let Some(clock) = super::download_clock::ClockWrong::from_client(&error) {
        return BootstrapError::clock_wrong(error.to_string(), clock);
    }
    if let Some(proxy) = internet::proxy_failure(&error) {
        return BootstrapError::new(BootstrapErrorClass::DownloadFailed, proxy.to_string());
    }
    let class = match &error {
        error if is_unknown_issuer(error) => BootstrapErrorClass::UnknownCertificate,
        Error::StatusCode(status) => status_class(*status),
        Error::HostNotFound
        | Error::Timeout(_)
        | Error::Io(_)
        | Error::RedirectFailed
        | Error::ConnectionFailed
        | Error::TooManyRedirects
        | Error::Tls(_)
        | Error::Rustls(_)
        | Error::BodyExceedsLimit(_)
        | Error::Other(_) => BootstrapErrorClass::DownloadFailed,
        _ => BootstrapErrorClass::ListUnusable,
    };
    BootstrapError::new(class, error.to_string())
}

fn status_class(status: u16) -> BootstrapErrorClass {
    match status {
        408 | 429 | 500..=599 => BootstrapErrorClass::DownloadFailed,
        _ => BootstrapErrorClass::ListUnusable,
    }
}

pub(super) fn http_uri(url: &str) -> Result<Uri, String> {
    let uri: Uri = url.parse().map_err(|_| "invalid release URL")?;
    let authority = uri.authority().ok_or("release URL has no host")?;
    let host = authority.host();
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || host.is_empty()
        || authority.as_str().contains('@')
        || (authority.as_str() != host && uri.port_u16().filter(|port| *port != 0).is_none())
        || url.contains('#')
    {
        return Err("invalid HTTP release URL".into());
    }
    Ok(uri)
}

#[cfg(feature = "test-support")]
pub(super) fn loopback_host(uri: &ureq::http::Uri) -> Option<&str> {
    match (uri.scheme_str(), uri.host()?) {
        (Some("http" | "https"), host @ ("127.0.0.1" | "[::1]" | "localhost")) => Some(host),
        _ => None,
    }
}

#[cfg(feature = "test-support")]
#[derive(Debug)]
struct LoopbackResolver;

#[cfg(feature = "test-support")]
impl ureq::unversioned::resolver::Resolver for LoopbackResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

        // ureq resolves redirects as well as the initial URL. Never consult
        // the system resolver, even for localhost, on the fixture path.
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("https") {
                443
            } else {
                80
            });
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        let mut addresses = self.empty();
        match loopback_host(uri) {
            Some("127.0.0.1") => addresses.push(v4),
            Some("[::1]") => addresses.push(v6),
            Some("localhost") => {
                addresses.push(v4);
                addresses.push(v6);
            }
            _ => {
                return Err(ureq::Error::Other(
                    "test release redirect left loopback".into(),
                ))
            }
        }
        Ok(addresses)
    }
}

#[cfg(test)]
mod tests {
    use ureq::tls::TlsProvider;

    use super::*;

    #[test]
    fn clock_failure_from_rustls_keeps_its_detail_and_is_not_an_unknown_issuer() {
        use rustls::CertificateError as Cert;
        for (error, how) in [
            (Cert::Expired, "network_clock_wrong"),
            (Cert::NotValidYet, "network_clock_wrong"),
            (Cert::UnknownIssuer, "download_failed"),
            (Cert::NotValidForName, "download_failed"),
        ] {
            let tls = rustls::Error::InvalidCertificate(error.clone());
            let expected = tls.to_string();
            for error in [
                ureq::Error::Rustls(tls.clone()),
                ureq::Error::Io(std::io::Error::other(tls)),
            ] {
                let bootstrap = source_error(error);
                assert_eq!(bootstrap.cause().code, how);
                assert_eq!(
                    bootstrap
                        .sentence()
                        .starts_with("This computer's clock may be wrong."),
                    how == "network_clock_wrong"
                );
                assert!(!bootstrap.sentence().contains(&expected));
                assert!(bootstrap.to_string().contains(&expected));
            }
        }
    }

    #[test]
    fn production_source_is_fixed_and_has_no_explicit_test_key() {
        let source = Source::select(false, INSTALL_INDEX_DEADLINE, |name| {
            panic!("production consulted {name}")
        })
        .unwrap();
        assert_eq!(source.url, "https://cortexkit.io/releases/v1/index.json");
        assert_eq!(source.key, None);
        assert!(!source.preserves_test_source());

        let config = source.agent.config();
        assert!(config.proxy().is_none());
        assert!(config.max_redirects() > 0);
        assert_eq!(config.timeouts().global, Some(INSTALL_INDEX_DEADLINE));
        // A program's download has no limit in all, only one for silence.
        assert_eq!(source.patient.config().timeouts().global, None);
        assert_eq!(config.tls_config().provider(), TlsProvider::Rustls);
        assert!(matches!(
            config.tls_config().root_certs(),
            RootCerts::WebPki
        ));
    }
}
