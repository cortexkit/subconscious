//! What the adapter knows about each server's child, readable at any moment.
//!
//! It is kept by the server's name, so it outlives a change of the server's
//! settings, and every change of it can be announced to the readers of the
//! Connectors rows.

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

    /// Returns the status to go back to if the start is given up.
    pub(super) fn begin_start(&self, server: &str) -> ServerStatus {
        match self.set(server, ServerStatus::Starting) {
            failed @ ServerStatus::Failed(_) => failed,
            _ => ServerStatus::Idle,
        }
    }
}
