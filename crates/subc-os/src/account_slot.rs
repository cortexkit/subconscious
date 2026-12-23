//! A starting place in a list of choices that all accounts on a computer share, such as
//! loopback ports, so that two accounts don't pick the same one even when only one of
//! them is signed in.

/// The number that the system gives the first account a person creates.
#[cfg(target_os = "macos")]
pub const FIRST_ACCOUNT: u32 = 501;
/// The number that the system gives the first account a person creates.
#[cfg(windows)]
pub const FIRST_ACCOUNT: u32 = 1001;
/// The number that the system gives the first account a person creates.
#[cfg(not(any(target_os = "macos", windows)))]
pub const FIRST_ACCOUNT: u32 = 1000;

/// The number of the account this process runs as: the user id, or on Windows the last
/// number of the account's SID. [`FIRST_ACCOUNT`] if Windows doesn't tell.
pub fn account_number() -> u32 {
    #[cfg(unix)]
    {
        crate::effective_uid()
    }
    #[cfg(not(unix))]
    {
        crate::named_pipe::current_user_sid_string()
            .ok()
            .and_then(|sid| last_number(&sid))
            .unwrap_or(FIRST_ACCOUNT)
    }
}

/// Where the account with this number starts in a list of `slots` choices: the first
/// account at 0, the second at 1, and so on, starting over after the end of the list.
/// A system account, whose number is below the first one's, also starts at 0.
///
/// # Panics
///
/// If `slots` is 0.
pub fn account_slot(account: u32, slots: u16) -> u16 {
    let slot = account.saturating_sub(FIRST_ACCOUNT) % u32::from(slots);
    u16::try_from(slot).expect("a remainder is smaller than its u16 divisor")
}

#[cfg(any(not(unix), test))]
fn last_number(sid: &str) -> Option<u32> {
    sid.rsplit_once('-')?.1.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_start_one_after_the_other_and_start_over_after_the_list() {
        assert_eq!(account_slot(FIRST_ACCOUNT, 100), 0);
        assert_eq!(account_slot(FIRST_ACCOUNT + 1, 100), 1);
        assert_eq!(account_slot(FIRST_ACCOUNT + 99, 100), 99);
        assert_eq!(account_slot(FIRST_ACCOUNT + 100, 100), 0);
        assert_eq!(account_slot(0, 100), 0);
        assert_eq!(account_slot(FIRST_ACCOUNT - 1, 100), 0);
        assert!(account_slot(u32::MAX, 70) < 70);
    }

    #[test]
    fn the_last_number_of_a_sid_is_the_accounts() {
        assert_eq!(last_number("S-1-5-21-11-22-33-1002"), Some(1002));
        assert_eq!(last_number("S-1-5-18"), Some(18));
        assert_eq!(last_number("unknown"), None);
    }
}
