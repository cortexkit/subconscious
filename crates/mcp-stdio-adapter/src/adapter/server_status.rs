//! What the adapter knows about each server's child, readable at any moment.
//!
//! A server's own state is locked for as long as a call to it runs. Readers of
//! the Connectors rows must not wait for that, so every change is also noted
//! here, behind a lock that is only ever held briefly.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use tokio::sync::watch;

use super::SpawnFailureCause;

/// Tells watchers that something a row or the Access choices are made of may
/// have changed. Several changes in a row look like one to a slow watcher.
#[derive(Clone)]
pub(crate) struct Changes(Arc<watch::Sender<()>>);

impl Changes {
    pub(crate) fn new() -> Self {
        Self(Arc::new(watch::Sender::new(())))
    }

    pub(crate) fn note(&self) {
        self.0.send_replace(());
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerStatus {
    /// Nothing runs, and nothing went wrong when the child last ended.
    Idle,
    Starting,
    Running,
    /// The last start was refused or failed, or the server ended right after it.
    Failed(SpawnFailureCause),
}

pub(super) struct ServerStatuses {
    /// Servers that aren't listed are idle.
    known: Mutex<BTreeMap<String, ServerStatus>>,
    changes: Changes,
}

impl ServerStatuses {
    pub(super) fn new(changes: Changes) -> Self {
        Self {
            known: Mutex::new(BTreeMap::new()),
            changes,
        }
    }

    pub(super) fn get(&self, server: &str) -> ServerStatus {
        let known = self.known.lock().expect("server status lock");
        known.get(server).copied().unwrap_or(ServerStatus::Idle)
    }

    /// Returns what was known before.
    pub(super) fn set(&self, server: &str, status: ServerStatus) -> ServerStatus {
        let before = {
            let mut known = self.known.lock().expect("server status lock");
            match status {
                ServerStatus::Idle => known.remove(server),
                status => known.insert(server.to_string(), status),
            }
            .unwrap_or(ServerStatus::Idle)
        };
        if before != status {
            self.changes.note();
        }
        before
    }

    /// The child is gone. A failure noted just before stays: it says why.
    pub(super) fn child_ended(&self, server: &str) {
        if self.get(server) == ServerStatus::Running {
            self.set(server, ServerStatus::Idle);
        }
    }

    pub(super) fn begin_start<'a>(&'a self, server: &'a str) -> Start<'a> {
        let before = match self.set(server, ServerStatus::Starting) {
            failed @ ServerStatus::Failed(_) => failed,
            _ => ServerStatus::Idle,
        };
        Start {
            statuses: self,
            server,
            outcome: before,
        }
    }
}

/// A start in progress. A caller can give up in the middle of one, which drops
/// this and puts back what was known before.
pub(super) struct Start<'a> {
    statuses: &'a ServerStatuses,
    server: &'a str,
    outcome: ServerStatus,
}

impl Start<'_> {
    pub(super) fn end(mut self, outcome: ServerStatus) {
        self.outcome = outcome;
    }
}

impl Drop for Start<'_> {
    fn drop(&mut self) {
        self.statuses.set(self.server, self.outcome);
    }
}
