//! The hub instance's `server.conf`, at `<cortexkit data dir>/nats-hub/server.conf`.
//!
//! - The hub operator (`operator.jwt` beside the file) and its system account, with a
//!   `full` (directory) resolver under the same directory that preloads the system
//!   account and the user's hub account. Later account updates (revocations) are pushed
//!   through the system account and kept by the resolver.
//! - JetStream with domain `hub`, its store under the same directory. A box's own
//!   server has domain `{box}`; the two must differ for an inbox to source across.
//! - `leafnodes { no_advertise: true }`. The leaf port and its TLS are not here: the
//!   engine builds the listener from the `hub_listener` state ck-bus sends, because the
//!   certificate's key lives in the vault.
//! - One client listener, on IPv4 loopback only, for ck-bus's own admin connection.
//!   Hub setup chooses its port (see [`choose_ports`]) and the hub record keeps it. A hub
//!   whose port another program took gets another one (see [`with_admin_port`]).

use std::{
    net::{Ipv4Addr, TcpListener},
    ops::Range,
    path::Path,
};

/// The hub's usual leaf port. The engine opens it at 127.0.0.1 only; other computers
/// reach it through Callosum, which gets the number from `ckbus.hub_identity_read`.
pub const HUB_LEAF_PORT: u16 = 7422;

/// The usual port of the hub instance's client listener, which only ck-bus uses. It is
/// below every platform's ephemeral range (Linux starts at 32768, macOS and Windows at
/// 49152), so no outgoing connection can be holding it.
pub const HUB_ADMIN_PORT: u16 = 17422;

const PORT_STEP: u16 = 10;
/// How many pairs there are. The last one is 8112 and 18112. All of them stay clear of the
/// ports `ck setup` gives the local server, whose client ports start at 14222 and
/// monitoring ports at 18222.
const PORT_PAIRS: u16 = 70;

/// The two ports of one hub instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubPorts {
    pub leaf: u16,
    pub admin: u16,
}

/// The ports for a hub that is set up for the first time, or that has to move because
/// another program holds one of its ports: the first pair that is free, from the account's
/// own place in the list on. The first account's place is the usual
/// pair. All accounts on a computer share the loopback ports, and another account's hub
/// may have its ports free now only because that account is signed out. `account` is the
/// number that `subc_os::account_number` gives. `local` is the local server's client port,
/// which is never chosen, even while that server is down.
pub fn choose_ports(
    account: u32,
    local: Option<u16>,
    is_free: impl Fn(u16) -> bool,
) -> Result<HubPorts, String> {
    let own = subc_os::account_slot(account, PORT_PAIRS);
    let free = |port| local != Some(port) && is_free(port);
    (own..PORT_PAIRS)
        .chain(0..own)
        .map(|step| HubPorts {
            leaf: HUB_LEAF_PORT + step * PORT_STEP,
            admin: HUB_ADMIN_PORT + step * PORT_STEP,
        })
        .find(|ports| free(ports.leaf) && free(ports.admin))
        .ok_or_else(|| {
            format!(
                "no free pair of ports for the hub between {HUB_LEAF_PORT}/{HUB_ADMIN_PORT} and \
                 {}/{}",
                HUB_LEAF_PORT + (PORT_PAIRS - 1) * PORT_STEP,
                HUB_ADMIN_PORT + (PORT_PAIRS - 1) * PORT_STEP
            )
        })
}

/// Whether a server can listen on this loopback port now.
pub fn port_is_free(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

/// The only host the admin listener is ever written with.
pub const HUB_ADMIN_HOST: &str = "127.0.0.1";

/// The JetStream domain of every hub, self-hosted or hosted.
pub const HUB_DOMAIN: &str = "hub";

const HEADER: &str = "# Written by ck-bus hub setup; ck-bus rewrites it when a hub key rotates.\n";

/// What the file names. Paths are absolute.
pub struct HubConf<'a> {
    pub admin_port: u16,
    pub js_dir: &'a Path,
    pub operator_jwt: &'a Path,
    pub jwt_dir: &'a Path,
    pub system_account: &'a str,
    pub system_account_jwt: &'a str,
    pub hub_account: &'a str,
    pub hub_account_jwt: &'a str,
}

