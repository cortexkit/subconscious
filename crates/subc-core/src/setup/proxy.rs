//! The proxy that is set on this computer, for every request of `ck`.
//!
//! A variable of the terminal counts first, then the setting `proxy` of CortexKit,
//! then the settings of macOS or Windows. `cortexkit-tls` finds the first and the
//! last and has the rules: which servers go direct, and that nothing goes around a
//! proxy that is set. It doesn't know CortexKit's setting, so [`take_over_setting`]
//! turns that one into variables. This module says in plain words what is wrong
//! with a proxy, and hands it to the programs that download for `ck`.
//!
//! Its name and password only go to the proxy itself, to the standard input of
//! `curl` and to the environment of PowerShell. No text here has them.

use std::{
    env, fmt, io,
    net::{TcpStream, ToSocketAddrs},
    sync::mpsc,
    thread,
    time::Duration,
};

use cortexkit_tls::proxy::{
    self, connect_over, Proxy, ProxyAddress, ProxyError, ProxyErrorCode, ProxyKind, ProxySource,
};
use subc_daemon::proxy_setting::{self, FileError, ProxySetting};
use ureq::http::Uri;

mod computer;

const FOR_HTTP: [&str; 4] = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];
const FOR_HTTPS: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"];
const EXCEPTIONS: [&str; 2] = ["NO_PROXY", "no_proxy"];

/// Holds the address that [`take_over_setting`] put into the variables, so that `ck`
/// and a `ck` that it starts can tell it from a variable of the terminal.
const FROM_SETTING: &str = "CK_PROXY_FROM_SETTING";
/// Asks `ck` whether the settings of macOS or Windows name a proxy.
#[cfg(all(
    not(feature = "test-support"),
    any(target_os = "macos", target_os = "windows")
))]
const ASK_COMPUTER: &str = "CK_ASK_COMPUTER_PROXY";

/// Stands for any server that nobody has made an exception for. The ending is
/// reserved, so no such server exists.
const ELSEWHERE: &str = "another-server.invalid";
/// Leads nowhere, so whatever is sent there fails instead of going direct.
const NOWHERE: &str = "http://unusable-proxy-setting.invalid:80";

/// What a person can do about a proxy that stopped a download.
const ADVICE: &str = "Check the proxy or ask your network's administrator, then try again.";

/// For a proxy whose address has a name and password. The setting has neither.
pub(crate) const SIGN_IN_ISNT_SAVED: &str = "The proxy needs a name and password, and CortexKit doesn't save those. Its parts go online only if the service gets HTTPS_PROXY, too. How: https://docs.cortexkit.io/troubleshooting/inspected-connections";

/// Where a proxy is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// The variable's name.
    Variable(&'static str),
    /// The setting `proxy` in `daemon.jsonc`.
    CortexKitSettings,
    ComputerSettings,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Variable(name) => name,
            Self::CortexKitSettings => "CortexKit's settings",
            Self::ComputerSettings => "this computer's network settings",
        })
    }
}

/// A proxy that a connection has to take.
#[derive(Clone, Debug)]
pub(crate) struct SetProxy {
    pub(crate) proxy: Proxy,
    place: Place,
}

/// The proxy for a connection to `host:port`, or none for a direct one. The first
/// call can take up to three seconds, while macOS or Windows gives its settings.
pub(crate) fn for_target(scheme: &str, host: &str, port: u16) -> Option<SetProxy> {
    let proxy = proxy::for_target(scheme, host, port)?;
    let names = if scheme.eq_ignore_ascii_case("http") {
        FOR_HTTP
    } else {
        FOR_HTTPS
    };
    let variable = first_set(&names);
    let is_from_setting = proxy.source() == ProxySource::Variables
        && variable
            .as_ref()
            .is_some_and(|(_, value)| env::var(FROM_SETTING).is_ok_and(|from| from == *value));
    let place = if is_from_setting {
        Place::CortexKitSettings
    } else {
        match source_of(&proxy)? {
            ProxySource::Variables => Place::Variable(variable.map_or(names[0], |(name, _)| name)),
            _ => Place::ComputerSettings,
        }
    };
    Some(SetProxy { proxy, place })
}

