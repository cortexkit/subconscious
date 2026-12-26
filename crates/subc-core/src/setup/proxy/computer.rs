//! The proxy in the network settings of macOS or Windows, for Setup to save.
//!
//! `cortexkit-tls` reads the same settings for `ck`'s own requests, but it answers only
//! for one address at a time and gives no list of the servers that go direct. The
//! setting needs that list, so this reads the system's settings itself.

/// What this computer's network settings say about the way to encrypted servers.
// Linux has no such settings.
#[cfg_attr(
    not(any(target_os = "macos", windows, feature = "test-support")),
    allow(dead_code)
)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum OfComputer {
    #[default]
    Nothing,
    Fixed(Fixed),
    /// A script chooses the proxy for each address, and CortexKit runs none.
    Script,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Fixed {
    /// As the setting has it, such as `http://proxy.example:8080`. With a sign-in, it
    /// isn't for anybody's eyes.
    pub(crate) address: String,
    pub(crate) has_sign_in: bool,
    /// The exceptions as `NO_PROXY` has them.
    pub(crate) direct: Vec<String>,
}

/// Reads the answer of `scutil --proxy`. It has one `key : value` on each line, and the
/// exceptions stand as a numbered list between braces.
///
/// Only the proxy for encrypted servers counts, because CortexKit talks to no other
/// ones. Without it, a browser goes direct there, too.
#[cfg(any(all(target_os = "macos", not(feature = "test-support")), test))]
fn from_macos(answer: &str) -> OfComputer {
    let mut exceptions = Vec::new();
    let mut in_exceptions = false;
    let mut values = std::collections::BTreeMap::new();
    for line in answer.lines().map(str::trim) {
        let Some((key, value)) = line.split_once(" : ") else {
            in_exceptions &= line != "}";
            continue;
        };
        if in_exceptions {
            exceptions.push(value);
        } else if value.ends_with('{') {
            in_exceptions = key == "ExceptionsList";
        } else {
            values.insert(key, value);
        }
    }
    let is_on = |key| values.get(key).is_some_and(|value| *value != "0");
    let host = values.get("HTTPSProxy").filter(|host| !host.is_empty());
    match host.filter(|_| is_on("HTTPSEnable")) {
        Some(host) => OfComputer::Fixed(Fixed {
            address: address(&with_port(host, values.get("HTTPSPort").copied())),
            has_sign_in: values.contains_key("HTTPSUser"),
            direct: exceptions.into_iter().filter_map(exception).collect(),
        }),
        None if is_on("ProxyAutoConfigEnable") => OfComputer::Script,
        None => OfComputer::Nothing,
    }
}

#[cfg(any(all(target_os = "macos", not(feature = "test-support")), test))]
fn with_port(host: &str, port: Option<&str>) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    match port.filter(|port| *port != "0") {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// The systems leave out what is usual: that it's an HTTP proxy, and its port 80.
#[cfg(any(target_os = "macos", windows, feature = "test-support", test))]
fn address(place: &str) -> String {
    let place = place.trim_end_matches('/');
    let (kind, place) = place.split_once("://").unwrap_or(("http", place));
    let has_port = place
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.bytes().all(|byte| byte.is_ascii_digit()));
    let port = if has_port { "" } else { ":80" };
    format!("{kind}://{place}{port}")
}

/// Reads the values that Windows keeps for an account. `server` is one proxy for
/// everything, or one for each kind: `http=a:80;https=b:80;socks=c:1080`.
#[cfg(any(all(windows, not(feature = "test-support")), test))]
fn from_windows(is_on: bool, server: &str, exceptions: &str, script: &str) -> OfComputer {
    let mut entries = server
        .split(|c: char| c == ';' || c.is_whitespace())
        .filter(|entry| !entry.is_empty());
    let place = entries
        .clone()
        .find_map(|entry| {
            let (kind, place) = entry.split_once('=')?;
            kind.eq_ignore_ascii_case("https").then_some(place)
        })
        .or_else(|| entries.find(|entry| !entry.contains('=')))
        .filter(|place| is_on && !place.is_empty());
    match place {
        Some(place) => OfComputer::Fixed(Fixed {
            address: address(place),
            has_sign_in: place.contains('@'),
            direct: exceptions
                .split(|c: char| c == ';' || c == ',' || c.is_whitespace())
                .filter_map(exception)
                .collect(),
        }),
        None if !script.trim().is_empty() => OfComputer::Script,
        None => OfComputer::Nothing,
    }
}

/// An exception of the system as `NO_PROXY` writes it: `*.example` becomes `.example`,
/// and the short forms of a network, `169.254/16` and `10.*`, become complete. Names
/// without a dot (`<local>`) have no form there. The rest stays, and the setting's own
/// check decides about it.
#[cfg(any(
    all(any(target_os = "macos", windows), not(feature = "test-support")),
    test
))]
fn exception(entry: &str) -> Option<String> {
    let entry = entry.trim();
    if entry.is_empty() || entry.eq_ignore_ascii_case("<local>") {
        return None;
    }
    if let Some((start, bits)) = entry.split_once('/') {
        if let Some((network, _)) = network(start) {
            return Some(format!("{network}/{bits}"));
        }
    }
    if let Some(start) = entry.strip_suffix(".*") {
        if let Some((network, parts)) = network(start.trim_end_matches(".*")) {
            return Some(format!("{network}/{}", parts * 8));
        }
    }
    let ending = entry.strip_prefix('*').filter(|end| end.starts_with('.'));
    Some(ending.unwrap_or(entry).to_owned())
}

