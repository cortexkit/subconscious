use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};
#[cfg(test)]
use subc_jsonc::jsonc_member_span;
use subc_jsonc::{
    insert_member_with, jsonc_to_json, read_document, remove_member, to_string_pretty_sorted,
};

use super::{file_modes, model::Component};
use subc_daemon::config_gate::standard::{self, NARROWING_DECLARATIONS as DECLARATIONS};

const VAULT_ENV: &str = "modules.claustrum.env";
const VAULT_KEY_PATH: &str = "modules.claustrum.env.CK_MASTER_KEY_PATH";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigConflict {
    pub key: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigChange {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
}

impl ConfigChange {
    /// Renders the planned edit without showing two complete copies of an
    /// operator-owned configuration file.
    pub fn render_diff(&self) -> String {
        unified_diff(&self.before, &self.after, &self.path)
    }

    pub(super) fn had_module(&self, module: &str) -> Result<bool, String> {
        if self.before.is_empty() {
            return Ok(false);
        }
        let strict = jsonc_to_json(&self.before)
            .map_err(|error| format!("could not parse prior {}: {error}", self.path.display()))?;
        let document: Value = serde_json::from_str(&strict)
            .map_err(|error| format!("could not parse prior {}: {error}", self.path.display()))?;
        Ok(document
            .get("modules")
            .and_then(|modules| modules.get(module))
            .is_some())
    }
}

fn unified_diff(before: &str, after: &str, path: &Path) -> String {
    let before_lines = before.lines().collect::<Vec<_>>();
    let after_lines = after.lines().collect::<Vec<_>>();
    let mut lcs = vec![vec![0_usize; after_lines.len() + 1]; before_lines.len() + 1];
    for before_index in (0..before_lines.len()).rev() {
        for after_index in (0..after_lines.len()).rev() {
            lcs[before_index][after_index] =
                if before_lines[before_index] == after_lines[after_index] {
                    lcs[before_index + 1][after_index + 1] + 1
                } else {
                    lcs[before_index + 1][after_index].max(lcs[before_index][after_index + 1])
                };
        }
    }

    #[derive(Clone, Copy)]
    enum DiffLine<'a> {
        Context(&'a str),
        Added(&'a str),
        Removed(&'a str),
    }

    let mut lines = Vec::new();
    let mut before_index = 0;
    let mut after_index = 0;
    while before_index < before_lines.len() || after_index < after_lines.len() {
        if before_index < before_lines.len()
            && after_index < after_lines.len()
            && before_lines[before_index] == after_lines[after_index]
        {
            lines.push(DiffLine::Context(before_lines[before_index]));
            before_index += 1;
            after_index += 1;
        } else if after_index < after_lines.len()
            && (before_index == before_lines.len()
                || lcs[before_index][after_index + 1] >= lcs[before_index + 1][after_index])
        {
            lines.push(DiffLine::Added(after_lines[after_index]));
            after_index += 1;
        } else {
            lines.push(DiffLine::Removed(before_lines[before_index]));
            before_index += 1;
        }
    }

    let mut changed = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (!matches!(line, DiffLine::Context(_))).then_some(index))
        .collect::<Vec<_>>();
    let mut rendered = format!("--- {}\n+++ {}\n", path.display(), path.display());
    while let Some(first) = changed.first().copied() {
        let mut start = first.saturating_sub(3);
        let mut end = (first + 4).min(lines.len());
        let mut consumed = 1;
        while consumed < changed.len() && changed[consumed] <= end + 3 {
            end = (changed[consumed] + 4).min(lines.len());
            consumed += 1;
        }
        changed.drain(..consumed);
        if start > end {
            start = end;
        }
        let old_start = lines[..start]
            .iter()
            .filter(|line| !matches!(line, DiffLine::Added(_)))
            .count()
            + 1;
        let new_start = lines[..start]
            .iter()
            .filter(|line| !matches!(line, DiffLine::Removed(_)))
            .count()
            + 1;
        let old_count = lines[start..end]
            .iter()
            .filter(|line| !matches!(line, DiffLine::Added(_)))
            .count();
        let new_count = lines[start..end]
            .iter()
            .filter(|line| !matches!(line, DiffLine::Removed(_)))
            .count();
        rendered.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for line in &lines[start..end] {
            match line {
                DiffLine::Context(text) => rendered.push_str(&format!(" {text}\n")),
                DiffLine::Added(text) => rendered.push_str(&format!("+{text}\n")),
                DiffLine::Removed(text) => rendered.push_str(&format!("-{text}\n")),
            }
        }
    }
    rendered
}

/// Inspect one component's exact leaf values without changing the file. Existing
/// values are never authorization to replace a different user-owned value.
#[cfg(test)]
pub fn plan_component(
    path: impl Into<PathBuf>,
    component: Component,
    binary_home: &Path,
) -> Result<Option<ConfigChange>, ConfigConflict> {
    plan_component_with_key(path, component, binary_home, None)
}

#[cfg(test)]
pub fn plan_component_with_key(
    path: impl Into<PathBuf>,
    component: Component,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
) -> Result<Option<ConfigChange>, ConfigConflict> {
    plan_component_config(
        &path.into(),
        component,
        binary_home,
        claustrum_key_path,
        None,
        false,
    )
    .map(|plan| plan.change)
}

pub(super) struct ComponentConfigPlan {
    pub change: Option<ConfigChange>,
    pub removed_key_notice: Option<String>,
}

/// Plans one component using the same explicit vault key path as bootstrap.
pub(super) fn plan_component_config(
    path: &Path,
    component: Component,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
    data_dir: Option<&Path>,
    installed: bool,
) -> Result<ComponentConfigPlan, ConfigConflict> {
    let (before, mut document) = read_component_config(path)?;
    let pending = pending_values_against(
        &document,
        component,
        binary_home,
        claustrum_key_path,
        installed,
    )?;
    let mut after = before.clone();
    let mut removed_key_notice = None;
    if let Some(SavedVaultKey::Missing { saved, member }) =
        saved_vault_key(&document, component, claustrum_key_path, data_dir)
    {
        let removed = remove_member(&mut after, &member.split('.').collect::<Vec<_>>())
            .map_err(|_| ConfigConflict { key: member.into() })?;
        if !removed {
            return Err(ConfigConflict { key: member.into() });
        }
        removed_key_notice = Some(format!(
            "Removed CK_MASTER_KEY_PATH {saved}: the vault refuses a key file inside its own data folder, and no key file exists there."
        ));
    }
    for (key, desired) in pending {
        // Keep the parsed document as the conflict authority. The textual
        // insertion below deliberately changes only missing values.
        insert_value(&mut document, &key, desired.clone()).map_err(|key| ConfigConflict { key })?;
        if !before.is_empty() {
            insert_textual_value(
                &mut after,
                &key,
                desired,
                component == Component::Claustrum && key == "modules.claustrum",
            )
            .map_err(|key| ConfigConflict { key })?;
        }
    }
    if before.is_empty() && document.as_object().is_some_and(|root| !root.is_empty()) {
        after = format!("{}\n", to_string_pretty_sorted(&document));
        if component == Component::Claustrum {
            insert_claustrum_reserved_comment(&mut after, "\n");
        }
    }
    Ok(ComponentConfigPlan {
        change: (after != before).then_some(ConfigChange {
            path: path.to_owned(),
            before,
            after,
        }),
        removed_key_notice,
    })
}

fn read_component_config(path: &Path) -> Result<(String, Value), ConfigConflict> {
    let before = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => {
            return Err(ConfigConflict {
                key: path.display().to_string(),
            })
        }
    };
    let document = if before.is_empty() {
        Value::Object(Map::new())
    } else {
        let strict = jsonc_to_json(&before).map_err(|_| ConfigConflict {
            key: path.display().to_string(),
        })?;
        serde_json::from_str::<Value>(&strict).map_err(|_| ConfigConflict {
            key: path.display().to_string(),
        })?
    };
    if !document.is_object() {
        return Err(ConfigConflict {
            key: "<root>".to_string(),
        });
    }

    Ok((before, document))
}

/// Whether `key` is `modules.<id>.<declaration>`.
pub(super) fn is_module_declaration(key: &str) -> bool {
    key.strip_prefix("modules.")
        .and_then(|key| key.rsplit_once('.'))
        .is_some_and(|(_, name)| DECLARATIONS.contains(&name))
}

/// What those declarations do, for the person.
pub(super) fn only_our_program(module_id: &str) -> String {
    format!(
        "Only the program that CortexKit starts can register as {} now",
        Component::module_name(None, module_id)
    )
}

/// Plan only the missing declarations for a matching managed program's existing entry.
pub(super) fn plan_registration_channel(
    path: &Path,
    module_id: &str,
    program: &Path,
) -> Result<Option<ConfigChange>, String> {
    let Some((before, document)) = read_registration_config(path)? else {
        return Ok(None);
    };
    if !missing_registration_channel(&document, module_id, program) {
        return Ok(None);
    }
    let mut after = before.clone();
    for name in DECLARATIONS {
        if document["modules"][module_id].get(name).is_none() {
            let key = format!("modules.{module_id}.{name}");
            insert_textual_value(&mut after, &key, Value::Bool(true), false)
                .map_err(|key| format!("could not add {key} to {}", path.display()))?;
        }
    }
    Ok(Some(ConfigChange {
        path: path.to_owned(),
        before,
        after,
    }))
}

pub(super) fn read_registration_config(path: &Path) -> Result<Option<(String, Value)>, String> {
    let before = match fs::read_to_string(path) {
        Ok(contents) if !contents.is_empty() => contents,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let strict = jsonc_to_json(&before)
        .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
    let document: Value = serde_json::from_str(&strict)
        .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
    Ok(Some((before, document)))
}

pub(super) fn missing_registration_channel(
    document: &Value,
    module_id: &str,
    program: &Path,
) -> bool {
    document
        .get("modules")
        .and_then(|modules| modules.get(module_id))
        .and_then(Value::as_object)
        .is_some_and(|entry| {
            entry.get("program").and_then(Value::as_str).map(Path::new) == Some(program)
                && needs_channel_declaration(entry)
        })
}

fn needs_channel_declaration(entry: &Map<String, Value>) -> bool {
    entry
        .get("protocol")
        .is_none_or(|protocol| protocol.as_str() == Some("subc"))
        && DECLARATIONS.iter().any(|name| !entry.contains_key(*name))
}

pub(super) struct ConfigStatus {
    pub pending_keys: Vec<String>,
    pub kept_key_notice: Option<String>,
}

/// Dotted keys setup would add or remove, without changing the file.
pub(super) fn inspect_component_config(
    path: &Path,
    component: Component,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
    data_dir: Option<&Path>,
    installed: bool,
) -> Result<ConfigStatus, ConfigConflict> {
    let (_, document) = read_component_config(path)?;
    let mut pending_keys = pending_values_against(
        &document,
        component,
        binary_home,
        claustrum_key_path,
        installed,
    )?
    .into_iter()
    .map(|(key, _)| key)
    .collect::<Vec<_>>();
    let mut kept_key_notice = None;
    match saved_vault_key(&document, component, claustrum_key_path, data_dir) {
        Some(SavedVaultKey::Missing { member, .. }) => pending_keys.push(member.into()),
        Some(SavedVaultKey::Present(saved)) => {
            kept_key_notice = Some(format!(
                "Kept CK_MASTER_KEY_PATH: a key file exists at {saved} inside the vault's data folder. If the vault refuses it, follow 'Windows: vault still in the Roaming folder' in the claustrum operator runbook: https://github.com/cortexkit/claustrum/blob/master/docs/operator-runbook.md#windows-vault-still-in-the-roaming-folder"
            ));
        }
        None => {}
    }
    Ok(ConfigStatus {
        pending_keys,
        kept_key_notice,
    })
}

pub(super) fn claustrum_data_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("claustrum")
}

/// Where the vault keeps its own key, encrypted by the system or with a
/// password. It's beside the vault's data, never inside it.
pub(super) fn claustrum_key_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("claustrum-key")
}

