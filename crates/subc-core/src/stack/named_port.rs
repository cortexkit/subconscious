//! Why the service can't start when the settings name a port that another program has.
//! Without a named port the service takes a free one, so this is the only such case.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, TcpListener},
    path::Path,
};

/// One sentence with the way out, or `None` when the settings name no port or it is free.
/// Ask only while this account's service isn't running, because it would hold the port.
pub(crate) fn in_use(settings: &Path) -> Option<String> {
    let port = subc_daemon::daemon_config::load(settings).ok()??.port?;
    let error = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).err()?;
    (error.kind() == ErrorKind::AddrInUse).then(|| {
        format!(
            "Another program uses port {port}, which your settings name for CortexKit: change or remove \"port\" in {}, then run ck stack start.",
            settings.display()
        )
    })
}