/// The first one to four parts of an IPv4 address, filled up with zeros, and how many
/// there were.
#[cfg(any(
    all(any(target_os = "macos", windows), not(feature = "test-support")),
    test
))]
fn network(start: &str) -> Option<(std::net::IpAddr, usize)> {
    let mut parts = [0_u8; 4];
    let mut count = 0;
    for part in start.split('.') {
        *parts.get_mut(count)? = part.parse().ok()?;
        count += 1;
    }
    Some((parts.into(), count))
}

/// The settings of the person who runs this. Test builds never read them.
#[cfg(all(target_os = "macos", not(feature = "test-support")))]
pub(crate) fn read() -> OfComputer {
    use std::{
        io::Read as _,
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::Duration,
    };

    let child = Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return OfComputer::Nothing;
    };
    let Some(mut output) = child.stdout.take() else {
        return OfComputer::Nothing;
    };
    let (send, answer) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let read = output.read_to_string(&mut text).map(|_| text);
        let _ = send.send(read);
    });
    // The system's configuration service can hang, and Setup can do without it.
    let answer = answer.recv_timeout(Duration::from_secs(3));
    let _ = child.kill();
    let _ = child.wait();
    match answer {
        Ok(Ok(text)) => from_macos(&text),
        _ => OfComputer::Nothing,
    }
}

#[cfg(all(windows, not(feature = "test-support")))]
pub(crate) fn read() -> OfComputer {
    let user = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let Ok(settings) =
        user.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
    else {
        return OfComputer::Nothing;
    };
    let text = |name| settings.get_value::<String, _>(name).unwrap_or_default();
    let is_on = settings.get_value::<u32, _>("ProxyEnable").unwrap_or(0) != 0;
    from_windows(
        is_on,
        &text("ProxyServer"),
        &text("ProxyOverride"),
        &text("AutoConfigURL"),
    )
}

#[cfg(all(not(any(target_os = "macos", windows)), not(feature = "test-support")))]
pub(crate) fn read() -> OfComputer {
    OfComputer::Nothing
}

