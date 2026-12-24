//! The program files that a plan's view shows to a person: where each comes
//! from, its version, and who signed it. None of it is part of what the person
//! approves. The plan itself binds the files by path, size and checksum.

use super::release_rule::{installed, kept_lists, origin, Programs};
use super::*;
use crate::config_gate::{CapturedInput, InputKey};
use crate::program_origin::kept_lists::KeptLists;
use subc_config::RecordedValue;
use subc_control::config::{
    ConfigProgram, ConfigProgramChange, ConfigProgramSigner, ConfigSignerState,
};

#[derive(Default)]
pub(super) struct ProgramRows {
    /// Set for a plan that approves only the program files of this module.
    pub(super) module: Option<String>,
    /// The program files that were approved for this module so far.
    pub(super) before: Programs,
    /// Every program file that turning settings approval on approves.
    pub(super) approved: Vec<ConfigProgram>,
    pub(super) changes: Vec<ConfigProgramChange>,
}

impl PreparedPlan {
    fn programs_now(&self) -> Programs {
        self.candidate
            .diagnostic
            .inputs
            .iter()
            .filter(|(key, _)| key.is_program())
            .map(|(key, input)| (key.clone(), input.clone()))
            .collect()
    }

    /// The modules that [`Self::describe_programs`] needs a name for.
    pub(crate) fn program_modules(&self) -> BTreeSet<String> {
        self.programs_now()
            .keys()
            .filter_map(|key| key.module().map(str::to_owned))
            .collect()
    }

    /// Fill in what a page shows about the programs of this plan. `names` has
    /// the modules' names for a person. This reads files and asks the system
    /// about signatures, so it runs on a blocking worker and without the
    /// owner's lock.
    pub(crate) fn describe_programs(&mut self, names: &BTreeMap<String, String>) {
        let rows = Rows {
            lists: kept_lists(),
            names,
        };
        if let Some(module) = &self.programs.module {
            let before = &self.programs.before;
            let mut now = self.candidate.diagnostic.programs(module);
            let mut keys: BTreeSet<InputKey> = before.keys().chain(now.keys()).cloned().collect();
            keys.retain(|key| {
                let same = before.get(key).zip(now.get(key));
                !same.is_some_and(|(before, now)| before.same_program(now))
            });
            now.retain(|key, _| keys.contains(key));
            let signers = signers(&now);
            self.programs.changes = keys
                .iter()
                .map(|key| {
                    let old = before.get(key).map(|input| {
                        // Another file is there now, so only what the approval
                        // recorded can say something about this one.
                        let state = recorded_signer(input).unwrap_or(ConfigSignerState::NotChecked);
                        rows.row(key, input, ConfigProgramSigner::new(state))
                    });
                    let new = now
                        .get(key)
                        .map(|input| rows.row(key, input, signers[key].clone()));
                    ConfigProgramChange::new(started_by(key), old, new)
                })
                .collect();
        } else if self.kind == PlanKind::Stamp {
            let now = self.programs_now();
            let signers = signers(&now);
            self.programs.approved = now
                .iter()
                .map(|(key, input)| rows.row(key, input, signers[key].clone()))
                .collect();
        }
    }
}

/// The path that a module starts this program by.
fn started_by(key: &InputKey) -> &str {
    match key {
        InputKey::Program { path, .. } => path,
        _ => "",
    }
}

struct Rows<'a> {
    lists: KeptLists,
    names: &'a BTreeMap<String, String>,
}

impl Rows<'_> {
    fn row(
        &self,
        key: &InputKey,
        input: &CapturedInput,
        signer: ConfigProgramSigner,
    ) -> ConfigProgram {
        let module = key.module().unwrap_or_default();
        let name = self.names.get(module).map_or(module, String::as_str);
        let path = input
            .program_member("path")
            .unwrap_or_else(|| started_by(key));
        let sha256 = input
            .program_member("raw")
            .and_then(|raw| raw.strip_prefix("sha256:"))
            .unwrap_or_default();
        let bytes = recorded(input, "length").and_then(serde_json::Value::as_u64);
        let shown = installed(&self.lists, key).map_or_else(
            || path.to_owned(),
            |installed| installed.name_for_a_person(path),
        );
        let mut row = ConfigProgram::new(module, name, shown, bytes.unwrap_or_default(), sha256);
        (row.origin, row.version) = origin(&self.lists, module, path, sha256);
        row.signer = signer;
        row
    }
}

fn recorded<'a>(input: &'a CapturedInput, member: &str) -> Option<&'a serde_json::Value> {
    match &input.value {
        RecordedValue::Value { value } => value.get(member),
        _ => None,
    }
}

/// What reading the file has already told about its signature. `None` when
/// only the system can tell who signed it.
fn recorded_signer(input: &CapturedInput) -> Option<ConfigSignerState> {
    if !cfg!(target_os = "macos") {
        return Some(ConfigSignerState::NotChecked);
    }
    if recorded(input, "signature_invalid").is_some() {
        return Some(ConfigSignerState::Invalid);
    }
    // A file without this member isn't a Mac program, for example a script.
    let hashes = recorded(input, "cdhashes").and_then(serde_json::Value::as_array);
    hashes
        .is_none_or(Vec::is_empty)
        .then_some(ConfigSignerState::Unsigned)
}

/// Who signed each of these installed files.
fn signers(programs: &Programs) -> BTreeMap<InputKey, ConfigProgramSigner> {
    let mut signers = BTreeMap::new();
    let mut unknown = Vec::new();
    for (key, input) in programs {
        match recorded_signer(input) {
            Some(state) => {
                signers.insert(key.clone(), ConfigProgramSigner::new(state));
            }
            None => unknown.push((key, input)),
        }
    }
    signers.extend(ask_signers(&unknown));
    signers
}

#[cfg(not(target_os = "macos"))]
fn ask_signers(_: &[(&InputKey, &CapturedInput)]) -> Vec<(InputKey, ConfigProgramSigner)> {
    Vec::new()
}

/// Ask macOS about the signatures, several at a time. A plan waits for the
/// answers, so after this time the rest stays unchecked.
#[cfg(target_os = "macos")]
fn ask_signers(programs: &[(&InputKey, &CapturedInput)]) -> Vec<(InputKey, ConfigProgramSigner)> {
    const ALL_ANSWERS: Duration = Duration::from_secs(8);
    const AT_ONCE: usize = 4;
    let unchecked = || ConfigProgramSigner::new(ConfigSignerState::NotChecked);
    let deadline = tokio::time::Instant::now() + ALL_ANSWERS;
    let runtime = tokio::runtime::Handle::try_current();
    let ask = |input: &CapturedInput| {
        let path = std::path::Path::new(input.program_member("path")?);
        // codesign opens the file itself, so the guard for our own reads
        // applies to it, too.
        if super::program_check::macos_guards(path) {
            return None;
        }
        let hashes: Vec<String> =
            serde_json::from_value(recorded(input, "cdhashes")?.clone()).ok()?;
        runtime.as_ref().ok()?.block_on(async {
            tokio::time::timeout_at(deadline, crate::code_signer::signer(path, &hashes))
                .await
                .ok()
        })
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut answers = Vec::new();
        while let Some((key, input)) =
            programs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        {
            answers.push(((*key).clone(), ask(input).unwrap_or_else(unchecked)));
        }
        answers
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..AT_ONCE.min(programs.len()))
            .map(|_| scope.spawn(work))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("a signature check doesn't panic"))
            .collect()
    })
}