/// Puts the proxy from CortexKit's setting into the variables of this process where
/// the terminal has none, so that it counts before the computer's settings, also for
/// the programs that `ck` starts. A setting that can't be used counts as none, as for
/// the service, which reports it.
///
/// Call it before the first thread starts: other threads may read the variables.
pub fn take_over_setting() {
    let file = proxy_setting::settings_file();
    let Ok(Some(setting)) = ProxySetting::in_file(&file) else {
        return;
    };
    // Set by the `ck` that started this one, not by the terminal.
    let inherited = env::var(FROM_SETTING).ok();
    let mut is_taken = false;
    for names in [FOR_HTTPS, FOR_HTTP] {
        let is_set_here = first_set(&names)
            .is_some_and(|(_, value)| Some(&value) != inherited.as_ref() && !is_computers_proxy());
        if !is_set_here {
            set_both([names[0], names[1]], setting.address());
            is_taken = true;
        }
    }
    if !is_taken {
        return;
    }
    env::set_var(FROM_SETTING, setting.address());
    let ours = setting.no_proxy();
    let direct = match first_set(&EXCEPTIONS) {
        Some((_, set)) if set.ends_with(&ours) => set,
        Some((_, set)) => format!("{set},{ours}"),
        None => ours,
    };
    set_both(EXCEPTIONS, &direct);
}

/// Windows has one variable for both spellings.
fn set_both(names: [&str; 2], value: &str) {
    for name in names {
        env::set_var(name, value);
    }
}

/// Whether the variables stand for the network settings of a test's computer.
fn is_computers_proxy() -> bool {
    cfg!(feature = "test-support") && env::var_os("CK_TEST_COMPUTER_PROXY").is_some()
}

/// The proxy that this terminal has in a variable.
pub(crate) struct OfTerminal {
    pub(crate) address: ProxyAddress,
    pub(crate) variable: &'static str,
    pub(crate) has_sign_in: bool,
    /// The entries of `NO_PROXY`.
    pub(crate) direct: Vec<String>,
}

/// The proxy for the internet that `ck` takes from a variable, if it does.
pub(crate) fn of_terminal() -> Option<OfTerminal> {
    let set = for_target("https", ELSEWHERE, 443)?;
    let Place::Variable(variable) = set.place else {
        return None;
    };
    Some(OfTerminal {
        address: set.proxy.address().clone(),
        variable,
        has_sign_in: set.has_sign_in(),
        direct: exceptions_of_variables(),
    })
}

