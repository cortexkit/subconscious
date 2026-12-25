//! The leaf credential: the leaf key's public half and the hub-issued user JWT for it.

use std::{collections::BTreeSet, time::Duration};

use crate::{
    bootstrap::account_jwt::decode_claims,
    credentials::{
        nkey::{encode_public, NkeyRole},
        refusal::RefusalWait,
        wire::VaultPublicKey,
    },
    grants::permission_digest,
};

/// The leaf key as the vault last reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafKey {
    /// `U...`: the nkey the hub's JWT must name as its subject.
    pub nkey: String,
    /// The vault's id for the key's current public half. It changes exactly when the
    /// operator replaces the key.
    pub key_id: String,
}

impl LeafKey {
    pub fn from_vault(public: &VaultPublicKey) -> Self {
        Self {
            nkey: encode_public(NkeyRole::User, &public.public),
            key_id: public.key_id.clone(),
        }
    }
}

const EXPIRY_MARGIN: Duration = Duration::from_secs(599);
const DOUBT_AFTER: Duration = Duration::from_secs(600);

/// A leaf user JWT the hub issued, and when to replace it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafCredential {
    pub jwt: String,
    pub expires_at: i64,
    /// How long it is good for, from the two times the hub wrote into it. This computer's
    /// clock can differ from the hub's and can be set, so it has no say in that.
    life: Duration,
    /// When it arrived, as time since the computer started.
    arrived: Duration,
    /// The hub doesn't let this computer in with it, so a new one is due.
    doubted: bool,
    /// The leaf key the JWT names. A signature by any other key would not match it.
    pub key_id: String,
    /// The hub (fingerprint) that issued it.
    pub hub: String,
    pub(crate) purge_streams: Vec<String>,
    /// The digest of the permissions the JWT carries (`grants::permission_digest`).
    pub grant_digest: String,
}

impl LeafCredential {
    /// Checks a JWT the hub returned for `key` and reads its lifetime. A JWT for another
    /// key or without a lifetime is refused: presenting it would only fail at the hub.
    /// `uptime` is the time since the computer started, sleep included.
    pub fn accept(jwt: &str, key: &LeafKey, hub: &str, uptime: Duration) -> Result<Self, String> {
        let jwt = jwt.trim();
        let claims = decode_claims(jwt).ok_or("the issued leaf JWT does not decode")?;
        if claims["sub"].as_str() != Some(key.nkey.as_str()) {
            return Err(format!(
                "the issued leaf JWT names {:?}, not this machine's leaf key {}",
                claims["sub"], key.nkey
            ));
        }
        let expires_at = claims["exp"]
            .as_i64()
            .ok_or("the issued leaf JWT has no expiry")?;
        let life = claims["iat"]
            .as_i64()
            .and_then(|issued_at| u64::try_from(expires_at.checked_sub(issued_at)?).ok())
            .filter(|life| *life > 0)
            .map(Duration::from_secs)
            .ok_or("the issued leaf JWT has no lifetime")?;
        let prefix = format!(
            "{}.STREAM.PURGE.",
            cortexkit_bus_naming::federation::HUB_API_PREFIX
        );
        let subjects = |direction: &str, list: &str| -> BTreeSet<String> {
            claims["nats"][direction][list]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|subject| subject.as_str().map(str::to_owned))
                .collect()
        };
        let grant_digest = permission_digest(
            &subjects("pub", "allow"),
            &subjects("sub", "allow"),
            &subjects("pub", "deny"),
            &subjects("sub", "deny"),
        );
        let mut purge_streams: Vec<_> = claims["nats"]["pub"]["allow"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|subject| subject.as_str()?.strip_prefix(&prefix).map(str::to_owned))
            .collect();
        purge_streams.sort_unstable();
        purge_streams.dedup();
        Ok(Self {
            jwt: jwt.to_string(),
            expires_at,
            life,
            arrived: uptime,
            doubted: false,
            key_id: key.key_id.clone(),
            hub: hub.to_string(),
            purge_streams,
            grant_digest,
        })
    }

    /// How long until the renewal. Renew at half-life or when fewer than ten minutes
    /// remain, whichever comes first.
    pub fn renew_in(&self, uptime: Duration) -> Duration {
        if self.doubted {
            return Duration::ZERO;
        }
        let renew_after = (self.life / 2).min(self.life.saturating_sub(EXPIRY_MARGIN));
        renew_after.saturating_sub(self.age(uptime))
    }

    fn age(&self, uptime: Duration) -> Duration {
        uptime.saturating_sub(self.arrived)
    }

    /// Asks for a new one, because no link came up with this one. A clock that was set on
    /// the hub computer can end it early. One that is hardly older than `DOUBT_AFTER` is
    /// kept: then something else is wrong, and asking again and again wouldn't help.
    pub fn doubt(&mut self, uptime: Duration) {
        self.doubted = self.age(uptime) >= DOUBT_AFTER;
    }

    /// When it expires, as time since the computer started.
    pub fn expires_at_uptime(&self) -> Duration {
        self.arrived + self.life
    }
}

