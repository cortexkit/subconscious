//! Values of a setting marked `x-ck-kind: "schedule"`.
//!
//! A schedule is either empty (`""`, or only white space), meaning off, or a cron expression of exactly five
//! fields, read in the computer's local time:
//! `minute hour day-of-month month day-of-week`. The accepted form is kept
//! small so that every value accepted here is one a module's scheduler can
//! run: numbers only (no month or weekday names, no `@daily`-style macros, no
//! seconds field), and each field a comma-separated list of `*`, `n`, `a-b`,
//! `*/s`, `a-b/s` or `n/s` (from n up to the field's maximum, every s).

/// Name and inclusive bounds of each field, in order. Day-of-week 0 and 7
/// both mean Sunday.
const FIELDS: [(&str, u32, u32); 5] = [
    ("minute", 0, 59),
    ("hour", 0, 23),
    ("day-of-month", 1, 31),
    ("month", 1, 12),
    ("day-of-week", 0, 7),
];

/// The longest each month can be, January first. February counts 29 days
/// because 29 February is a real date in leap years.
const MONTH_DAYS: [u32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/// Checks `text` as a schedule. The error names the problem in plain words
/// without repeating the submitted text, since a refusal never carries the
/// refused value.
pub(super) fn check(text: &str) -> Result<(), String> {
    // Only white space is off too, as surrounding white space around a cron
    // expression is already allowed.
    if text.trim().is_empty() {
        return Ok(());
    }
    let fields: Vec<&str> = text.split_whitespace().collect();
    if fields.len() != FIELDS.len() {
        return Err("needs exactly 5 fields: minute hour day-of-month month day-of-week".into());
    }
    let mut sets = [0u64; 5];
    for ((set, field), &(name, low, high)) in sets.iter_mut().zip(&fields).zip(&FIELDS) {
        *set = values(field, name, low, high)?;
    }
    // As in standard cron, a day field starting with `*` leaves the day
    // unrestricted. When both day fields are restricted, a day matching either
    // one runs, so some day of every month matches. Only a restricted
    // day-of-month with an unrestricted day-of-week can name no real date, such
    // as 31 February: it needs a chosen day that exists in a chosen month.
    let restricted = |field: &str| !field.starts_with('*');
    if restricted(fields[2]) && !restricted(fields[4]) {
        let (days, months) = (sets[2], sets[3]);
        let exists = (1..=12u32)
            .filter(|month| months & (1 << month) != 0)
            .any(|month| (1..=MONTH_DAYS[month as usize - 1]).any(|day| days & (1 << day) != 0));
        if !exists {
            return Err("day-of-month never falls in any of the chosen months".into());
        }
    }
    Ok(())
}

/// The values one field selects, as a bit set where bit n stands for value n.
fn values(field: &str, name: &str, low: u32, high: u32) -> Result<u64, String> {
    let mut set = 0u64;
    for piece in field.split(',') {
        if piece.is_empty() {
            return Err(format!("{name} has an empty item in its list"));
        }
        let (base, step) = match piece.split_once('/') {
            Some((base, step)) => match number(step, name)? {
                0 => return Err(format!("{name} step must be at least 1")),
                step => (base, Some(step)),
            },
            None => (piece, None),
        };
        let (from, to) = if base == "*" {
            (low, high)
        } else if let Some((from, to)) = base.split_once('-') {
            let (from, to) = (
                bounded(from, name, low, high)?,
                bounded(to, name, low, high)?,
            );
            if from > to {
                return Err(format!("{name} range must go from low to high"));
            }
            (from, to)
        } else {
            let from = bounded(base, name, low, high)?;
            // `n/s` runs from n up to the field's maximum.
            (from, if step.is_some() { high } else { from })
        };
        let step = u64::from(step.unwrap_or(1));
        let mut value = u64::from(from);
        while value <= u64::from(to) {
            set |= 1 << value;
            value += step;
        }
    }
    Ok(set)
}

/// A field number inside the field's bounds.
fn bounded(text: &str, name: &str, low: u32, high: u32) -> Result<u32, String> {
    let n = number(text, name)?;
    if !(low..=high).contains(&n) {
        return Err(format!("{name} must be between {low} and {high}"));
    }
    Ok(n)
}

/// Plain ASCII digits that fit in `u32`. A larger number is refused rather than
/// read as some other value, so a scheduler that parses the same text agrees.
fn number(text: &str, name: &str) -> Result<u32, String> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{name} may hold only numbers, *, ranges like 1-5, steps like */15 and commas"
        ));
    }
    text.parse()
        .map_err(|_| format!("{name} has a number too large to use"))
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn schedule_accepts_off_and_the_supported_cron_forms() {
        for text in [
            "",
            "0 2 * * *",
            "0 4 * * 0",
            "15 3 * * *",
            "*/15 * * * *",
            "0 9-17/2 * * 1-5",
            "5/10 * * * *",
            "0 0 29 2 *",
            "0 0 31 2 1",
            "0 0 * * 7",
            "  0   2 * * *  ",
            "0,30 1,13 1-7,15 */2 *",
            "0 0 31 */2 *",
        ] {
            assert_eq!(check(text), Ok(()), "{text:?}");
        }
    }

    #[test]
    fn schedule_refuses_what_the_scheduler_cannot_run_and_names_the_problem() {
        let fields = "needs exactly 5 fields: minute hour day-of-month month day-of-week";
        let syntax = |name: &str| {
            format!("{name} may hold only numbers, *, ranges like 1-5, steps like */15 and commas")
        };
        let never = "day-of-month never falls in any of the chosen months";
        for (text, problem) in [
            ("0 2 * *", fields.to_owned()),
            ("0 2 * * * *", fields.to_owned()),
            ("@daily", fields.to_owned()),
            ("0 2 * * MON", syntax("day-of-week")),
            ("0 0 1 JAN *", syntax("month")),
            ("60 * * * *", "minute must be between 0 and 59".to_owned()),
            ("0 24 * * *", "hour must be between 0 and 23".to_owned()),
            (
                "0 0 0 * *",
                "day-of-month must be between 1 and 31".to_owned(),
            ),
            ("0 0 * 13 *", "month must be between 1 and 12".to_owned()),
            (
                "0 0 * * 8",
                "day-of-week must be between 0 and 7".to_owned(),
            ),
            (
                "0 0 * * 99999999999",
                "day-of-week has a number too large to use".to_owned(),
            ),
            ("*/0 * * * *", "minute step must be at least 1".to_owned()),
            (
                "*/4294967296 * * * *",
                "minute has a number too large to use".to_owned(),
            ),
            (
                "99999999999 * * * *",
                "minute has a number too large to use".to_owned(),
            ),
            (
                "5-1 * * * *",
                "minute range must go from low to high".to_owned(),
            ),
            (
                "1,,2 * * * *",
                "minute has an empty item in its list".to_owned(),
            ),
            (
                "1, * * * *",
                "minute has an empty item in its list".to_owned(),
            ),
            ("-1 * * * *", syntax("minute")),
            ("1-2-3 * * * *", syntax("minute")),
            ("*/5/2 * * * *", syntax("minute")),
            ("*/ * * * *", syntax("minute")),
            ("0 0 31 2 *", never.to_owned()),
            ("0 0 30 2 *", never.to_owned()),
            ("0 0 31 4,6,9,11 *", never.to_owned()),
            ("0 0 30-31 2 */2", never.to_owned()),
        ] {
            assert_eq!(check(text), Err(problem), "{text:?}");
        }
    }
}