fn exceptions_of_variables() -> Vec<String> {
    first_set(&EXCEPTIONS).map_or_else(Vec::new, |(_, list)| {
        list.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// A proxy that Setup can save for CortexKit's parts.
pub(crate) struct ToSave {
    pub(crate) address: String,
    pub(crate) has_sign_in: bool,
    /// The servers that go direct, as in `NO_PROXY`.
    pub(crate) direct: Vec<String>,
    /// Whose proxy it is, for the sentence that says that it was saved.
    pub(crate) owner: &'static str,
}

#[derive(Default)]
pub(crate) enum Found {
    #[default]
    Nothing,
    Proxy(ToSave),
    /// The computer leaves the choice to a script, which CortexKit doesn't run.
    Script,
}

/// The proxy of this terminal, or the fixed one in the computer's network settings.
/// CortexKit's parts don't all read those settings.
pub(crate) fn to_save() -> Found {
    if let Some(proxy) = of_terminal() {
        return Found::Proxy(ToSave {
            address: proxy.address.to_string(),
            has_sign_in: proxy.has_sign_in,
            direct: proxy.direct,
            owner: "this terminal",
        });
    }
    // This terminal wants no proxy at all.
    if is_switched_off() {
        return Found::Nothing;
    }
    match computer::read() {
        computer::OfComputer::Nothing => Found::Nothing,
        computer::OfComputer::Script => Found::Script,
        computer::OfComputer::Fixed(fixed) => Found::Proxy(ToSave {
            address: fixed.address,
            has_sign_in: fixed.has_sign_in,
            direct: fixed.direct,
            owner: "this computer",
        }),
    }
}

/// Why nobody can use the proxy in CortexKit's settings file.
pub(crate) fn unusable_setting() -> Option<String> {
    let file = proxy_setting::settings_file();
    match ProxySetting::in_file(&file) {
        Err(FileError::Unusable(problem)) => Some(format!(
            "The proxy in {} can't be used: {} {}.",
            file.display(),
            problem.pointer(),
            problem.message
        )),
        _ => None,
    }
}

/// The proxy that only this terminal knows, so that CortexKit's parts go direct.
pub(crate) fn only_of_terminal() -> Option<OfTerminal> {
    let proxy = of_terminal()?;
    let setting = ProxySetting::in_file(&proxy_setting::settings_file());
    (!matches!(setting, Ok(Some(_))) && !computer_names_one()).then_some(proxy)
}

/// A variable hides the settings of macOS and Windows from `cortexkit-tls`, so a `ck`
/// without the variables has to look. Other systems have no such settings, and test
/// builds never read them.
#[cfg(all(
    not(feature = "test-support"),
    any(target_os = "macos", target_os = "windows")
))]
fn computer_names_one() -> bool {
    use std::process::{Command, Stdio};

    let Ok(program) = env::current_exe() else {
        return false;
    };
    let mut command = Command::new(program);
    for name in HandOver::variables().chain(EXCEPTIONS) {
        command.env_remove(name);
    }
    command
        .env(ASK_COMPUTER, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(any(
    feature = "test-support",
    not(any(target_os = "macos", target_os = "windows"))
))]
fn computer_names_one() -> bool {
    false
}

/// Ends the program with the answer if `ck` was started to look at the computer's
/// settings, see [`only_of_terminal`]. Success means that they name a proxy.
pub fn answer_if_asked() {
    #[cfg(all(
        not(feature = "test-support"),
        any(target_os = "macos", target_os = "windows")
    ))]
    if env::var_os(ASK_COMPUTER).is_some() {
        let names_one = proxy::for_target("https", ELSEWHERE, 443).is_some();
        std::process::exit(i32::from(!names_one));
    }
}

pub(crate) fn for_uri(uri: &Uri) -> Option<SetProxy> {
    let (scheme, host, port) = target_of(uri)?;
    for_target(scheme, host, port)
}

pub(crate) fn target_of(uri: &Uri) -> Option<(&str, &str, u16)> {
    let scheme = uri.scheme_str()?;
    let usual = if scheme == "http" { 80 } else { 443 };
    Some((scheme, uri.host()?, uri.port_u16().unwrap_or(usual)))
}

#[cfg(not(feature = "test-support"))]
fn source_of(proxy: &Proxy) -> Option<ProxySource> {
    Some(proxy.source())
}

/// Test builds never use the network settings of the computer they run on. With
/// `CK_TEST_COMPUTER_PROXY` the variables stand for those settings, and a program
/// that `ck` starts doesn't see the variables either.
#[cfg(feature = "test-support")]
fn source_of(proxy: &Proxy) -> Option<ProxySource> {
    match proxy.source() {
        ProxySource::Variables if env::var_os("CK_TEST_COMPUTER_PROXY").is_some() => {
            Some(ProxySource::System)
        }
        ProxySource::Variables => Some(ProxySource::Variables),
        _ => None,
    }
}