enum SavedVaultKey<'a> {
    Missing {
        saved: &'a str,
        member: &'static str,
    },
    Present(&'a str),
}

fn saved_vault_key<'a>(
    document: &'a Value,
    component: Component,
    explicit_key_path: Option<&Path>,
    data_dir: Option<&Path>,
) -> Option<SavedVaultKey<'a>> {
    if component != Component::Claustrum || explicit_key_path.is_some() {
        return None;
    }
    let vault = claustrum_data_dir(data_dir?);
    let saved = existing_value(document, VAULT_KEY_PATH)?.as_str()?;
    let key = Path::new(saved);
    // The daemon may start in a different directory from the setup CLI.
    if !key.is_absolute() {
        return None;
    }
    let vault_absolute = absolute_without_parents(&vault).ok()?;
    let vault_real = vault
        .canonicalize()
        .unwrap_or_else(|_| vault_absolute.clone());
    match fs::metadata(key) {
        Ok(metadata) if metadata.is_file() => {
            let key_real = key.canonicalize().ok()?;
            is_inside(&key_real, &vault_real, cfg!(windows))
                .then_some(SavedVaultKey::Present(saved))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key_absolute = absolute_without_parents(key).ok()?;
            if !is_inside(&key_absolute, &vault_absolute, cfg!(windows))
                && !is_inside(&key_absolute, &vault_real, cfg!(windows))
            {
                return None;
            }
            let env = existing_value(document, VAULT_ENV)?.as_object()?;
            let member = if env.len() == 1 {
                VAULT_ENV
            } else {
                VAULT_KEY_PATH
            };
            Some(SavedVaultKey::Missing { saved, member })
        }
        // An inaccessible path is not proof that the key is missing.
        _ => None,
    }
}

fn absolute_without_parents(path: &Path) -> io::Result<PathBuf> {
    use std::path::Component::ParentDir;

    let mut absolute = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        if component == ParentDir {
            absolute.pop();
        } else {
            absolute.push(component);
        }
    }
    Ok(absolute)
}

