//! The look at the hub's two ports before its engine opens them.
//!
//! NATS ends the whole engine when a port is taken, and the daemon gives up on a module that
//! keeps ending. So the engine gets its listener only once both ports can be bound. A port
//! that stays taken is reported to ck-bus, which moves the hub to other ports and sends
//! them as the next state.

use std::{
    future::Future,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::time::{sleep_until, Instant};

/// How often a taken port is looked at again, and for how long. An earlier server may still
/// be ending, and frees its port by itself.
const LOOK_EVERY: Duration = Duration::from_secs(1);
const LOOK_FOR: Duration = Duration::from_secs(15);

/// What came of telling ck-bus about a taken port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Report {
    /// The hub has other ports now. They come with the next state.
    Moved,
    /// Nothing changed, for example because the port is free again.
    Unchanged,
    /// ck-bus can't be reached right now.
    Unavailable,
    /// ck-bus doesn't know the request, as before version 0.13.96, or refuses it.
    Refused(String),
}

/// The port that keeps the engine waiting now, for health. A plain lock, because the wait
/// isn't polled all the time and must not queue for a lock that others wait for.
#[derive(Clone, Default)]
pub(crate) struct TakenPort(Arc<Mutex<Option<u16>>>);

impl TakenPort {
    pub fn get(&self) -> Option<u16> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, port: Option<u16>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = port;
    }
}

/// Returns once the engine should open its ports: when `taken` names none any more, or when
/// `report` is refused, because nobody then moves the hub. The engine's own error tells
/// the rest, as it did before this check. After a move it never returns: these ports are
/// given up, and the caller starts over with the next state.
pub(crate) async fn wait<R: Future<Output = Report>>(
    taken: impl Fn() -> Option<u16>,
    shown: &TakenPort,
    report: impl Fn(u16) -> R,
) {
    loop {
        let began = Instant::now();
        let mut look = began;
        let port = loop {
            let port = taken();
            shown.set(port);
            let Some(port) = port else { return };
            if look >= began + LOOK_FOR {
                break port;
            }
            look += LOOK_EVERY;
            sleep_until(look).await;
        };
        eprintln!("ck-nats-server: another program uses port {port}, which the hub needs");
        match report(port).await {
            Report::Moved => std::future::pending().await,
            Report::Unchanged | Report::Unavailable => {}
            Report::Refused(reason) => {
                eprintln!("ck-nats-server: the hub keeps port {port}: {reason}");
                return;
            }
        }
    }
}

/// The first of the hub's two ports that can't be bound on 127.0.0.1 now. The admin port is
/// read from `server.conf` each time, because ck-bus can rewrite the file meanwhile. A file
/// without a readable one is the engine's to refuse.
pub(crate) fn taken(leaf: u16, config: &Path) -> Option<u16> {
    let admin = std::fs::read_to_string(config)
        .ok()
        .and_then(|text| admin_port(&text));
    [Some(leaf), admin]
        .into_iter()
        .flatten()
        .find(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, *port)).is_err())
}

/// The port of the `listen: "127.0.0.1:<port>"` line that ck-bus writes.
fn admin_port(config: &str) -> Option<u16> {
    config
        .lines()
        .find_map(|line| line.strip_prefix("listen: \"127.0.0.1:"))?
        .split_once('"')?
        .0
        .parse()
        .ok()
}
