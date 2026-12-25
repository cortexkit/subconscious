//! Closing the modules' hub connections when this computer's hub becomes another one.
//!
//! A module reaches the hub through its own connection to the local server, and that
//! connection stays open when the leaf link moves to another hub. Issuance drops the old
//! hub's credentials (`Issuance::end_hub_credentials`); this file closes their
//! connections, so that each module reconnects, learns that its credential is over and
//! asks for one of the new hub.
//!
//! A connection that ck-bus saw connect is kicked, and no account JWT is needed for it:
//! ck-bus holds the private key and signs no connect for an ended credential. ck-bus does
//! not see every connection, though. One made before this process started, for example
//! before an update in place, is unknown (see `connections`), and the grant of ck-bus's
//! system user does not let it ask the server for the list. The census still names the
//! credential of such a connection, so that credential is revoked: the server closes
//! every connection of a revoked user itself.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use cortexkit_bus_naming::federation::HUB_MODULES;
use futures_util::future::join_all;
use serde_json::json;

use super::{handler::Area, kick_target, log_event, RevocationPlane, Target};
use crate::{
    bootstrap::census::HUB_PREFIX,
    issuance::{
        census::CensusValue, EndedHubCredential, EndedProgress, HubChange, HubCredentials, Issuance,
    },
};

/// The longest wait for the census. The leaf link waits for this read, so every row it
/// returns was written under the old hub. A read that came back later could show a
/// credential of the new hub, which must not be revoked.
const CENSUS_WAIT: Duration = Duration::from_secs(1);

/// Ends the modules' hub credentials when the hub changes.
pub struct HubCredentialEnder {
    issuance: Arc<Issuance>,
    area: Arc<Area>,
}

type CensusRow = (&'static str, Result<Option<CensusValue>, String>);

impl HubCredentialEnder {
    pub fn new(issuance: Arc<Issuance>, area: Arc<Area>) -> Self {
        Self { issuance, area }
    }

    /// Kicks the known connections of an ended credential. Returns whether this process
    /// ever knew one.
    async fn kick(&self, plane: &RevocationPlane, ended: &EndedHubCredential) -> bool {
        let public = &ended.issued.credential_public;
        let targets = self.area.revoker().connections().targets(public);
        if targets.is_empty() {
            return ended.progress == EndedProgress::Kicked;
        }
        self.issuance
            .hub_credential_progress(ended, EndedProgress::Kicked);
        for target in &targets {
            if let Err(reason) = kick_target(plane.system.as_ref(), target).await {
                log_event(
                    "ckbus.revocation.hub_change_kick_failed",
                    json!({
                        "level": "WARN",
                        "module_id": ended.issued.module_id,
                        "credential_public": public,
                        "client_id": target.client_id,
                        "reason": reason,
                        "residual": RESIDUAL,
                    }),
                );
            }
        }
        true
    }

    /// The hub credentials that the census names now.
    async fn census(&self, plane: &RevocationPlane) -> Vec<CensusRow> {
        join_all(HUB_MODULES.iter().map(|module_id| async move {
            let key = format!("{HUB_PREFIX}{module_id}");
            let read = plane.box_plane.census_get(&plane.names, &key);
            let row = match tokio::time::timeout(CENSUS_WAIT, read).await {
                Ok(Ok(row)) => row.map(|row| CensusValue::parse(&row.value)).transpose(),
                Ok(Err(error)) => Err(error.message),
                Err(_) => Err(format!("no answer within {CENSUS_WAIT:?}")),
            };
            (*module_id, row)
        }))
        .await
    }

    /// The credentials whose connections this process can't kick: those that an earlier
    /// ck-bus process issued, and ended ones of which it never saw a connection.
    fn unseen(&self, rows: Vec<CensusRow>, kicked: &[&str]) -> Vec<Target> {
        let custody = &self.area.revoker().credentials.custody;
        let mut unseen = Vec::new();
        for (module_id, row) in rows {
            match row {
                Ok(None) => {}
                Ok(Some(value)) => {
                    let key = format!("{HUB_PREFIX}{module_id}");
                    let public = &value.credential_public;
                    let current = self
                        .issuance
                        .current(&key)
                        .is_some_and(|current| current.credential_public == *public);
                    if !current && !kicked.contains(&public.as_str()) && !custody.is_revoked(public)
                    {
                        unseen.push(Target::from_census(&key, &value));
                    }
                }
                Err(reason) => log_event(
                    "ckbus.revocation.hub_change_census_unread",
                    json!({
                        "level": "WARN",
                        "module_id": module_id,
                        "reason": reason,
                        "residual": RESIDUAL,
                    }),
                ),
            }
        }
        unseen
    }
}

/// What is left when a connection could not be closed.
const RESIDUAL: &str = "the module learns of the new hub at its next renewal or reconnect";

#[async_trait]
impl HubCredentials for HubCredentialEnder {
    fn end(&self, new_hub: Option<&str>) {
        self.issuance.end_hub_credentials(new_hub);
    }

    async fn close(&self, change: HubChange) {
        let ended = self.issuance.ended_hub_credentials();
        let plane = self.area.plane();
        let unseen = if let Some(plane) = &plane {
            let (known, rows) = tokio::join!(
                join_all(ended.iter().map(|ended| self.kick(plane, ended))),
                self.census(plane),
            );
            let kicked: Vec<&str> = ended
                .iter()
                .zip(known)
                .filter(|(_, known)| *known)
                .map(|(ended, _)| ended.issued.credential_public.as_str())
                .collect();
            self.unseen(rows, &kicked)
        } else {
            log_event(
                "ckbus.revocation.hub_change_connections_kept",
                json!({
                    "level": "WARN",
                    "reason": "ck-bus has no connection to the local server yet",
                    "residual": RESIDUAL,
                }),
            );
            Vec::new()
        };

        let mut modules: Vec<&str> = ended
            .iter()
            .filter(|ended| ended.progress == EndedProgress::Ended)
            .map(|ended| {
                self.issuance
                    .hub_credential_progress(ended, EndedProgress::Logged);
                ended.issued.module_id.as_str()
            })
            .chain(unseen.iter().filter_map(|target| {
                let logged = ended.iter().any(|ended| {
                    ended.progress != EndedProgress::Ended
                        && ended.issued.credential_public == target.user_public
                });
                (!logged).then(|| module_of(target))
            }))
            .collect();
        modules.sort_unstable();
        modules.dedup();
        if !modules.is_empty() {
            let issued_under = ended.iter().find_map(|ended| ended.issued.hub_id.clone());
            log_event(
                "ckbus.federation.hub_credentials_ended",
                json!({
                    "old_hub": change.old_hub.or(issued_under),
                    "new_hub": change.new_hub,
                    "old_hub_computer": change.old_computer,
                    "new_hub_computer": change.new_computer,
                    "modules": modules,
                }),
            );
        }

        let Some(plane) = plane else { return };
        for target in unseen {
            let module_id = module_of(&target).to_owned();
            // A revocation that fails keeps its record, and the revocation task retries it.
            if let Err(error) = self.area.revoker().revoke(&plane, target).await {
                log_event(
                    "ckbus.revocation.hub_change_revocation_failed",
                    json!({
                        "level": "WARN",
                        "module_id": module_id,
                        "reason": error.to_string(),
                        "residual": RESIDUAL,
                    }),
                );
            }
        }
    }
}

fn module_of(target: &Target) -> &str {
    let key = &target.identity.module_id;
    key.strip_prefix(HUB_PREFIX).unwrap_or(key)
}
