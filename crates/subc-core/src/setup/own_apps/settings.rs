//! Builds module settings from the choices a person used in their own apps.
//! The old plugins' files are never targets of these edits.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{entries, entries::App, protocol::Refusal, switch_files};

pub(super) mod inverse;
#[cfg(test)]
mod tests;
pub(super) mod transaction;

#[derive(Clone, Copy)]
pub(super) struct Profile<'a> {
    pub(super) app: App,
    pub(super) id: &'a str,
    pub(super) default_model: Option<&'a str>,
}

pub(super) fn bad_report() -> Refusal {
    Refusal::new(
        "unreadable_settings_report",
        "CortexKit couldn't read the report about your old settings.",
    )
}

/// A report's two sources never set the same task. Keep the explicit empty
/// orders and insert the app's default only for otherwise unnamed nightly work.
pub(super) fn model_profiles(
    report: &Value,
    profiles: &[Profile<'_>],
    approved_projects: &BTreeSet<(App, String)>,
) -> Result<Vec<Value>, Refusal> {
    let rows = |value: &Value| value.as_array().cloned().ok_or_else(bad_report);
    let choices = &report["choices"];
    let app_rows = rows(&choices["apps"])?;
    let project_rows = rows(&choices["projects"])?;
    let nightly = rows(&report["nightly"])?;
    let mut result = Vec::new();
    for profile in profiles {
        let app = profile.app.wire();
        let mut choices = Vec::new();
        for row in app_rows.iter().filter(|row| row["app"] == app) {
            extend(&mut choices, rows(&row["choices"])?)?;
        }
        if nightly
            .iter()
            .any(|row| row["app"] == app && row["on"] == true && row["model"] == "chat_model")
            && !choices
                .iter()
                .any(|choice| choice["consumer"] == "magic-context.dream")
        {
            if let Some(model) = profile.default_model {
                choices
                    .push(json!({"consumer": "magic-context.dream", "order": [{"model": model}]}));
            }
        }
        let mut projects = BTreeMap::<&str, Vec<Value>>::new();
        for row in project_rows.iter().filter(|row| row["app"] == app) {
            let id = row["project_id"].as_str().ok_or_else(bad_report)?;
            match row["set_by"].as_str() {
                Some("person") => {}
                Some("project_file")
                    if approved_projects.contains(&(profile.app, id.to_owned())) => {}
                Some("project_file") => continue,
                _ => return Err(bad_report()),
            }
            extend(projects.entry(id).or_default(), rows(&row["choices"])?)?;
        }
        let projects: Vec<_> = projects
            .into_iter()
            .map(|(id, choices)| json!({"project_id": id, "choices": choices}))
            .collect();
        result.push(json!({"harness": app, "profile_id": profile.id, "choices": choices, "projects": projects}));
    }
    Ok(result)
}

fn extend(choices: &mut Vec<Value>, additions: Vec<Value>) -> Result<(), Refusal> {
    for row in additions {
        let consumer = row["consumer"].as_str().ok_or_else(bad_report)?;
        let order = row["order"].as_array().ok_or_else(bad_report)?;
        if choices.iter().any(|choice| choice["consumer"] == consumer)
            || (consumer != "magic-context.summary"
                && order.iter().any(|entry| entry.get("chat_model").is_some()))
        {
            return Err(bad_report());
        }
        choices.push(row);
    }
    Ok(())
}

pub(super) fn merge_models(old: Option<&Value>, moved: Vec<Value>) -> Result<Value, Refusal> {
    let mut rows = match old {
        Some(old) => old.as_array().cloned().ok_or_else(bad_report)?,
        None => Vec::new(),
    };
    for row in moved {
        if let Some(old) = rows
            .iter_mut()
            .find(|old| old["harness"] == row["harness"] && old["profile_id"] == row["profile_id"])
        {
            *old = row;
        } else {
            rows.push(row);
        }
    }
    Ok(Value::Array(rows))
}

#[derive(Deserialize, Serialize)]
pub(super) struct FileEdit {
    pub(super) path: PathBuf,
    pub(super) before: Option<String>,
    pub(super) after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) before_backup: Option<SavedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) after_backup: Option<SavedFile>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct SavedFile {
    path: PathBuf,
    hash: entries::Fingerprint,
}

impl SavedFile {
    pub(super) fn new(path: PathBuf, contents: &str) -> Self {
        Self {
            path,
            hash: entries::fingerprint(contents.as_bytes()),
        }
    }