/// Whether only a script or automatic detection would choose a proxy for HTTPS.
#[cfg(not(feature = "test-support"))]
pub(crate) fn only_script() -> bool {
    matches!(proxy::status().https, proxy::ProxySetting::OnlyScript(_))
}

#[cfg(feature = "test-support")]
pub(crate) fn only_script() -> bool {
    env::var_os("CK_TEST_PROXY_SCRIPT").is_some()
}

fn first_set(names: &[&'static str]) -> Option<(&'static str, String)> {
    names.iter().find_map(|name| {
        let value = env::var_os(name)?.to_string_lossy().into_owned();
        (!value.trim().is_empty()).then_some((*name, value))
    })
}

/// Why a connection through a proxy failed. Its text is one sentence that begins
/// with "The proxy", which [`named_in`] relies on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProxyFailure {
    pub(crate) address: ProxyAddress,
    pub(crate) place: Place,
    what: Box<str>,
    /// What a person can do.
    pub(crate) hint: String,
    /// The technical reason, for a log.
    pub(crate) reason: String,
}

impl fmt::Display for ProxyFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            address,
            place,
            what,
            ..
        } = self;
        write!(f, "The proxy {address} from {place} {what}.")
    }
}

impl std::error::Error for ProxyFailure {}

impl SetProxy {
    pub(crate) fn failure(&self, error: &ProxyError) -> ProxyFailure {
        let code = error.code();
        let kind = self.proxy.address().kind();
        // The variable that a person changes, or a new one before the settings.
        let variable = match self.place {
            Place::Variable(name) => name,
            Place::CortexKitSettings | Place::ComputerSettings => FOR_HTTPS[0],
        };
        let (what, hint) = match code {
            ProxyErrorCode::NoAnswer => (
                "didn't answer".to_owned(),
                format!("Check the proxy's address in {} and whether this computer is in the network it belongs to, then try again.", self.place),
            ),
            ProxyErrorCode::SignInRequired if self.has_sign_in() => (
                "didn't accept the name and password".to_owned(),
                format!("Check the name and password in {variable}, then try again."),
            ),
            ProxyErrorCode::SignInRequired => (
                "wants a sign-in".to_owned(),
                format!("Set {variable} to the proxy's address with your name and password, such as http://name:password@proxy.example:8080, then try again."),
            ),
            ProxyErrorCode::SignInUnsupported => (
                "wants a sign-in that CortexKit doesn't have, such as the one of Windows".to_owned(),
                "Ask your network's administrator for a proxy that takes a name and password or needs no sign-in.".to_owned(),
            ),
            ProxyErrorCode::Refused => (
                match error.status() {
                    Some(status) if kind == ProxyKind::Socks5 => {
                        format!("refused the connection (SOCKS5 answer {status})")
                    }
                    Some(status) => format!("refused the connection (status {status})"),
                    None => "refused the connection".to_owned(),
                },
                "Ask your network's administrator to allow connections to cortexkit.io and github.com.".to_owned(),
            ),
            ProxyErrorCode::MalformedAnswer => (
                "gave an answer that CortexKit doesn't understand".to_owned(),
                format!("Check that {} names an HTTP or SOCKS5 proxy, then try again.", self.place),
            ),
            ProxyErrorCode::Unsupported => (
                "can't be used, because CortexKit only knows HTTP and SOCKS5 proxies".to_owned(),
                format!("Set {variable} to the address of an HTTP or SOCKS5 proxy, such as http://proxy.example:8080, then try again."),
            ),
            _ => (
                "couldn't connect to the server".to_owned(),
                ADVICE.to_owned(),
            ),
        };
        let mut reason = code.as_str().to_owned();
        if let Some(cause) = std::error::Error::source(error) {
            reason = format!("{reason}: {cause}");
        }
        ProxyFailure {
            address: self.proxy.address().clone(),
            place: self.place,
            what: what.into(),
            hint,
            reason,
        }
    }

    fn has_sign_in(&self) -> bool {
        self.proxy.url().contains('@')
    }

