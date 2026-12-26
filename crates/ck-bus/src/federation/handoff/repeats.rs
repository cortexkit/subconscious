//! The log lines for messages that this computer has already, and therefore drops. A few of
//! them are normal after a lost connection. Many from one computer can mean that it gives
//! numbers out twice, and then its new messages get lost.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use cortexkit_bus_naming::federation::BoxId;
use serde_json::json;
use tokio::time::Instant;

use crate::federation::leaf::area::log_event;

/// For each sender, there is at most one line in this time.
const EVERY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Repeats(Mutex<BTreeMap<String, Sender>>);

#[derive(Default)]
struct Sender {
    /// Dropped since the last line.
    count: u64,
    logged: Option<Instant>,
}

impl Repeats {
    /// Only for a sender whose signature was checked, so that nobody can fill the list.
    pub(super) fn dropped(&self, sender: &BoxId) {
        let mut senders = self.lock();
        let entry = senders.entry(sender.as_str().to_owned()).or_default();
        entry.count += 1;
        entry.log(sender.as_str());
    }

    /// Logs what came after a line, once its minute is over.
    pub(super) async fn run(&self) {
        loop {
            tokio::time::sleep(EVERY).await;
            for (name, sender) in self.lock().iter_mut() {
                sender.log(name);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Sender>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl Sender {
    fn log(&mut self, name: &str) {
        if self.count == 0 || self.logged.is_some_and(|at| at.elapsed() < EVERY) {
            return;
        }
        log_event(
            "ckbus.federation.repeats_dropped",
            json!({ "sender": name, "count": self.count }),
        );
        *self = Self {
            count: 0,
            logged: Some(Instant::now()),
        };
    }
}
