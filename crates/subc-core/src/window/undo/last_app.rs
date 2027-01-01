//! Read enough of a completed update to avoid guessing what it changed.

use std::{io::Read, path::Path};

use serde_json::Value;
use subc_daemon::update_runs;

use crate::setup::Component;

const LIMIT: u64 = 16 * 1024 * 1024;

enum Outcome {
    Unchanged,
    App { version: String, finished: u64 },
    Other,
}

/// A later successful app-only update, if the records establish one.
pub(super) fn after(root: &Path, older: Option<u64>) -> Option<String> {
    for id in update_runs::ids(root).ok()?.iter().rev() {
        let mut bytes = Vec::new();
        update_runs::open(root, id)
            .ok()??
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > LIMIT {
            return None;
        }
        match parse(&bytes)? {
            Outcome::Unchanged => continue,
            Outcome::App { version, finished } if older.is_none_or(|older| finished > older) => {
                return Some(version);
            }
            _ => return None,
        }
    }
    None
}

fn parse(bytes: &[u8]) -> Option<Outcome> {
    if bytes.last()? != &b'\n' {
        return None;
    }
    let lines = bytes[..bytes.len() - 1].split(|byte| *byte == b'\n');
    let mut plan = None;
    let mut done = false;
    let mut ended = None;
    for (index, line) in lines.enumerate() {
        let line: Value = serde_json::from_slice(line).ok()?;
        if line["schema"] != "ck.setup.event/v1"
            || line["seq"].as_u64()? != index as u64 + 1
            || ended.is_some()
        {
            return None;
        }
        let kind = line["type"].as_str()?;
        if index == 0 && kind != "start" {
            return None;
        }
        match kind {
            "start" if index == 0 => {}
            "start" => return None,
            "plan" if plan.is_none() => plan = Some(line["parts"].as_array()?.clone()),
            "plan" => return None,
            "part"
                if line["component"] == Component::AlfonsoDesktop.label()
                    && line["state"] == "done" =>
            {
                done = true
            }
            "end" => ended = Some(line),
            _ => {}
        }
    }
    let end = ended?;
    match end["upgrade"]["result"].as_str()? {
        "nothing_changed" => Some(Outcome::Unchanged),
        "updated" => {
            let parts = plan?;
            let [app] = parts.as_slice() else {
                return Some(Outcome::Other);
            };
            let version = end["upgrade"]["app"]["version"].as_str()?;
            if app["component"] != Component::AlfonsoDesktop.label()
                || app["version"] != version
                || end["upgrade"]["app"]["state"] != "placed"
                || !done
                || semver::Version::parse(version).is_err()
            {
                return Some(Outcome::Other);
            }
            Some(Outcome::App {
                version: version.to_owned(),
                finished: end["at_ms"].as_u64()?,
            })
        }
        _ => Some(Outcome::Other),
    }
}
