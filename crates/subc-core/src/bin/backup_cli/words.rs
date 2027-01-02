//! How `ck backup` writes times, sizes and the reasons that the module gives as codes.

use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use serde_json::Value;

use super::service::MODULE;

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX))
}

/// A person reads the day and the time of this computer.
pub(super) fn moment(at_ms: u64) -> Option<String> {
    let at = DateTime::from_timestamp_millis(i64::try_from(at_ms).ok()?)?;
    Some(
        at.with_timezone(&Local)
            .format("%-d %b %Y, %H:%M")
            .to_string(),
    )
}

/// The backup service counts a gigabyte as 1,000,000,000 bytes.
pub(super) fn size(bytes: u64) -> String {
    let (unit, name) = match bytes {
        1_000_000_000.. => (1e9, "GB"),
        1_000_000.. => (1e6, "MB"),
        1_000.. => (1e3, "KB"),
        _ => return format!("{bytes} bytes"),
    };
    let number = format!("{:.1}", bytes as f64 / unit);
    format!("{} {name}", number.strip_suffix(".0").unwrap_or(&number))
}

pub(super) fn as_sentence(text: &str) -> String {
    let text = subc_core::terminal_text::one_line(text.trim());
    let mut letters = text.chars();
    let mut sentence: String = letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default();
    if !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    sentence
}

/// Why the last try ended, or what it waits for. `None` when the module gives no reason.
pub(super) fn reason(setup: &Value) -> Option<String> {
    let reason = setup["reason"].as_str()?;
    let waits = setup["state"] == "setting_up";
    let goes_on = |why: &str| format!("{why} This goes on by itself once that changes.");
    let proxy = |why: &str| {
        if waits {
            goes_on(why)
        } else {
            why.to_owned()
        }
    };
    Some(match reason {
        "cancelled" => "The last request was cancelled. Nothing was changed.".into(),
        "declined" => "The answer was no, so nothing was changed.".into(),
        "timed_out" => "Nobody said yes in time, so nothing was changed.".into(),
        "interrupted" => {
            "CortexKit started again before it was done. Nothing was changed.".into()
        }
        "nobody_can_confirm" => match super::super::ck_terminal_confirm::why_not_asked(None) {
            Some(why) => format!("Nobody could be asked whether it's you: {why}."),
            None => "Nothing on this computer can check that it's you. Set up a password for your account on it, or answer on a phone that is connected with it.".into(),
        },
        "update_required" if setup["state"] == "failed" => {
            "CortexKit on this computer is too old for this.".into()
        }
        "update_required" => "Update CortexKit on the other computer first.".into(),
        "account_not_active" => {
            "Your account isn't active, so backup can't be turned on.".into()
        }
        "old_backup_cleanup" => match setup["cleanupUntilMs"].as_u64().and_then(moment) {
            Some(until) => format!(
                "Your old backup is still being removed. You can turn on backup again after {until}."
            ),
            None => "Your old backup is still being removed. Try again tomorrow.".into(),
        },
        "vault_unavailable" if waits => "Credential Vault on this computer is locked or still starting. This goes on by itself once it answers. If it has a password, run: ck auth unlock".into(),
        "vault_unavailable" => {
            "Credential Vault on this computer doesn't answer. Try again in a minute.".into()
        }
        "cloud_unavailable" => "CortexKit's servers don't answer. Try again in a minute.".into(),
        "cloud_proxy_unreachable" => {
            proxy("Backup and Restore can't reach the proxy that is set on this computer.")
        }
        "cloud_proxy_refused" => proxy("The proxy that is set on this computer doesn't let Backup and Restore reach the backup service."),
        "cloud_proxy_sign_in" => proxy("The proxy that is set on this computer wants a sign-in that Backup and Restore doesn't have."),
        "clock_wrong" | "cloud_certificate_date" => {
            proxy("The date or time of this computer seems to be wrong. Set it right.")
        }
        "old_keys_unreadable" => "The old backup keys on this computer can't be read, so nothing was changed.".into(),
        "computer_away" => "The other computer isn't reachable. Turn it on, and this goes on by itself.".into(),
        "asked_too_often" => match setup["retryAtMs"].as_u64().and_then(moment) {
            Some(at) => format!("Three requests in the last hour weren't allowed, so the other computer takes the next one at {at}. This goes on by itself."),
            None => "Three requests in the last hour weren't allowed, so the other computer takes none for now. This goes on by itself.".into(),
        },
        "not_paired" => "The other computer is no longer connected with this one. Nothing was changed.".into(),
        "computers_disagree" => "These two computers know different histories of your account, so nothing was changed.".into(),
        _ => known_cause(setup).unwrap_or_else(|| {
            if waits {
                "CortexKit is still working on it.".into()
            } else {
                "Backup couldn't be turned on.".into()
            }
        }),
    })
}

/// A newer module can give a reason that isn't listed here, with causes that the shared
/// catalog has a sentence for.
fn known_cause(setup: &Value) -> Option<String> {
    let causes = cortexkit_causes::Causes::from_object(setup)?.into_vec();
    subc_core::prompt_words::cause_line(MODULE, &causes)
}
