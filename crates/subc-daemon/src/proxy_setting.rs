//! The setting `proxy` of `daemon.jsonc`: the proxy that CortexKit's parts take to
//! the internet.
//!
//! The service hands it to each module in the variables that programs read, and `ck`
//! takes it for its own requests. Its address never has a name or password, because
//! a settings file is no place for a secret.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::daemon_config;

const ADDRESS: &str = "/proxy/address";
const DIRECT: &str = "/proxy/direct";

/// The longest name that a name server knows.
const NAME_LIMIT: usize = 253;
pub const DIRECT_LIMIT: usize = 100;

/// Why Settings protection doesn't go on by itself. The person confirms the proxy
/// with one question, so `ck` recognises this sentence and says where.
pub const UNCONFIRMED: &str =
    "This computer uses a proxy for CortexKit that nobody has confirmed yet.";

/// What goes direct whatever the setting says: this computer, and names that only
/// the local network knows.
const ALWAYS_DIRECT: [&str; 4] = ["localhost", "127.0.0.1", "::1", ".local"];

/// The variables for each kind of connection. Programs disagree on which spelling
/// counts. On Windows the two are one variable.
const PROXY_VARIABLES: [[&str; 2]; 2] =
    [["HTTPS_PROXY", "https_proxy"], ["HTTP_PROXY", "http_proxy"]];
const DIRECT_VARIABLES: [&str; 2] = ["NO_PROXY", "no_proxy"];
/// It would count for the kinds of connections that have no variable of their own.
/// Both have one now, so a value from elsewhere could only contradict the setting.
const REMOVED_VARIABLES: [&str; 2] = ["ALL_PROXY", "all_proxy"];

/// A usable setting that names a proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxySetting {
    address: String,
    direct: Vec<String>,
}

/// One part of the setting that can't be used, and why. The text never repeats the
/// value, which could be a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The entry of `direct`, if it isn't the address or the list as a whole.
    entry: Option<usize>,
    path: &'static str,
    pub message: &'static str,
}

impl Problem {
    /// Where it stands in `daemon.jsonc`, as a JSON pointer.
    pub fn pointer(&self) -> String {
        match self.entry {
            Some(entry) => format!("{}/{entry}", self.path),
            None => self.path.to_owned(),
        }
    }
}

/// Why a settings file gives no answer about the proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileError {
    /// Nobody can read any setting in it.
    Unreadable(String),
    /// The file is fine except for its proxy.
    Unusable(Problem),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(reason) => f.write_str(reason),
            Self::Unusable(problem) => write!(f, "{} {}", problem.pointer(), problem.message),
        }
    }
}

/// What is wrong with the proxy in the settings `document`. Values of a wrong type
/// are the schema's to refuse.
pub fn problem_in(document: &Value) -> Option<Problem> {
    let proxy = document.get("proxy")?;
    if let Some(address) = proxy["address"].as_str().filter(|text| !text.is_empty()) {
        if let Err(message) = check_address(address) {
            return Some(Problem {
                entry: None,
                path: ADDRESS,
                message,
            });
        }
    }
    let direct = proxy["direct"].as_array()?;
    if direct.len() > DIRECT_LIMIT {
        return Some(Problem {
            entry: None,
            path: DIRECT,
            message: "must have at most 100 entries",
        });
    }
    direct.iter().enumerate().find_map(|(entry, value)| {
        let message = check_direct(value.as_str()?).err()?;
        Some(Problem {
            entry: Some(entry),
            path: DIRECT,
            message,
        })
    })
}

/// Whether `address` can be the setting's: `http://` or `socks5://`, a name or an
/// address, and a port.
pub fn check_address(address: &str) -> Result<(), &'static str> {
    if address.contains('@') {
        return Err("must not have a name or password, because settings files don't keep secrets");
    }
    if address.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("must not contain spaces or control characters");
    }
    let Some(place) = ["http://", "socks5://"]
        .iter()
        .find_map(|scheme| address.strip_prefix(scheme))
    else {
        return Err("must start with http:// or socks5://");
    };
    if place.contains(['/', '\\', '?', '#']) {
        return Err("must end after the port, such as http://proxy.example:8080");
    }
    let Some((host, port)) = split_port(place) else {
        return Err("must end with a port from 1 to 65535, such as http://proxy.example:8080");
    };
    if port.is_none() {
        return Err("must name the port, such as http://proxy.example:8080");
    }
    // An IPv6 address without brackets would swallow the port.
    if is_name(host) || (place.starts_with('[') && host.parse::<Ipv6Addr>().is_ok()) {
        Ok(())
    } else {
        Err("must name the proxy's server, such as http://proxy.example:8080")
    }
}

/// Whether `entry` can stand in the list of servers that go direct.
pub fn check_direct(entry: &str) -> Result<(), &'static str> {
    if entry == "*" {
        return Err("must not be *, which stands for every server; to use no proxy, leave the whole proxy setting out");
    }
    if entry.len() > NAME_LIMIT {
        return Err("must be at most 253 characters");
    }
    if entry
        .chars()
        .any(|c| c == ',' || c.is_control() || c.is_whitespace())
    {
        return Err("must be one server, without commas, spaces or control characters");
    }
    is_exception(entry).then_some(()).ok_or(
        "must be a server's name, an ending such as .example, an address or a range such as 10.0.0.0/8, and may end with a port except for a range",
    )
}