impl HubConf<'_> {
    pub fn render(&self) -> Result<String, String> {
        for key in [self.system_account, self.hub_account] {
            if !key.starts_with('A') || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(format!("{key:?} is not an account public key"));
            }
        }
        Ok(format!(
            "{HEADER}\
             listen: {listen}\n\
             max_control_line: 65536\n\
             jetstream {{\n  store_dir: {js}\n  domain: {HUB_DOMAIN}\n}}\n\
             operator: {operator}\n\
             system_account: {system}\n\
             resolver {{\n  type: full\n  dir: {jwt}\n  allow_delete: false\n}}\n\
             resolver_preload {{\n  {system}: {system_jwt}\n  {hub}: {hub_jwt}\n}}\n\
             leafnodes {{\n  no_advertise: true\n}}\n",
            listen = quoted(&format!("{HUB_ADMIN_HOST}:{}", self.admin_port))?,
            js = path_text(self.js_dir)?,
            operator = path_text(self.operator_jwt)?,
            system = self.system_account,
            jwt = path_text(self.jwt_dir)?,
            system_jwt = quoted(self.system_account_jwt)?,
            hub = self.hub_account,
            hub_jwt = quoted(self.hub_account_jwt)?,
        ))
    }
}

/// A moved hub keeps its operator and preloaded account JWTs. Edit only the
/// three path lines written by the hub renderer, leaving other files alone.
pub(super) fn with_current_paths(
    text: &str,
    js_dir: &Path,
    operator_jwt: &Path,
    jwt_dir: &Path,
) -> Result<Option<String>, String> {
    if text.lines().next() != Some(HEADER.trim_end_matches('\n')) {
        return Ok(None);
    }

    let mut fields = [
        ("  store_dir: ", path_text(js_dir)?, false),
        ("operator: ", path_text(operator_jwt)?, false),
        ("  dir: ", path_text(jwt_dir)?, false),
    ];
    let mut updated = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if let Some((prefix, path, seen)) = fields
            .iter_mut()
            .find(|(prefix, _, _)| body.starts_with(*prefix))
        {
            if *seen {
                return Err(format!("more than one {} path", prefix.trim()));
            }
            *seen = true;
            let value = &body[prefix.len()..];
            let end = quoted_path_end(value)
                .ok_or_else(|| format!("invalid quoted {} path", prefix.trim()))?;
            updated.push_str(prefix);
            updated.push_str(path);
            updated.push_str(&line[prefix.len() + end..]);
        } else {
            updated.push_str(line);
        }
    }
    if let Some((prefix, _, _)) = fields.iter().find(|(_, _, seen)| !seen) {
        return Err(format!("missing {} path", prefix.trim()));
    }
    Ok((updated != text).then_some(updated))
}

/// The admin port that a `server.conf` names.
pub(super) fn admin_port(text: &str) -> Result<u16, String> {
    let digits = &text[admin_port_range(text)?];
    digits
        .parse()
        .map_err(|_| format!("{digits:?} is not a port"))
}

/// The same `server.conf` with another admin port. Every other byte stays: the accounts and
/// their JWTs in it are signed, and they don't depend on the port.
pub(super) fn with_admin_port(text: &str, port: u16) -> Result<String, String> {
    let mut updated = text.to_string();
    updated.replace_range(admin_port_range(text)?, &port.to_string());
    Ok(updated)
}

/// Where the admin port stands in the one `listen` line that [`HubConf::render`] writes.
fn admin_port_range(text: &str) -> Result<Range<usize>, String> {
    let prefix = format!("listen: \"{HUB_ADMIN_HOST}:");
    let mut found = None;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        if let Some((port, _)) = line
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once('"'))
        {
            if found.is_some() {
                return Err("more than one listen line".into());
            }
            let start = line_start + prefix.len();
            found = Some(start..start + port.len());
        }
        line_start += line.len();
    }
    found.ok_or_else(|| "missing listen line".into())
}

fn quoted_path_end(value: &str) -> Option<usize> {
    let mut escaped = false;
    for (index, byte) in value.strip_prefix('"')?.bytes().enumerate() {
        if byte == b'"' && !escaped {
            return Some(index + 2);
        }
        escaped = byte == b'\\' && !escaped;
    }
    None
}

/// The admin connection's URL.
pub fn admin_url(admin_port: u16) -> String {
    format!("nats://{HUB_ADMIN_HOST}:{admin_port}")
}

/// The port of a `nats://host:port` URL, for the collision check against the local
/// server.
pub fn url_port(url: &str) -> Option<u16> {
    let authority = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = authority.split('/').next()?;
    authority.rsplit_once(':')?.1.parse().ok()
}

