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
    /// ck-bus refuses the request. An older one that doesn't know it answers like this, too.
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

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// Waits for a port that is taken until `free_after`, while ck-bus answers with
    /// `answers` in turn. Returns when the wait ended and when each report was made, in
    /// seconds, and how often the port was looked at.
    async fn waited(
        free_after: u64,
        answers: &[Report],
    ) -> (Option<u64>, Vec<u64>, usize, Option<u16>) {
        let began = Instant::now();
        let looks = Cell::new(0);
        let reports = RefCell::new(Vec::new());
        let shown = TakenPort::default();
        let wait = wait(
            || {
                looks.set(looks.get() + 1);
                (began.elapsed() < Duration::from_secs(free_after)).then_some(17852)
            },
            &shown,
            |port| {
                assert_eq!(port, 17852);
                assert_eq!(shown.get(), Some(17852));
                let mut reports = reports.borrow_mut();
                let answer = answers[reports.len()].clone();
                reports.push(began.elapsed().as_secs());
                async { answer }
            },
        );
        let ended = tokio::time::timeout(Duration::from_secs(1_000), wait).await;
        let ended = ended.ok().map(|()| began.elapsed().as_secs());
        (ended, reports.take(), looks.get(), shown.get())
    }

    #[tokio::test(start_paused = true)]
    async fn a_free_port_is_not_waited_for_and_a_taken_one_is_looked_at_every_second() {
        assert_eq!(waited(0, &[]).await, (Some(0), vec![], 1, None));
        assert_eq!(waited(5, &[]).await, (Some(5), vec![], 6, None));
        assert_eq!(waited(15, &[]).await, (Some(15), vec![], 16, None));
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_that_stays_taken_is_reported_after_15_seconds() {
        // After a move the next state decides, not this wait.
        assert_eq!(
            waited(20, &[Report::Moved]).await,
            (None, vec![15], 16, Some(17852))
        );
        // Without one, the ports are looked at again.
        assert_eq!(
            waited(40, &[Report::Unchanged, Report::Unavailable]).await,
            (Some(40), vec![15, 30], 43, None)
        );
        // Nobody moves the hub, so its engine is started as if nobody had looked.
        let refused = Report::Refused("unknown".into());
        assert_eq!(
            waited(1_000, &[refused]).await,
            (Some(15), vec![15], 16, Some(17852))
        );
    }

    #[test]
    fn the_leaf_port_and_the_one_in_the_configuration_are_both_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("server.conf");
        let hold = || TcpListener::bind("127.0.0.1:0").unwrap();
        let port = |listener: &TcpListener| listener.local_addr().unwrap().port();
        let (leaf, admin) = (hold(), hold());
        let (leaf_port, admin_port) = (port(&leaf), port(&admin));
        std::fs::write(
            &config,
            format!("# ck-bus\nlisten: \"127.0.0.1:{admin_port}\"\nmax_control_line: 65536\n"),
        )
        .unwrap();
        assert_eq!(taken(leaf_port, &config), Some(leaf_port));
        drop(leaf);
        assert_eq!(taken(leaf_port, &config), Some(admin_port));
        drop(admin);
        assert_eq!(taken(leaf_port, &config), None);
        assert_eq!(taken(leaf_port, &dir.path().join("none")), None);
    }
}
