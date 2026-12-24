//! One settings value in words. No value is rounded: two different values must
//! not read the same because of the unit they are shown in.

use super::{display_text, is_opaque, is_secret, shorten, TEXT_LIMIT};
use crate::is_vault_reference;
use serde_json::{Number, Value};

pub(super) const SAVED_KEY: &str = "a saved key";
/// Text values are cut after this many characters.
const STRING_LIMIT: usize = 80;

const MICROS_PER_MS: i128 = 1_000;
const MICROS_PER_SECOND: i128 = 1_000 * MICROS_PER_MS;
const MICROS_PER_MINUTE: i128 = 60 * MICROS_PER_SECOND;
const MICROS_PER_HOUR: i128 = 60 * MICROS_PER_MINUTE;
const MICROS_PER_DAY: i128 = 24 * MICROS_PER_HOUR;

/// `value` in words, read with the normalized schema of its setting. Use
/// `Value::Null` as the schema of a setting that isn't declared.
///
/// A value whose schema marks it as a credential is always "a saved key", and
/// so is a reference to one.
pub fn value_text(leaf: &Value, value: &Value) -> String {
    if value.is_null() {
        return "not set".into();
    }
    if is_secret(leaf) || is_vault_reference(value) {
        return SAVED_KEY.into();
    }
    if let Some(title) = declared_title(leaf, value) {
        return title;
    }
    let text = match value {
        Value::Null => return "not set".into(),
        Value::Bool(true) => "On".into(),
        Value::Bool(false) => "Off".into(),
        Value::Number(number) => number_text(leaf, number),
        Value::String(text) => return string_text(leaf, text),
        Value::Array(items) => listed(leaf, items).unwrap_or_else(|| entries(items.len())),
        Value::Object(members) => entries(members.len()),
    };
    display_text(&text, TEXT_LIMIT)
}

/// The title that the schema gives to this one value of a choice.
fn declared_title(leaf: &Value, value: &Value) -> Option<String> {
    let choice = leaf
        .get("oneOf")?
        .as_array()?
        .iter()
        .find(|choice| choice.get("const") == Some(value))?;
    super::name_text(choice.get("title")?.as_str()?)
}

/// The entries of a list, as many as fit in a line. "3 entries" wouldn't say
/// which websites somebody is about to allow. `None` for a list whose entries
/// aren't plain texts or numbers.
fn listed(leaf: &Value, items: &[Value]) -> Option<String> {
    let schema = leaf.get("items").unwrap_or(&Value::Null);
    if items.is_empty() || is_opaque(leaf) || is_secret(schema) {
        return None;
    }
    let mut shown = String::new();
    for (index, item) in items.iter().enumerate() {
        let text = match item {
            Value::String(text) => {
                declared_title(schema, item).unwrap_or_else(|| display_text(text, STRING_LIMIT))
            }
            Value::Number(number) => number_text(schema, number),
            _ => return None,
        };
        // One entry must not read like two, or like the end of a longer list.
        if text.is_empty() || text.contains(',') || text.contains(" and ") {
            return None;
        }
        if index > 0 {
            if shown.chars().count() + ", ".len() + text.chars().count() > STRING_LIMIT {
                return Some(format!("{shown} and {} more", items.len() - index));
            }
            shown.push_str(", ");
        }
        shown.push_str(&text);
    }
    Some(shown)
}

fn entries(count: usize) -> String {
    match count {
        0 => "no entries".into(),
        1 => "1 entry".into(),
        count => format!("{count} entries"),
    }
}

fn string_text(leaf: &Value, text: &str) -> String {
    let known = match leaf["x-ck-kind"].as_str() {
        Some("schedule") => schedule_text(text),
        Some("duration") => written_duration(text),
        _ => None,
    };
    known.unwrap_or_else(|| {
        let shown = shorten(text, STRING_LIMIT, STRING_LIMIT);
        if shown.is_empty() {
            "empty".into()
        } else {
            shown
        }
    })
}

fn number_text(leaf: &Value, number: &Number) -> String {
    let unit = leaf["x-ck-unit"].as_str();
    match (leaf["x-ck-kind"].as_str(), unit) {
        (Some("duration"), Some(unit)) => {
            duration_text(number, unit).unwrap_or_else(|| format!("{} {unit}", plain(number)))
        }
        (Some("bytes"), unit) => bytes_text(number, unit.unwrap_or("bytes")),
        (Some("percent"), _) => format!("{} %", plain(number)),
        (_, Some(unit)) => format!("{} {unit}", plain(number)),
        _ => plain(number),
    }
}

/// JSON tells 80.0 from 80, a person doesn't.
fn plain(number: &Number) -> String {
    let text = number.to_string();
    match text.strip_suffix(".0") {
        Some(whole) => whole.into(),
        None => text,
    }
}

/// `number` times `factor`, if that is a whole number that isn't negative.
fn whole(number: &Number, factor: i128) -> Option<i128> {
    if let Some(number) = number.as_u64() {
        return i128::from(number).checked_mul(factor);
    }
    let product = number.as_f64()? * factor as f64;
    let rounded = product.round();
    // 0.1 has no exact binary form, so allow for its error, but not for more.
    // Above this range, neighbouring whole numbers are the same float.
    ((0.0..9e15).contains(&product) && (product - rounded).abs() < 1e-3).then_some(rounded as i128)
}