    fn read(&self) -> Result<String, Refusal> {
        let text = FileEdit::read(&self.path)?.ok_or_else(io)?;
        (entries::fingerprint(text.as_bytes()) == self.hash)
            .then_some(text)
            .ok_or_else(io)
    }
}

pub(super) fn io() -> Refusal {
    Refusal::new(
        "settings_file_unavailable",
        "CortexKit couldn't read or write a module's settings file.",
    )
}

impl FileEdit {
    pub(super) fn read(path: &Path) -> Result<Option<String>, Refusal> {
        entries::read(path)
            .map_err(|_| io())?
            .map(String::from_utf8)
            .transpose()
            .map_err(|_| io())
    }

    /// Alternate files are created only when absent. Their previous bytes are
    /// never read from the separate file that the old plugin still sees.
    pub(super) fn alternate(path: PathBuf, value: &Value) -> Result<Option<Self>, Refusal> {
        if Self::read(&path)?.is_some() {
            return Ok(None);
        }
        let contents = serde_json::to_string_pretty(value).map_err(|_| io())?;
        let after = format!("// CortexKit uses this file; the old plugin reads the original settings file.\n{contents}\n");
        Ok(Some(Self {
            path,
            before: None,
            after: Some(after),
            before_backup: None,
            after_backup: None,
        }))
    }

    pub(super) fn setting(
        path: PathBuf,
        member: &str,
        change: impl FnOnce(Option<&Value>) -> Result<Value, Refusal>,
    ) -> Result<Option<Self>, Refusal> {
        let before = Self::read(&path)?;
        let mut after = before.clone().unwrap_or_else(|| "{}\n".to_owned());
        let json = subc_jsonc::jsonc_to_json(&after).map_err(|_| io())?;
        let document: Value = serde_json::from_str(&json).map_err(|_| io())?;
        let have = document.get(member);
        let need = change(have)?;
        if have == Some(&need) {
            return Ok(None);
        }
        subc_jsonc::set_member(&mut after, &[member], &need).map_err(|_| io())?;
        Ok(Some(Self {
            path,
            before,
            after: Some(after),
            before_backup: None,
            after_backup: None,
        }))
    }

    pub(super) fn publish(&self) -> Result<(), Refusal> {
        let current = Self::read(&self.path)?;
        let after = Self::snapshot(&self.after, self.after_backup.as_ref())?;
        if current == after {
            return Ok(());
        }
        if current != Self::snapshot(&self.before, self.before_backup.as_ref())? {
            return Err(Refusal::new(
                "settings_file_changed",
                "A module's settings file changed while CortexKit was working.",
            ));
        }
        self.replace(current.as_deref(), after.as_deref())
    }

    pub(super) fn restore_unapproved(&self) -> Result<bool, Refusal> {
        let current = Self::read(&self.path)?;
        let before = Self::snapshot(&self.before, self.before_backup.as_ref())?;
        if current == before {
            return Ok(true);
        }
        if current != Self::snapshot(&self.after, self.after_backup.as_ref())? {
            return Ok(false);
        }
        self.replace(current.as_deref(), before.as_deref())?;
        Ok(true)
    }

    fn snapshot(
        inline: &Option<String>,
        backup: Option<&SavedFile>,
    ) -> Result<Option<String>, Refusal> {
        backup.map_or_else(|| Ok(inline.clone()), |file| file.read().map(Some))
    }

    fn replace(&self, before: Option<&str>, after: Option<&str>) -> Result<(), Refusal> {
        match after {
            Some(after) => entries::apply(&self.path, before.map(str::as_bytes), after),
            None => before.map_or(Ok(()), |before| {
                entries::apply_delete(&self.path, before.as_bytes())
            }),
        }
        .map_err(|_| io())
    }

    pub(super) fn approved_file(&self) -> ApprovedFile {
        ApprovedFile {
            path: self.path.clone(),
            hash: self
                .after_backup
                .as_ref()
                .map(|file| file.hash)
                .or_else(|| {
                    self.after
                        .as_deref()
                        .map(|text| entries::fingerprint(text.as_bytes()))
                }),
        }
    }
}

/// Approved module settings remain after a failed app proof. The receipt is
/// enough to decide whether those settings can be reused on the next try.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Approved {
    pub(super) generation: u64,
    pub(super) files: Vec<ApprovedFile>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct ApprovedFile {
    path: PathBuf,
    hash: Option<entries::Fingerprint>,
}

impl Approved {
    pub(super) fn matches_files(&self) -> Result<bool, Refusal> {
        for file in &self.files {
            let current = entries::read(&file.path).map_err(|_| io())?;
            if switch_files::pin(current.as_deref()) != file.hash {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
