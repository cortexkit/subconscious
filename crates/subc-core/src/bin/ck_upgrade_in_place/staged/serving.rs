//! What is running at the moment `ck` stops, for the final line.
//!
//! An exit code says how far the upgrade got, not which program serves now: a
//! service that was restarted meanwhile started whatever file was at its startup
//! path. The parent decides from `serving` whether the old files may go back.

use std::{path::PathBuf, time::Duration};

use serde::Serialize;
use serde_json::Value;
use subc_control::ClientControlRequest;
use tokio::time::{self, Instant};

use super::super::{read, staged_clock, POLL_INTERVAL};
use super::{
    prepare::{PinnedClient, StartupIdentity},
    reconcile::observation,
};

/// A restarted service answers before it has hashed its own program, so allow
/// for that and no more: the parent is waiting for the final line.
const SERVING_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Serving {
    /// The same process running the same program as before the upgrade.
    Original,
    /// The program the parent asked to upgrade to, in any process.
    Candidate,
    /// Anything else, including a new process running the original program.
    Other,
    /// No service answered with its own digest in time.
    Unknown,
}

/// The service and program recorded before the request, and the wanted program.
pub(super) struct Installation {
    path: PathBuf,
    pid: u32,
    original_sha256: String,
    candidate_sha256: String,
}

impl Installation {
    pub(super) fn new(path: PathBuf, original: &StartupIdentity, candidate_sha256: &str) -> Self {
        Self {
            path,
            pid: original.pid,
            original_sha256: original.executable_sha256.clone(),
            candidate_sha256: candidate_sha256.into(),
        }
    }

    /// Ask on fresh connections until one reply names both the process and its
    /// digest. The connection file is read again each time, because a new
    /// service writes a new one at the same path.
    pub(super) async fn serving(&self) -> Serving {
        let deadline = staged_clock::deadline(SERVING_WAIT);
        time::timeout_at(deadline, async {
            while Instant::now() < deadline {
                if let Some(serving) = self.ask().await {
                    return serving;
                }
                time::sleep(POLL_INTERVAL).await;
            }
            Serving::Unknown
        })
        .await
        .unwrap_or(Serving::Unknown)
    }

    async fn ask(&self) -> Option<Serving> {
        let mut client = PinnedClient::connect(self.path.clone()).await.ok()?;
        let described = observation(&mut client, ClientControlRequest::ServerDescribe {}).await?;
        self.classify(&described)
    }

    fn classify(&self, described: &Value) -> Option<Serving> {
        if described["op"] != "server.describe" {
            return None;
        }
        let identity = &described["counters"]["daemon_identity"];
        let pid: u32 = read(&identity["pid"])?;
        let digest = identity["executable_sha256"].as_str()?;
        if pid == 0 || digest.is_empty() || described["pid"] != pid {
            return None;
        }
        Some(if pid == self.pid && digest == self.original_sha256 {
            Serving::Original
        } else if digest == self.candidate_sha256 {
            Serving::Candidate
        } else {
            Serving::Other
        })
    }
}
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const PID: u32 = 4321;

    #[test]
    fn a_program_is_named_by_process_and_digest_together() {
        let (old, new, third) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let installation = Installation {
            path: PathBuf::new(),
            pid: PID,
            original_sha256: old.clone(),
            candidate_sha256: new.clone(),
        };
        let describe = |pid: u32, digest: &str| {
            json!({"op": "server.describe", "pid": pid, "counters": {"daemon_identity": {
                "pid": pid, "executable_sha256": digest,
            }}})
        };
        for (pid, digest, expected) in [
            (PID, &old, Serving::Original),
            (PID, &new, Serving::Candidate),
            (PID + 1, &new, Serving::Candidate),
            // Restarted into the old file: the process the parent recorded is
            // gone, so its modules and connections are too.
            (PID + 1, &old, Serving::Other),
            (PID, &third, Serving::Other),
            (PID + 1, &third, Serving::Other),
        ] {
            assert_eq!(
                installation.classify(&describe(pid, digest)),
                Some(expected),
                "{pid} {digest}"
            );
        }

        let mut unhashed = describe(PID, &old);
        unhashed["counters"] = json!({});
        let mut inconsistent = describe(PID, &old);
        inconsistent["pid"] = json!(PID + 1);
        let mut other_reply = describe(PID, &old);
        other_reply["op"] = json!("supervisor.list");
        for reply in [unhashed, inconsistent, other_reply] {
            assert_eq!(installation.classify(&reply), None, "{reply}");
        }
    }
}
