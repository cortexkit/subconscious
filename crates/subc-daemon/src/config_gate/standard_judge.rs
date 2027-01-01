//! Whether Settings protection can go on without a question: nothing on this
//! computer differs from what `ck setup` installs, so there is nothing that a
//! person would have to look at.
//!
//! Every program of the same user may ask for this, and none of them may get a
//! change of its own approved that way. Three things take care of that. Only
//! what the service knows by itself counts as standard: the table in
//! `standard.rs`, signed releases, and the declarations of processes that the
//! service started from those releases. Values that would weaken the protection
//! don't count, even where Setup writes them, because the service can't tell who
//! wrote them. And the judgement is made again when the plan is applied, about
//! exactly the bytes that are approved.

use std::path::Path;

use serde_json::Value;
use subc_config::{Layer, LayerValue, Schema, ValidationContext};
use subc_control::config::{
    ConfigDifference, ConfigFileError, ConfigProgramOrigin, ConfigSafetyLevelEntry, SafetyLevel,
};

use super::release_rule::{genuine, kept_lists};
use super::safety_levels::{collect_marks, equal, summarize};
use super::*;
use crate::config_gate::{
    capture::{capture_known_program, parse_layer, CapturedFile, CapturedModule},
    daemon_settings::DAEMON_SETTINGS_MODULE,
    file_problem::{module_name, settings_file_problem},
    project_registry::{RegistryScope, RootSettings},
    proxy_change,
    standard::{self, codes, Installation, StandardModule},
    CapturedInput, InputKey,
};
use crate::program_origin::kept_lists::KeptLists;

/// The answer about one installation at one moment.
#[derive(Clone, Default)]
pub(super) struct Judgement {
    /// Empty for a standard installation.
    pub(super) not_standard: Vec<ConfigDifference>,
    /// The safety level that the settings match, if they match one.
    pub(super) safety_level: Option<SafetyLevel>,
}

/// What the judgement needs beside the bytes that would be approved. Reading
/// it can take long, so it's read before the owner's lock is taken.
#[derive(Default)]
pub(super) struct Evidence {
    pub(super) lists: KeptLists,
    /// Programs that modules start themselves and that aren't genuine, and
    /// projects with settings of their own.
    pub(super) differences: Vec<ConfigDifference>,
    /// The connection of each module that is ready, as the registry has it.
    pub(super) ready: BTreeMap<String, ConnectionId>,
}

/// Name and place of something that differs.
#[derive(Clone, Copy, Default)]
struct Found<'a> {
    module: Option<&'a str>,
    file: Option<&'a Path>,
    setting: Option<&'a str>,
    program: Option<&'a Path>,
}

fn differs(code: &str, found: Found<'_>, message: String) -> ConfigDifference {
    let mut row = ConfigDifference::new(code, message);
    row.module_id = found.module.map(str::to_owned);
    row.name = found.module.map(name);
    row.file = found.file.map(|path| path.to_string_lossy().into_owned());
    row.setting = found.setting.map(str::to_owned);
    row.program = found
        .program
        .map(|path| path.to_string_lossy().into_owned());
    row
}

/// The module's name for a person.
fn name(module: &str) -> String {
    module_name(module).to_owned()
}

impl RuntimeOwner {
    /// Remember where CortexKit is installed. Without it no installation is
    /// standard.
    pub(crate) fn with_installation(self, installation: Option<Installation>) -> Self {
        if let Some(installation) = installation {
            self.remember_installation(installation);
        }
        self
    }

    pub(super) fn remember_installation(&self, installation: Installation) {
        let _ = self.installation.set(installation);
    }

    pub(super) fn installation(&self) -> Option<&Installation> {
        self.installation.get()
    }

    /// Everything that is looked at without the owner's lock: the signed
    /// release lists, the programs that modules start themselves, and whether a
    /// project has settings. None of it is approved with the plan. A project's
    /// settings file still waits for its own approval when the project is
    /// opened, so a file that appears after this look isn't approved by it.
    async fn standard_evidence(
        self: &std::sync::Arc<Self>,
        projects: bool,
        ready: BTreeMap<String, ConnectionId>,
    ) -> Result<Evidence> {
        let (modules, mut evidence) = self
            .on_blocking(move |owner| {
                let modules = owner.modules_in_file()?;
                let lists = kept_lists();
                let differences = owner.changed_companions(&modules, &lists);
                let evidence = Evidence {
                    lists,
                    differences,
                    ready,
                };
                Ok((modules, evidence))
            })
            .await?;
        if projects {
            evidence
                .differences
                .extend(self.projects_with_settings(&modules).await);
        }
        Ok(evidence)
    }