/// Retry spacing after a failed issue or vault read: 1 s doubling to 5 min, or the longer
/// `RefusalWait` when the vault refused the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backoff {
    next: Duration,
    refusals: RefusalWait,
}

pub const BACKOFF_FIRST: Duration = Duration::from_secs(1);
pub const BACKOFF_CAP: Duration = Duration::from_secs(300);

impl Default for Backoff {
    fn default() -> Self {
        Self {
            next: BACKOFF_FIRST,
            refusals: RefusalWait::default(),
        }
    }
}

impl Backoff {
    /// The wait before the next attempt, doubling the one after.
    pub fn failed(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(BACKOFF_CAP);
        wait
    }

    /// The wait after a failure that may be the vault refusing a key.
    pub fn failed_key(&mut self, refused: bool) -> Duration {
        if refused {
            self.refusals.refused()
        } else {
            self.failed()
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use serde_json::json;

    use super::*;

    fn jwt(claims: serde_json::Value) -> String {
        format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ed25519-nkey"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    }

    fn key() -> LeafKey {
        LeafKey {
            nkey: "UKEY".to_string(),
            key_id: "k1".to_string(),
        }
    }

    #[test]
    fn renews_at_half_life() {
        let credential = LeafCredential::accept(
            &jwt(json!({"sub": "UKEY", "iat": 1_000, "exp": 1_000 + 86_400})),
            &key(),
            "hub",
            // This computer's clock may be days away from the hub's; only the time that
            // has passed counts.
            Duration::from_secs(70),
        )
        .unwrap();
        let renew_in = |credential: &LeafCredential, after: u64| {
            credential
                .renew_in(Duration::from_secs(70 + after))
                .as_secs()
        };
        assert_eq!(renew_in(&credential, 0), 43_200);
        assert_eq!(renew_in(&credential, 43_199), 1);
        assert_eq!(renew_in(&credential, 80_000), 0);
        let mut short = LeafCredential {
            life: Duration::from_secs(800),
            ..credential
        };
        assert_eq!(renew_in(&short, 200), 1);
        assert_eq!(renew_in(&short, 201), 0);

        short.life = Duration::from_secs(86_400);
        short.doubt(Duration::from_secs(70 + 599));
        assert_eq!(renew_in(&short, 599), 43_200 - 599);
        short.doubt(Duration::from_secs(70 + 600));
        assert_eq!(renew_in(&short, 600), 0);
    }

    #[test]
    fn refuses_a_jwt_for_another_key_or_without_a_lifetime() {
        assert!(LeafCredential::accept(
            &jwt(json!({"sub": "UOTHER", "iat": 1, "exp": 10_000})),
            &key(),
            "hub",
            Duration::ZERO
        )
        .is_err());
        assert!(LeafCredential::accept(
            &jwt(json!({"sub": "UKEY", "iat": 5, "exp": 5})),
            &key(),
            "hub",
            Duration::ZERO
        )
        .is_err());
        for claims in [
            json!({"sub": "UKEY"}),
            json!({"sub": "UKEY", "exp": 10_000}),
        ] {
            let accepted = LeafCredential::accept(&jwt(claims), &key(), "hub", Duration::ZERO);
            assert!(accepted.is_err());
        }
    }

    #[test]
    fn backoff_doubles_from_one_second_to_five_minutes() {
        let mut backoff = Backoff::default();
        let waits: Vec<u64> = (0..11).map(|_| backoff.failed().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        backoff.reset();
        assert_eq!(backoff.failed(), Duration::from_secs(1));
    }
}
