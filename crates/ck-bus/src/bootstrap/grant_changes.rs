//! Retire stale permissions before exposing bootstrap's box plane to issuance.
//!
//! A credential keeps the permissions it was signed with for as long as its connection
//! lives: renewal re-signs the same key, and nothing makes the holder reconnect. So when
//! a module's grant changes between builds, boot revokes the credential its census row
//! names, and the holder fetches a fresh one under the current grant.
//!
//! Box credentials are users of the box account, revoked through the box account JWT
//! bootstrap has just pushed. Hub credentials (`hub.<module>` census rows) are users of
//! the federation account `fed_<machine id>` on the same local server, revoked through
//! that account's own JWT.

use super::{
    account_jwt::{decode_claims, revocations, sign_account_jwt, AccountClaims},
    cause,
    census::{recover_credential_public, CensusValue, HUB_PREFIX},
    federation_account::{
        federation_account_name, federation_claims_from_server, hub_module_user_grant,
    },
    log_event,
    plane::{apply_account_jwt, ApplyError, BoxPlane, SystemPlane},
    unix_now, Failure,
};
use crate::{credentials::Credentials, grants};
use cortexkit_bus_naming::{federation::BoxId, AccountNames};
use serde_json::json;

/// The federation account that hub-module users belong to, when boot knows one.
pub(crate) struct FederationAccount<'a> {
    /// This computer's box id (its machine id), which every hub grant is derived from.
    pub box_id: &'a BoxId,
    /// The federation account's public key (`A...`).
    pub account_public: &'a str,
}