/// In a test, `CK_TEST_COMPUTER_PROXY` says that the variables stand for the settings.
#[cfg(feature = "test-support")]
pub(crate) fn read() -> OfComputer {
    if super::only_script() {
        return OfComputer::Script;
    }
    if std::env::var_os("CK_TEST_COMPUTER_PROXY").is_none() {
        return OfComputer::Nothing;
    }
    let Some((_, place)) = super::first_set(&super::FOR_HTTPS) else {
        return OfComputer::Nothing;
    };
    OfComputer::Fixed(Fixed {
        has_sign_in: place.contains('@'),
        address: address(&place),
        direct: super::exceptions_of_variables(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(address: &str, direct: &[&str]) -> OfComputer {
        OfComputer::Fixed(Fixed {
            address: address.into(),
            has_sign_in: false,
            direct: direct.iter().map(|entry| (*entry).into()).collect(),
        })
    }

    /// The answer of macOS 15, with a proxy for each kind and a script beside them.
    const MACOS: &str = "<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 169.254/16
    2 : intranet.example
  }
  ExcludeSimpleHostnames : 1
  FTPPassive : 1
  HTTPEnable : 1
  HTTPPort : 3128
  HTTPProxy : web.example
  HTTPSEnable : 1
  HTTPSPort : 8443
  HTTPSProxy : secure.example
  ProxyAutoConfigEnable : 1
  ProxyAutoConfigURLString : http://pac.example/proxy.pac
}
";

    #[test]
    fn the_settings_of_macos_give_the_fixed_proxy_with_its_exceptions() {
        let direct = [".local", "169.254.0.0/16", "intranet.example"];
        assert_eq!(
            from_macos(MACOS),
            fixed("http://secure.example:8443", &direct)
        );

        // macOS keeps the address of a proxy that is switched off.
        let off = MACOS.replace("HTTPSEnable : 1", "HTTPSEnable : 0");
        assert_eq!(from_macos(&off), OfComputer::Script);
        let without = off.replace("ProxyAutoConfigEnable : 1", "ProxyAutoConfigEnable : 0");
        assert_eq!(from_macos(&without), OfComputer::Nothing);
        assert_eq!(
            from_macos("<dictionary> {\n  FTPPassive : 1\n}\n"),
            OfComputer::Nothing
        );

        let user = MACOS.replace("  FTPPassive : 1\n", "  HTTPSUser : ada\n");
        assert!(matches!(
            from_macos(&user),
            OfComputer::Fixed(Fixed {
                has_sign_in: true,
                ..
            })
        ));
        let six = MACOS.replace("secure.example", "fd00::1");
        assert_eq!(from_macos(&six), fixed("http://[fd00::1]:8443", &direct));
    }

    #[test]
    fn the_settings_of_windows_give_the_fixed_proxy_with_its_exceptions() {
        let one = |server| from_windows(true, server, "", "");
        for place in ["proxy.example:8080", "http://proxy.example:8080/"] {
            assert_eq!(one(place), fixed("http://proxy.example:8080", &[]));
        }
        assert_eq!(one("proxy.example"), fixed("http://proxy.example:80", &[]));
        assert_eq!(
            one("http=web.example:80;https=secure.example:8443;socks=s.example:1080"),
            fixed("http://secure.example:8443", &[])
        );
        // A browser goes direct to encrypted servers here.
        assert_eq!(one("http=web.example:80"), OfComputer::Nothing);
        assert_eq!(one("socks=s.example:1080"), OfComputer::Nothing);
        assert_eq!(
            from_windows(
                true,
                "proxy.example:8080",
                "10.*;192.168.*.*;*.corp.example;intranet;<local>",
                "http://pac.example/proxy.pac"
            ),
            fixed(
                "http://proxy.example:8080",
                &["10.0.0.0/8", "192.168.0.0/16", ".corp.example", "intranet"]
            )
        );
        let off = |script| from_windows(false, "proxy.example:8080", "", script);
        assert_eq!(off(""), OfComputer::Nothing);
        assert_eq!(off("http://pac.example/proxy.pac"), OfComputer::Script);
    }

    /// Everything that comes out here can stand in the setting, or is refused there.
    #[test]
    fn an_exception_has_the_form_that_the_setting_takes() {
        for (entry, written) in [
            ("*.example", ".example"),
            ("10/8", "10.0.0.0/8"),
            ("10.1.2.3", "10.1.2.3"),
            ("intranet.example:8443", "intranet.example:8443"),
        ] {
            assert_eq!(exception(entry).as_deref(), Some(written));
            assert_eq!(
                subc_daemon::proxy_setting::check_direct(written),
                Ok(()),
                "{written}"
            );
        }
        for entry in ["*", "in*.example"] {
            let written = exception(entry).unwrap();
            assert!(
                subc_daemon::proxy_setting::check_direct(&written).is_err(),
                "{written}"
            );
        }
        for entry in ["", " ", "<local>", "<LOCAL>"] {
            assert_eq!(exception(entry), None);
        }
    }
}