fn micros_per(unit: &str) -> Option<i128> {
    Some(match unit {
        "ms" => MICROS_PER_MS,
        "s" => MICROS_PER_SECOND,
        "min" => MICROS_PER_MINUTE,
        "h" => MICROS_PER_HOUR,
        "d" => MICROS_PER_DAY,
        _ => return None,
    })
}

fn duration_text(number: &Number, unit: &str) -> Option<String> {
    let micros = whole(number, micros_per(unit)?)?;
    Some(micros_text(micros, unit))
}

/// `unit` is the one that nothing is counted in: "0 min".
fn micros_text(micros: i128, unit: &str) -> String {
    if micros == 0 {
        let unit = if unit == "d" { "days" } else { unit };
        return format!("0 {unit}");
    }
    let mut parts = Vec::new();
    let mut rest = micros;
    for (size, name) in [
        (MICROS_PER_DAY, "days"),
        (MICROS_PER_HOUR, "h"),
        (MICROS_PER_MINUTE, "min"),
    ] {
        let count = rest / size;
        rest %= size;
        match (count, name) {
            (0, _) => {}
            (1, "days") => parts.push("1 day".into()),
            (count, name) => parts.push(format!("{count} {name}")),
        }
    }
    if parts.is_empty() && rest < MICROS_PER_SECOND {
        parts.push(format!("{} ms", decimal(rest, MICROS_PER_MS)));
    } else if rest > 0 {
        parts.push(format!("{} s", decimal(rest, MICROS_PER_SECOND)));
    }
    parts.join(" ")
}

/// `amount / size` with every decimal it has. `size` is a power of ten or, for
/// bytes, one that the caller has checked to need no more than two decimals.
fn decimal(amount: i128, size: i128) -> String {
    let mut text = (amount / size).to_string();
    let mut rest = amount % size;
    if rest > 0 {
        text.push('.');
    }
    while rest > 0 {
        rest *= 10;
        text.push_str(&(rest / size).to_string());
        rest %= size;
    }
    text
}

/// A duration that a string holds with its own units, such as "5s" or "1h30m".
fn written_duration(text: &str) -> Option<String> {
    let mut rest = text.trim();
    let mut micros = 0_i128;
    let mut last = None;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (count, after) = rest.split_at(digits);
        let after = after.trim_start();
        let letters = after
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(after.len());
        let (unit, after) = after.split_at(letters);
        let unit = if unit == "m" { "min" } else { unit };
        let count = match count.parse::<u64>() {
            Ok(count) => Number::from(count),
            Err(_) => Number::from_f64(count.parse().ok()?)?,
        };
        micros = micros.checked_add(whole(&count, micros_per(unit)?)?)?;
        last = Some(unit);
        rest = after.trim_start();
    }
    Some(micros_text(micros, last?))
}

/// Bytes in the largest unit that shows them exactly. The units count by 1024
/// and have the short names that the apps use.
fn bytes_text(number: &Number, unit: &str) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let own = match unit {
        "KiB" => 1,
        "MiB" => 2,
        "GiB" => 3,
        _ => 0,
    };
    let inexact = || format!("{} {}", plain(number), UNITS[own]);
    let exact = number.as_u64().is_some()
        || number
            .as_f64()
            .is_some_and(|n| (n * 1024_f64.powi(own as i32)).fract() == 0.0);
    let Some(bytes) = whole(number, 1024_i128.pow(own as u32)).filter(|_| exact) else {
        return inexact();
    };
    if bytes == 0 {
        return format!("0 {}", UNITS[own]);
    }
    for (power, name) in UNITS.iter().enumerate().skip(1).rev() {
        let size = 1024_i128.pow(power as u32);
        if bytes >= size && (bytes % size) * 100 % size == 0 {
            return format!("{} {name}", decimal(bytes, size));
        }
    }
    if bytes == 1 {
        "1 byte".into()
    } else {
        format!("{bytes} bytes")
    }
}

/// `None` for a schedule that has no short sentence; its line is shown then.
fn schedule_text(line: &str) -> Option<String> {
    if line.trim().is_empty() {
        return Some("Off".into());
    }
    if super::super::schedule::check(line).is_err() {
        return None;
    }
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [minute, hour, "*", "*", weekday] = fields[..] else {
        return None;
    };
    let number = |field: &str| field.parse::<u32>().ok();
    // A step that doesn't divide the hour or the day leaves an uneven gap at
    // its end, so "every 7 minutes" would be wrong.
    let every = |field: &str, whole: u32| {
        let step = match field.strip_prefix('*')? {
            "" => 1,
            step => number(step.strip_prefix('/')?)?,
        };
        whole.is_multiple_of(step).then_some(step)
    };
    if weekday == "*" {
        if let (Some(step), "*") = (every(minute, 60), hour) {
            return Some(match step {
                1 => "Every minute".into(),
                60 => "Every hour".into(),
                step => format!("Every {step} minutes"),
            });
        }
        if let (Some(0), Some(step)) = (number(minute), every(hour, 24)) {
            return Some(match step {
                1 => "Every hour".into(),
                24 => "Every day at 00:00".into(),
                step => format!("Every {step} hours"),
            });
        }
    }
    let days = match weekday {
        "*" => "Every day",
        "1-5" => "Monday to Friday",
        day => match number(day)? {
            0 | 7 => "Every Sunday",
            1 => "Every Monday",
            2 => "Every Tuesday",
            3 => "Every Wednesday",
            4 => "Every Thursday",
            5 => "Every Friday",
            6 => "Every Saturday",
            _ => return None,
        },
    };
    Some(format!(
        "{days} at {:02}:{:02}",
        number(hour)?,
        number(minute)?
    ))
}