fn is_inside(path: &Path, directory: &Path, windows: bool) -> bool {
    fn windows_spelling(path: &Path) -> Option<String> {
        let spelling = path.to_str()?.replace('/', "\\").to_lowercase();
        // Windows canonicalize returns a verbatim path; lexical normalization
        // of a missing path may still be in the ordinary drive or UNC form.
        if let Some(unc) = spelling.strip_prefix(r"\\?\unc\") {
            Some(format!(r"\\{unc}"))
        } else {
            Some(
                spelling
                    .strip_prefix(r"\\?\")
                    .unwrap_or(&spelling)
                    .to_owned(),
            )
        }
    }

    if !windows {
        return path != directory && path.starts_with(directory);
    }
    let (Some(path), Some(directory)) = (windows_spelling(path), windows_spelling(directory))
    else {
        return false;
    };
    path.strip_prefix(directory.trim_end_matches('\\'))
        .and_then(|suffix| suffix.strip_prefix('\\'))
        .is_some_and(|suffix| !suffix.is_empty())
}

/// Whether an entry starts the program that setup placed. The rest of it, such
/// as arguments or an environment of the person's own, is theirs.
fn starts_our_program(entry: &Map<String, Value>, ours: &Value) -> bool {
    let path = |entry: Option<&Value>| entry.and_then(Value::as_str).map(PathBuf::from);
    path(entry.get("program")).is_some_and(|program| Some(program) == path(ours.get("program")))
        && entry.get("enabled") != Some(&Value::Bool(false))
}

/// With `installed`, setup has placed this component before. An entry that
/// starts its program then stays as it is, whatever else it says: it may be
/// older than setup, and refusing it would keep every other part from being
/// installed.
fn pending_values_against(
    document: &Value,
    component: Component,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
    installed: bool,
) -> Result<Vec<(String, Value)>, ConfigConflict> {
    let mut pending = Vec::new();
    for (key, mut desired) in desired_values_with_key(component, binary_home, claustrum_key_path) {
        match existing_value(document, &key) {
            Some(actual) if actual == &desired => {}
            Some(Value::Object(actual)) if key.starts_with("modules.") => {
                let mut managed = actual.clone();
                // Keep any existing declaration and respect an explicit
                // protocol choice, including opting out of subc entirely.
                for name in DECLARATIONS {
                    managed.remove(name);
                }
                if matches!(
                    managed.get("protocol").and_then(Value::as_str),
                    Some("subc" | "none")
                ) {
                    managed.remove("protocol");
                }
                // A saved vault environment does not conflict unless the
                // operator explicitly asks for a different key path.
                if component == Component::Claustrum && claustrum_key_path.is_none() {
                    managed.remove("env");
                }
                // An entry from before setup wrote this variable works without it.
                if component == Component::Engram
                    && !managed.contains_key("env")
                    && desired.get("env") == Some(&standard::backup_environment())
                {
                    managed.insert("env".to_string(), standard::backup_environment());
                }
                let declared = desired.as_object_mut().map_or(Vec::new(), |entry| {
                    DECLARATIONS
                        .iter()
                        .filter_map(|name| Some((*name, entry.remove(*name)?)))
                        .collect()
                });
                let kept = installed
                    && claustrum_key_path.is_none()
                    && starts_our_program(actual, &desired);
                if !kept && Value::Object(managed) != desired {
                    return Err(ConfigConflict { key });
                }
                if needs_channel_declaration(actual) {
                    pending.extend(
                        declared
                            .into_iter()
                            .filter(|(name, _)| !actual.contains_key(*name))
                            .map(|(name, value)| (format!("{key}.{name}"), value)),
                    );
                }
            }
            Some(_) => return Err(ConfigConflict { key }),
            None => pending.push((key, desired)),
        }
    }
    Ok(pending)
}

/// Sections a live daemon would have to restart to apply, derived locally from
/// the keys core setup would write. No RPC: at dry-run time the new section is
/// not on disk yet, so asking the daemon about the current file always answers
/// empty. A stopped daemon starts later on the new file and needs no restart.
pub fn restart_required_from_pending_keys(
    runtime_live: bool,
    pending_dotted_keys: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<String> {
    if !runtime_live {
        return Vec::new();
    }
    let mut sections = Vec::new();
    for key in pending_dotted_keys {
        let top = key.as_ref().split('.').next().unwrap_or("");
        if subc_daemon::daemon_config::RestartRequiredSection::ALL
            .iter()
            .map(|section| section.label())
            .any(|label| label == top)
            && !sections.iter().any(|section| section == top)
        {
            sections.push(top.to_string());
        }
    }
    sections
}

pub fn apply(change: &ConfigChange) -> Result<(), String> {
    let parent = change.path.parent().ok_or_else(|| {
        format!(
            "configuration path {} has no parent directory",
            change.path.display()
        )
    })?;
    file_modes::ensure_owned_directory(parent, 0o700)?;
    file_modes::write_atomic(&change.path, change.after.as_bytes(), 0o600, 0o600)
}

/// Write `change`, unless somebody else has changed the file since it was read.
pub(super) fn apply_recorded(
    change: &ConfigChange,
    inventory: &mut super::inventory::Inventory,
) -> Result<(), String> {
    let current = match fs::read_to_string(&change.path) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "could not reread {}: {error}",
                change.path.display()
            ))
        }
    };
    if current != change.before {
        return Err(format!(
            "refusal: configuration {} changed while planning",
            change.path.display()
        ));
    }
    if let Some(transaction) = inventory.transaction() {
        return transaction.write(&change.path, change.after.as_bytes(), 0o600);
    }
    apply(change)
}

pub(super) fn plan_component_removal(
    path: &Path,
    component: Component,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
) -> Result<ConfigChange, String> {
    let before = fs::read_to_string(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let mut after = before.clone();
    for key in desired_values_with_key(component, binary_home, claustrum_key_path).keys() {
        remove_member(&mut after, &key.split('.').collect::<Vec<_>>()).map_err(|error| {
            format!("could not remove '{key}' from {}: {error}", path.display())
        })?;
    }
    if component == Component::Plexus {
        super::local_mcp::remove_entry(&mut after, path, binary_home)?;
    }
    Ok(ConfigChange {
        path: path.to_owned(),
        before,
        after,
    })
}

/// Removes only a component's values when setup must unwind a later failure.
/// Matching the generated values prevents rollback from deleting a user edit
/// that occurred after setup wrote the original component entry.
#[cfg(test)]
pub(super) fn rollback_change(change: &ConfigChange) -> Result<bool, String> {
    let current = match fs::read_to_string(&change.path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("could not read {}: {error}", change.path.display())),
    };
    if current == change.after {
        if change.before.is_empty() {
            fs::remove_file(&change.path)
                .map_err(|error| format!("could not remove {}: {error}", change.path.display()))?;
        } else {
            apply(&ConfigChange {
                path: change.path.clone(),
                before: current,
                after: change.before.clone(),
            })?;
        }
        return Ok(true);
    }
    let old: Value = if change.before.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(
            &jsonc_to_json(&change.before)
                .map_err(|error| format!("could not parse prior configuration: {error}"))?,
        )
        .map_err(|error| format!("could not parse prior configuration: {error}"))?
    };
    let written: Value = serde_json::from_str(
        &jsonc_to_json(&change.after)
            .map_err(|error| format!("could not parse written configuration: {error}"))?,
    )
    .map_err(|error| format!("could not parse written configuration: {error}"))?;
    let mut updated = current.clone();
    let mut removed = false;
    for (key, desired) in inserted_values(&old, &written) {
        let parsed: Value = serde_json::from_str(
            &jsonc_to_json(&updated)
                .map_err(|error| format!("could not parse {}: {error}", change.path.display()))?,
        )
        .map_err(|error| format!("could not parse {}: {error}", change.path.display()))?;
        if existing_value(&parsed, &key) == Some(&desired) {
            if let Some(span) = jsonc_member_span(&updated, &key.split('.').collect::<Vec<_>>())? {
                updated.replace_range(span, "");
                removed = true;
            }
        }
    }
    if removed {
        // Drop only parent objects that this invocation created and that are
        // still empty. An operator's newly added sibling keeps its parent.
        let mut created_parents = Vec::new();
        for (key, _) in inserted_values(&old, &written) {
            let mut parent = key.rsplit_once('.').map(|(parent, _)| parent);
            while let Some(path) = parent {
                if existing_value(&old, path).is_none()
                    && !created_parents.contains(&path.to_string())
                {
                    created_parents.push(path.to_string());
                }
                parent = path.rsplit_once('.').map(|(next, _)| next);
            }
        }
        created_parents.sort_by_key(|path| std::cmp::Reverse(path.matches('.').count()));
        for path in created_parents {
            let parsed: Value = serde_json::from_str(
                &jsonc_to_json(&updated)
                    .map_err(|error| format!("could not parse edited configuration: {error}"))?,
            )
            .map_err(|error| format!("could not parse edited configuration: {error}"))?;
            if existing_value(&parsed, &path)
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
            {
                if let Some(span) =
                    jsonc_member_span(&updated, &path.split('.').collect::<Vec<_>>())?
                {
                    updated.replace_range(span, "");
                }
            }
        }
    }
    if removed {
        apply(&ConfigChange {
            path: change.path.clone(),
            before: current,
            after: updated,
        })?;
    }
    Ok(removed)
}

#[cfg(test)]
fn inserted_values(before: &Value, after: &Value) -> Vec<(String, Value)> {
    fn collect(
        before: Option<&Value>,
        after: &Value,
        prefix: &str,
        result: &mut Vec<(String, Value)>,
    ) {
        if let Some(object) = after.as_object() {
            for (key, value) in object {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect(
                    before.and_then(|old| old.as_object()?.get(key)),
                    value,
                    &path,
                    result,
                );
            }
        } else if before.is_none() && !prefix.is_empty() {
            result.push((prefix.to_string(), after.clone()));
        }
    }
    let mut result = Vec::new();
    collect(Some(before), after, "", &mut result);
    result
}

