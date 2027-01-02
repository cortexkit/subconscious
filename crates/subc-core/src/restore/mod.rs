//! Plans and drives a restore without granting any authority to a backup folder.

mod backup;
mod backup_run;
mod cli;
mod control;
mod copy;
mod cut;
mod drive;
mod host;
mod journal;
mod minimum;
mod plan;
pub(crate) mod program;
mod recovery_key;
mod run_cli;
mod update;
pub use update::refuse_program_change;
#[cfg(test)]
mod tests;
mod wait;

pub use cli::dispatch;

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::LazyLock,
};

use cortexkit_causes::CauseList;
use serde_json::{json, Value};
use subc_protocol::session::Causes;

use crate::terminal_text::one_line;

const CAUSE_OWNER: &str = "ck";
const CAUSE_LIST: &str = include_str!("../../causes-ck.json");
/// How many names a list for people has before it's shortened, and how many it keeps then.
const MOST_NAMES: usize = 3;
const SHORTENED_NAMES: usize = 2;
/// The refusals that every part shares, with a sentence for each.
static SHARED_REFUSALS: LazyLock<CauseList> = LazyLock::new(|| {
    CauseList::parse(cortexkit_restore::causes::CAUSE_LIST_JSON).expect("valid restore causes")
});
static CAUSE_CATALOG: LazyLock<CauseList> =
    LazyLock::new(|| CauseList::parse(CAUSE_LIST).expect("valid ck cause catalog"));

#[derive(Debug)]
struct PartSentence(String);

#[derive(Debug)]
struct Refusal {
    code: String,
    message: Box<str>,
    /// Whether `message` is the part's own sentence, not one that stands in for it.
    in_its_words: bool,
    /// What a part said when CortexKit also needs to explain why it was asking.
    part_sentence: Option<Box<PartSentence>>,
    module: Option<Box<str>>,
    module_owns_cause: bool,
    values: BTreeMap<String, Value>,
    causes: Vec<subc_control::restore::Cause>,
}

impl Refusal {
    fn new(code: &str, message: &'static str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            in_its_words: false,
            part_sentence: None,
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

    fn with_part_sentence(mut self, sentence: Option<&str>) -> Self {
        self.part_sentence = sentence
            .and_then(subc_control::restore::refusal_sentence)
            .map(|sentence| Box::new(PartSentence(sentence)));
        self
    }

    /// The values and causes that a part gave with its code, in the answer of its
    /// command or in the file that its start leaves. Causes without an owner are
    /// the part's own.
    fn with_the_parts_facts(mut self, values: Option<Value>, causes: Option<&Value>) -> Self {
        self = self.with_causes_from(Some(&json!({ "causes": causes })));
        for cause in &mut self.causes {
            cause.module = cause
                .module
                .take()
                .or_else(|| self.module.as_deref().map(str::to_owned));
        }
        self.values = values
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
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
            if let Some(module) = self.module.as_deref() {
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

fn part_name(module: &str) -> String {
    subc_daemon::cortexkit_modules::display_name(module)
        .map_or_else(|| one_line(module), str::to_owned)
}

/// Several parts in the middle of a sentence: every name if they are few, else the
/// first ones and how many more there are.
fn part_names<'a>(modules: impl IntoIterator<Item = &'a str>) -> String {
    let names: BTreeSet<_> = modules.into_iter().map(part_name).collect();
    let mut names: Vec<_> = names.into_iter().collect();
    let last = if names.len() > MOST_NAMES {
        let more = names.len() - SHORTENED_NAMES;
        names.truncate(SHORTENED_NAMES);
        format!("{more} more")
    } else {
        names.pop().unwrap_or_default()
    };
    if names.is_empty() {
        last
    } else {
        format!("{} and {last}", names.join(", "))
    }
}

/// The words for a refusal that every part shares. The published list says "module",
/// which means nothing to a person.
fn shared_refusal(code: &str) -> Option<String> {
    let mut shared = SHARED_REFUSALS.causes.iter();
    shared
        .find(|cause| cause.code == code)
        .map(|cause| cause.about.replace("module", "part"))
}

impl fmt::Display for Refusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::setup::presentation::rough_size;
        let part = self.module.as_deref().map(part_name);
        match (self.in_its_words, &part, &self.part_sentence) {
            (_, Some(part), Some(sentence)) => write!(
                out,
                "{} {part} says: {}",
                self.message,
                one_line(&sentence.0)
            )?,
            (true, Some(part), _) => write!(out, "{part}: {}", one_line(&self.message))?,
            (_, Some(part), _) => write!(out, "{} ({part})", self.message)?,
            _ => out.write_str(&self.message)?,
        }
        if self.module_owns_cause && !self.in_its_words && self.part_sentence.is_none() {
            match shared_refusal(&self.code) {
                Some(about) => write!(out, " {about}")?,
                None => write!(out, " Reason: {}.", one_line(&self.code))?,
            }
        }
        let bytes = |name: &str| self.values.get(name).and_then(Value::as_u64);
        let room = bytes("needed_bytes").zip(bytes("free_bytes"));
        if let Some((needed, free)) = room {
            let (needed, free) = (rough_size(needed), rough_size(free));
            write!(out, " It needs {needed}, and {free} are free.")?;
        }
        for (name, value) in &self.values {
            match (name.as_str(), value) {
                ("needed_bytes" | "free_bytes", _) if room.is_some() => {}
                ("modules", Value::Array(modules)) => {
                    let parts: Vec<_> = modules
                        .iter()
                        .filter_map(Value::as_str)
                        .map(part_name)
                        .collect();
                    write!(out, " Parts: {}.", parts.join(", "))?;
                }
                // The part's sentence has said it already.
                _ if self.in_its_words => {}
                _ => write!(out, " {}: {}", one_line(name), one_line(&value.to_string()))?,
            }
        }
        Ok(())
    }
}
