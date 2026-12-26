//! Ending the modules of a daemon that stops on Windows.

use std::{future::Future, time::Duration};

use subc_control::ModuleProtocol;
use tokio::time::{sleep, timeout, Instant};
use tracing::{info, warn};

use super::{shutdown_budget, shutdown_cap, ChildRoster};

const POLL: Duration = Duration::from_millis(10);

/// Give every module the time to run its own teardown before the daemon exits.
///
/// The caller has already closed every connection, which is a module's one stop
/// request. Whatever still runs after its drain budget ends with this process:
/// each child is in a job that Windows ends when the daemon's handle to it
/// closes. That also ends `protocol: "none"` programs, which have no connection
/// and which Windows has no way to ask, so nothing waits for them.
///
/// Spawns are refused first, so a module exiting on EOF is not restarted.
pub(crate) async fn end_children_for_daemon_shutdown(
    roster: &ChildRoster,
    signal_deadline: Option<Instant>,
    already_escalated: bool,
    escalate: impl Future<Output = ()>,
) {
    roster.close();
    if already_escalated {
        return;
    }
    let started = Instant::now();
    let cap = shutdown_cap(started, signal_deadline);
    let wait = async {
        tokio::join!(
            wait_for_modules(roster, started, cap),
            // A probe that doesn't end ends with the daemon, like the modules.
            async { drop(timeout(cap, roster.join_catalog_probes()).await) },
        );
    };
    tokio::select! {
        () = escalate => {}
        () = wait => {}
    }
    info!(
        child_stop_elapsed_ms = started.elapsed().as_millis() as u64,
        "supervised child shutdown wait complete"
    );
}

async fn wait_for_modules(roster: &ChildRoster, started: Instant, cap: Duration) {
    loop {
        let (late, waiting): (Vec<_>, Vec<_>) = roster
            .live()
            .into_iter()
            .map(|(_, entry)| entry)
            .filter(|entry| entry.protocol == ModuleProtocol::Subc)
            .partition(|entry| started.elapsed() >= shutdown_budget(entry, cap));
        if waiting.is_empty() {
            for entry in late {
                warn!(
                    module_id = %entry.module_id,
                    pid = entry.pid,
                    "supervised module still running at its shutdown deadline after EOF; it ends with the daemon"
                );
            }
            return;
        }
        sleep(POLL).await;
    }
}