/// Everything setup writes into `subc.jsonc` for this component on this system,
/// by dotted key. The service judges an installation by the same table.
fn desired_values_with_key(
    component: Component,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
) -> BTreeMap<String, Value> {
    let system = standard::System::current();
    let mut values = BTreeMap::new();
    let module_id = match component {
        Component::Account | Component::AlfonsoDesktop => return values,
        Component::Core => {
            // Keyed on the leaf, not the object: an operator config that already
            // carries an explicit `data_home` matches on the backend and keeps its
            // home, instead of conflicting on a whole-object comparison.
            for (key, value) in standard::service_settings() {
                values.insert(key.to_string(), value);
            }
            // The shim connects to this supervised gateway's connection file;
            // installing its binary alone leaves agent connections unavailable.
            "subc-mcp"
        }
        _ => component.module_id().expect("non-core modules have an id"),
    };
    let mut entry = standard::module(module_id)
        .expect("setup writes only modules of the table")
        .entry(system, binary_home);
    if let Some(key_path) = claustrum_key_path.filter(|_| component == Component::Claustrum) {
        entry.insert(
            "env".to_string(),
            serde_json::json!({standard::VAULT_KEY_PATH: key_path.to_string_lossy()}),
        );
    }
    values.insert(format!("modules.{module_id}"), Value::Object(entry));
    for capability in standard::reserved_capabilities(module_id) {
        values.insert(
            format!("reserved_capabilities.{capability}"),
            Value::from(module_id),
        );
    }
    values
}

fn insert_claustrum_reserved_comment(rendered: &mut String, newline: &str) {
    let Some(claustrum) = rendered.find("\"claustrum\": {") else {
        return;
    };
    let Some(reserved) = rendered[claustrum..].find("\"reserved\": true") else {
        return;
    };
    let reserved = claustrum + reserved;
    let line_start = rendered[..reserved].rfind('\n').unwrap_or(0) + 1;
    let indentation = &rendered[line_start..reserved];
    rendered.insert_str(
        line_start,
        &format!(
            "{indentation}// without it any local process completing the handshake can claim the vault's module id and be handed bearer capability handles{newline}"
        ),
    );
}

/// Inserts a missing dotted value at the closest existing parent object. The
/// editor works on byte offsets in the original JSONC, so comments and the
/// operator's layout survive rather than being rebuilt from a serde value.
fn insert_textual_value(
    document: &mut String,
    dotted_key: &str,
    desired: Value,
    add_claustrum_comment: bool,
) -> Result<(), String> {
    let keys = dotted_key.split('.').collect::<Vec<_>>();
    insert_member_with(document, &keys, &desired, |member, newline| {
        if add_claustrum_comment {
            insert_claustrum_reserved_comment(member, newline);
        }
    })
    .map_err(|_| dotted_key.to_string())
}

#[cfg(test)]
fn platform_binary(name: &str) -> String {
    standard::System::current().program(name)
}

/// Plans adding `value` at `dotted_key` in an existing configuration, keeping
/// comments and layout. Returns `None` when the key already has any value: an
/// existing entry belongs to the operator and is never replaced.
pub fn plan_missing_value(
    path: &Path,
    dotted_key: &str,
    value: Value,
) -> Result<Option<ConfigChange>, String> {
    let (before, document) = read_document(path)?;
    if existing_value(&document, dotted_key).is_some() {
        return Ok(None);
    }
    let mut after = before.clone();
    insert_textual_value(&mut after, dotted_key, value, false)
        .map_err(|key| format!("could not add {key} to {}", path.display()))?;
    Ok(Some(ConfigChange {
        path: path.to_path_buf(),
        before,
        after,
    }))
}

pub fn existing_value<'a>(document: &'a Value, dotted_key: &str) -> Option<&'a Value> {
    dotted_key
        .split('.')
        .try_fold(document, |value, key| value.as_object()?.get(key))
}

fn insert_value(document: &mut Value, dotted_key: &str, desired: Value) -> Result<(), String> {
    let mut keys = dotted_key.split('.').peekable();
    let mut current = document
        .as_object_mut()
        .ok_or_else(|| "<root>".to_string())?;
    while let Some(key) = keys.next() {
        if keys.peek().is_none() {
            current.insert(key.to_string(), desired);
            return Ok(());
        }
        let value = current
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        current = value.as_object_mut().ok_or_else(|| key.to_string())?;
    }
    unreachable!("a desired configuration key always has a segment")
}

