//! Read-only index resolution for the first-install handoff.

use std::{ffi::OsString, time::Duration};

use cortexkit_release_index::{RELEASE_INDEX_KEY_GENERATION, RELEASE_INDEX_PUBKEY};
use ureq::{
    http::{header, Response, Uri},
    tls::RootCerts,
    Body,
};

use super::{
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    internet::{self, is_unknown_issuer, tls_config},
    release_index::{
        unix_now_ms, verify_fresh_index, SignedIndex, DEFAULT_RELEASE_INDEX_URL,
        INSTALL_INDEX_DEADLINE, SIGNATURE_HEADER,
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
    key: [u8; 32],
    agent: ureq::Agent,
    isolated: bool,
}

impl Source {
    pub(super) fn current(allow_test_source: bool) -> Result<Self, BootstrapError> {
        Self::select(allow_test_source, INSTALL_INDEX_DEADLINE, |name| {
            std::env::var_os(name)
        })
    }

    pub(super) fn select(
        allow_test_source: bool,
        deadline: Duration,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, BootstrapError> {
        // `ureq` must not read the proxy variables itself: a test source stays on
        // this computer, and `internet::agent` finds the proxy for the real one.
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(deadline))
            .tls_config(tls_config(RootCerts::WebPki))
            .build();

        #[cfg(feature = "test-support")]
        if allow_test_source {
            use base64::{engine::general_purpose::STANDARD, Engine as _};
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
                let agent = ureq::Agent::with_parts(
                    config,
                    ureq::unversioned::transport::DefaultConnector::new(),
                    LoopbackResolver,
                );
                return Ok(Self {
                    url,
                    key,
                    agent,
                    isolated: true,
                });
            }
        }
        #[cfg(not(feature = "test-support"))]
        let _ = (allow_test_source, env);

        Ok(Self {
            url: http_uri(DEFAULT_RELEASE_INDEX_URL).map_err(BootstrapError::unavailable)?,
            key: RELEASE_INDEX_PUBKEY,
            agent: internet::agent(config),
            isolated: false,
        })
    }

    pub(super) fn preserves_test_source(&self) -> bool {
        self.isolated
    }

    pub(super) fn fetch_index(&self) -> Result<SignedIndex, BootstrapError> {
        let now_ms = unix_now_ms();
        let mut response = self.get(&self.url)?;
        let signature = response
            .headers()
            .get_all(SIGNATURE_HEADER)
            .iter()
            .next_back()
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                BootstrapError::new(
                    BootstrapErrorClass::ListUnusable,
                    "the release index has no valid signature header",
                )
            })?
            .to_owned();
        let bytes = response.body_mut().read_to_vec().map_err(source_error)?;
        let index = verify_fresh_index(
            &bytes,
            &signature,
            &self.url.to_string(),
            &self.key,
            RELEASE_INDEX_KEY_GENERATION,
            now_ms,
        )
        .map_err(|error| {
            BootstrapError::new(BootstrapErrorClass::ListUnusable, error.to_string())
        })?;
        Ok(SignedIndex {
            bytes,
            signature,
            index,
        })
    }

    pub(super) fn get(&self, url: &Uri) -> Result<Response<Body>, BootstrapError> {
        #[cfg(feature = "test-support")]
        if self.isolated && loopback_host(url).is_none() {
            return Err(BootstrapError::new(
                BootstrapErrorClass::ListUnusable,
                "the test release URL must be loopback",
            ));
        }
        let response = internet::get(&self.agent, url, (header::ACCEPT_ENCODING, "identity"))
            .map_err(source_error)?;
        if !response.status().is_success() {
            let status = response.status();
            return Err(BootstrapError::new(
                status_class(status.as_u16()),
                format!("the release source returned {status}"),
            ));
        }
        Ok(response)
    }
}

fn source_error(error: ureq::Error) -> BootstrapError {
    use ureq::Error;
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
    fn production_source_is_fixed_and_uses_the_embedded_key() {
        let source = Source::select(false, INSTALL_INDEX_DEADLINE, |name| {
            panic!("production consulted {name}")
        })
        .unwrap();
        assert_eq!(source.url, "https://cortexkit.io/releases/v1/index.json");
        assert_eq!(source.key, RELEASE_INDEX_PUBKEY);
        assert!(!source.preserves_test_source());

        let config = source.agent.config();
        assert!(config.proxy().is_none());
        assert!(config.max_redirects() > 0);
        assert_eq!(config.timeouts().global, Some(INSTALL_INDEX_DEADLINE));
        assert_eq!(config.tls_config().provider(), TlsProvider::Rustls);
        assert!(matches!(
            config.tls_config().root_certs(),
            RootCerts::WebPki
        ));
    }
}