    /// Windows PowerShell can use HTTP proxies only.
    fn refused_by_powershell(&self) -> ProxyFailure {
        ProxyFailure {
            address: self.proxy.address().clone(),
            place: self.place,
            what: "can't be used for downloads on Windows, because Windows only downloads through HTTP proxies".into(),
            hint: ADVICE.to_owned(),
            reason: "PowerShell takes HTTP proxies only".to_owned(),
        }
    }
}

/// The sentence of a [`ProxyFailure`] inside of a longer text. Downloads pass their
/// errors on as text, so this finds the cause again for the person.
pub(crate) fn named_in(text: &str) -> Option<&str> {
    let sentence = &text[text.find("The proxy ")?..];
    // The dots of an address stand before another character, never before a space.
    let end = sentence
        .match_indices('.')
        .map(|(at, _)| at + 1)
        .find(|end| {
            sentence[*end..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        })?;
    Some(&sentence[..end])
}

/// The sentence about the proxy from a failed download, and what to do about it.
pub fn explained(text: &str) -> Option<String> {
    named_in(text).map(|sentence| format!("{sentence} {ADVICE}"))
}

/// Why the proxy doesn't lead to the server of `url`, or `None` if it does or if
/// the connection goes direct. The download programs don't say it in a form that
/// a program can rely on, so ask the proxy once more after a failed download.
pub(super) fn failure_for(url: &str, limit: Duration) -> Option<ProxyFailure> {
    let uri = url.parse::<Uri>().ok()?;
    let set = for_uri(&uri)?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let asked = set.clone();
    // Nothing bounds the search for the address of the proxy's name.
    thread::spawn(move || {
        let _ = sender.send(ask(&asked.proxy, &uri, limit));
    });
    match receiver.recv_timeout(limit) {
        Ok(answer) => answer.err(),
        Err(_) => Some(ProxyError::not_reached(
            &set.proxy,
            io::ErrorKind::TimedOut.into(),
        )),
    }
    .map(|error| set.failure(&error))
}

fn ask(proxy: &Proxy, uri: &Uri, limit: Duration) -> Result<(), ProxyError> {
    let address = proxy.address();
    let mut stream = dial(address, limit).map_err(|error| ProxyError::not_reached(proxy, error))?;
    // The rest of the talk with such a proxy is encrypted, which only `curl` can do.
    if address.kind() == ProxyKind::Https {
        return Ok(());
    }
    let Some((_, host, port)) = target_of(uri) else {
        return Ok(());
    };
    connect_over(&mut stream, proxy, host, port)
}

fn dial(address: &ProxyAddress, limit: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for place in (address.host(), address.port()).to_socket_addrs()? {
        match TcpStream::connect_timeout(&place, limit) {
            Ok(stream) => {
                stream.set_read_timeout(Some(limit))?;
                stream.set_write_timeout(Some(limit))?;
                return Ok(stream);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// What a download program has to be told about the proxy for one address.
#[derive(Debug)]
pub(super) struct HandOver {
    set: SetProxy,
    /// The host of the address goes direct, and only a redirect to another one
    /// takes the proxy.
    direct: Option<String>,
}

impl HandOver {
    /// `None` if no proxy is set. Then the program needs to be told nothing.
    pub(super) fn of(url: &str) -> Option<Self> {
        let uri = url.parse::<Uri>().ok()?;
        let (scheme, host, port) = target_of(&uri)?;
        if let Some(set) = for_target(scheme, host, port) {
            return Some(Self { set, direct: None });
        }
        let host = host.trim_start_matches('[').trim_end_matches(']');
        Some(Self {
            set: for_target(scheme, ELSEWHERE, port)?,
            direct: Some(host.to_owned()),
        })
    }

    /// The variables that `curl` must not read beside its settings from
    /// [`Self::for_curl`].
    pub(super) fn variables() -> impl Iterator<Item = &'static str> {
        FOR_HTTP.into_iter().chain(FOR_HTTPS)
    }

    /// Settings for the standard input of `curl`, where nobody else can read the
    /// password. A program's arguments are visible to the whole computer.
    pub(super) fn for_curl(&self) -> Result<String, ProxyFailure> {
        let proxy = &self.set.proxy;
        if self.direct.is_none() && proxy.address().kind() == ProxyKind::Unsupported {
            let error = ProxyError::not_reached(proxy, io::ErrorKind::Unsupported.into());
            return Err(self.set.failure(&error));
        }
        // `socks5h` in this address lets the proxy resolve the names. `curl` gives
        // the address it asked last, which can be the one of a redirect.
        let mut settings = format!(
            "proxy = {}\nwrite-out = \"%{{url_effective}}\"\n",
            quoted(&proxy.url())
        );
        if let Some(host) = &self.direct {
            let mut hosts = first_set(&EXCEPTIONS).map_or_else(String::new, |(_, set)| set + ",");
            hosts.push_str(host);
            settings.push_str(&format!("noproxy = {}\n", quoted(&hosts)));
        }
        Ok(settings)
    }

    /// Variables for the environment of PowerShell, which `PROXY_SCRIPT` reads. None
    /// if PowerShell takes the proxy from the settings of Windows by itself.
    pub(super) fn for_powershell(&self) -> Result<Vec<(&'static str, String)>, ProxyFailure> {
        let is_http = self.set.proxy.address().kind() == ProxyKind::Http;
        let Some(host) = &self.direct else {
            return match (is_http, self.set.place) {
                (false, _) => Err(self.set.refused_by_powershell()),
                (true, Place::ComputerSettings) => Ok(Vec::new()),
                (true, Place::Variable(_) | Place::CortexKitSettings) => {
                    Ok(vec![("CK_PROXY", self.set.proxy.url())])
                }
            };
        };
        let proxy = if is_http {
            self.set.proxy.url()
        } else {
            NOWHERE.to_owned()
        };
        Ok(vec![
            ("CK_PROXY", proxy),
            ("CK_PROXY_NOT_FOR", host.clone()),
        ])
    }
}

/// Whether `NO_PROXY` makes an exception for every server, so that also PowerShell
/// must not take the proxy from the settings of Windows.
pub(super) fn is_switched_off() -> bool {
    first_set(&EXCEPTIONS)
        .is_some_and(|(_, set)| set.split([',', ' ']).any(|entry| entry.trim() == "*"))
}

/// A value in a settings file of `curl`.
fn quoted(value: &str) -> String {
    let mut text = String::from("\"");
    for c in value.chars().filter(|c| !c.is_control()) {
        if matches!(c, '"' | '\\') {
            text.push('\\');
        }
        text.push(c);
    }
    text.push('"');
    text
}

/// The proxy from the settings of macOS or Windows as variables, for programs that
/// read nothing else, such as Node and `gh`. Empty if a variable is set already, also
/// by [`take_over_setting`], or nothing is. Such programs don't all know SOCKS5, so it's left out.
pub fn variables_for_children() -> Vec<(&'static str, String)> {
    let mut variables = Vec::new();
    for (name, scheme, port) in [(FOR_HTTPS[0], "https", 443), (FOR_HTTP[0], "http", 80)] {
        if let Some(set) = for_target(scheme, ELSEWHERE, port) {
            if set.place == Place::ComputerSettings && set.proxy.address().kind() == ProxyKind::Http
            {
                variables.push((name, set.proxy.url()));
            }
        }
    }
    if !variables.is_empty() {
        let set = first_set(&EXCEPTIONS).map_or_else(String::new, |(_, set)| set + ",");
        variables.push((EXCEPTIONS[0], set + "localhost,127.0.0.1,::1"));
    }
    variables
}

#[cfg(test)]
#[path = "proxy/tests.rs"]
mod tests;