#[cfg(test)]
mod byte_pins;
#[cfg(test)]
mod standard_table;

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn fixture_path(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    #[test]
    fn core_gateway_fresh_plan_configures_the_reserved_module() {
        let root = fixture_path("core-gateway-fresh");
        let change = plan_component(root.join("subc.jsonc"), Component::Core, &root)
            .expect("plan")
            .expect("fresh config changes");
        let planned: Value = serde_json::from_str(&change.after).expect("json");
        let binary = if cfg!(windows) {
            "ck-subc-mcp.exe"
        } else {
            "ck-subc-mcp"
        };
        assert_eq!(
            planned["modules"]["subc-mcp"],
            serde_json::json!({
                "program": root.join(binary).to_string_lossy(),
                "args": ["module"],
                "reserved": true,
                "registration_channel": true,
            })
        );
    }

    #[test]
    fn core_gateway_existing_correct_entry_is_untouched() {
        let root = fixture_path("core-gateway-existing");
        let config = root.join("subc.jsonc");
        let original = format!(
            "{{\n  // operator's gateway entry\n  \"version\": 1,\n  \"storage\": {{\"backend\": \"sqlite\"}},\n  \"modules\": {{\"subc-mcp\": {{\"program\": {}, \"args\": [\"module\"], \"reserved\": true, \"registration_channel\": true}}}}\n}}\n",
            serde_json::to_string(&root.join(platform_binary("ck-subc-mcp"))).unwrap()
        );
        fs::write(&config, &original).unwrap();
        assert!(plan_component(&config, Component::Core, &root)
            .expect("matching config")
            .is_none());
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }

    #[test]
    fn core_gateway_conflicting_entry_refuses_by_name_without_writing() {
        let root = fixture_path("core-gateway-conflict");
        let config = root.join("subc.jsonc");
        let original = r#"{"version":1,"storage":{"backend":"sqlite"},"modules":{"subc-mcp":{"program":"operator-gateway"}}}"#;
        fs::write(&config, original).unwrap();
        let conflict = plan_component(&config, Component::Core, &root).expect_err("conflict");
        assert_eq!(conflict.key, "modules.subc-mcp");
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }

    /// Entries that people wrote before setup existed name every member, also
    /// those that say what holds anyway.
    #[test]
    fn an_installed_part_keeps_an_entry_that_starts_its_program() {
        let bin = Path::new("/data/cortexkit/bin");
        let pending = |id: &str, component, entry: &Value, key: Option<&Path>, installed| {
            let mut document = serde_json::json!({"version": 1, "storage": {"backend": "sqlite"}});
            document["modules"][id] = entry.clone();
            pending_values_against(&document, component, bin, key, installed)
                .map(|pending| pending.into_iter().map(|(key, _)| key).collect::<Vec<_>>())
                .map_err(|conflict| conflict.key)
        };
        let gateway = serde_json::json!({
            "registration_channel": true,
            "reserved": true,
            "program": bin.join(platform_binary("ck-subc-mcp")),
            "args": ["module", "--connection-file", "/data/cortexkit/run/subc-mcp-connection.json"],
            "env": {},
            "enabled": true,
        });
        let vault = serde_json::json!({
            "program": bin.join(platform_binary("ck-claustrum")),
            "args": [],
            "env": {},
            "enabled": true,
        });
        for (id, component, entry, missing) in [
            ("subc-mcp", Component::Core, &gateway, vec![]),
            (
                "claustrum",
                Component::Claustrum,
                &vault,
                vec![
                    "modules.claustrum.registration_channel",
                    "modules.claustrum.reserved",
                ],
            ),
        ] {
            let conflict = Err(format!("modules.{id}"));
            let missing = missing.into_iter().map(String::from).collect();
            assert_eq!(pending(id, component, entry, None, true), Ok(missing));
            assert_eq!(pending(id, component, entry, None, false), conflict);
            for (member, value) in [
                ("program", serde_json::json!("/elsewhere/program")),
                ("enabled", serde_json::json!(false)),
            ] {
                let mut other = entry.clone();
                other[member] = value;
                assert_eq!(
                    pending(id, component, &other, None, true),
                    conflict,
                    "{member}"
                );
            }
        }
        assert_eq!(
            pending(
                "claustrum",
                Component::Claustrum,
                &vault,
                Some(Path::new("/keys/vault.key")),
                true
            ),
            Err("modules.claustrum".into())
        );
    }

    #[test]
    fn component_plan_leaves_protocol_none_and_existing_declarations_untouched() {
        let root = fixture_path("setup-existing-registration-channel");
        let config = root.join("subc.jsonc");
        let program = root.join(platform_binary("ck-aft"));
        for (fields, expected) in [
            (r#""protocol": "none""#, None),
            (r#""registration_channel": false, "reserved": false"#, None),
            (r#""registration_channel": true, "reserved": true"#, None),
            (
                r#""protocol": "subc", "registration_channel": false"#,
                Some((false, true)),
            ),
            (r#""reserved": false"#, Some((true, false))),
            (r#""protocol": "subc""#, Some((true, true))),
        ] {
            let original = format!(
                "{{\n  // keep this comment\n  \"modules\": {{\"aft\": {{\"program\": {}, {fields}}}}}\n}}\n",
                serde_json::to_string(&program).unwrap()
            );
            fs::write(&config, &original).unwrap();
            let plan = plan_component(&config, Component::Aft, &root).unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), original);
            assert_eq!(plan.is_some(), expected.is_some(), "{fields}");
            if let Some(change) = plan {
                let document: Value =
                    serde_json::from_str(&jsonc_to_json(&change.after).unwrap()).unwrap();
                let aft = &document["modules"]["aft"];
                let (channel, reserved) = expected.unwrap();
                assert_eq!(aft["registration_channel"], channel, "{fields}");
                assert_eq!(aft["reserved"], reserved, "{fields}");
            }
        }
    }

    #[test]
    fn failed_setup_restores_existing_version_and_jsonc_comments() {
        let root = fixture_path("config-rollback-existing-version");
        let config = root.join("subc.jsonc");
        let original = "{\n  // operator's version must survive\n  \"version\": 1,\n  \"modules\": {\n    // existing module\n    \"custom\": {\"program\": \"/usr/bin/custom\"}\n  }\n}\n";
        fs::write(&config, original).unwrap();
        let change = plan_component(&config, Component::Core, &root)
            .expect("core config")
            .expect("storage.backend is missing");
        assert!(change.after.contains("\"backend\""));
        let result = (|| -> Result<(), String> {
            apply(&change)?;
            Err("forced failure after config insert".to_string())
        })();
        assert_eq!(result.unwrap_err(), "forced failure after config insert");
        rollback_change(&change).unwrap();
        let restored = fs::read_to_string(&config).unwrap();
        let parsed: Value = serde_json::from_str(&jsonc_to_json(&restored).unwrap()).unwrap();
        let version_ok = parsed.pointer("/version") == Some(&Value::from(1));
        let comments_ok = restored.contains("// operator's version must survive");
        assert!(
            version_ok && comments_ok,
            "existing version survived: {version_ok}; JSONC comments survived: {comments_ok}"
        );
        assert_eq!(
            restored, original,
            "rollback must restore the original bytes"
        );
    }

    #[test]
    fn rollback_after_another_edit_removes_only_inserted_storage() {
        let root = fixture_path("config-rollback-edited");
        let config = root.join("subc.jsonc");
        let original = "{\n  // keep this note\n  \"version\": 1,\n  \"modules\": {}\n}\n";
        fs::write(&config, original).unwrap();
        let change = plan_component(&config, Component::Core, &root)
            .unwrap()
            .unwrap();
        apply(&change).unwrap();
        let current = fs::read_to_string(&config).unwrap();
        fs::write(
            &config,
            current.replace("// keep this note", "// edited by operator"),
        )
        .unwrap();
        assert!(rollback_change(&change).unwrap());
        let restored = fs::read_to_string(&config).unwrap();
        assert!(restored.contains("// edited by operator"));
        let parsed: Value = serde_json::from_str(&jsonc_to_json(&restored).unwrap()).unwrap();
        assert_eq!(parsed.pointer("/version"), Some(&Value::from(1)));
        assert!(parsed.pointer("/storage").is_none());
    }

    #[test]
    fn rollback_preserves_new_sibling_in_inserted_storage_object() {
        let root = fixture_path("config-rollback-storage-sibling");
        let config = root.join("subc.jsonc");
        fs::write(&config, "{\n  \"version\": 1\n}\n").unwrap();
        let change = plan_component(&config, Component::Core, &root)
            .unwrap()
            .unwrap();
        apply(&change).unwrap();
        let current = fs::read_to_string(&config).unwrap();
        fs::write(
            &config,
            current.replace(
                "\"backend\": \"sqlite\"",
                "\"backend\": \"sqlite\", \"data_home\": \"/custom\" // operator setting",
            ),
        )
        .unwrap();
        assert!(rollback_change(&change).unwrap());
        let restored = fs::read_to_string(&config).unwrap();
        let parsed: Value = serde_json::from_str(&jsonc_to_json(&restored).unwrap()).unwrap();
        assert_eq!(parsed.pointer("/version"), Some(&Value::from(1)));
        assert!(parsed.pointer("/storage/backend").is_none());
        assert_eq!(
            parsed.pointer("/storage/data_home"),
            Some(&Value::from("/custom"))
        );
        assert!(restored.contains("// operator setting"));
    }

    #[test]
    fn rollback_removes_only_the_failed_component_configuration() {
        let root = fixture_path("config-rollback-component");
        let config = root.join("subc.jsonc");
        let aft = plan_component(&config, Component::Aft, &root)
            .expect("aft configuration")
            .expect("aft missing");
        apply(&aft).expect("write aft");
        let claustrum = plan_component(&config, Component::Claustrum, &root)
            .expect("claustrum configuration")
            .expect("claustrum missing");
        apply(&claustrum).expect("write claustrum");

        assert!(rollback_change(&claustrum).expect("remove failed component"));

        let written: Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        assert!(written.pointer("/modules/aft").is_some());
        assert!(written.pointer("/modules/claustrum").is_none());
    }

    #[test]
    fn adding_mc_preserves_the_existing_aft_configuration() {
        let root = fixture_path("config-additive");
        let config = root.join("subc.jsonc");
        fs::write(
            &config,
            r#"{"version":1,"modules":{"aft":{"program":"/user/aft","reserved":true}}}"#,
        )
        .expect("write fixture");
        let change = plan_component(&config, Component::Mc, &root)
            .expect("MC configuration is additive")
            .expect("MC is absent");
        apply(&change).expect("apply additive change");
        let written: Value =
            serde_json::from_str(&fs::read_to_string(&config).expect("read config"))
                .expect("written config parses");
        assert_eq!(
            written.pointer("/modules/aft"),
            Some(&serde_json::json!({"program":"/user/aft","reserved":true}))
        );
        assert_eq!(
            written.pointer("/modules/magic-context/program"),
            Some(&Value::String(
                root.join(platform_binary("ck-mc"))
                    .to_string_lossy()
                    .into_owned()
            ))
        );
    }

    /// Eleventh finding of the macOS operator drive: the archive installed
    /// `ck-aft` (the corrected managed name) while the config pointed the
    /// daemon at `bin/aft`, and the spawn failed on a path that did not
    /// exist. The program the config names must be the first binary the
    /// component installs — the same table, so they cannot disagree.
    #[test]
    fn commented_config_insertion_is_byte_identical_outside_the_new_member() {
        let root = fixture_path("config-comment-preservation");
        let config = root.join("subc.jsonc");
        let original = "{\n  // root comment\n  \"version\": 1, // version comment\n  /* preserve this block comment */\n  \"modules\": {\n    // keep the module comment\n    \"aft\": { \"program\": \"/user/aft\" }, // keep the aft comment\n  }, // keep the modules comment\n}\n";
        fs::write(&config, original).expect("write fixture");

        let change = plan_component(&config, Component::Mc, root.path())
            .expect("additive configuration")
            .expect("missing MC configuration");
        let suffix_start = original.rfind("\n  },").expect("modules closing line");
        assert!(
            change.after.starts_with(&original[..suffix_start]),
            "the existing prefix changed:\n{}",
            change.after
        );
        assert!(
            change.after.ends_with(&original[suffix_start..]),
            "the existing suffix changed:\n{}",
            change.after
        );
        assert!(change.after.contains("// root comment"));
        assert!(change.after.contains("/* preserve this block comment */"));
        assert!(change.after.contains("// keep the module comment"));
        assert!(change.after.contains("\"magic-context\""));
        assert!(
            change.render_diff().contains("+    \"magic-context\":"),
            "diff must show the insertion only:\n{}",
            change.render_diff()
        );

        apply(&change).expect("apply insertion");
        let loaded = subc_daemon::daemon_config::load(&config).expect("daemon parses JSONC");
        assert!(
            loaded.is_some(),
            "daemon must load the inserted configuration"
        );
    }

    #[test]
    fn four_space_files_keep_their_indentation_for_root_insertions() {
        let root = fixture_path("config-four-space-indent");
        let config = root.join("subc.jsonc");
        fs::write(&config, "{\n    \"version\": 1\n}\n").expect("write fixture");

        let change = plan_component(&config, Component::Core, root.path())
            .expect("additive configuration")
            .expect("storage is missing");
        assert!(
            change.after.contains("\n    \"storage\": {"),
            "root insertion must use the file's four-space indentation:\n{}",
            change.after
        );
    }

    #[test]
    fn empty_modules_object_needs_no_leading_comma() {
        let root = fixture_path("config-empty-modules");
        let config = root.join("subc.jsonc");
        fs::write(&config, "{\n  \"version\": 1,\n  \"modules\": {}\n}\n").expect("write fixture");

        let change = plan_component(&config, Component::Mc, root.path())
            .expect("additive configuration")
            .expect("missing MC configuration");
        assert!(
            !change.after.contains("\"modules\": {,"),
            "an empty object cannot have a separator before its first member:\n{}",
            change.after
        );
        assert!(
            !change.after.contains("{,\n"),
            "the first member needs no leading comma:\n{}",
            change.after
        );
    }

    #[test]
    fn configured_program_is_the_component_s_first_installed_binary() {
        for component in [
            Component::Aft,
            Component::Mc,
            Component::Insula,
            Component::Claustrum,
            Component::Synapse,
        ] {
            let root = fixture_path(&format!("program-name-{}", component.label()));
            let config = root.join("subc.jsonc");
            let change = plan_component(&config, component, &root)
                .expect("additive")
                .expect("absent");
            apply(&change).expect("apply");
            // The written file is JSONC (claustrum's entry carries a comment
            // explaining `reserved`); parse it the way the daemon does.
            let stripped =
                jsonc_to_json(&fs::read_to_string(&config).expect("read")).expect("jsonc strips");
            let written: Value = serde_json::from_str(&stripped).expect("jsonc parses");
            let module_id = component.module_id().expect("module");
            let program = written
                .pointer(&format!("/modules/{module_id}/program"))
                .and_then(Value::as_str)
                .expect("program written");
            let expected = root.join(platform_binary(
                super::super::components::module_program(component).expect("module program"),
            ));
            assert_eq!(
                Path::new(program),
                expected.as_path(),
                "{component}: config must spawn the module program"
            );
        }
    }

    #[test]
    fn claustrum_default_config_has_no_key_override() {
        let root = fixture_path("claustrum-default-key-store");
        let change = plan_component(root.join("subc.jsonc"), Component::Claustrum, &root)
            .unwrap()
            .unwrap();
        assert!(!change.after.contains("CK_MASTER_KEY_PATH"));
        let written: Value = serde_json::from_str(&jsonc_to_json(&change.after).unwrap()).unwrap();
        assert!(written.pointer("/modules/claustrum/env").is_none());
    }

    #[test]
    fn claustrum_missing_saved_key_is_removed_by_a_journaled_config_edit() {
        use super::super::{install_journal::bootstrap::FileRecovery, inventory::Inventory};

        let root = fixture_path("claustrum-remove-old-key");
        let config = root.join("subc.jsonc");
        let key = root.join("claustrum/master.key");
        let initial = plan_component_with_key(&config, Component::Claustrum, &root, Some(&key))
            .unwrap()
            .unwrap();
        let expected_notice = format!(
            "Removed CK_MASTER_KEY_PATH {}: the vault refuses a key file inside its own data folder, and no key file exists there.",
            key.display()
        );
        let mut inventory = Inventory::load_locked(
            root.join("manifest.json"),
            "test",
            "test",
            std::time::Duration::ZERO,
        )
        .unwrap();

        for keep_sibling in [false, true] {
            let mut before = initial.after.clone();
            if keep_sibling {
                insert_textual_value(
                    &mut before,
                    "modules.claustrum.env.OPERATOR_SETTING",
                    Value::String("keep".into()),
                    false,
                )
                .unwrap();
            }
            fs::write(&config, &before).unwrap();
            let status = inspect_component_config(
                &config,
                Component::Claustrum,
                &root,
                None,
                Some(&root),
                false,
            )
            .unwrap();
            let removed_member = if keep_sibling {
                VAULT_KEY_PATH
            } else {
                VAULT_ENV
            };
            assert_eq!(status.pending_keys, [removed_member]);
            assert!(status.kept_key_notice.is_none());

            let plan = plan_component_config(
                &config,
                Component::Claustrum,
                &root,
                None,
                Some(&root),
                false,
            )
            .unwrap();
            assert_eq!(
                plan.removed_key_notice.as_deref(),
                Some(expected_notice.as_str())
            );
            let change = plan
                .change
                .expect("missing key should produce a configuration edit");
            assert!(change
                .render_diff()
                .lines()
                .any(|line| line.starts_with('-') && line.contains("\"CK_MASTER_KEY_PATH\"")));
            assert_eq!(
                fs::read_to_string(&config).unwrap(),
                before,
                "planning must not write"
            );
            let after: Value =
                serde_json::from_str(&jsonc_to_json(&change.after).unwrap()).unwrap();
            assert!(existing_value(&after, VAULT_KEY_PATH).is_none());
            assert_eq!(
                existing_value(&after, VAULT_ENV),
                keep_sibling
                    .then(|| serde_json::json!({"OPERATOR_SETTING": "keep"}))
                    .as_ref(),
            );

            inventory.start_transaction().unwrap();
            apply_recorded(&change, &mut inventory).unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), change.after);
            inventory.undo_transaction(&mut FileRecovery).unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), before);
        }
    }

    #[test]
    fn a_change_that_somebody_saves_meanwhile_is_never_overwritten() {
        for transaction in [false, true] {
            let root = fixture_path(&format!("saved-meanwhile-{transaction}"));
            fs::create_dir_all(&root).unwrap();
            let config = root.join("subc.jsonc");
            fs::write(&config, "{\"version\": 1}\n").unwrap();
            let change = plan_component_with_key(&config, Component::Aft, &root, None)
                .unwrap()
                .expect("a module without an entry needs one");
            let theirs = "{\"version\": 1, \"note\": \"theirs\"}\n";
            fs::write(&config, theirs).unwrap();

            let mut inventory = super::super::inventory::Inventory::load_locked(
                root.join("manifest.json"),
                "test",
                "test",
                std::time::Duration::ZERO,
            )
            .unwrap();
            if transaction {
                inventory.start_transaction().unwrap();
            }
            let error = apply_recorded(&change, &mut inventory).unwrap_err();
            assert!(error.starts_with("refusal: configuration"), "{error}");
            assert_eq!(fs::read_to_string(&config).unwrap(), theirs);
        }
    }

    #[test]
    fn claustrum_existing_saved_key_is_kept_with_recovery_notice() {
        let root = fixture_path("claustrum-keep-old-key");
        let config = root.join("subc.jsonc");
        fs::create_dir_all(root.join("claustrum/nested")).unwrap();
        let key = root.join("claustrum/nested/../master.key");
        fs::write(&key, "existing key file").unwrap();
        let initial = plan_component_with_key(&config, Component::Claustrum, &root, Some(&key))
            .unwrap()
            .unwrap();
        apply(&initial).unwrap();

        let status = inspect_component_config(
            &config,
            Component::Claustrum,
            &root,
            None,
            Some(&root),
            false,
        )
        .unwrap();
        assert!(
            status.pending_keys.is_empty(),
            "a saved key with a file must not be a pending removal"
        );
        assert_eq!(
            status.kept_key_notice.unwrap(),
            format!(
                "Kept CK_MASTER_KEY_PATH: a key file exists at {} inside the vault's data folder. If the vault refuses it, follow 'Windows: vault still in the Roaming folder' in the claustrum operator runbook: https://github.com/cortexkit/claustrum/blob/master/docs/operator-runbook.md#windows-vault-still-in-the-roaming-folder",
                key.display()
            )
        );
        let plan = plan_component_config(
            &config,
            Component::Claustrum,
            &root,
            None,
            Some(&root),
            false,
        )
        .unwrap();
        assert!(plan.change.is_none());
        assert!(plan.removed_key_notice.is_none());
        assert_eq!(fs::read_to_string(&config).unwrap(), initial.after);
    }

    #[test]
    fn claustrum_explicit_key_path_skips_cleanup_and_still_refuses_conflicts() {
        let root = fixture_path("claustrum-explicit-old-key");
        let config = root.join("subc.jsonc");
        let key = root.join("claustrum/master.key");
        let initial = plan_component_config(
            &config,
            Component::Claustrum,
            &root,
            Some(&key),
            Some(&root),
            false,
        )
        .unwrap()
        .change
        .unwrap();
        apply(&initial).unwrap();
        let plan = plan_component_config(
            &config,
            Component::Claustrum,
            &root,
            Some(&key),
            Some(&root),
            false,
        )
        .unwrap();
        assert!(plan.change.is_none());
        assert!(plan.removed_key_notice.is_none());
        assert!(plan_component_config(
            &config,
            Component::Claustrum,
            &root,
            Some(&root.join("different.key")),
            Some(&root),
            false
        )
        .is_err());
    }

    #[test]
    fn claustrum_path_comparison_is_case_insensitive_on_windows_only() {
        let path = Path::new(r"c:\Users\ALICE\CortexKit\CLAUSTRUM\master.key");
        let vault = Path::new(r"\\?\C:\users\Alice\cortexkit\claustrum");
        assert!(is_inside(path, vault, true));
        assert!(!is_inside(
            Path::new(r"C:\Users\Alice\CortexKit\claustrum-old\master.key"),
            vault,
            true
        ));
        assert!(!is_inside(
            Path::new(r"c:\Users\Alice\CortexKit\CLAUSTRUM"),
            vault,
            true
        ));
        assert!(!is_inside(
            Path::new("/data/CLAUSTRUM/master.key"),
            Path::new("/data/claustrum"),
            false
        ));
    }

    #[test]
    fn claustrum_missing_saved_key_uses_lexical_parents_but_not_the_cli_cwd() {
        let root = fixture_path("claustrum-lexical-key-location");
        let config = root.join("subc.jsonc");
        for (key, pending) in [
            (root.join("claustrum/nested/../master.key"), true),
            (root.join("claustrum/../master.key"), false),
            (PathBuf::from("claustrum/master.key"), false),
        ] {
            let initial = plan_component_with_key(
                root.join("unused.jsonc"),
                Component::Claustrum,
                &root,
                Some(&key),
            )
            .unwrap()
            .unwrap();
            fs::write(&config, initial.after).unwrap();
            let status = inspect_component_config(
                &config,
                Component::Claustrum,
                &root,
                None,
                Some(&root),
                false,
            )
            .unwrap();
            assert_eq!(
                status.pending_keys.contains(&VAULT_ENV.to_owned()),
                pending,
                "{key:?}"
            );
            assert!(status.kept_key_notice.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn claustrum_follows_symlinks_only_for_existing_keys() {
        let root = fixture_path("claustrum-symlink-key-location");
        let config = root.join("subc.jsonc");
        let external = root.join("external.key");
        let internal = root.join("claustrum/master.key");
        fs::create_dir_all(internal.parent().unwrap()).unwrap();
        fs::write(&external, "external key file").unwrap();
        fs::write(&internal, "internal key file").unwrap();
        let inside_alias = root.join("claustrum/external-link.key");
        let outside_alias = root.join("internal-link.key");
        std::os::unix::fs::symlink(&external, &inside_alias).unwrap();
        std::os::unix::fs::symlink(&internal, &outside_alias).unwrap();
        for (key, kept_notice) in [(&inside_alias, false), (&outside_alias, true)] {
            let initial = plan_component_with_key(
                root.join("unused.jsonc"),
                Component::Claustrum,
                &root,
                Some(key),
            )
            .unwrap()
            .unwrap();
            fs::write(&config, initial.after).unwrap();
            let status = inspect_component_config(
                &config,
                Component::Claustrum,
                &root,
                None,
                Some(&root),
                false,
            )
            .unwrap();
            assert!(status.pending_keys.is_empty());
            assert_eq!(status.kept_key_notice.is_some(), kept_notice, "{key:?}");
        }
    }

    #[test]
    fn claustrum_rerun_without_key_path_preserves_the_operator_environment() {
        let root = fixture_path("claustrum-retain-key");
        let config = root.join("subc.jsonc");
        let key = root.join("secrets/master.key");
        let initial = plan_component_with_key(&config, Component::Claustrum, &root, Some(&key))
            .unwrap()
            .unwrap();
        apply(&initial).unwrap();
        let before = fs::read_to_string(&config).unwrap();

        let status = inspect_component_config(
            &config,
            Component::Claustrum,
            &root,
            None,
            Some(&root),
            false,
        )
        .unwrap();
        assert!(status.pending_keys.is_empty());
        assert!(status.kept_key_notice.is_none());
        let plan = plan_component_config(
            &config,
            Component::Claustrum,
            &root,
            None,
            Some(&root),
            false,
        )
        .unwrap();
        assert!(plan.change.is_none());
        assert!(plan.removed_key_notice.is_none());
        assert_eq!(fs::read_to_string(&config).unwrap(), before);

        let other = plan_component(&config, Component::Core, &root)
            .unwrap()
            .unwrap();
        apply(&other).unwrap();
        let written: Value =
            serde_json::from_str(&jsonc_to_json(&fs::read_to_string(&config).unwrap()).unwrap())
                .unwrap();
        assert_eq!(
            written.pointer("/modules/claustrum/env/CK_MASTER_KEY_PATH"),
            Some(&Value::String(key.to_string_lossy().into_owned()))
        );

        assert!(
            plan_component_with_key(
                &config,
                Component::Claustrum,
                &root,
                Some(&root.join("different.key"))
            )
            .is_err(),
            "an explicit conflicting key path must still be refused"
        );
    }

    #[test]
    fn claustrum_uses_one_key_path_for_the_generated_environment() {
        let root = fixture_path("claustrum-key");
        let config = root.join("subc.jsonc");
        let key_path = root.join("keys/master.key");
        let change = plan_component_with_key(&config, Component::Claustrum, &root, Some(&key_path))
            .expect("claustrum configuration is additive")
            .expect("claustrum entry is absent");
        assert!(change.after.contains("CK_MASTER_KEY_PATH"));
        // Compare the JSON-encoded form: on Windows the path's separators are
        // escaped in the written text, so a raw substring check reads false
        // against a correct file.
        let encoded_key_path = serde_json::to_string(&*key_path.to_string_lossy())
            .expect("path encodes as a JSON string");
        assert!(
            change.after.contains(&encoded_key_path),
            "generated config does not carry the key path {encoded_key_path}: {}",
            change.after
        );
        assert!(change
            .after
            .contains("without it any local process completing the handshake"));
    }

    /// The daemon delivers a storage descriptor in HELLO_ACK only when the
    /// config has a storage section; modules that open their store from the
    /// descriptor refuse to start without one. Core setup must write it, and
    /// must not conflict with an operator's explicit `data_home`.
    #[test]
    fn core_configuration_declares_sqlite_storage_and_keeps_an_explicit_data_home() {
        let root = fixture_path("core-storage");
        let fresh = root.join("fresh.jsonc");
        let change = plan_component(&fresh, Component::Core, root.path())
            .expect("plan")
            .expect("fresh config changes");
        apply(&change).expect("apply");
        let written: Value = serde_json::from_str(
            &jsonc_to_json(&fs::read_to_string(&fresh).expect("read")).expect("jsonc"),
        )
        .expect("json");
        assert_eq!(written["storage"]["backend"], "sqlite");
        assert!(
            written["storage"].get("data_home").is_none(),
            "no host path is written"
        );

        let explicit = root.join("explicit.jsonc");
        fs::write(
            &explicit,
            r#"{"version":1,"storage":{"backend":"sqlite","data_home":"/srv/ck"},"modules":{}}"#,
        )
        .expect("write");
        let change = plan_component(&explicit, Component::Core, root.path())
            .expect("plan")
            .expect("gateway is missing");
        apply(&change).expect("apply gateway");
        let written: Value = serde_json::from_str(&fs::read_to_string(&explicit).unwrap()).unwrap();
        assert_eq!(written["storage"]["data_home"], "/srv/ck");
        assert!(plan_component(&explicit, Component::Core, root.path())
            .expect("plan")
            .is_none());

        let other = root.join("other.jsonc");
        fs::write(
            &other,
            r#"{"version":1,"storage":{"backend":"postgres"},"modules":{}}"#,
        )
        .expect("write");
        let conflict = plan_component(&other, Component::Core, root.path()).expect_err("conflict");
        assert_eq!(conflict.key, "storage.backend");
    }

    #[test]
    fn conflicting_user_value_refuses_without_writing_a_byte() {
        let root = fixture_path("config-conflict");
        let config = root.join("subc.jsonc");
        let original = "{\n  // user-owned version\n  \"version\": 2\n}\n";
        fs::write(&config, original).expect("write fixture");

        let conflict = plan_component(&config, Component::Core, &root).expect_err("must refuse");
        assert_eq!(conflict.key, "version");
        assert_eq!(
            fs::read_to_string(&config).expect("read unchanged"),
            original
        );
    }

    #[test]
    fn pending_privileged_operator_prompt_requires_restart_only_on_a_live_host() {
        let keys = [
            "privileged_operator_prompt",
            "modules.example.enabled",
            "privileged_operator_prompt",
        ];
        assert_eq!(
            restart_required_from_pending_keys(true, keys),
            ["privileged_operator_prompt"]
        );
        assert!(restart_required_from_pending_keys(false, keys).is_empty());
        assert!(restart_required_from_pending_keys(true, ["modules.example.enabled"]).is_empty());
    }

    #[test]
    fn live_host_missing_storage_is_a_restart_required_section() {
        let root = fixture_path("pending-storage-restart");
        let config = root.join("subc.jsonc");
        fs::write(&config, r#"{"version":1}"#).expect("write");
        let keys =
            inspect_component_config(&config, Component::Core, root.path(), None, None, false)
                .expect("pending")
                .pending_keys;
        assert!(
            keys.iter().any(|key| key == "storage.backend"),
            "core would write storage.backend: {keys:?}"
        );
        assert_eq!(restart_required_from_pending_keys(true, &keys), ["storage"]);
        assert!(
            restart_required_from_pending_keys(false, &keys).is_empty(),
            "a stopped daemon starts on the new file"
        );
    }

    #[test]
    fn live_host_already_carrying_storage_backend_needs_no_restart() {
        let root = fixture_path("has-storage-restart");
        let config = root.join("subc.jsonc");
        fs::write(&config, r#"{"version":1,"storage":{"backend":"sqlite"}}"#).expect("write");
        let keys =
            inspect_component_config(&config, Component::Core, root.path(), None, None, false)
                .expect("pending")
                .pending_keys;
        assert_eq!(keys, ["modules.subc-mcp"]);
        assert!(restart_required_from_pending_keys(true, &keys).is_empty());
    }
    #[test]
    fn setup_new_module_configuration_is_reserved_and_registers_over_its_channel() {
        let binary_home = Path::new("bin");
        for (component, id) in [
            (Component::Fusiform, "fusiform"),
            (Component::Cingulate, "cingulate"),
            (Component::Entorhinal, "entorhinal"),
            (Component::Astrocyte, "astrocyte"),
            (Component::Striatum, "striatum"),
            (Component::Broca, "broca"),
            (Component::Cerebellum, "cerebellum"),
        ] {
            assert_eq!(
                desired_values_with_key(component, binary_home, Some(Path::new("key"))),
                BTreeMap::from([(
                    format!("modules.{id}"),
                    serde_json::json!({
                        "program": binary_home.join(platform_binary(&format!("ck-{id}"))),
                        "reserved": true,
                        "registration_channel": true,
                    })
                )])
            );
        }
    }

    #[test]
    fn setup_plexus_configuration_is_reserved_without_args_or_env() {
        let binary_home = Path::new("bin");
        assert_eq!(
            desired_values_with_key(Component::Plexus, binary_home, Some(Path::new("vault-key"))),
            BTreeMap::from([(
                "modules.plexus".into(),
                serde_json::json!({
                    "program": binary_home.join(platform_binary("ck-plexus")),
                    "reserved": true,
                    "registration_channel": true,
                })
            )])
        );
    }

    #[test]
    fn setup_occipital_reserves_its_capabilities_without_changing_other_bindings() {
        let root = fixture_path("occipital-capabilities");
        let path = root.join("subc.jsonc");
        fs::write(
            &path,
            r#"{"version":1,"reserved_capabilities":{"example/v1":"example"}}"#,
        )
        .unwrap();
        let change = plan_component(&path, Component::Occipital, root.path())
            .unwrap()
            .unwrap();
        let document: Value = serde_json::from_str(&jsonc_to_json(&change.after).unwrap()).unwrap();
        assert_eq!(
            document["reserved_capabilities"],
            serde_json::json!({
                "app-server/v1": "occipital",
                "tool-display/v1": "occipital",
                "example/v1": "example",
            })
        );
        assert_eq!(
            document["modules"]["occipital"],
            serde_json::json!({
                "program": root.join(platform_binary("ck-occipital")),
                "reserved": true,
                "registration_channel": true,
            })
        );

        fs::write(
            &path,
            r#"{"version":1,"reserved_capabilities":{"app-server/v1":"another-module"}}"#,
        )
        .unwrap();
        let conflict = plan_component(&path, Component::Occipital, root.path()).unwrap_err();
        assert_eq!(conflict.key, "reserved_capabilities.app-server/v1");
    }

    #[test]
    fn setup_stack_entries_include_only_the_required_supervisor_fields() {
        let bin = Path::new("bin");
        for (component, id, program, extra) in [
            (
                Component::Thalamus,
                "thalamus-harness",
                "ck-thalamus-harness",
                serde_json::json!({"carry_containment": true}),
            ),
            (
                Component::Prefrontal,
                "prefrontal",
                "ck-prefrontal",
                serde_json::json!({"health": {"on_degraded": "report", "critical": true}}),
            ),
            (
                Component::Colliculus,
                "colliculus",
                "ck-colliculus",
                serde_json::json!({}),
            ),
            (
                Component::Engram,
                "engram",
                "ck-engram",
                if cfg!(target_os = "macos") {
                    serde_json::json!({"env": {"MallocSpaceEfficient": "1"}})
                } else {
                    serde_json::json!({})
                },
            ),
            (Component::Motor, "motor", "ck-motor", serde_json::json!({})),
            (
                Component::Wernicke,
                "wernicke",
                "ck-wernicke",
                serde_json::json!({}),
            ),
        ] {
            let mut expected = serde_json::json!({
                "program": bin.join(platform_binary(program)),
                "reserved": true,
                "registration_channel": true,
            });
            expected
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(
                desired_values_with_key(component, bin, None),
                BTreeMap::from([(format!("modules.{id}"), expected)])
            );
        }
    }

    #[test]
    fn a_backup_entry_without_the_memory_line_is_kept_and_one_with_another_env_conflicts() {
        let bin = Path::new("/data/cortexkit/bin");
        let mut entry = serde_json::json!({
            "program": bin.join(platform_binary("ck-engram")),
            "reserved": true,
            "registration_channel": true,
        });
        let pending = |entry: &Value| {
            pending_values_against(
                &serde_json::json!({"version": 1, "modules": {"engram": entry}}),
                Component::Engram,
                bin,
                None,
                false,
            )
            .map_err(|conflict| conflict.key)
        };
        assert_eq!(pending(&entry), Ok(Vec::new()));
        entry["env"] = serde_json::json!({"OTHER": "1"});
        assert_eq!(pending(&entry), Err("modules.engram".to_string()));
    }
}