    fn modules_in_file(&self) -> Result<BTreeSet<String>> {
        let document = CapturedFile::open(&self.capturer.daemon_path)?.parse()?;
        Ok(document["modules"]
            .as_object()
            .map(|modules| modules.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// The programs beside a module's own one that aren't genuine.
    fn changed_companions(
        &self,
        modules: &BTreeSet<String>,
        lists: &KeptLists,
    ) -> Vec<ConfigDifference> {
        let Some(installation) = self.installation() else {
            return Vec::new();
        };
        let mut looked_at = BTreeSet::new();
        let mut rows = Vec::new();
        for module in modules.iter().filter_map(|id| standard::module(id)) {
            // A placement record of a development computer names one file. Such
            // a build brings companions that no list knows.
            if own_program_is_placed(module, installation, lists) {
                continue;
            }
            for path in module.companion_paths(installation) {
                // Older lists give some of these files no checksum. Then
                // nothing can be said about them, and nothing is approved: the
                // module checks what it starts.
                if !path.exists() || !lists.can_check(&path) || !looked_at.insert(path.clone()) {
                    continue;
                }
                let known = capture_known_program(&path)
                    .ok()
                    .and_then(|(_, input, _)| genuine_input(lists, module, &input));
                if known.is_none() {
                    rows.push(not_a_release(module.id, &path));
                }
            }
        }
        rows
    }

    /// The projects and workspaces whose folder holds settings for a module.
    async fn projects_with_settings(&self, modules: &BTreeSet<String>) -> Vec<ConfigDifference> {
        if modules.is_empty() || !self.capturer.projects.provider_configured() {
            return Vec::new();
        }
        let scopes = modules
            .iter()
            .map(|module| (module.clone(), RegistryScope::all()))
            .collect();
        let revisions = match self.capturer.projects.capture_batch(&scopes).await {
            Ok((_, revisions)) => revisions,
            Err(error) => {
                tracing::info!(code = %error.code, detail = %error.detail, "the projects can't be listed for a standard installation");
                return vec![differs(
                    codes::PROJECTS_UNKNOWN,
                    Found::default(),
                    "CortexKit can't see right now whether a project has settings of its own."
                        .into(),
                )];
            }
        };
        let mut rows = BTreeMap::new();
        for (module, revision) in &revisions {
            for (path, settings) in revision.root_settings() {
                let found = Found {
                    module: Some(module),
                    file: Some(&path),
                    ..Found::default()
                };
                let row = match settings {
                    RootSettings::None => continue,
                    RootSettings::Present => differs(
                        codes::PROJECT_SETTINGS,
                        found,
                        format!("A project has settings of its own for {}.", name(module)),
                    ),
                    RootSettings::Unknown => differs(
                        codes::PROJECTS_UNKNOWN,
                        found,
                        format!(
                            "CortexKit can't read whether a project has settings of its own for {}.",
                            name(module)
                        ),
                    ),
                };
                rows.insert((module.clone(), path.clone()), row);
            }
        }
        rows.into_values().collect()
    }

    /// Judge what `captured` holds. The caller has read it under the lock, and
    /// approves exactly it.
    fn judge_standard(
        &self,
        state: &OwnerState,
        captured: &CapturedConfiguration,
        evidence: &Evidence,
    ) -> Judgement {
        let mut rows = Vec::new();
        let service = |code, message: &str| differs(code, Found::default(), message.to_owned());
        match state.store.loaded_admission_state().0 {
            // Whatever waits here waits for a person. It must not get approved
            // by turning on what is on already.
            StoreState::Stamped => rows.push(service(
                codes::ALREADY_ON,
                "Settings protection is on already. A change of the settings needs its own approval.",
            )),
            StoreState::StoreMissing | StoreState::StoreUnverified => rows.push(service(
                codes::APPROVAL_UNKNOWN,
                "CortexKit can't read what was approved on this computer before.",
            )),
            StoreState::Unstamped if state.store.was_turned_off() => rows.push(service(
                codes::TURNED_OFF_BEFORE,
                "Settings protection was on here before and is off now. Only you can turn it on again.",
            )),
            StoreState::Unstamped => {}
        }
        let Some(installation) = self.installation() else {
            rows.push(service(
                codes::UNKNOWN_MODULE,
                "CortexKit doesn't know where its programs are installed.",
            ));
            return Judgement {
                not_standard: rows,
                safety_level: None,
            };
        };
        let document = captured.daemon.parse().unwrap_or_default();
        self.judge_service_file(&document, installation, &mut rows);
        judge_programs(captured, evidence, &mut rows);
        judge_processes(state, captured, &mut rows);
        let mut levels = Vec::new();
        for (module, settings) in &captured.modules {
            judge_settings(module, settings, installation, &mut levels, &mut rows);
        }
        self.judge_refused_files(captured, &mut rows);
        self.judge_undeclared_files(state, &document, captured, evidence, &mut rows);
        rows.extend(evidence.differences.iter().cloned());
        rows.sort_by(|a, b| {
            (&a.module_id, &a.file, &a.setting).cmp(&(&b.module_id, &b.file, &b.setting))
        });
        Judgement {
            not_standard: rows,
            safety_level: summarize(&levels).0,
        }
    }

    fn judge_service_file(
        &self,
        document: &Value,
        installation: &Installation,
        rows: &mut Vec<ConfigDifference>,
    ) {
        let file = Some(self.capturer.daemon_path.as_path());
        for difference in standard::compare_service_settings(document) {
            let setting = format!("/{}", difference.member);
            let message = match difference.code {
                codes::DECLARATION_MISSING => {
                    "CortexKit's settings file lacks a line that keeps other programs out. Run ck upgrade.".into()
                }
                _ => format!(
                    "CortexKit's settings file has another value for {} than Setup writes.",
                    difference.member
                ),
            };
            let found = Found {
                file,
                setting: Some(&setting),
                ..Found::default()
            };
            rows.push(differs(difference.code, found, message));
        }
        for (module, entry) in document["modules"].as_object().into_iter().flatten() {
            for difference in standard::compare(module, entry, installation) {
                let setting = match difference.member.as_str() {
                    "" => format!("/modules/{module}"),
                    member => format!("/modules/{module}/{member}"),
                };
                let program = entry["program"].as_str().map(Path::new);
                let found = Found {
                    module: Some(module),
                    file,
                    setting: Some(&setting),
                    program: program.filter(|_| {
                        [codes::OTHER_PROGRAM, codes::UNKNOWN_MODULE].contains(&difference.code)
                    }),
                };
                rows.push(differs(
                    difference.code,
                    found,
                    entry_sentence(module, &difference),
                ));
            }
        }
    }

    fn judge_refused_files(
        &self,
        captured: &CapturedConfiguration,
        rows: &mut Vec<ConfigDifference>,
    ) {
        let refused = |module: &str, setting: &str, code: &str, reason: &str| {
            let file = self.settings_path(module);
            let mut error = ConfigFileError::new(code, reason);
            error.path = Some(file.to_string_lossy().into_owned());
            error.pointer = Some(setting.to_owned()).filter(|setting| !setting.is_empty());
            differs(
                codes::SETTINGS_FILE_REFUSED,
                Found {
                    module: Some(module),
                    file: Some(&file),
                    setting: error.pointer.as_deref(),
                    ..Found::default()
                },
                settings_file_problem(module, &error),
            )
        };
        for skipped in &captured.stamp_skipped {
            rows.push(refused(
                &skipped.module_id,
                &skipped.path,
                &skipped.code,
                &skipped.message,
            ));
        }
        if let Some(error) = &captured.daemon_file_error {
            let setting = error.settings_pointer().unwrap_or_default();
            rows.push(refused(
                DAEMON_SETTINGS_MODULE,
                setting,
                &error.code,
                &error.detail,
            ));
        }
    }

    /// Settings files of modules that never said which settings they have, for
    /// example because they never ran. Nobody can say what such a file does,
    /// unless the module works without having said it: then it takes no settings
    /// from CortexKit, and its file belongs to somebody else, such as a plugin.
    fn judge_undeclared_files(
        &self,
        state: &OwnerState,
        document: &Value,
        captured: &CapturedConfiguration,
        evidence: &Evidence,
        rows: &mut Vec<ConfigDifference>,
    ) {
        let refused = |module: &str| {
            captured
                .stamp_skipped
                .iter()
                .any(|skipped| skipped.module_id == module)
        };
        for module in document["modules"].as_object().into_iter().flatten() {
            let module = module.0;
            if captured.modules.contains_key(module)
                || refused(module)
                || takes_no_settings(state, captured, evidence, module)
            {
                continue;
            }
            if !self.has_only_setup_settings(module) {
                let file = self.settings_path(module);
                rows.push(differs(
                    codes::SETTINGS_NOT_DECLARED,
                    Found {
                        module: Some(module),
                        file: Some(&file),
                        ..Found::default()
                    },
                    format!(
                        "{} has a settings file, and CortexKit can't check it because the module hasn't run yet.",
                        name(module)
                    ),
                ));
            }
        }
    }

    /// Whether the settings file of `module` is absent or what Setup writes.
    pub(super) fn has_only_setup_settings(&self, module: &str) -> bool {
        match CapturedFile::open(&self.settings_path(module)).map(|file| file.bytes) {
            Ok(None) => true,
            Ok(Some(bytes)) => standard::settings_file(module).is_some_and(|written| {
                parse_layer(&bytes).is_ok_and(|found| {
                    parse_layer(written.as_bytes()).is_ok_and(|written| written == found)
                })
            }),
            Err(_) => false,
        }
    }

    fn settings_path(&self, module: &str) -> std::path::PathBuf {
        self.capturer.user_file_in_use(module)
    }
}

fn entry_sentence(module: &str, difference: &standard::Difference) -> String {
    let name = name(module);
    match difference.code {
        codes::UNKNOWN_MODULE => format!("{name} isn't a module that Setup installs."),
        codes::OTHER_PROGRAM => format!("{name} starts another program than CortexKit's own."),
        codes::ARGUMENTS => format!("{name} starts with other options than Setup writes."),
        codes::ENVIRONMENT => format!("{name} starts with other variables than Setup writes."),
        codes::VAULT_KEY_PATH => format!("{name} takes its key from a file that somebody chose."),
        codes::DECLARATION_MISSING => {
            format!(
                "The entry of {name} lacks a line that keeps other programs out. Run ck upgrade."
            )
        }
        _ => format!(
            "The entry of {name} has another value for {} than Setup writes.",
            difference.member
        ),
    }
}

fn not_a_release(module: &str, path: &Path) -> ConfigDifference {
    differs(
        codes::NOT_A_RELEASE,
        Found {
            module: Some(module),
            program: Some(path),
            ..Found::default()
        },
        format!(
            "A program file of {} isn't a CortexKit release this computer can check.",
            name(module)
        ),
    )
}

pub(super) fn genuine_input(
    lists: &KeptLists,
    module: &StandardModule,
    input: &CapturedInput,
) -> Option<ConfigProgramOrigin> {
    let path = Path::new(input.program_member("path")?);
    let sha256 = input.program_member("raw")?.strip_prefix("sha256:")?;
    genuine(lists, module, path, sha256)
}

fn own_program_is_placed(
    module: &StandardModule,
    installation: &Installation,
    lists: &KeptLists,
) -> bool {
    cfg!(feature = "dev-placement")
        && capture_known_program(&module.program_path(installation))
            .ok()
            .and_then(|(_, input, _)| genuine_input(lists, module, &input))
            == Some(ConfigProgramOrigin::Development)
}

fn judge_programs(
    captured: &CapturedConfiguration,
    evidence: &Evidence,
    rows: &mut Vec<ConfigDifference>,
) {
    for (key, input) in &captured.diagnostic.inputs {
        let InputKey::Program { module, path } = key else {
            continue;
        };
        let known = standard::module(module)
            .and_then(|module| genuine_input(&evidence.lists, module, input));
        if known.is_none() {
            rows.push(not_a_release(module, Path::new(path)));
        }
    }
}

/// Whether the approved program of `module` runs, is ready and has declared no
/// settings. If it declares some later, for example after an update, its file
/// waits for an approval like any change: nothing of it is approved now.
fn takes_no_settings(
    state: &OwnerState,
    captured: &CapturedConfiguration,
    evidence: &Evidence,
    module: &str,
) -> bool {
    // A process that is about to replace the running one counts, too.
    let declared = state.declarations.values().any(|(id, _)| id == module);
    !declared
        && evidence.ready.get(module).is_some_and(|connection| {
            state.delivery.has_reported_ready(*connection, module)
                && runs_approved_program(state, captured, module, *connection)
        })
}

/// Whether the process on `connection` was proven to run the file that would be
/// approved as the program of `module`.
fn runs_approved_program(
    state: &OwnerState,
    captured: &CapturedConfiguration,
    module: &str,
    connection: ConnectionId,
) -> bool {
    let Some(running) = state.delivery.proven_program_of(connection) else {
        return false;
    };
    captured.diagnostic.inputs.iter().any(|(key, input)| {
        matches!(key, InputKey::Program { module: id, .. } if id == module)
            && input
                .program_member("raw")
                .and_then(|raw| raw.strip_prefix("sha256:"))
                == Some(running.as_str())
    })
}

/// A module's settings are judged by what its process declared: which values
/// are built in, and which belong to a safety level. So that process must run
/// the very file that is approved. Without this look, somebody could start
/// another program in the module's place, let it declare weaker values as
/// built-in ones, and put the genuine file back.
fn judge_processes(
    state: &OwnerState,
    captured: &CapturedConfiguration,
    rows: &mut Vec<ConfigDifference>,
) {
    for module in captured.modules.keys() {
        if module == DAEMON_SETTINGS_MODULE {
            continue;
        }
        let approved = state
            .active_declarations
            .get(module)
            .is_some_and(|connection| runs_approved_program(state, captured, module, *connection));
        if !approved {
            rows.push(differs(
                codes::PROCESS_NOT_CHECKED,
                Found {
                    module: Some(module),
                    ..Found::default()
                },
                format!(
                    "CortexKit hasn't confirmed yet that {} runs from its program file. If this stays, run ck module restart {module}.",
                    name(module)
                ),
            ));
        }
    }
}

/// Compare the settings that `module`'s own file sets with the built-in ones.
fn judge_settings(
    module: &str,
    captured: &CapturedModule,
    installation: &Installation,
    levels: &mut Vec<ConfigSafetyLevelEntry>,
    rows: &mut Vec<ConfigDifference>,
) {
    let mut report = |code, setting: &str, message: String| {
        let found = Found {
            module: Some(module),
            file: Some(&captured.file.path),
            setting: Some(setting),
            ..Found::default()
        };
        rows.push(differs(code, found, message));
    };
    let differs_from_setup = |setting: &str| {
        if module == DAEMON_SETTINGS_MODULE && proxy_change::is_proxy_setting(setting) {
            // Setup writes it, too, but the service can't tell who wrote it.
            return crate::proxy_setting::UNCONFIRMED.to_owned();
        }
        format!(
            "{} has another value for {setting} than Setup or a safety level gives it.",
            name(module)
        )
    };
    let schema = &captured.schema;
    let Some((written, mut effective)) = own_settings(module, schema, &captured.file) else {
        // A module can still use the file, but automatic protection must not
        // treat a line nobody reviewed as a standard settings file.
        let unused = (module != DAEMON_SETTINGS_MODULE)
            .then(|| {
                let document = captured.file.parse().ok()?;
                let fit = schema
                    .fit_local_layer(
                        Layer::User,
                        &[],
                        &document,
                        &ValidationContext::new(module, None),
                    )
                    .ok()?;
                fit.left_out.into_iter().next()
            })
            .flatten();
        if let Some(part) = unused {
            let file = crate::privileged_prompt::path_from_home(
                &captured.file.path,
                crate::privileged_prompt::home_folders(),
            );
            report(
                codes::SETTINGS_FILE_REFUSED,
                &part.path,
                format!(
                    "CortexKit doesn't accept `{}` in {}.",
                    part.path.trim_start_matches('/'),
                    file.display()
                ),
            );
            return;
        }
        let reason = format!("CortexKit can't read the settings of {}.", name(module));
        report(codes::SETTINGS_FILE_REFUSED, "", reason);
        return;
    };
    // A line that has no effect, or another one than it says, can't be judged
    // by the effect.
    for setting in changed_settings(&written, &effective, Side::First) {
        report(
            codes::SETTING_CHANGED,
            &setting,
            differs_from_setup(&setting),
        );
    }
    let mut built_in = schema.settings_defaults().effective;
    let mut marks = Vec::new();
    if collect_marks(
        schema.normalized(),
        "",
        installation.system.name(),
        &mut marks,
    )
    .is_err()
    {
        marks.clear();
    }
    for mark in marks {
        let value = effective.pointer(&mark.path).cloned().unwrap_or_default();
        let default = built_in.pointer(&mark.path).cloned().unwrap_or_default();
        let is = |level| {
            mark.levels
                .get(level)
                .is_some_and(|choice| equal(&value, &choice.value, mark.set))
        };
        let matched: Vec<_> = SafetyLevel::ALL
            .into_iter()
            .filter(|level| is(*level))
            .collect();
        // A program that turned everything to Open and then the protection on
        // would leave a protection that asks nobody. So a value that only Open
        // has needs a look, also where it's the built-in one. Without a value for
        // Balanced, that level leaves the built-in value as it is.
        let strict = matched.iter().any(|level| *level != SafetyLevel::Open);
        let kept_by_balanced =
            equal(&value, &default, mark.set) && mark.levels.get(SafetyLevel::Balanced).is_none();
        if !strict && !kept_by_balanced {
            if matched.is_empty() && !equal(&value, &default, mark.set) {
                report(
                    codes::SETTING_CHANGED,
                    &mark.path,
                    differs_from_setup(&mark.path),
                );
            } else {
                report(
                    codes::LOOSER_THAN_BALANCED,
                    &mark.path,
                    format!(
                        "{} has the value of the safety level Open for {}, which protects less than Balanced.",
                        name(module),
                        mark.path
                    ),
                );
            }
        }
        levels.push(ConfigSafetyLevelEntry::new(
            module.into(),
            name(module),
            mark.path.clone(),
            mark.levels,
            value,
            matched,
        ));
        forget(&mut effective, &mark.path);
        forget(&mut built_in, &mark.path);
    }
    // What Setup writes itself, value by value: the person may have changed
    // something else in the same file.
    if let Some(setup) =
        standard::settings_file(module).and_then(|written| parse_layer(written.as_bytes()).ok())
    {
        for setting in settings(&setup) {
            if effective.pointer(&setting) == setup.pointer(&setting) {
                forget(&mut effective, &setting);
                forget(&mut built_in, &setting);
            }
        }
    }
    for setting in changed_settings(&effective, &built_in, Side::Both) {
        report(
            codes::SETTING_CHANGED,
            &setting,
            differs_from_setup(&setting),
        );
    }
}

/// The document of the module's own file, and the settings with it alone.
/// Settings of a fleet come from a person's own approval on another device,
/// not from a file here, so they aren't looked at.
fn own_settings(module: &str, schema: &Schema, file: &CapturedFile) -> Option<(Value, Value)> {
    let written = file.parse().ok()?;
    let layers = match file.bytes {
        Some(_) => vec![LayerValue::new(Layer::User, written.clone())],
        None => Vec::new(),
    };
    let effective = schema
        .review_tuple(&layers, &ValidationContext::new(module, None))
        .ok()?
        .effective;
    Some((without_editor_line(written), without_editor_line(effective)))
}

/// A settings file without its `$schema` line. That line tells an editor where
/// to look up the settings, older installers wrote it, and it changes nothing
/// in the module.
fn without_editor_line(mut document: Value) -> Value {
    if let Some(members) = document.as_object_mut() {
        if members.get("$schema").is_some_and(Value::is_string) {
            members.remove("$schema");
        }
    }
    document
}

fn forget(document: &mut Value, setting: &str) {
    if let Some(value) = document.pointer_mut(setting) {
        *value = Value::Null;
    }
}

/// Every place in a document that isn't a group.
fn settings(document: &Value) -> Vec<String> {
    changed_settings(document, &Value::Null, Side::First)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Only what the first document holds.
    First,
    Both,
}

/// The places at which two documents differ, as pointers. An absent value is
/// the same as `null`.
fn changed_settings(first: &Value, second: &Value, side: Side) -> Vec<String> {
    fn walk(first: &Value, second: &Value, side: Side, path: &str, found: &mut Vec<String>) {
        if first == second || side == Side::First && first.is_null() {
            return;
        }
        let empty = serde_json::Map::new();
        let members = |value: &Value| match value {
            Value::Null => Some(empty.clone()),
            value => value.as_object().cloned(),
        };
        let (Some(a), Some(b)) = (members(first), members(second)) else {
            found.push(path.to_owned());
            return;
        };
        let keys: BTreeSet<_> = match side {
            Side::First => a.keys().collect(),
            Side::Both => a.keys().chain(b.keys()).collect(),
        };
        for key in keys {
            let place = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
            let member = |object: &serde_json::Map<String, Value>| {
                object.get(key).cloned().unwrap_or_default()
            };
            walk(&member(&a), &member(&b), side, &place, found);
        }
    }
    let mut found = Vec::new();
    walk(first, second, side, "", &mut found);
    found
}

impl RuntimeOwner {
    /// Look at what a plan without edits needs to know about a standard
    /// installation: whether this is one, or which modules the plan adds. `ready`
    /// has the connection of each module that is ready.
    pub(crate) async fn judge_installation(
        self: &std::sync::Arc<Self>,
        mut prepared: PreparedPlan,
        ready: BTreeMap<String, ConnectionId>,
    ) -> Result<PreparedPlan> {
        let turns_on = prepared.kind == PlanKind::Stamp;
        let evidence = self.standard_evidence(turns_on, ready).await?;
        if !turns_on {
            prepared.evidence = Some(evidence);
            return Ok(prepared);
        }
        self.on_blocking(move |owner| {
            let state = owner.lock()?;
            prepared.standard = Some(owner.judge_standard(&state, &prepared.candidate, &evidence));
            drop(state);
            Ok(prepared)
        })
        .await
    }

    /// Look at everything again before the locks of an approval are taken.
    /// The owner keeps the evidence for [`Self::still_standard`].
    pub(crate) async fn recheck_standard(
        self: &std::sync::Arc<Self>,
        attempt: u64,
        ready: BTreeMap<String, ConnectionId>,
    ) -> Result<()> {
        let applies = self
            .on_blocking(move |owner| {
                let state = owner.lock()?;
                let digest = state.gate.approval_digest(attempt)?;
                let turns_on = state.gate.plans[&digest].is_standard()
                    || state.gate.asks_for_protection(attempt);
                let asks = turns_on || state.gate.asks_for_modules(attempt);
                Ok(asks.then_some((digest, turns_on)))
            })
            .await?;
        let Some((digest, turns_on)) = applies else {
            return Ok(());
        };
        let evidence = self.standard_evidence(turns_on, ready).await?;
        self.on_blocking(move |owner| {
            owner.lock()?.standard_evidence = Some((digest, evidence));
            Ok(())
        })
        .await
    }

    /// Refuse a plan if what let it go without a review isn't true any more.
    /// `current` was read under the lock that the approval publishes under, and
    /// the gate compares its bytes with the plan's.
    pub(super) fn still_standard(
        &self,
        state: &mut OwnerState,
        attempt: u64,
        digest: &Digest,
        current: &CapturedConfiguration,
    ) -> Result<()> {
        // The person said yes. The question named the proxy, if there is one, and
        // the gate compares its bytes.
        let said_yes = state.gate.asks_for_protection(attempt);
        let turns_on = state.gate.plans[digest].is_standard() || said_yes;
        if !turns_on && !state.gate.asks_for_modules(attempt) {
            return Ok(());
        }
        let evidence = state
            .standard_evidence
            .take()
            .filter(|(checked, _)| checked == digest)
            .map(|(_, evidence)| evidence)
            .ok_or_else(GateError::stale)?;
        if !turns_on {
            let plan = &state.gate.plans[digest];
            let now = self.module_set(&state.store, &plan.snapshot, &evidence);
            return if now.is_some() && now == plan.view.module_set {
                Ok(())
            } else {
                Err(GateError::stale())
            };
        }
        let judgement = self.judge_standard(state, current, &evidence);
        if let Some(row) = judgement
            .not_standard
            .iter()
            .find(|row| !(said_yes && proxy_change::a_yes_settles(row)))
        {
            tracing::info!(code = %row.code, detail = %row.message, "the installation changed since the plan was made");
            return Err(GateError::stale());
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "test-support"))]
#[path = "standard_judge_tests.rs"]
pub(super) mod tests;