/// A credential to revoke: its census key, its user public key, and the logged cause.
type Change = (String, String, &'static str);

/// A revoked credential's census key and the cause logged for it.
pub(crate) type Revoked = (String, &'static str);

/// Revokes every credential whose census row records a grant other than the current
/// one, and answers the census keys it revoked with their causes. Without a federation
/// account (`federation` is `None`), `hub.` rows are skipped: no account exists that
/// could hold, or revoke, their users.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn revoke_changed(
    credentials: &Credentials,
    system: &dyn SystemPlane,
    box_plane: &dyn BoxPlane,
    names: &AccountNames,
    own_module: &str,
    signer_id: &str,
    claims: &mut AccountClaims,
    federation: Option<FederationAccount<'_>>,
) -> Result<Vec<Revoked>, Failure> {
    let census_failure = |message| Failure::retry(cause::CENSUS_UNAVAILABLE, message);
    let mut changed = Vec::new();
    let mut hub_changed = Vec::new();
    for module_id in box_plane
        .census_keys(names)
        .await
        .map_err(|e| census_failure(e.message))?
    {
        // ck-bus has its own grant and rotates its user on every boot already.
        if module_id == own_module {
            continue;
        }
        let hub_module = module_id.strip_prefix(HUB_PREFIX).map(str::to_owned);
        if hub_module.is_some() && federation.is_none() {
            continue;
        }
        let Some(record) = box_plane
            .census_get(names, &module_id)
            .await
            .map_err(|e| census_failure(e.message))?
        else {
            continue;
        };
        let value = match CensusValue::parse(&record.value) {
            Ok(value) => value,
            Err(reason) => {
                log_event(
                    "ckbus.bootstrap.census_value_damaged",
                    json!({"level": "WARN", "key": module_id, "reason": reason}),
                );
                if let Some(key) = recover_credential_public(&record.value) {
                    if hub_module.is_some() {
                        // Checked against the federation account's revocations later.
                        hub_changed.push((module_id, key, "census_damaged"));
                    } else if !claims.revocations.contains_key(&key) {
                        changed.push((module_id, key, "census_damaged"));
                    }
                }
                continue;
            }
        };
        if let (Some(module), Some(federation)) = (&hub_module, &federation) {
            let reason = match hub_module_user_grant(federation.box_id, module) {
                Some(grant)
                    if value.grant_digest.as_deref()
                        == Some(grant.permission_digest().as_str()) =>
                {
                    continue
                }
                Some(_) => "grant_changed",
                None => "grant_removed",
            };
            hub_changed.push((module_id, value.credential_public, reason));
            continue;
        }
        if claims.revocations.contains_key(&value.credential_public) {
            continue;
        }
        // Reuse the existing key: its inbox is itself part of the permission set.
        // Issuance currently binds no rooms, regardless of older census metadata.
        let reason = match grants::issued_grant(names, &module_id, &value.credential_public, &[]) {
            Ok(grant)
                if value.grant_digest.as_deref() == Some(grant.permission_digest().as_str()) =>
            {
                continue
            }
            Ok(_) => "grant_changed",
            Err(_) => "grant_removed",
        };
        changed.push((module_id, value.credential_public, reason));
    }
    let mut revoked = revoke_box(credentials, system, signer_id, claims, changed).await?;
    if let Some(federation) = federation {
        revoked.extend(
            revoke_hub(
                credentials,
                system,
                signer_id,
                claims,
                &federation,
                hub_changed,
            )
            .await?,
        );
    }
    Ok(revoked)
}

/// One box account update retires every changed box credential.
async fn revoke_box(
    credentials: &Credentials,
    system: &dyn SystemPlane,
    signer_id: &str,
    claims: &mut AccountClaims,
    changed: Vec<Change>,
) -> Result<Vec<Revoked>, Failure> {
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let now = unix_now();
    let cutoff = credentials.latest_issue.cutoff(now);
    for (_, user, _) in &changed {
        claims.revocations.insert(user.clone(), cutoff);
    }
    claims.issued_at = now.max(claims.issued_at + 1);
    push(credentials, system, signer_id, claims).await?;
    // Keep census rows until replacement issuance; no consumer, stream, KV value, or
    // flow state is deleted.
    Ok(changed
        .into_iter()
        .map(|(module_id, _, reason)| {
            log_event(
                "ckbus.bootstrap.module_revoked",
                json!({"module_id": module_id, "cause": reason}),
            );
            (module_id, reason)
        })
        .collect())
}

/// One federation account update retires every changed hub credential. The account
/// JWT is looked up and rebuilt here, under the lock issuance and runtime revocation
/// take for the same account, because bootstrap holds no claims for it.
async fn revoke_hub(
    credentials: &Credentials,
    system: &dyn SystemPlane,
    signer_id: &str,
    box_claims: &AccountClaims,
    federation: &FederationAccount<'_>,
    changed: Vec<Change>,
) -> Result<Vec<Revoked>, Failure> {
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let _update = credentials.federation_account_update.lock().await;
    let account_public = federation.account_public;
    let Some(jwt) = system
        .lookup(account_public)
        .await
        .map_err(|error| Failure::retry(cause::BROKER_UNAVAILABLE, error.message))?
    else {
        // No account on the server means no hub user can authenticate either.
        log_event(
            "ckbus.bootstrap.hub_rows_skipped",
            json!({
                "account_public": account_public,
                "reason": "the server holds no JWT for the federation account",
            }),
        );
        return Ok(Vec::new());
    };
    let existing = decode_claims(&jwt)
        .filter(|claims| claims["sub"].as_str() == Some(account_public))
        .ok_or_else(|| {
            Failure::retry(
                cause::BROKER_UNAVAILABLE,
                format!("the server's JWT for {account_public} is not a JWT for that account"),
            )
        })?;
    let mut revoked = revocations(&existing);
    let changed: Vec<Change> = changed
        .into_iter()
        .filter(|(_, user, _)| !revoked.contains_key(user))
        .collect();
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let now = unix_now();
    let cutoff = credentials.latest_issue.cutoff(now);
    for (_, user, _) in &changed {
        revoked.insert(user.clone(), cutoff);
    }
    let claims = federation_claims_from_server(
        Some(&existing),
        account_public,
        &federation_account_name(federation.box_id.as_str()),
        Some((box_claims.name.as_str(), box_claims.account_public.as_str())),
        revoked,
        now,
        credentials.lifetime,
    );
    push(credentials, system, signer_id, &claims).await?;
    Ok(changed
        .into_iter()
        .map(|(module_id, _, reason)| {
            log_event(
                "ckbus.bootstrap.module_revoked",
                json!({"module_id": module_id, "domain": "hub", "cause": reason}),
            );
            (module_id, reason)
        })
        .collect())
}

/// Signs `claims` with the operator signer, pushes them and reads them back.
async fn push(
    credentials: &Credentials,
    system: &dyn SystemPlane,
    signer_id: &str,
    claims: &AccountClaims,
) -> Result<(), Failure> {
    let jwt = sign_account_jwt(
        credentials.vault.as_ref(),
        &credentials.key_ids,
        signer_id,
        claims,
    )
    .await
    .map_err(|error| Failure::retry(cause::ROOT_KEY_UNREACHABLE, error.to_string()))?;
    apply_account_jwt(system, &claims.account_public, &jwt)
        .await
        .map_err(|error| match error {
            ApplyError::ReadBackMismatch { .. } => {
                Failure::retry(cause::CLAIMS_READBACK_MISMATCH, error.to_string())
            }
            ApplyError::Plane(error) => Failure::retry(cause::BROKER_UNAVAILABLE, error.message),
        })
}
