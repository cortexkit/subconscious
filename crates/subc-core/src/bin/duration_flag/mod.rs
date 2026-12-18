//! Duration flags such as `--since 10m` and `--within 5m`.

use std::time::Duration;

use super::CkError;

/// A duration such as `90s`, `10m` or `2h` given to `flag`.
pub(super) fn parse(flag: &str, value: &str) -> Result<Duration, CkError> {
    let split = value
        .find(|character: char| !character.is_ascii_digit())
        .ok_or_else(|| {
            CkError::Usage(format!("{flag} '{value}' needs a unit (ms, s, m, h, d, w)"))
        })?;
    let amount = value[..split]
        .parse::<u64>()
        .map_err(|_| CkError::Usage(format!("invalid {flag} duration '{value}'")))?;
    let multiplier = match &value[split..] {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => return Err(CkError::Usage(format!("invalid {flag} duration '{value}'"))),
    };
    Ok(Duration::from_millis(amount.saturating_mul(multiplier)))
}
