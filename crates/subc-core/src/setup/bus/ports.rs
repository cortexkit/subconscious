use std::{
    fs,
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    time::Duration,
};

use subc_os::socket_peer::{loopback_socket_peer, SocketPeer};

use super::{BusControl, BusPaths, Ports, BUS_FAILURE, NATS_SERVER_MODULE};

pub(super) const NATS_HUB: &str = "nats-hub";
pub(super) const KEEP_SETTINGS: &str =
    "Setup left your port settings alone. Check those settings, then run `ck setup` again.";

pub(crate) struct Listener {
    pub(crate) process: Option<SocketPeer>,
    pub(crate) parent_pid: Option<u32>,
}

pub(super) fn loopback_port(conf: &str, name: &str) -> Option<u16> {
    conf.lines().find_map(|line| {
        let (key, address) = line.split_once(':')?;
        (key.trim() == name.trim_end_matches(':')).then_some(())?;
        let address = address.trim();
        address
            .strip_prefix('"')
            .and_then(|address| address.strip_suffix('"'))
            .unwrap_or(address)
            .strip_prefix("127.0.0.1:")?
            .parse::<u16>()
            .ok()
            .filter(|&port| port != 0)
    })
}

pub(crate) fn configured_listener(data_dir: &Path) -> Option<(u16, Option<String>)> {
    let conf = fs::read_to_string(data_dir.join("nats/server.conf")).ok()?;
    ["listen", "http"].into_iter().find_map(|name| {
        let port = loopback_port(&conf, name)?;
        Some((port, listener(port)?.program()))
    })
}

pub(crate) fn listener(port: u16) -> Option<Listener> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let error = TcpListener::bind(address).err()?;
    if error.kind() != ErrorKind::AddrInUse {
        return None;
    }
    // A bind alone also fails for sockets that are closing. A connection
    // confirms there is a listener, even if its process isn't visible to us.
    let stream = TcpStream::connect_timeout(&address, Duration::from_millis(100)).ok()?;
    let process = stream
        .local_addr()
        .ok()
        .and_then(|local| loopback_socket_peer(local, address));
    let parent_pid = process
        .as_ref()
        .and_then(|process| subc_os::parent_pid(process.pid));
    Some(Listener {
        process,
        parent_pid,
    })
}

#[derive(Debug)]
pub(super) struct Conflict {
    pub port: u16,
    pub program: Option<String>,
    pub holder: Holder,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Holder {
    Other,
    LocalServer,
    Hub,
    Unknown,
}

impl Conflict {
    pub fn reason(&self) -> String {
        let port = self.port;
        match self.holder {
            Holder::Other => {
                let program = self.program.as_deref().unwrap_or("Another program");
                format!("{program} uses port {port}.")
            }
            Holder::LocalServer => {
                format!("The local message bus server is already running on port {port}.")
            }
            Holder::Hub => {
                format!("The message bus for your other computers already uses port {port}.")
            }
            Holder::Unknown => {
                format!("Port {port} is in use, but Setup could not tell which program holds it.")
            }
        }
    }

    pub fn sentence(&self, action: &str) -> String {
        format!("{BUS_FAILURE} could not start. {} {action}", self.reason())
    }
}

impl Listener {
    pub(crate) fn program(&self) -> Option<String> {
        let name = self.process.as_ref()?.executable.file_name()?.to_str()?;
        (!name.chars().any(char::is_control)).then(|| name.to_owned())
    }

    fn belongs_to(&self, pid: u32) -> bool {
        // The socket can belong to the engine child of the supervised wrapper.
        self.parent_pid == Some(pid)
            || self
                .process
                .as_ref()
                .is_some_and(|process| process.pid == pid)
    }

    fn is_installed_server(&self, paths: &BusPaths<'_>) -> bool {
        let Some(process) = &self.process else {
            return false;
        };
        ["ck-nats-server", "ck-nats-engine"]
            .into_iter()
            .any(|name| {
                let installed = paths
                    .ck_bus
                    .with_file_name(crate::setup::components::platform_binary(name));
                process.executable == installed
                    || installed
                        .canonicalize()
                        .is_ok_and(|path| path == process.executable)
            })
    }
}

pub(super) fn conflict(
    control: &mut dyn BusControl,
    paths: &BusPaths<'_>,
    ports: Ports,
) -> Option<Conflict> {
    let (port, listener) = [ports.client, ports.monitor]
        .into_iter()
        .find_map(|port| Some((port, control.listener(port)?)))?;
    let holder = match server_process(control, NATS_SERVER_MODULE) {
        // Never move a running server, even if a different listener blocks its
        // other port. Only claim it holds this port when the PID confirms it.
        Some(Some(server)) if listener.belongs_to(server) => Holder::LocalServer,
        Some(None) => match server_process(control, NATS_HUB) {
            Some(Some(hub)) if listener.belongs_to(hub) => Holder::Hub,
            // A previous wrapper can leave its engine briefly behind while it
            // exits. Don't treat this installation's program as foreign.
            _ if listener.is_installed_server(paths) => Holder::Unknown,
            Some(Some(_)) if listener.parent_pid.is_some() => Holder::Other,
            // Both of our supervised servers are down. This also covers a
            // listener owned by another login whose process the OS hides.
            Some(None) => Holder::Other,
            _ => Holder::Unknown,
        },
        _ => Holder::Unknown,
    };
    if holder == Holder::Other && control.port_is_free(port) {
        return None;
    }
    Some(Conflict {
        port,
        program: listener.program(),
        holder,
    })
}

/// No answer, a confirmed absence, or an observed child PID, respectively.
pub(super) fn server_process(control: &mut dyn BusControl, module: &str) -> Option<Option<u32>> {
    let Some(status) = control.status(module).ok()? else {
        return Some(None);
    };
    if status.waiting_for_previous {
        return None;
    }
    // A server can already hold a listener before it registers, so a false
    // serving flag does not rule out a process that the supervisor launched.
    let pid = control.provenance(module).ok()?;
    (pid.is_some() || !status.live).then_some(pid)
}