impl ProxySetting {
    /// The proxy in the `settings` of `daemon.jsonc`, or `None` if they name none or
    /// one that can't be used.
    pub fn in_settings(settings: &Value) -> Option<Self> {
        if problem_in(settings).is_some() {
            return None;
        }
        let proxy = settings.get("proxy")?;
        let address = proxy["address"].as_str().filter(|text| !text.is_empty())?;
        let direct = proxy["direct"].as_array().map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .filter_map(|entry| Some(entry.as_str()?.to_owned()))
                .collect()
        });
        Some(Self {
            address: address.to_owned(),
            direct,
        })
    }

    /// The proxy in the settings file at `path`, which can be missing. For programs
    /// that need it while the service doesn't run.
    pub fn in_file(path: &Path) -> Result<Option<Self>, FileError> {
        let unreadable = |error: &dyn fmt::Display| FileError::Unreadable(error.to_string());
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unreadable(&error)),
        };
        let json = subc_jsonc::jsonc_to_json(&text).map_err(|error| unreadable(&error))?;
        let settings: Value = serde_json::from_str(&json).map_err(|error| unreadable(&error))?;
        match problem_in(&settings) {
            Some(problem) => Err(FileError::Unusable(problem)),
            None => Ok(Self::in_settings(&settings)),
        }
    }

    /// Kind, host and port, such as `http://proxy.example:8080`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The servers that go direct because of this setting.
    pub fn direct(&self) -> &[String] {
        &self.direct
    }

    /// All servers that go direct, as in `NO_PROXY`.
    pub fn no_proxy(&self) -> String {
        let mut list = ALWAYS_DIRECT.join(",");
        for entry in &self.direct {
            list.push(',');
            list.push_str(entry);
        }
        list
    }

    /// What a module's environment gets, by variable. `None` takes the variable away.
    ///
    /// `own` says whether the module's own configuration sets a variable. Then its
    /// value counts, and the other spelling goes away so that every program sees it.
    pub(crate) fn variables(
        &self,
        own: impl Fn(&str) -> bool,
    ) -> Vec<(&'static str, Option<String>)> {
        let mut variables = Vec::new();
        let mut give = |spellings: [&'static str; 2], value: &str| {
            let is_own = spellings.iter().any(|name| own(name));
            for name in spellings {
                if own(name) || (cfg!(windows) && name != spellings[0]) {
                    continue;
                }
                variables.push((name, (!is_own).then(|| value.to_owned())));
            }
        };
        for spellings in PROXY_VARIABLES {
            give(spellings, &self.address);
        }
        give(DIRECT_VARIABLES, &self.no_proxy());
        variables.extend(
            REMOVED_VARIABLES
                .into_iter()
                .filter(|name| !own(name))
                .map(|name| (name, None)),
        );
        variables
    }
}

/// The settings file of the service.
pub fn settings_file() -> PathBuf {
    daemon_config::default_config_home().join("cortexkit/daemon.jsonc")
}

/// Whether `entry` is one of those that count without being named.
pub fn is_always_direct(entry: &str) -> bool {
    ALWAYS_DIRECT
        .iter()
        .any(|always| always.eq_ignore_ascii_case(entry.trim_start_matches("*")))
}

/// Whether `NO_PROXY` can have it: a name, which stands for every name below it, too,
/// an address, each with an optional port, or a range of addresses.
fn is_exception(entry: &str) -> bool {
    if let Some((address, bits)) = entry.split_once('/') {
        let most = match address.parse() {
            Ok(IpAddr::V4(_)) => 32,
            Ok(IpAddr::V6(_)) => 128,
            Err(_) => return false,
        };
        return bits.parse::<u8>().is_ok_and(|bits| bits <= most);
    }
    let Some((host, _)) = split_port(entry) else {
        return false;
    };
    let name = host.strip_prefix('.').unwrap_or(host);
    let name = name.strip_suffix('.').unwrap_or(name);
    host.parse::<IpAddr>().is_ok() || is_name(name)
}

/// Splits `host[:port]`. An IPv6 host has brackets if a port follows it, and comes
/// back without them. `None` if the port isn't one.
fn split_port(place: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = place.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        host.parse::<Ipv6Addr>().ok()?;
        match rest {
            "" => return Some((host, None)),
            _ => (host, rest.strip_prefix(':')?),
        }
    } else {
        match place.split_once(':') {
            Some((_, rest)) if rest.contains(':') => return Some((place, None)),
            Some((host, port)) => (host, port),
            None => return Some((place, None)),
        }
    };
    // `parse` alone would also take a plus sign.
    let digits = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    let port = port.parse().ok().filter(|port| digits && *port != 0)?;
    Some((host, Some(port)))
}

/// Whether it's a server's name or an IPv4 address.
fn is_name(host: &str) -> bool {
    host.len() <= NAME_LIMIT
        && host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

#[cfg(test)]
#[path = "proxy_setting/tests.rs"]
mod tests;
