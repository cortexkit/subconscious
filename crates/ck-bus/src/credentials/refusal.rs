//! How long to wait before asking the vault again for a key it refused.
//!
//! The vault records every refusal. A computer that doesn't share messages with other
//! computers never gets permission for the sharing keys, so asking for them at a fixed
//! interval fills that record for nothing. Any other failure (the vault or the server is
//! still starting, for example) clears by itself and keeps its caller's own interval.

use std::{fmt, time::Duration};

use super::{issue::IssueError, vault::VaultError};

pub const REFUSED_FIRST: Duration = Duration::from_secs(5);
/// Nothing tells ck-bus that the vault's permissions changed, so this is also the longest
/// a permission given later can go unnoticed.
pub const REFUSED_LIMIT: Duration = Duration::from_secs(10 * 60);

/// The growing wait after refusals: 5 s, doubling up to 10 minutes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalWait {
    next: Duration,
}

impl Default for RefusalWait {
    fn default() -> Self {
        Self {
            next: REFUSED_FIRST,
        }
    }
}

impl RefusalWait {
    /// The wait after one more refusal.
    pub fn refused(&mut self) -> Duration {
        let wait = self.next;
        self.next = (wait * 2).min(REFUSED_LIMIT);
        wait
    }

    /// Starts again at the first wait: a request succeeded, or something changed that can
    /// make the next one succeed.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The wait after the `count`th refusal in a row, for a caller that is told the count
    /// instead of keeping this value between attempts.
    pub fn after(count: i64) -> Duration {
        let doublings = u32::try_from(count.saturating_sub(1).clamp(0, 16)).unwrap_or(0);
        (REFUSED_FIRST * (1 << doublings)).min(REFUSED_LIMIT)
    }
}

/// Why a step that may ask the vault for a key failed, and whether the vault refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFailure {
    pub refused: bool,
    pub message: String,
}

impl KeyFailure {
    /// A vault failure for the key `credential_id`, which the message names.
    pub fn for_key(credential_id: &str, error: &VaultError) -> Self {
        Self {
            refused: error.is_refusal(),
            message: format!("{credential_id}: {error}"),
        }
    }
}

impl fmt::Display for KeyFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<String> for KeyFailure {
    fn from(message: String) -> Self {
        Self {
            refused: false,
            message,
        }
    }
}

impl From<&str> for KeyFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<VaultError> for KeyFailure {
    fn from(error: VaultError) -> Self {
        Self {
            refused: error.is_refusal(),
            message: error.to_string(),
        }
    }
}

impl From<IssueError> for KeyFailure {
    fn from(error: IssueError) -> Self {
        Self {
            refused: matches!(&error, IssueError::Vault(vault) if vault.is_refusal()),
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::vault::Retry;

    #[test]
    fn a_refusal_doubles_the_wait_from_five_seconds_to_ten_minutes() {
        let mut wait = RefusalWait::default();
        let waits: Vec<u64> = (0..9).map(|_| wait.refused().as_secs()).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 320, 600, 600]);
        let counted: Vec<u64> = (1..=9)
            .map(|count| RefusalWait::after(count).as_secs())
            .collect();
        assert_eq!(counted, waits);
        assert_eq!(RefusalWait::after(i64::MAX), REFUSED_LIMIT);
        assert_eq!(RefusalWait::after(0), REFUSED_FIRST);
    }

    #[test]
    fn a_reset_starts_again_at_five_seconds() {
        let mut wait = RefusalWait::default();
        wait.refused();
        wait.refused();
        wait.reset();
        assert_eq!(wait.refused(), Duration::from_secs(5));
    }

    #[test]
    fn only_a_missing_permission_counts_as_a_refusal() {
        let refused = |code: &str| VaultError::Refused {
            code: code.into(),
            class: None,
        };
        let route = |code: Option<&str>| VaultError::Route {
            code: code.map(str::to_owned),
            retry: Retry::Retryable,
            message: "unreachable".into(),
        };
        // The vault answers `not_found` for a key without a grant; only its own record
        // says `no_grant`.
        let not_found = VaultError::RootKeyUnreachable {
            credential_id: "signing:key:1".into(),
        };
        for error in [not_found, refused("no_grant"), route(Some("no_grant"))] {
            assert!(KeyFailure::from(error.clone()).refused, "{error}");
            assert!(KeyFailure::from(IssueError::Vault(error)).refused);
        }
        for error in [
            refused("vault_locked"),
            refused("grant_revocations_pending"),
            route(Some("target_unavailable")),
            route(None),
            VaultError::Malformed("no result".into()),
        ] {
            assert!(!KeyFailure::from(error.clone()).refused, "{error}");
        }
    }
}
