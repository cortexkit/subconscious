//! The check of the two JWT signing inputs before setup's root key signs them.
//!
//! `ck-bus install-plan` writes the inputs and names their digests, so a
//! replaced plan with replaced files agrees with itself. Whoever a signed input
//! authorizes controls the message bus. So setup compares every key in it with
//! the public keys it read from the vault itself.

use crate::setup::apply::vault::decode_public_key_hex;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{de::IgnoredAny, Deserialize};

/// The header ck-bus writes on both JWTs.
const HEADER: &str = r#"{"alg":"ed25519-nkey","typ":"JWT"}"#;
const CLAIMS_VERSION: u8 = 2;
const OPERATOR_PREFIX: u8 = 14 << 3;
const ACCOUNT_PREFIX: u8 = 0;
const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// The only keys the two inputs may name. The first three are raw Ed25519
/// public keys in hexadecimal, as the vault prints them.
pub struct CeremonyKeys<'a> {
    pub root_pub: &'a str,
    pub signer_pub: &'a str,
    pub sysaccount_pub: &'a str,
    /// The public ID of the system account, `A...`.
    pub system_account: &'a str,
}

/// Unknown and repeated members are refused. The NATS server could read a key
/// from a member that setup doesn't know.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims<N> {
    iss: String,
    sub: String,
    nats: N,
    #[serde(rename = "iat")]
    _iat: i64,
    #[serde(rename = "jti")]
    _jti: String,
    #[serde(rename = "name")]
    _name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperatorClaims {
    #[serde(rename = "type")]
    kind: String,
    version: u8,
    system_account: String,
    signing_keys: Vec<String>,
    #[serde(rename = "strict_signing_key_usage")]
    _strict_signing_key_usage: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountClaims {
    #[serde(rename = "type")]
    kind: String,
    version: u8,
    signing_keys: Vec<String>,
    // Neither of these can name a key.
    #[serde(rename = "limits")]
    _limits: IgnoredAny,
    #[serde(rename = "default_permissions")]
    _default_permissions: IgnoredAny,
}

/// Whether both signing inputs authorize exactly `keys` and nothing else.
pub fn ceremony_inputs_match(keys: &CeremonyKeys<'_>, operator: &[u8], account: &[u8]) -> bool {
    matches(keys, operator, account).unwrap_or(false)
}

fn matches(keys: &CeremonyKeys<'_>, operator: &[u8], account: &[u8]) -> Option<bool> {
    let root = nkey(OPERATOR_PREFIX, &decode_public_key_hex(keys.root_pub)?);
    let signer = nkey(OPERATOR_PREFIX, &decode_public_key_hex(keys.signer_pub)?);
    let sysaccount = nkey(ACCOUNT_PREFIX, &decode_public_key_hex(keys.sysaccount_pub)?);
    let operator: Claims<OperatorClaims> = decode(operator)?;
    let account: Claims<AccountClaims> = decode(account)?;
    Some(
        is_account_id(keys.system_account)
            && operator.iss == root
            && operator.sub == root
            && operator.nats.kind == "operator"
            && operator.nats.version == CLAIMS_VERSION
            && operator.nats.system_account == keys.system_account
            && operator.nats.signing_keys == [signer]
            && account.iss == root
            && account.sub == keys.system_account
            && account.nats.kind == "account"
            && account.nats.version == CLAIMS_VERSION
            && account.nats.signing_keys == [sysaccount],
    )
}

/// The claims of a signing input, `<base64url header>.<base64url claims>`.
fn decode<N: for<'de> Deserialize<'de>>(input: &[u8]) -> Option<Claims<N>> {
    let (header, claims) = std::str::from_utf8(input).ok()?.split_once('.')?;
    if header != URL_SAFE_NO_PAD.encode(HEADER) {
        return None;
    }
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).ok()?).ok()
}

/// The NATS text form of a public key: the role byte, the key and a
/// CRC-16/XMODEM of both, in base32. These 35 bytes need no padding.
fn nkey(prefix: u8, public: &[u8; 32]) -> String {
    let mut raw = vec![prefix];
    raw.extend_from_slice(public);
    let crc = raw.iter().fold(0_u16, |crc, byte| {
        (0..8).fold(crc ^ (u16::from(*byte) << 8), |crc, _| {
            (crc << 1) ^ if crc & 0x8000 == 0 { 0 } else { 0x1021 }
        })
    });
    raw.extend_from_slice(&crc.to_le_bytes());
    raw.chunks(5)
        .flat_map(|chunk| {
            let bits = chunk
                .iter()
                .fold(0_u64, |bits, byte| bits << 8 | u64::from(*byte));
            (0..8).map(move |at| BASE32[(bits >> (35 - 5 * at) & 31) as usize] as char)
        })
        .collect()
}

fn is_account_id(text: &str) -> bool {
    let mut raw = Vec::with_capacity(35);
    for chunk in text.as_bytes().chunks(8) {
        let mut bits = 0_u64;
        for byte in chunk {
            let Some(value) = BASE32.iter().position(|digit| digit == byte) else {
                return false;
            };
            bits = bits << 5 | value as u64;
        }
        raw.extend_from_slice(&bits.to_be_bytes()[3..]);
    }
    // Writing the key again compares the role, the checksum and the length.
    raw.get(1..33)
        .and_then(|public| <&[u8; 32]>::try_from(public).ok())
        .is_some_and(|public| nkey(ACCOUNT_PREFIX, public) == text)
}

/// Claims of both inputs as `ck-bus install-plan` builds them, for tests that
/// stand in for ck-bus. ck-bus's own tests compare the check with real inputs.
#[cfg(feature = "test-support")]
pub mod testing {
    use super::*;
    use serde_json::{json, Value};

    pub const SYSTEM_ACCOUNT_KEY: [u8; 32] = [0x2a; 32];

    pub fn account_id(public: &[u8; 32]) -> String {
        nkey(ACCOUNT_PREFIX, public)
    }

    pub fn operator_key(public_hex: &str) -> String {
        nkey(OPERATOR_PREFIX, &decode_public_key_hex(public_hex).unwrap())
    }

    pub fn account_key(public_hex: &str) -> String {
        nkey(ACCOUNT_PREFIX, &decode_public_key_hex(public_hex).unwrap())
    }

    pub fn claims(keys: &CeremonyKeys<'_>) -> [Value; 2] {
        let root = operator_key(keys.root_pub);
        [
            json!({
                "iat": 1, "iss": root, "jti": "operator", "name": "ckbus-operator", "sub": root,
                "nats": {
                    "type": "operator", "version": 2, "system_account": keys.system_account,
                    "signing_keys": [operator_key(keys.signer_pub)],
                    "strict_signing_key_usage": false,
                },
            }),
            json!({
                "iat": 1, "iss": root, "jti": "account", "name": "SYS", "sub": keys.system_account,
                "nats": {
                    "type": "account", "version": 2, "limits": {"subs": -1},
                    "signing_keys": [account_key(keys.sysaccount_pub)],
                    "default_permissions": {"pub": {}, "sub": {}},
                },
            }),
        ]
    }

    pub fn signing_input(claims: &str) -> String {
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(HEADER),
            URL_SAFE_NO_PAD.encode(claims)
        )
    }
}
