//! Why the service can't start when the settings name a port that another program has.
//! Without a named port the service takes a free one, so this is the only such case.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, TcpListener},
    path::Path,
};

pub(crate) fn in_use(settings: &Path) -> Option<String> {
    conflict(settings).map(|conflict| conflict.reason)
}

#[derive(Clone)]
pub(crate) struct PortConflict {
    pub(crate) port: u16,
    pub(crate) reason: String,
}

/// Ask only while this account's service isn't running, because it would hold the port.
pub(crate) fn conflict(settings: &Path) -> Option<PortConflict> {
    let port = subc_daemon::daemon_config::load(settings).ok()??.port?;
    let error = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).err()?;
    (error.kind() == ErrorKind::AddrInUse).then(|| PortConflict {
        port,
        reason: format!(
            "Another program uses port {port}, which your settings name for CortexKit: change or remove \"port\" in {}, then run ck stack start.",
            settings.display()
        ),
    })
}
