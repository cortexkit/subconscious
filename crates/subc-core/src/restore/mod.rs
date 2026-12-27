//! Plans and drives a restore without granting any authority to a backup folder.

mod account;
mod backup;
mod backup_run;
mod cli;
mod control;
mod copy;
mod cut;
mod drive;
mod host;
mod journal;
mod plan;
mod program;
mod run_cli;
#[cfg(test)]
mod tests;
mod wait;

pub use cli::dispatch;

use std::{borrow::Cow, collections::BTreeMap, fmt, sync::LazyLock};

use cortexkit_causes::CauseList;
use serde_json::Value;
use subc_protocol::session::Causes;

const CAUSE_OWNER: &str = "ck";
const CAUSE_LIST: &str = include_str!("../../causes-ck.json");
static CAUSE_CATALOG: LazyLock<CauseList> =
    LazyLock::new(|| CauseList::parse(CAUSE_LIST).expect("valid ck cause catalog"));

#[derive(Debug)]
struct Refusal {
    code: String,
    message: &'static str,
    module: Option<String>,
    module_owns_cause: bool,
    values: BTreeMap<String, Value>,
    causes: Vec<subc_control::restore::Cause>,
}

impl Refusal {
    fn new(code: &str, message: &'static str) -> Self {
        Self {
            code: code.into(),
            message,
            module: None,
            module_owns_cause: false,
            values: BTreeMap::new(),
            causes: Vec::new(),
        }
    }

    fn in_module(mut self, module: &str) -> Self {
        self.module = Some(module.into());
        self
    }

    fn from_module(code: &str, message: &'static str, module: &str) -> Self {
        let mut refusal = Self::new(code, message).in_module(module);
        refusal.module_owns_cause = true;
        refusal
    }

    fn with_causes_from(mut self, object: Option<&Value>) -> Self {
        if let Some(causes) = object.and_then(Causes::from_object) {
            self.causes = causes.into_vec();
        }
        self
    }

    fn fallback_cause(&self) -> subc_control::restore::Cause {
        use subc_control::restore::Cause;
        let (owner, group) = if self.module_owns_cause {
            (self.module.as_deref().unwrap_or(CAUSE_OWNER), "other")
        } else {
            let group = CAUSE_CATALOG
                .causes
                .iter()
                .find(|row| row.code == self.code)
                .map_or("other", |row| row.group.as_str());
            (CAUSE_OWNER, group)
        };
        let mut cause = Cause::new(self.code.clone(), group).with_module(owner);
        if self.code == "data_on_other_disk" && !self.module_owns_cause {
            if let Some(module) = &self.module {
                cause.values.insert(
                    "module".into(),
                    subc_control::restore::CauseValue::thing(module),
                );
            }
        }
        for (name, value) in &self.values {
            if let Ok(value) = serde_json::from_value(value.clone()) {
                let value = match name.as_str() {
                    "needed_bytes" | "free_bytes" => self.values[name]
                        .as_u64()
                        .map_or(value, subc_control::restore::CauseValue::size),
                    _ => value,
                };
                cause.values.insert(name.clone(), value);
                if cause.check().is_err() {
                    cause.values.remove(name);
                }
            }
        }
        cause
    }

    fn into_causes(self) -> Vec<subc_control::restore::Cause> {
        if self.causes.is_empty() {
            return vec![self.fallback_cause()];
        }
        self.causes
    }

    fn cause_rows(&self) -> Cow<'_, [subc_control::restore::Cause]> {
        if self.causes.is_empty() {
            Cow::Owned(vec![self.fallback_cause()])
        } else {
            Cow::Borrowed(&self.causes)
        }
    }
}

fn one_line(text: &str) -> String {
    text.chars().flat_map(|ch| {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            ch.escape_default().collect::<Vec<_>>()
        } else {
            vec![ch]
        }
    }).collect()
}

impl fmt::Display for Refusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message)?;
        if let Some(module) = &self.module {
            write!(out, " ({})", one_line(module))?;
        }
        if !self.values.is_empty() {
            write!(
                out,
                " {}",
                one_line(&serde_json::to_string(&self.values).map_err(|_| fmt::Error)?)
            )?;
        }
        Ok(())
    }
}
