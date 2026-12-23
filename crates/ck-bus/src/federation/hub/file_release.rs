//! Deletes files from the hub's object store when their sender or receiver asks.
//!
//! Computers and modules can't purge that store themselves. They send a request to
//! `HubFile::release_subject`, and this side checks the subject and purges exactly that
//! file. The server has already checked that the first id in the subject belongs to the
//! computer that asks: its grant allows no other.

use std::time::Duration;

use cortexkit_bus_naming::federation::{HubFile, CUTS_RELEASE_SUBJECT, CUTS_STREAM};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use super::{production::CONNECTION_REUSE, seams::ReleaseConnection};
use crate::{bootstrap::plane::OpenClient, federation::leaf::area::log_event};

/// How long the server may take to purge one subject.
const PURGE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long after a request the answer may still be sent.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(60);

/// The allow lists of the user that serves these requests. It may answer each request
/// once, and it can reach no other stream.
pub fn user_permissions(user_public: &str) -> (Vec<String>, Vec<String>) {
    (
        vec![purge_api()],
        vec![
            CUTS_RELEASE_SUBJECT.to_string(),
            format!("_INBOX.{user_public}.>"),
        ],
    )
}

fn purge_api() -> String {
    format!("$JS.API.STREAM.PURGE.{CUTS_STREAM}")
}

/// One connection that answers release requests until this is dropped.
pub struct ReleaseService {
    open: OpenClient,
    opened: tokio::time::Instant,
    task: JoinHandle<()>,
}

impl ReleaseService {
    /// Returns once the server has the subscription, so that a new connection can take
    /// over from an old one without missing a request.
    pub async fn start(open: OpenClient) -> Result<Self, String> {
        let mut requests = open
            .client
            .subscribe(CUTS_RELEASE_SUBJECT)
            .await
            .map_err(|error| format!("subscribe to file releases: {error}"))?;
        open.client
            .flush()
            .await
            .map_err(|error| format!("subscribe to file releases: {error}"))?;
        let client = open.client.clone();
        let task = tokio::spawn(async move {
            let mut last_refusal = None;
            while let Some(request) = requests.next().await {
                let answer = match release(&client, request.subject.as_str()).await {
                    Ok(()) => json!({ "released": true }),
                    Err(refusal) => {
                        refusal.log_once(request.subject.as_str(), &mut last_refusal);
                        refusal.to_json()
                    }
                };
                if let Some(reply) = request.reply {
                    // A lost answer is harmless: the computer asks again.
                    let _ = client.publish(reply, answer.to_string().into()).await;
                }
            }
        });
        Ok(Self {
            open,
            opened: tokio::time::Instant::now(),
            task,
        })
    }
}

impl ReleaseConnection for ReleaseService {
    /// Also false when this connection's credential ends soon.
    fn usable(&self) -> bool {
        !self.task.is_finished()
            && self.opened.elapsed() < CONNECTION_REUSE
            && self.open.client.connection_state() == async_nats::connection::State::Connected
    }
}

impl Drop for ReleaseService {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Refused {
    /// `invalid_release`: asking again can't help. `release_failed`: ask again later.
    code: &'static str,
    message: String,
}

impl Refused {
    fn to_json(&self) -> Value {
        json!({ "error": { "code": self.code, "message": self.message } })
    }

    /// A computer that repeats the same request must not fill the log.
    fn log_once(&self, subject: &str, last: &mut Option<(String, Refused)>) {
        let computer = subject.split('.').nth(2).unwrap_or_default();
        if last
            .as_ref()
            .is_some_and(|(who, refusal)| who == computer && refusal == self)
        {
            return;
        }
        log_event(
            "ckbus.federation.file_release_refused",
            json!({ "computer": computer, "code": self.code, "reason": self.message }),
        );
        *last = Some((computer.to_string(), self.clone()));
    }
}

/// Purges the file that `subject` names. A file that is already gone counts as released.
async fn release(client: &async_nats::Client, subject: &str) -> Result<(), Refused> {
    let (file, _) = HubFile::parse_release(subject).map_err(|error| Refused {
        code: "invalid_release",
        message: error.to_string(),
    })?;
    // The content first: while the description is there, the file can still be named.
    for subject in [file.content_subject(), file.description_subject()] {
        purge(client, &subject).await.map_err(|message| Refused {
            code: "release_failed",
            message,
        })?;
    }
    Ok(())
}

/// Purges one exact subject. The subject comes from [`HubFile`], so it has no wildcard.
async fn purge(client: &async_nats::Client, subject: &str) -> Result<(), String> {
    let request = json!({ "filter": subject }).to_string();
    let reply = tokio::time::timeout(PURGE_TIMEOUT, client.request(purge_api(), request.into()))
        .await
        .map_err(|_| "the message bus server didn't answer in time".to_string())?
        .map_err(|error| format!("the message bus server didn't answer: {error}"))?;
    let reply: Value = serde_json::from_slice(&reply.payload)
        .map_err(|error| format!("the message bus server's answer is not JSON: {error}"))?;
    if reply["success"] == json!(true) {
        return Ok(());
    }
    Err(format!(
        "the message bus server refused: {}",
        reply["error"]["description"]
            .as_str()
            .unwrap_or("no reason given")
    ))
}