/// A double-quoted string in the nats-server config grammar, where `\` starts an escape
/// (so a Windows path needs its backslashes doubled).
fn quoted(value: &str) -> Result<String, String> {
    if value.chars().any(char::is_control) {
        return Err(format!("{value:?} contains a control character"));
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn path_text(path: &Path) -> Result<String, String> {
    quoted(
        path.to_str()
            .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_has_one_loopback_listener_domain_hub_and_both_accounts_preloaded() {
        let conf = HubConf {
            admin_port: 17432,
            js_dir: Path::new(r"C:\hub dir\js"),
            operator_jwt: Path::new("/hub/operator.jwt"),
            jwt_dir: Path::new("/hub/jwt"),
            system_account: "ASYS",
            system_account_jwt: "s.s.s",
            hub_account: "AHUB",
            hub_account_jwt: "h.h.h",
        }
        .render()
        .unwrap();
        assert!(conf.starts_with(HEADER));
        let listens: Vec<_> = conf.lines().filter(|l| l.starts_with("listen")).collect();
        assert_eq!(listens, ["listen: \"127.0.0.1:17432\""]);
        assert!(!conf.contains("http"), "{conf}");
        assert!(conf.contains("  domain: hub\n"), "{conf}");
        assert!(conf.contains("  type: full\n"), "{conf}");
        assert!(
            conf.contains("  ASYS: \"s.s.s\"\n  AHUB: \"h.h.h\"\n"),
            "{conf}"
        );
        assert!(
            conf.contains("leafnodes {\n  no_advertise: true\n}"),
            "{conf}"
        );
        assert!(conf.contains(r#"store_dir: "C:\\hub dir\\js""#), "{conf}");
        // The leaf port and TLS come from the engine's state, never from this file.
        assert!(!conf.contains("7422") && !conf.contains("tls"), "{conf}");
    }

    #[test]
    fn a_port_reads_back_from_its_url() {
        assert_eq!(url_port("nats://127.0.0.1:14222"), Some(14222));
        assert_eq!(url_port(&admin_url(17432)), Some(17432));
    }

    #[test]
    fn another_admin_port_changes_nothing_else_in_the_file() {
        let conf = "# listen: \"127.0.0.1:1\"\nlisten: \"127.0.0.1:17422\" # 17422\r\nx: 17422";
        assert_eq!(admin_port(conf), Ok(17422));
        let moved = with_admin_port(conf, 7).unwrap();
        assert_eq!(
            moved,
            "# listen: \"127.0.0.1:1\"\nlisten: \"127.0.0.1:7\" # 17422\r\nx: 17422"
        );
        assert_eq!(admin_port(&moved), Ok(7));
        for unreadable in [
            "",
            "listen: 127.0.0.1:17422",
            "listen: \"0.0.0.0:17422\"",
            "listen: \"127.0.0.1:1\"\nlisten: \"127.0.0.1:2\"",
        ] {
            assert!(admin_port(unreadable).is_err(), "{unreadable}");
            assert!(with_admin_port(unreadable, 7).is_err(), "{unreadable}");
        }
    }

    #[test]
    fn every_account_starts_at_its_own_pair_and_wraps_around_the_list() {
        let ports = |leaf, admin| Ok(HubPorts { leaf, admin });
        let first = subc_os::FIRST_ACCOUNT;
        assert_eq!(choose_ports(first, None, |_| true), ports(7422, 17422));
        assert_eq!(choose_ports(first + 1, None, |_| true), ports(7432, 17432));
        assert_eq!(
            choose_ports(first + 1, None, |port| port != 17432),
            ports(7442, 17442)
        );
        assert_eq!(choose_ports(first + 69, None, |_| true), ports(8112, 18112));
        assert_eq!(
            choose_ports(first + 69, None, |port| port != 8112),
            ports(7422, 17422)
        );
    }

    #[test]
    fn the_usual_pair_is_taken_when_free_and_otherwise_the_next_pair_where_both_are() {
        let ports = |leaf, admin| Ok(HubPorts { leaf, admin });
        assert_eq!(
            choose_ports(subc_os::FIRST_ACCOUNT, None, |_| true),
            ports(7422, 17422)
        );
        assert_eq!(
            choose_ports(subc_os::FIRST_ACCOUNT, None, |port| port != 7422),
            ports(7432, 17432)
        );
        // One port of a pair is not enough.
        assert_eq!(
            choose_ports(subc_os::FIRST_ACCOUNT, None, |port| ![7422, 17432]
                .contains(&port)),
            ports(7442, 17442)
        );
        // The local server's port isn't chosen, although it is free while that server is down.
        assert_eq!(
            choose_ports(subc_os::FIRST_ACCOUNT, Some(17422), |_| true),
            ports(7432, 17432)
        );

        let asked = std::cell::RefCell::new(Vec::new());
        let error = choose_ports(subc_os::FIRST_ACCOUNT, None, |port| {
            asked.borrow_mut().push(port);
            port < 10_000
        })
        .unwrap_err();
        assert!(error.contains("7422/17422"), "{error}");
        for port in asked.into_inner() {
            assert!(
                (7422..14222).contains(&port) || (17422..18222).contains(&port),
                "{port}"
            );
        }
    }
}
